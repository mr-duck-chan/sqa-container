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
    let project = project
        .canonicalize()
        .map_err(|error| format!("{error}: {}", project.display()))?;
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
        event::{AccessKind, CreateKind, Flag, ModifyKind, RemoveKind, RenameMode},
    };
    use std::time::Instant;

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

    #[test]
    fn reacts_only_to_synced_paths() {
        let root = Path::new("/project");
        for (path, expected) in [
            ("/project", true),
            ("/project/src/a.ts", true),
            ("/project/.gitignore", true),
            ("/project/.environment", true),
            ("/project/src/.git-keep", true),
            ("/project/env", true),
            ("/project/.git/index", false),
            ("/project/packages/a/.git/HEAD", false),
            ("/project/node_modules", false),
            ("/project/.env", false),
            ("/project/apps/web/.env.local", false),
            ("/project/.beads/db", false),
            ("/project/.codegraph/index", false),
            ("/project/.npmrc", false),
            ("/project/.ssh/key", false),
            ("/project/.aws/credentials", false),
            ("/other/src/a.ts", false),
            // Same prefix as text, but a sibling directory.
            ("/project-2/src/a.ts", false),
            ("src/a.ts", false),
        ] {
            let event = Event::new(EventKind::Modify(ModifyKind::Any)).add_path(path.into());
            assert_eq!(relevant(&event, root), expected, "{path}");
        }
    }

    #[test]
    fn reacts_to_every_kind_of_change_but_not_to_access() {
        let root = Path::new("/project");
        for (kind, expected) in [
            (EventKind::Any, true),
            (EventKind::Other, true),
            (EventKind::Create(CreateKind::File), true),
            (EventKind::Remove(RemoveKind::Folder), true),
            (EventKind::Modify(ModifyKind::Name(RenameMode::From)), true),
            (EventKind::Access(AccessKind::Any), false),
            (EventKind::Access(AccessKind::Read), false),
        ] {
            let event = Event::new(kind).add_path(root.join("a.ts"));
            assert_eq!(relevant(&event, root), expected, "{kind:?}");
            // Without paths there is nothing to look at.
            assert!(!relevant(&Event::new(kind), root), "{kind:?}");
        }
    }

    #[test]
    fn one_synced_path_is_enough() {
        let root = Path::new("/project");
        let ignored = Event::new(EventKind::Modify(ModifyKind::Any))
            .add_path("/other/a".into())
            .add_path(root.join(".git/index"));
        assert!(!relevant(&ignored, root));
        assert!(relevant(&ignored.add_path(root.join("a.ts")), root));
        // The system dropped events, so the paths it does report prove nothing.
        let rescan = Event::new(EventKind::Access(AccessKind::Any))
            .add_path(root.join(".git"))
            .set_flag(Flag::Rescan);
        assert!(relevant(&rescan, root));
    }

    #[tokio::test]
    async fn groups_a_burst_into_one_change() -> Result<()> {
        let (tx, mut events) = watch::channel(());
        let started = Instant::now();
        let burst = async {
            for _ in 0..4 {
                tx.send(()).unwrap();
                tokio::time::sleep(QUIET / 5).await;
            }
            Instant::now()
        };
        let (changed, last) = tokio::join!(
            async {
                changes(&mut events).await?;
                Result::Ok(Instant::now())
            },
            burst
        );
        assert!(changed? > last, "no esperó al final de la ráfaga");
        assert!(started.elapsed() >= QUIET);
        // The burst is consumed; only another edit wakes it again.
        assert!(timeout(QUIET * 2, changes(&mut events)).await.is_err());
        tx.send(())?;
        assert!(timeout(QUIET * 8, changes(&mut events)).await?.is_ok());
        Ok(())
    }

    #[tokio::test]
    async fn fails_when_the_watcher_is_gone() {
        let (tx, mut events) = watch::channel(());
        tx.send(()).unwrap();
        let (changed, ()) = tokio::join!(changes(&mut events), async move { drop(tx) });
        assert!(changed.is_err());
        assert!(changes(&mut events).await.is_err());
    }
}
