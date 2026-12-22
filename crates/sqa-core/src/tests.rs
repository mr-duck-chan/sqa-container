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

#[test]
fn background_jobs_deduplicate_apart_from_interactive_ones() {
    let mut queue = JobQueue::default();
    let slow = |source| Job {
        background: true,
        ..job(source, "src")
    };
    let commit = || Commit { sha: "abc".into() };
    assert!(queue.enqueue(slow(commit())));
    assert!(!queue.enqueue(slow(commit())));
    assert!(queue.enqueue(slow(Continuous { generation: 1 })));
    assert!(queue.enqueue(slow(Continuous { generation: 4 })));
    assert!(!queue.enqueue(slow(Continuous { generation: 3 })));
    // The same work asked for interactively is another job.
    assert!(queue.enqueue(job(commit(), "src")));
    assert!(queue.enqueue(job(Continuous { generation: 1 }, "src")));

    assert_eq!(
        queue.dequeue(),
        Some(job(Continuous { generation: 1 }, "src"))
    );
    assert_eq!(queue.dequeue(), Some(job(commit(), "src")));
    // Arrival order, whatever the source.
    assert_eq!(queue.dequeue(), Some(slow(commit())));
    assert_eq!(queue.dequeue(), Some(slow(Continuous { generation: 4 })));
    assert_eq!(queue.dequeue(), None);
}

#[rstest]
#[case::continuous(|| Continuous { generation: 1 })]
#[case::commit(|| Commit { sha: "abc".into() })]
fn different_commands_are_not_duplicates(#[case] source: fn() -> Source) {
    let mut queue = JobQueue::default();
    let command = |program: &str, args: &[&str]| Job {
        source: source(),
        program: program.into(),
        args: args.iter().map(|a| a.to_string()).collect(),
        background: false,
    };
    let commands: [(&str, &[&str]); 5] = [
        ("oxlint", &["a", "b"]),
        ("knip", &["a", "b"]),
        ("oxlint", &["b", "a"]),
        ("oxlint", &["a b"]),
        ("oxlint", &[]),
    ];
    for (program, args) in commands {
        assert!(queue.enqueue(command(program, args)), "{program} {args:?}");
        assert!(!queue.enqueue(command(program, args)), "{program} {args:?}");
    }
    for (program, args) in commands {
        assert_eq!(queue.dequeue(), Some(command(program, args)));
    }
    assert_eq!(queue.dequeue(), None);
}

#[test]
fn accepts_any_generation_once_the_pending_one_started() {
    let mut queue = JobQueue::default();
    let live = |generation| job(Continuous { generation }, "src");
    assert!(queue.enqueue(live(5)));
    assert_eq!(queue.dequeue(), Some(live(5)));
    assert!(queue.enqueue(live(5)));
    assert!(!queue.enqueue(live(4)));
    assert_eq!(queue.dequeue(), Some(live(5)));
    assert_eq!(queue.dequeue(), None);
}

#[test]
fn finishing_returns_the_job_and_frees_its_slot() {
    let mut scheduler = Scheduler::new(3.try_into().unwrap());
    for target in ["a", "b", "c", "d", "e"] {
        assert!(scheduler.enqueue(job(OnDemand, target)));
    }
    let a = scheduler.try_start().unwrap();
    let b = scheduler.try_start().unwrap();
    let c = scheduler.try_start().unwrap();
    assert!(scheduler.try_start().is_none());
    // Jobs may finish in any order.
    assert_eq!(b.finish(), job(OnDemand, "b"));
    let d = scheduler.try_start().unwrap();
    assert_eq!(d.job().args, ["d"]);
    assert!(scheduler.try_start().is_none());
    assert_eq!(a.finish().args, ["a"]);
    assert_eq!(c.finish().args, ["c"]);
    assert_eq!(scheduler.try_start().unwrap().job().args, ["e"]);
    assert!(scheduler.try_start().is_none());
}

#[test]
fn scheduler_reports_duplicates_and_outlives_its_running_jobs() {
    let mut scheduler = Scheduler::new(1.try_into().unwrap());
    let live = |generation| job(Continuous { generation }, "src");
    assert!(scheduler.enqueue(live(2)));
    assert!(!scheduler.enqueue(live(1)));
    let running = scheduler.try_start().unwrap();
    // The running job no longer counts as pending.
    assert!(scheduler.enqueue(live(1)));
    drop(scheduler);
    assert_eq!(running.finish(), live(2));
}

/// Every queue operation against an obvious, slow implementation of the same rules.
#[test]
fn queue_matches_a_naive_model() {
    let same_command = |a: &Job, b: &Job| {
        (a.background, &a.program, &a.args) == (b.background, &b.program, &b.args)
    };
    let mut seed: u64 = 42;
    let mut random = |bound: u64| {
        seed = seed
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (seed >> 33) % bound
    };
    let mut queue = JobQueue::default();
    let mut model: Vec<Job> = Vec::new();
    for step in 0..20_000 {
        // Slightly more arrivals than departures, so the queue is both long and empty at times.
        let arrivals = if step % 1_000 < 500 { 7 } else { 3 };
        if random(10) >= arrivals {
            let next = (0..model.len()).min_by_key(|&i| model[i].priority());
            let expected = next.map(|i| model.remove(i));
            assert_eq!(queue.dequeue(), expected, "step {step}");
            continue;
        }
        let (kind, number) = (random(3), random(4));
        let (background, target) = (random(3) == 0, random(3).to_string());
        let new = || Job {
            background,
            ..job(
                match kind {
                    0 => OnDemand,
                    1 => Continuous { generation: number },
                    _ => Commit {
                        sha: number.to_string(),
                    },
                },
                &target,
            )
        };
        let accepted = match new().source {
            OnDemand => true,
            Commit { .. } => !model.contains(&new()),
            Continuous { generation } => {
                let pending = model.iter().find_map(|j| match j.source {
                    Continuous { generation } if same_command(j, &new()) => Some(generation),
                    _ => None,
                });
                pending.is_none_or(|pending| generation > pending)
            }
        };
        assert_eq!(queue.enqueue(new()), accepted, "step {step}");
        if !accepted {
            continue;
        }
        // A newer generation takes the place of the pending one.
        let replaced = model.iter_mut().find(|j| {
            kind == 1 && matches!(j.source, Continuous { .. }) && same_command(j, &new())
        });
        match replaced {
            Some(pending) => *pending = new(),
            None => model.push(new()),
        }
    }
}
