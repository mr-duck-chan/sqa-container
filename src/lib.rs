pub mod docker;
mod node;
use std::collections::VecDeque;

mod scheduler;
pub use scheduler::{RunningJob, Scheduler};

#[derive(Debug, PartialEq, Eq)]
pub enum Source {
    OnDemand,
    Continuous { generation: u64 },
    Commit { sha: String },
}

#[derive(Debug, PartialEq, Eq)]
pub struct Job {
    pub source: Source,
    pub program: String,
    pub args: Vec<String>,
    pub background: bool,
}

impl Job {
    fn priority(&self) -> usize {
        if self.background {
            return 3;
        }
        match self.source {
            Source::OnDemand => 0,
            Source::Continuous { .. } => 1,
            Source::Commit { .. } => 2,
        }
    }
}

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

    fn dequeue_ready(&mut self, allow_background: bool) -> Option<Job> {
        let queue = self.pending.iter_mut().find(|q| !q.is_empty())?;
        if !allow_background && queue.front()?.background {
            return None;
        }
        queue.pop_front()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Source::*;
    use rstest::rstest;

    fn job(source: Source, target: &str) -> Job {
        Job {
            source,
            program: "oxlint".into(),
            args: vec![target.into()],
            background: false,
        }
    }

    #[rstest]
    #[case::on_demand(OnDemand)]
    #[case::continuous(Continuous { generation: 1 })]
    #[case::commit(Commit { sha: "abc".into() })]
    fn orders_by_priority_then_arrival(#[case] background_source: Source) {
        let mut queue = JobQueue::default();
        queue.enqueue(Job {
            background: true,
            ..job(background_source, "slow")
        });
        queue.enqueue(job(Commit { sha: "abc".into() }, "commit"));
        queue.enqueue(job(Continuous { generation: 1 }, "live"));
        queue.enqueue(job(OnDemand, "first"));
        queue.enqueue(job(OnDemand, "second"));
        queue.enqueue(job(OnDemand, "second"));

        for target in ["first", "second", "second", "live", "commit", "slow"] {
            assert_eq!(queue.dequeue().unwrap().args, [target]);
        }
        assert_eq!(queue.dequeue(), None);
    }

    #[test]
    fn keeps_latest_pending_generation_per_command() {
        let mut queue = JobQueue::default();
        let live = |generation, target| job(Continuous { generation }, target);
        assert!(queue.enqueue(live(1, "a.ts")));
        assert!(queue.enqueue(live(2, "b.ts")));
        assert!(queue.enqueue(live(3, "a.ts")));
        assert!(!queue.enqueue(live(2, "a.ts")));
        assert!(!queue.enqueue(live(3, "a.ts")));
        assert_eq!(queue.dequeue(), Some(live(3, "a.ts")));
        assert_eq!(queue.dequeue(), Some(live(2, "b.ts")));
        assert_eq!(queue.dequeue(), None);
    }

    #[test]
    fn deduplicates_only_pending_jobs_for_the_same_commit() {
        let mut queue = JobQueue::default();
        let check = |sha: &str| job(Commit { sha: sha.into() }, "src");
        assert!(queue.enqueue(check("abc")));
        assert!(!queue.enqueue(check("abc")));
        assert!(queue.enqueue(check("def")));
        assert_eq!(queue.dequeue(), Some(check("abc")));
        assert!(queue.enqueue(check("abc")));
        assert_eq!(queue.dequeue(), Some(check("def")));
    }

    #[test]
    fn full_scheduler_keeps_pending_jobs_and_rechecks_priority() {
        let mut scheduler = Scheduler::new(1.try_into().unwrap());
        assert!(scheduler.try_start().is_none());
        scheduler.enqueue(job(OnDemand, "running"));
        let running = scheduler.try_start().unwrap();
        scheduler.enqueue(job(Continuous { generation: 1 }, "live"));
        assert!(scheduler.try_start().is_none());
        scheduler.enqueue(job(Continuous { generation: 2 }, "live"));
        scheduler.enqueue(job(OnDemand, "urgent"));
        drop(running);
        assert_eq!(scheduler.try_start().unwrap().job().args, ["urgent"]);
        assert_eq!(
            scheduler.try_start().unwrap().job(),
            &job(Continuous { generation: 2 }, "live")
        );
        assert!(scheduler.try_start().is_none());
    }

    #[test]
    fn background_waits_for_idle_and_leaves_room_for_interactive_work() {
        let mut scheduler = Scheduler::new(2.try_into().unwrap());
        scheduler.enqueue(job(OnDemand, "first"));
        for target in ["slow", "later"] {
            scheduler.enqueue(Job {
                background: true,
                ..job(OnDemand, target)
            });
        }
        let first = scheduler.try_start().unwrap();
        assert!(scheduler.try_start().is_none());
        drop(first);
        let slow = scheduler.try_start().unwrap();
        assert_eq!(slow.job().args, ["slow"]);
        assert!(scheduler.try_start().is_none());
        scheduler.enqueue(job(OnDemand, "urgent"));
        let urgent = scheduler.try_start().unwrap();
        assert_eq!(urgent.job().args, ["urgent"]);
        scheduler.enqueue(job(OnDemand, "next"));
        assert!(scheduler.try_start().is_none());
        std::thread::spawn(move || drop(urgent)).join().unwrap();
        assert_eq!(scheduler.try_start().unwrap().job().args, ["next"]);
        drop(slow);
        assert_eq!(scheduler.try_start().unwrap().job().args, ["later"]);
    }
}
