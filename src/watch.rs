use crate::{
    install, print, run_all,
    tui::{Key, Log, Screen},
};
use notify::{Config, Event, RecommendedWatcher, RecursiveMode, Watcher};
use sqa_container::{
    Executor, Job, ResultStore, Source,
    docker::{DockerManager, LiveSync, Output, Result, excluded},
};
use std::{
    cell::RefCell,
    io::{self, IsTerminal},
    num::NonZeroUsize,
    path::Path,
    time::Duration,
};
use tokio::{
    sync::watch,
    time::{interval, timeout},
};

const QUIET: Duration = Duration::from_millis(250);
const FRAME: Duration = Duration::from_millis(100);

fn relevant(event: &Event, root: &Path) -> bool {
    event.need_rescan()
        || (!event.kind.is_access()
            && event.paths.iter().any(|path| {
                path.strip_prefix(root)
                    .is_ok_and(|relative| !excluded(relative))
            }))
}

async fn changes(events: &mut watch::Receiver<()>) -> Result<()> {
    events.changed().await?;
    while let Ok(next) = timeout(QUIET, events.changed()).await {
        next?;
    }
    Ok(())
}

async fn key(screen: &mut Option<Screen>) -> io::Result<Option<Key>> {
    match screen {
        Some(screen) => screen.key().await,
        None => std::future::pending().await,
    }
}

pub async fn watch(
    project: &Path,
    mut jobs: Vec<Job>,
    mut store: Option<ResultStore>,
) -> Result<()> {
    let project = project.canonicalize()?;
    let manager = DockerManager::connect(&project).await?;
    let mut executor = Executor::new(&manager, NonZeroUsize::MIN).with_history()?;
    let mut live = LiveSync::new(&manager);
    // Only the latest change matters while a job is running.
    let (tx, mut events) = watch::channel(());
    let root = project.clone();
    let mut watcher = RecommendedWatcher::new(
        move |event: notify::Result<Event>| {
            match event {
                Ok(event) if !relevant(&event, &root) => return,
                Err(error) => eprintln!("SQA: {error}"),
                _ => {}
            }
            let _ = tx.send(());
        },
        Config::default().with_follow_symlinks(false),
    )?;
    watcher.watch(&project, RecursiveMode::Recursive)?;
    // Piped output keeps the plain log so scripts can read it.
    let mut screen = match io::stdout().is_terminal() {
        true => Some(Screen::new()?),
        false => None,
    };
    let tui = screen.is_some();
    let log = RefCell::new(Log::default());
    let mut status = String::from("sincronizando");
    let note = |status: &mut String, text: String| {
        if tui {
            log.borrow_mut().line(&format!("SQA: {text}"));
        } else {
            eprintln!("SQA: {text}");
        }
        *status = text;
    };
    let emit = |output: Output<'_>| match output {
        Output::Stdout(bytes) | Output::Stderr(bytes) if tui => {
            log.borrow_mut().push(bytes);
            Ok(())
        }
        output => print(output),
    };
    let draw = |screen: &mut Option<Screen>, status: &str, paused: bool| match screen {
        Some(screen) => {
            let pause = if paused { " · en pausa" } else { "" };
            screen.draw(
                &format!("{} · {status}{pause}", manager.name()),
                &mut log.borrow_mut(),
            )
        }
        None => Ok(()),
    };
    let mut frames = interval(FRAME);
    let mut stop = tokio::spawn(tokio::signal::ctrl_c());
    let mut generation = 0;
    let (mut forced, mut paused) = (false, false);
    loop {
        match live.sync_if_changed().await {
            Ok(changed) if changed || forced => {
                forced = false;
                generation += 1;
                for job in &mut jobs {
                    job.source = Source::Continuous { generation };
                }
                note(&mut status, format!("generación {generation}"));
                if generation == 1
                    && let Err(error) = install(&manager, false, &emit).await
                {
                    note(&mut status, error.to_string());
                }
                let run = run_all(&mut executor, jobs, store.as_mut(), &emit);
                tokio::pin!(run);
                let outcome;
                (jobs, outcome) = loop {
                    draw(&mut screen, &status, paused)?;
                    tokio::select! {
                        biased;
                        signal = &mut stop => return Ok(signal??),
                        done = &mut run => break done?,
                        pressed = key(&mut screen) => match pressed? {
                            Some(Key::Quit) => return Ok(()),
                            Some(Key::Rerun) => forced = true,
                            Some(Key::Pause) => paused = !paused,
                            Some(Key::Clear) => log.borrow_mut().clear(),
                            Some(Key::Scroll(up)) => log.borrow_mut().scroll(up),
                            None => {}
                        },
                        _ = frames.tick(), if tui => {}
                    }
                };
                match outcome {
                    Ok(code) => note(
                        &mut status,
                        format!("generación {generation}, salida {code}"),
                    ),
                    Err(error) => note(&mut status, error.to_string()),
                }
            }
            Ok(_) => {}
            Err(error) if generation == 0 => return Err(error),
            Err(error) => note(&mut status, error.to_string()),
        }
        loop {
            draw(&mut screen, &status, paused)?;
            tokio::select! {
                biased;
                signal = &mut stop => return Ok(signal??),
                pressed = key(&mut screen) => match pressed? {
                    Some(Key::Quit) => return Ok(()),
                    Some(Key::Rerun) => {
                        forced = true;
                        break;
                    }
                    // Resuming checks for edits made while paused.
                    Some(Key::Pause) if paused => {
                        paused = false;
                        break;
                    }
                    Some(Key::Pause) => paused = true,
                    Some(Key::Clear) => log.borrow_mut().clear(),
                    Some(Key::Scroll(up)) => log.borrow_mut().scroll(up),
                    None => {}
                },
                changed = changes(&mut events), if !paused => {
                    changed?;
                    break;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use notify::{
        EventKind,
        event::{AccessKind, Flag, ModifyKind},
    };

    #[test]
    fn checks_both_rename_paths_and_ignores_reads() {
        let root = Path::new("project");
        let event = Event::new(EventKind::Modify(ModifyKind::Any))
            .add_path(root.join("nested/node_modules/file"));
        assert!(!relevant(&event, root));
        assert!(relevant(&event.add_path(root.join("src/file")), root));
        let read = Event::new(EventKind::Access(AccessKind::Read)).add_path(root.join("src/file"));
        assert!(!relevant(&read, root));
        assert!(relevant(
            &Event::new(EventKind::Other).set_flag(Flag::Rescan),
            root
        ));
    }
}
