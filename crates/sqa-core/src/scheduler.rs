use crate::{Job, JobQueue};
use std::{num::NonZeroUsize, sync::Arc};

/// One scheduler per project, driven by the executor.
pub struct Scheduler {
    queue: JobQueue,
    limit: NonZeroUsize,
    slots: Arc<()>,
}

/// Keep this handle alive until the underlying process exits.
#[must_use = "dropping a running job releases its slot"]
pub struct RunningJob {
    job: Job,
    _slot: Arc<()>,
}

impl RunningJob {
    /// Release the slot and return the job for its result.
    pub fn finish(self) -> Job {
        self.job
    }

    pub fn job(&self) -> &Job {
        &self.job
    }
}

impl Scheduler {
    pub fn new(limit: NonZeroUsize) -> Self {
        Self {
            queue: JobQueue::default(),
            limit,
            slots: Arc::new(()),
        }
    }

    pub fn enqueue(&mut self, job: Job) -> bool {
        self.queue.enqueue(job)
    }

    /// Reserves a slot without blocking. Only an idle project starts background work.
    pub fn try_start(&mut self) -> Option<RunningJob> {
        // Only this scheduler can create handles. Workers can only release them.
        let active = Arc::strong_count(&self.slots) - 1;
        if active >= self.limit.get() {
            return None;
        }
        Some(RunningJob {
            job: self.queue.dequeue_ready(active == 0)?,
            _slot: Arc::clone(&self.slots),
        })
    }
}
