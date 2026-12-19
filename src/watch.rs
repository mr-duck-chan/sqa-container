use crate::run_one;
use notify::{Config, Event, RecommendedWatcher, RecursiveMode, Watcher};
use sqa_container::{
    Executor, Job, ResultStore, Source,
    docker::{DockerManager, LiveSync, Result, excluded},
};
use std::{num::NonZeroUsize, path::Path, time::Duration};
use tokio::{sync::watch, time::timeout};

const QUIET: Duration = Duration::from_millis(250);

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

pub async fn watch(project: &Path, mut job: Job, mut store: Option<ResultStore>) -> Result<()> {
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
    let mut stop = tokio::spawn(tokio::signal::ctrl_c());
    let mut generation = 0;
    loop {
        match live.sync_if_changed().await {
            Ok(true) => {
                generation += 1;
                job.source = Source::Continuous { generation };
                eprintln!("SQA: generación {generation}");
                let outcome;
                (job, outcome) = run_one(&mut executor, job, store.as_mut()).await?;
                match outcome {
                    Ok(code) => eprintln!("SQA: generación {generation}, salida {code}"),
                    Err(error) => eprintln!("SQA: {error}"),
                }
            }
            Ok(false) => {}
            Err(error) if generation == 0 => return Err(error),
            Err(error) => eprintln!("SQA: {error}"),
        }
        tokio::select! {
            biased;
            signal = &mut stop => return Ok(signal??),
            changed = changes(&mut events) => changed?,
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
