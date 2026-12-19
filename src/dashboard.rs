use crate::{
    check,
    tui::{Log, Screen},
};
use crossterm::event::KeyCode;
use futures_util::future::join_all;
use ratatui::{
    layout::{Constraint, Layout},
    style::Stylize,
    text::Line,
    widgets::{Block, Row, Table, TableState},
};
use sqa_container::{
    ResultStore,
    docker::{DockerManager, Output, Result},
    registry,
};
use std::{
    cell::RefCell,
    env,
    future::Future,
    io::{self, IsTerminal},
    path::{Path, PathBuf},
    pin::Pin,
    rc::Rc,
    time::Duration,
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
        .and_then(|store| store.findings(None, None, true))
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

fn shown(path: &Path) -> String {
    match env::home_dir().and_then(|home| Some(Path::new("~").join(path.strip_prefix(home).ok()?)))
    {
        Some(short) => short.display().to_string(),
        None => path.display().to_string(),
    }
}

async fn open(path: PathBuf) -> Rc<Project> {
    let manager = DockerManager::connect(&path).await;
    Rc::new((path, manager.map_err(|error| error.to_string())))
}

/// Owns its list so projects can be added while a refresh is in flight.
fn sample_all(
    projects: &[Rc<Project>],
    delay: Duration,
) -> impl Future<Output = Vec<Sample>> + use<> {
    let projects = projects.to_vec();
    async move {
        sleep(delay).await;
        join_all(projects.iter().map(|project| sample(project))).await
    }
}

async fn add(projects: &mut Vec<Rc<Project>>, typed: &str) -> Result<String> {
    let typed = typed.trim();
    let path = match typed.strip_prefix("~/") {
        Some(rest) => env::home_dir()
            .ok_or("no se encontró el directorio personal")?
            .join(rest),
        None => PathBuf::from(typed),
    };
    let root = registry::register(&path)?;
    if projects.iter().any(|project| project.0 == root) {
        return Ok(format!("{} ya estaba registrado", shown(&root)));
    }
    let name = shown(&root);
    projects.push(open(root).await);
    Ok(format!("{name} añadido"))
}

pub async fn dashboard() -> Result<()> {
    if !io::stdout().is_terminal() {
        return Err("dashboard requiere una terminal".into());
    }
    let paths = registry::projects()?;
    let mut projects: Vec<Rc<Project>> = join_all(paths.into_iter().map(open)).await;
    let mut samples: Vec<Sample> = Vec::new();
    let mut sampling = Box::pin(sample_all(&projects, Duration::ZERO));
    let mut input: Option<String> = None;
    let log = RefCell::new(Log::default());
    let emit = |output: Output<'_>| {
        let (Output::Stdout(bytes) | Output::Stderr(bytes)) = output;
        log.borrow_mut().push(bytes);
        Ok(())
    };
    // shortcut: one action at a time across all projects; queue per project if that blocks work.
    let mut action: Option<Pin<Box<dyn Future<Output = Result<String>> + '_>>> = None;
    let mut status = String::from("cargando");
    let mut table = TableState::default().with_selected(0);
    let mut screen = Screen::new()?;
    let mut frames = interval(FRAME);
    let empty = Sample::default();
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
            let rows = projects.iter().enumerate().map(|(i, project)| {
                let s = samples.get(i).unwrap_or(&empty);
                Row::new([
                    shown(&project.0),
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
            frame.render_widget(log.borrow().tail(inner.height), inner);
            let help = match &input {
                Some(text) => Line::from(format!(
                    "Ruta del proyecto: {text}▏ · Enter añadir · Esc cancelar"
                )),
                None => Line::from(
                    "↑/↓ elegir · a añadir · s iniciar · x detener · c analizar · q salir",
                )
                .dim(),
            };
            frame.render_widget(help, foot);
        })?;
        tokio::select! {
            fresh = &mut sampling => {
                samples = fresh;
                if status == "cargando" {
                    status = match projects.is_empty() {
                        true => "sin proyectos: pulsa a para añadir uno".into(),
                        false => "listo".into(),
                    };
                }
                sampling = Box::pin(sample_all(&projects, REFRESH));
            }
            done = async { action.as_mut().unwrap().await }, if action.is_some() => {
                action = None;
                status = done.unwrap_or_else(|error| format!("error: {error}"));
                log.borrow_mut().line(&format!("SQA: {status}"));
                sampling = Box::pin(sample_all(&projects, Duration::ZERO));
            }
            pressed = screen.press() => {
                let Some(code) = pressed? else {
                    continue;
                };
                if let Some(text) = &mut input {
                    match code {
                        KeyCode::Enter => {
                            let typed = input.take().unwrap_or_default();
                            status = add(&mut projects, &typed)
                                .await
                                .unwrap_or_else(|error| format!("error: {error}"));
                            table.select(Some(projects.len().saturating_sub(1)));
                            sampling = Box::pin(sample_all(&projects, Duration::ZERO));
                        }
                        KeyCode::Esc => input = None,
                        KeyCode::Backspace => {
                            text.pop();
                        }
                        KeyCode::Char(c) => text.push(c),
                        _ => {}
                    }
                    continue;
                }
                let selected = table.selected().unwrap_or(0);
                match code {
                    KeyCode::Char('q') | KeyCode::Esc => return Ok(()),
                    KeyCode::Char('a') => input = Some(String::new()),
                    _ if selected >= projects.len() => {}
                    KeyCode::Down | KeyCode::Char('j') => {
                        table.select(Some((selected + 1).min(projects.len() - 1)));
                    }
                    KeyCode::Up | KeyCode::Char('k') => {
                        table.select(Some(selected.saturating_sub(1)));
                    }
                    KeyCode::Char(key @ ('s' | 'x' | 'c')) => {
                        if action.is_some() {
                            status = "espera a que termine la acción en curso".into();
                            continue;
                        }
                        let project = Rc::clone(&projects[selected]);
                        let name = shown(&project.0);
                        let (verb, done) = match key {
                            's' => ("iniciando", "iniciado"),
                            'x' => ("deteniendo", "detenido"),
                            _ => ("analizando", "analizado"),
                        };
                        status = format!("{verb} {name}");
                        log.borrow_mut().line(&format!("SQA: {status}"));
                        let emit = &emit;
                        action = Some(Box::pin(async move {
                            let (path, manager) = &*project;
                            let manager = manager.as_ref().map_err(String::clone)?;
                            let detail = match key {
                                's' => manager.start().await.map(|()| String::new())?,
                                'x' => manager.stop().await.map(|()| String::new())?,
                                _ => format!(", salida {}", check(path, emit).await?),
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
