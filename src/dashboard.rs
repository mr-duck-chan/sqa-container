use crate::{
    analyzers, check, start,
    tui::{Log, Screen},
};
use crossterm::event::KeyCode;
use futures_util::future::join_all;
use ratatui::{
    layout::{Constraint, Layout},
    style::{Color, Stylize},
    text::Line,
    widgets::{Block, Row, Table, TableState},
};
use serde_json::Value;
use sqa_container::{
    ResultStore,
    docker::{DockerManager, Output, Result},
    profile, registry,
};
use std::{
    cell::RefCell,
    env,
    future::Future,
    io::{self, IsTerminal},
    path::{Path, PathBuf},
    pin::Pin,
    time::{Duration, Instant},
};
use tokio::time::{interval, sleep};

const REFRESH: Duration = Duration::from_secs(2);
const FRAME: Duration = Duration::from_millis(100);
const MIB: u64 = 1024 * 1024;

type Project = (PathBuf, std::result::Result<DockerManager, String>);

#[derive(Default)]
struct Sample {
    state: String,
    cpu: String,
    ram: String,
    findings: String,
}

async fn sample((path, manager): &Project) -> Sample {
    let findings = ResultStore::open(path)
        .and_then(|store| store.findings(None, None, false, true))
        .map(|s| match s["generation"].is_null() {
            true => "—".into(),
            false => format!("{} E · {} W", s["errors"], s["warnings"]),
        })
        .unwrap_or_else(|error| error.to_string());
    let manager = match manager {
        Ok(manager) => manager,
        Err(error) => {
            return Sample {
                state: error.clone(),
                findings,
                ..Default::default()
            };
        }
    };
    let container = match manager.status().await {
        Ok(Some(container)) => container,
        Ok(None) => {
            return Sample {
                state: "ausente".into(),
                findings,
                ..Default::default()
            };
        }
        Err(error) => {
            return Sample {
                state: error.to_string(),
                findings,
                ..Default::default()
            };
        }
    };
    let state = container.state.as_ref();
    let mut sample = Sample {
        state: state
            .and_then(|s| s.status)
            .map_or("desconocido".into(), |s| s.to_string()),
        findings,
        ..Default::default()
    };
    if state.and_then(|s| s.running) == Some(true) {
        match manager.usage().await {
            Ok(usage) => {
                sample.cpu = format!("{:.1}%", usage.cpu);
                sample.ram = format!("{} / {} MiB", usage.memory / MIB, usage.limit / MIB);
            }
            Err(error) => sample.cpu = error.to_string(),
        }
    }
    sample
}

/// One finding as `severity file:line:col message rule`, colored by severity.
fn detail(f: &Value) -> Line<'static> {
    let text = |k: &str| f[k].as_str().unwrap_or("-").to_owned();
    let num = |k: &str| f[k].as_u64().map_or("?".into(), |n| n.to_string());
    let severity = text("severity");
    let color = if severity == "error" {
        Color::Red
    } else {
        Color::Yellow
    };
    Line::from(vec![
        format!("{severity:<8}").fg(color).bold(),
        format!("{}:{}:{} ", text("file"), num("line"), num("column")).cyan(),
        text("message").into(),
        format!("  {}", text("rule")).dim(),
    ])
}

/// An analyzer's JSON summary as `analyzer · N archivos · E errores · W avisos`.
fn summary(s: &Value) -> Line<'static> {
    let count = |k: &str| s[k].as_u64().unwrap_or(0);
    let paint = |n: u64, text: String, color: Color| match n {
        0 => text.dim(),
        _ => text.fg(color).bold(),
    };
    let (errors, warnings) = (count("errors"), count("warnings"));
    let mut line = vec![s["analyzer"].as_str().unwrap_or("?").to_owned().bold()];
    // Knip, audit and tests do not report how many files they read.
    if let Some(files) = s["files"].as_u64() {
        line.extend([" · ".dim(), format!("{files} archivos").into()]);
    }
    line.extend([
        " · ".dim(),
        paint(errors, format!("{errors} errores"), Color::Red),
        // Accepted errors do not fail the check, so say how many of them do.
        match count("new_errors") {
            new if new < errors => format!(" ({new} nuevos)").into(),
            _ => "".into(),
        },
        " · ".dim(),
        paint(warnings, format!("{warnings} avisos"), Color::Yellow),
    ]);
    Line::from(line)
}

