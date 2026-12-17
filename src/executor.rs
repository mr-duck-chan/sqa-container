use crate::{
    Job, ResultStore, Scheduler, Source,
    docker::{DockerManager, Output, Result},
    store::Capture,
};
use futures_util::{StreamExt, stream::FuturesUnordered};
use std::{io, num::NonZeroUsize, time::Instant};

pub struct Executor<'a> {
    manager: &'a DockerManager,
    scheduler: Scheduler,
    history: Option<ResultStore>,
}

impl<'a> Executor<'a> {
    pub fn new(manager: &'a DockerManager, limit: NonZeroUsize) -> Self {
        Self {
            manager,
            scheduler: Scheduler::new(limit),
            history: None,
        }
    }

    pub fn with_history(mut self) -> Result<Self> {
        self.history = Some(ResultStore::for_name(self.manager.name())?);
        Ok(self)
    }

    pub fn enqueue(&mut self, job: Job) -> Result<bool> {
        if matches!(job.source, Source::Commit { .. }) {
            return Err("los trabajos de commit requieren una copia exacta del SHA".into());
        }
        Ok(self.scheduler.enqueue(job))
    }

    /// Drain the queue. A failed job does not cancel unrelated work.
    pub async fn run(
        &mut self,
        emit: impl Fn(&Job, Output<'_>) -> io::Result<()>,
    ) -> Vec<(Job, Result<u8>)> {
        let mut active = FuturesUnordered::new();
        let mut results = Vec::new();
        let manager = self.manager;
        let record = self.history.is_some();
        let emit = &emit;
        loop {
            while let Some(running) = self.scheduler.try_start() {
                active.push(async move {
                    let job = running.job();
                    let started = Instant::now();
                    let mut capture = Capture::default();
                    let result = manager
                        .exec(&job.program, &job.args, |out| {
                            if record {
                                capture.push(&out);
                            }
                            emit(job, out)
                        })
                        .await;
                    (running.finish(), result, started.elapsed(), capture)
                });
            }
            match active.next().await {
                Some((job, outcome, duration, capture)) => {
                    if let Some(store) = &self.history
                        && let Err(error) = store.save(&job, &outcome, duration, capture)
                    {
                        eprintln!(
                            "SQA: no se pudo guardar el resultado de {}: {error}",
                            job.program
                        );
                    }
                    results.push((job, outcome));
                }
                None => return results,
            }
        }
    }
}
