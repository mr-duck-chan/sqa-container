use crate::{
    Job, Scheduler, Source,
    docker::{DockerManager, Output, Result},
};
use futures_util::{StreamExt, stream::FuturesUnordered};
use std::{io, num::NonZeroUsize};

pub struct Executor<'a> {
    manager: &'a DockerManager,
    scheduler: Scheduler,
}

impl<'a> Executor<'a> {
    pub fn new(manager: &'a DockerManager, limit: NonZeroUsize) -> Self {
        Self {
            manager,
            scheduler: Scheduler::new(limit),
        }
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
        let emit = &emit;
        loop {
            while let Some(running) = self.scheduler.try_start() {
                active.push(async move {
                    let job = running.job();
                    let result = manager
                        .exec(&job.program, &job.args, |out| emit(job, out))
                        .await;
                    (running.finish(), result)
                });
            }
            match active.next().await {
                Some(result) => results.push(result),
                None => return results,
            }
        }
    }
}