fn shown(path: &Path) -> String {
    match env::home_dir().and_then(|home| Some(Path::new("~").join(path.strip_prefix(home).ok()?)))
    {
        Some(short) => short.display().to_string(),
        None => path.display().to_string(),
    }
}

pub async fn dashboard() -> Result<()> {
    if !io::stdout().is_terminal() {
        return Err("dashboard requiere una terminal".into());
    }
    let mut screen = Screen::new()?;
    let log = RefCell::new(Log::default());
    let mut status = String::from("cargando");
    // Deleting a project reloads the list, which every borrow below depends on.
    while let Some(done) = session(&mut screen, &log, status).await? {
        status = done;
    }
    Ok(())
}

/// Runs until quit (`None`) or until a project is deleted (`Some(status)`).
async fn session(
    screen: &mut Screen,
    log: &RefCell<Log>,
    mut status: String,
) -> Result<Option<String>> {
    let paths = registry::projects()?;
    let projects: Vec<Project> = join_all(paths.into_iter().map(|path| async {
        let manager = DockerManager::connect(&path).await;
        (path, manager.map_err(|error| error.to_string()))
    }))
    .await;
    let sample_all = |delay| {
        let projects = &projects;
        async move {
            sleep(delay).await;
            join_all(projects.iter().map(sample)).await
        }
    };
    let mut samples: Vec<Sample> = projects.iter().map(|_| Sample::default()).collect();
    let mut sampling = Box::pin(sample_all(Duration::ZERO));
    let emit = |output: Output<'_>| {
        let mut log = log.borrow_mut();
        match output {
            // `check` captures each analyzer's report, so stdout only carries their JSON summaries.
            Output::Stdout(bytes) => match serde_json::from_slice::<Value>(bytes) {
                Ok(s) => log.styled(summary(&s)),
                Err(_) => log.push(bytes),
            },
            Output::Stderr(bytes) => log.push(bytes),
        }
        Ok(())
    };
    // shortcut: one action at a time across all projects; queue per project if that blocks work.
    let mut action: Option<Pin<Box<dyn Future<Output = Result<String>> + '_>>> = None;
    let mut deleting = false;
    let mut confirm = false;
    let mut table = TableState::default().with_selected(0);
    let mut frames = interval(FRAME);
    loop {
        screen.render(|frame| {
            let [head, list, output, foot] = Layout::vertical([
                Constraint::Length(1),
                Constraint::Length(projects.len() as u16 + 3),
                Constraint::Fill(1),
                Constraint::Length(1),
            ])
            .areas(frame.area());
            frame.render_widget(
                Line::from(format!("SQA · {} proyectos · {status}", projects.len()))
                    .bold()
                    .reversed(),
                head,
            );
            let rows = projects.iter().zip(&samples).map(|((path, _), s)| {
                Row::new([
                    shown(path),
                    s.state.clone(),
                    s.cpu.clone(),
                    s.ram.clone(),
                    s.findings.clone(),
                ])
            });
            let widths = [
                Constraint::Fill(3),
                Constraint::Fill(1),
                Constraint::Length(8),
                Constraint::Length(17),
                Constraint::Length(14),
            ];
            let header = Row::new(["Proyecto", "Estado", "CPU", "RAM", "Hallazgos"]).bold();
            frame.render_stateful_widget(
                Table::new(rows, widths)
                    .header(header)
                    .row_highlight_style(ratatui::style::Style::new().reversed())
                    .block(Block::bordered()),
                list,
                &mut table,
            );
            let block = Block::bordered().title("Salida");
            let inner = block.inner(output);
            frame.render_widget(block, output);
            frame.render_widget(log.borrow_mut().tail(inner.height), inner);
            let help = match confirm {
                true => "s confirmar · cualquier otra tecla cancela",
                false => "↑/↓ elegir · rueda/RePág/AvPág desplazar · m ratón/copiar · s iniciar · x detener · c analizar · t con tipos · l nivel · d eliminar · q salir",
            };
            frame.render_widget(Line::from(help).dim(), foot);
        })?;
        tokio::select! {
            fresh = &mut sampling => {
                samples = fresh;
                if projects.is_empty() {
                    status = "sin proyectos: ejecuta sqa-container register <directorio>".into();
                } else if status == "cargando" {
                    status = "listo".into();
                }
                sampling = Box::pin(sample_all(REFRESH));
            }
            done = async { action.as_mut().unwrap().await }, if action.is_some() => {
                action = None;
                status = done.unwrap_or_else(|error| format!("error: {error}"));
                log.borrow_mut().line(&format!("SQA: {status}"));
                if std::mem::take(&mut deleting) {
                    return Ok(Some(status));
                }
                sampling = Box::pin(sample_all(Duration::ZERO));
            }
            pressed = screen.press() => {
                let selected = table.selected().unwrap_or(0);
                let pressed = pressed?;
                let Some(pressed) = pressed else { continue };
                let Some((path, manager)) = projects.get(selected) else {
                    if matches!(pressed, KeyCode::Char('q') | KeyCode::Esc) {
                        return Ok(None);
                    }
                    continue;
                };
                if std::mem::take(&mut confirm) {
                    if pressed != KeyCode::Char('s') {
                        status = "eliminación cancelada".into();
                        continue;
                    }
                    // The lab is gone if this fails midway, so the list stays as it was.
                    deleting = true;
                    let name = shown(path);
                    status = format!("eliminando {name}");
                    log.borrow_mut().line(&format!("SQA: {status}"));
                    let Ok(manager) = manager else { continue };
                    action = Some(Box::pin(async move {
                        manager.remove().await?;
                        registry::unregister(path)?;
                        profile::forget(path)?;
                        Ok(format!("{name} eliminado"))
                    }));
                    continue;
                }
                if matches!(pressed, KeyCode::Char('q') | KeyCode::Esc) {
                    return Ok(None);
                }
                match Some(pressed) {
                    Some(KeyCode::Down | KeyCode::Char('j')) => {
                        table.select(Some((selected + 1).min(projects.len() - 1)));
                    }
                    Some(KeyCode::Up | KeyCode::Char('k')) => {
                        table.select(Some(selected.saturating_sub(1)));
                    }
                    Some(KeyCode::PageUp) => log.borrow_mut().scroll(true),
                    Some(KeyCode::PageDown) => log.borrow_mut().scroll(false),
                    Some(KeyCode::Char('l')) => {
                        let name = shown(path);
                        status = match profile::level(path)
                            .and_then(|l| profile::set_level(path, l.next()).map(|()| l.next()))
                        {
                            Ok(level) => format!("nivel de {name}: {}", level.name()),
                            Err(error) => format!("error: {error}"),
                        };
                    }
                    Some(KeyCode::Char('d')) => {
                        if action.is_some() {
                            status = "espera a que termine la acción en curso".into();
                        } else if manager.is_err() {
                            status = format!("{} no está disponible", shown(path));
                        } else {
                            confirm = true;
                            status = format!(
                                "¿Seguro que quieres eliminar {} y su contenedor? (s/n)",
                                shown(path)
                            );
                        }
                    }
                    Some(KeyCode::Char(key @ ('s' | 'x' | 'c' | 't'))) => {
                        if action.is_some() {
                            status = "espera a que termine la acción en curso".into();
                            continue;
                        }
                        let Ok(manager) = manager else {
                            status = format!("{} no está disponible", shown(path));
                            continue;
                        };
                        let name = shown(path);
                        let (verb, done) = match key {
                            's' => ("iniciando", "iniciado"),
                            'x' => ("deteniendo", "detenido"),
                            'c' => ("analizando", "analizado"),
                            _ => ("analizando con tipos", "analizado con tipos"),
                        };
                        status = format!("{verb} {name}");
                        log.borrow_mut().line(&format!("SQA: {status}"));
                        let emit = &emit;
                        action = Some(Box::pin(async move {
                            let detail = match key {
                                's' => start(manager, emit).await.map(|()| String::new())?,
                                'x' => manager.stop().await.map(|()| String::new())?,
                                _ => {
                                    let level = profile::level(path)?;
                                    let started = Instant::now();
                                    let code = check(path, analyzers(key == 't'), emit).await?;
                                    let took = started.elapsed();
                                    if let Some(severity) = level.severity() {
                                        let found = ResultStore::open(path)?
                                            .findings(None, severity, false, false)?;
                                        for f in found.as_array().into_iter().flatten() {
                                            log.borrow_mut().styled(detail(f));
                                        }
                                    }
                                    format!(", salida {code} en {took:.1?}")
                                }
                            };
                            Ok(format!("{name} {done}{detail}"))
                        }));
                    }
                    _ => {}
                }
            }
            _ = frames.tick(), if action.is_some() => {}
        }
    }
}
