use crate::{Job, Source};
use std::collections::VecDeque;

/// Pending jobs for one project. Lower priority numbers run first.
#[derive(Default)]
pub struct JobQueue {
    pending: [VecDeque<Job>; 4],
}

impl JobQueue {
    /// Returns false for duplicate or stale automatic jobs still in the queue.
    pub fn enqueue(&mut self, job: Job) -> bool {
        let queue = &mut self.pending[job.priority()];
        match job.source {
            Source::OnDemand => {}
            Source::Commit { .. } if queue.contains(&job) => return false,
            Source::Commit { .. } => {}
            Source::Continuous { generation } => {
                for pending in queue.iter_mut() {
                    if let Source::Continuous {
                        generation: current,
                    } = &mut pending.source
                        && pending.program == job.program
                        && pending.args == job.args
                    {
                        if generation <= *current {
                            return false;
                        }
                        *current = generation;
                        return true;
                    }
                }
            }
        }
        queue.push_back(job);
        true
    }

    pub fn dequeue(&mut self) -> Option<Job> {
        self.dequeue_ready(true)
    }

    pub(crate) fn dequeue_ready(&mut self, allow_background: bool) -> Option<Job> {
        let queue = self.pending.iter_mut().find(|q| !q.is_empty())?;
        if !allow_background && queue.front()?.background {
            return None;
        }
        queue.pop_front()
    }
}
