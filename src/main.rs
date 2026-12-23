mod cli;
mod dashboard;
mod tui;
mod watch;

use clap::Parser;
use cli::Cli;
use sqa_container::{
    Executor, Job, ResultStore, Source, analyzer,
    docker::{DockerManager, LiveSync, Output, Result},
    registry,
};
use std::{
    fmt::Display,
    io::{self, Write},
    num::NonZeroUsize,
    path::Path,
    process::ExitCode,
};

fn results(project: &Path, id: Option<i64>) -> Result<()> {
    let store = ResultStore::open(project)?;
    match id {
        Some(id) => say(store.get(id)?)?,
        None => say(serde_json::to_string(&store.recent()?)?)?,
    }
    Ok(())
}

/// `println!` panics when the reader closes the pipe early, as `head` does; that is not an error.
fn say(line: impl Display) -> io::Result<()> {
    match writeln!(io::stdout(), "{line}") {
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        written => written,
    }
}

fn print(output: Output<'_>) -> io::Result<()> {
    match output {
        Output::Stdout(bytes) => io::stdout().write_all(bytes),
        Output::Stderr(bytes) => io::stderr().write_all(bytes),
    }
}

/// Also returns whether the job failed, counting the errors its baseline accepts.
async fn run_one(
    executor: &mut Executor<'_>,
    job: Job,
    store: Option<&mut ResultStore>,
    emit: &dyn Fn(Output<'_>) -> io::Result<()>,
) -> Result<(Job, Result<u8>, bool)> {
    let scan = match store {
        Some(db) => Some((db.begin(&job.program)?, db)),
        None => None,
    };
    // The history preview is truncated, so parse the original stream instead.
    let report = std::cell::RefCell::new(Vec::new());
    executor.enqueue(job)?;
    let mut results = executor
        .run(|_, output| match output {
            Output::Stdout(bytes) if scan.is_some() => report.borrow_mut().write_all(bytes),
            output => emit(output),
        })
        .await;
    let (job, outcome) = results.pop().ok_or("trabajo sin resultado")?;
    let mut failed = true;
    let outcome = outcome.and_then(|code| {
        if let Some((generation, db)) = scan {
            let summary = db.publish(&job.program, generation, code, &report.into_inner())?;
            emit(Output::Stdout(format!("{summary}\n").as_bytes()))?;
            failed = summary["errors"] != 0;
            // Tools disagree on exit codes (Knip and audit exit 1 on warnings); new errors decide.
            return Ok(u8::from(summary["new_errors"] != 0));
        }
        failed = code != 0;
        Ok(code)
    });
    Ok((job, outcome, failed))
}

/// Run jobs in order; one failing does not skip the rest, except the load test after a failed
/// build, which would measure an old one. Returns the highest exit code.
async fn run_all(
    executor: &mut Executor<'_>,
    jobs: Vec<Job>,
    mut store: Option<&mut ResultStore>,
    emit: &dyn Fn(Output<'_>) -> io::Result<()>,
) -> Result<(Vec<Job>, Result<u8>)> {
    let (mut done, mut code) = (Vec::new(), Ok(0));
    let mut build_failed = false;
    for job in jobs {
        if build_failed && job.program == "sqa-load" {
            emit(Output::Stderr(
                "SQA: load omitido porque falló el build\n".as_bytes(),
            ))?;
            done.push(job);
            continue;
        }
        let (job, outcome, failed) = run_one(executor, job, store.as_deref_mut(), emit).await?;
        build_failed |= failed && job.program == "sqa-build";
        done.push(job);
        code = match (code, outcome) {
            (Ok(a), Ok(b)) => Ok(a.max(b)),
            (Err(e), _) | (_, Err(e)) => Err(e),
        };
    }
    Ok((done, code))
}

fn job(program: &str, args: Vec<&str>) -> Job {
    Job {
        source: Source::OnDemand,
        program: program.into(),
        args: args.into_iter().map(String::from).collect(),
        background: false,
    }
}

/// Oxlint, jscpd, Knip, Secretlint, the dependency audit, the tests, dependency weight,
/// RSC boundaries, the build and, last because it serves that build, a load test of `start`.
fn analyzers(type_check: bool) -> Vec<Job> {
    // `start` installs dependencies into the workspace, even in projects without a .gitignore.
    let mut args = vec!["--threads", "1", "--format", "json"];
    args.extend(["--ignore-pattern", "**/node_modules/**"]);
    if type_check {
        args.extend(["--type-aware", "--type-check"]);
    }
    args.push(".");
    vec![
        job("oxlint", args),
        job("sqa-jscpd", vec!["."]),
        job("sqa-knip", vec![]),
        job(
            "secretlint",
            vec![
                "--secretlintrc",
                "/opt/sqa/secretlintrc.json",
                // Test fixtures hold fake credentials; the project's .secretlintignore still applies.
                "--secretlintignore",
                "/opt/sqa/secretlintignore",
                "--format",
                "json",
                "**/*",
            ],
        ),
        job("sqa-audit", vec![]),
        job("sqa-test", vec![]),
        job("sqa-deps", vec![]),
        job("sqa-rsc", vec![]),
        job("sqa-build", vec![]),
        job("sqa-load", vec![]),
    ]
}

/// Too slow, or unrelated to the edited code, to repeat on every save.
const NOT_WATCHED: [&str; 5] = ["audit", "test", "deps", "build", "load"];

/// `only` wins over the reduced set that `watch` runs by default.
fn select(mut jobs: Vec<Job>, watch: bool, only: &[String], skip: &[String]) -> Vec<Job> {
    jobs.retain(|job| {
        let name = analyzer(&job.program).expect("analyzers() solo crea analizadores");
        let listed = |names: &[String]| names.iter().any(|n| n == name);
        match only.is_empty() {
            true => !listed(skip) && !(watch && NOT_WATCHED.contains(&name)),
            false => listed(only),
        }
    });
    jobs
}

/// Start the lab, sync the project and install its dependencies, which persist in the volume.
async fn start(manager: &DockerManager, emit: &dyn Fn(Output<'_>) -> io::Result<()>) -> Result<()> {
    manager.start().await?;
    manager.sync().await?;
    install(manager, true, emit).await
}

/// Install the synced project's dependencies; with `always` false, only when node_modules is missing.
pub(crate) async fn install(
    manager: &DockerManager,
    always: bool,
    emit: &dyn Fn(Output<'_>) -> io::Result<()>,
) -> Result<()> {
    // Bun reads npm, Yarn and pnpm lockfiles. --no-save keeps it from writing a lockfile
    // the host does not have; --ignore-scripts keeps package install scripts from running.
    let script = r#"[ -f package.json ] || exit 0
[ "$1" = always ] || [ ! -d node_modules ] || exit 0
exec >&2
bun install --no-save --ignore-scripts || exit
[ "$1" = always ] || exit 0
# Bun keeps dropped packages, and `bun prune` only trusts a bun.lock that matches package.json.
# Write one, then put back every file Bun may rewrite; sync.cjs does it if the lab dies before.
own=/workspace/.sqa-lock
prune() {
    # `exec` left its shared lock on descriptor 3: make it exclusive, so no job sees those files.
    flock -n 3 && stage=$(mktemp -d /workspace/.sqa-stage-XXXXXX) && mkdir "$stage/own" || return
    for f in package.json bun.lock bun.lockb yarn.lock; do
        [ ! -f "$f" ] || cp -p "$f" "$stage/own" || return
    done
    mv -T "$stage/own" "$own" || return
    bun install --lockfile-only --save-text-lockfile --ignore-scripts --silent
    # Bun writes no lockfile for a project without dependencies.
    [ -f bun.lock ] || echo '{"lockfileVersion":1,"workspaces":{"":{}},"packages":{}}' > bun.lock
    bun prune
    status=$?
    rm -f bun.lock yarn.lock
    cp -p "$own"/* . && mv "$own" "$stage" && rm -r "$stage" || exit
    return "$status"
}
# shortcut: if bunfig.toml stops Bun from saving a lockfile, this only warns; override it if a project needs that.
prune || echo 'SQA: node_modules puede conservar dependencias que ya no usas'"#;
    let mode = if always { "always" } else { "missing" };
    let args = ["-c", script, "sqa", mode].map(String::from);
    match manager.exec("sh", &args, emit).await? {
        0 => Ok(()),
        code => Err(format!("falló la instalación de dependencias (salida {code})").into()),
    }
}

/// Sync and analyze once, returning the highest analyzer exit code.
async fn check(
    path: &Path,
    jobs: Vec<Job>,
    emit: &dyn Fn(Output<'_>) -> io::Result<()>,
) -> Result<u8> {
    let mut store = ResultStore::open(path)?;
    let manager = DockerManager::connect(path).await?;
    LiveSync::new(&manager).sync_if_changed().await?;
    // Labs started before `start` installed dependencies, or whose volume was reset.
    install(&manager, false, emit).await?;
    let mut executor = Executor::new(&manager, NonZeroUsize::MIN).with_history()?;
    run_all(&mut executor, jobs, Some(&mut store), emit)
        .await?
        .1
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    run(Cli::parse()).await.unwrap_or_else(|error| {
        // Docker's client keeps the reason, such as a refused connection, only in the source.
        let mut message = error.to_string();
        let mut source = error.source();
        while let Some(cause) = source {
            let text = cause.to_string();
            if !message.contains(&text) {
                message = format!("{message}: {text}");
            }
            source = cause.source();
        }
        // `eprintln!` would panic if the reader of stderr is gone too, as in `2>&1 | head`.
        let _ = writeln!(io::stderr(), "Error: {message}");
        ExitCode::FAILURE
    })
}

async fn run(cli: Cli) -> Result<ExitCode> {
    let manager = match cli {
        Cli::Findings {
            project,
            file,
            severity,
            new,
            summary,
        } => {
            let store = ResultStore::open(&project.path)?;
            say(store.findings(file.as_deref(), severity.as_deref(), new, summary)?)?;
            return Ok(ExitCode::SUCCESS);
        }
        Cli::Check {
            project,
            watch,
            type_check,
            only,
            skip,
        } => {
            let jobs = select(analyzers(type_check), watch, &only, &skip);
            if watch {
                let store = ResultStore::open(&project.path)?;
                watch::watch(&project.path, jobs, Some(store)).await?;
                return Ok(ExitCode::SUCCESS);
            }
            return Ok(ExitCode::from(check(&project.path, jobs, &print).await?));
        }
        Cli::Baseline(project) => {
            let accepted = ResultStore::open(&project.path)?.accept()?;
            say(format_args!("aceptados={accepted}"))?;
            return Ok(ExitCode::SUCCESS);
        }
        Cli::Register(project) => {
            say(registry::register(&project.path)?.display())?;
            return Ok(ExitCode::SUCCESS);
        }
        Cli::Dashboard => {
            dashboard::dashboard().await?;
            return Ok(ExitCode::SUCCESS);
        }
        Cli::Results { project, id } => {
            results(&project.path, id)?;
            return Ok(ExitCode::SUCCESS);
        }
        Cli::Watch(exec) => {
            let (path, job) = exec.into_parts();
            watch::watch(&path, vec![job], None).await?;
            return Ok(ExitCode::SUCCESS);
        }
        Cli::Run(exec) => {
            let (path, job) = exec.into_parts();
            let manager = DockerManager::connect(&path).await?;
            let mut executor = Executor::new(&manager, NonZeroUsize::MIN).with_history()?;
            let (_, code, _) = run_one(&mut executor, job, None, &print).await?;
            return Ok(ExitCode::from(code?));
        }
        Cli::Start(project) => {
            let manager = DockerManager::connect(&project.path).await?;
            start(&manager, &print).await?;
            registry::register(&project.path)?;
            manager
        }
        Cli::Stop(project) => {
            let manager = DockerManager::connect(&project.path).await?;
            manager.stop().await?;
            manager
        }
        Cli::Status(project) => DockerManager::connect(&project.path).await?,
        Cli::Sync(project) => {
            let manager = DockerManager::connect(&project.path).await?;
            let report = manager.sync().await?;
            say(format_args!(
                "copiados={} eliminados={}",
                report.copied, report.removed
            ))?;
            manager
        }
    };
    let state = manager.status().await?;
    let status = state
        .as_ref()
        .and_then(|c| c.state.as_ref()?.status)
        .map(|s| s.to_string());
    say(format_args!(
        "{} {}",
        manager.name(),
        status.as_deref().unwrap_or("ausente")
    ))?;
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqa_container::ANALYZERS;

    #[test]
    fn selects_analyzers() {
        let names = |watch, only: &[&str], skip: &[&str]| {
            let list = |names: &[&str]| names.iter().map(|n| n.to_string()).collect::<Vec<_>>();
            select(analyzers(false), watch, &list(only), &list(skip))
                .iter()
                .map(|job| analyzer(&job.program).unwrap())
                .collect::<Vec<_>>()
        };
        assert_eq!(names(false, &[], &[]).len(), 10);
        assert_eq!(
            names(true, &[], &["knip"]),
            ["oxlint", "jscpd", "secretlint", "rsc"]
        );
        assert_eq!(names(true, &["test"], &[]), ["test"]);
        assert!(!names(false, &[], &["load"]).contains(&"load"));
    }

    fn selected(watch: bool, only: &[&str], skip: &[&str]) -> Vec<&'static str> {
        let list = |names: &[&str]| names.iter().map(|n| n.to_string()).collect::<Vec<_>>();
        select(analyzers(false), watch, &list(only), &list(skip))
            .iter()
            .map(|job| analyzer(&job.program).unwrap())
            .collect()
    }

    #[test]
    fn combines_watch_only_and_skip() {
        let all = ANALYZERS.map(|(_, name)| name);
        let watched = ["oxlint", "jscpd", "knip", "secretlint", "rsc"];
        for (watch, only, skip, expected) in [
            (false, &[][..], &[][..], &all[..]),
            (true, &[], &[], &watched),
            // Skipping what `watch` already leaves out changes nothing.
            (true, &[], &NOT_WATCHED, &watched),
            (true, &[], &watched, &[]),
            (false, &[], &all, &[]),
            (false, &[], &["load", "load"], &all[..9]),
            // The run order is SQA's, not the one in the list, and repeats run once.
            (false, &["load", "build", "load"], &[], &["build", "load"]),
            (true, &["load", "oxlint"], &[], &["oxlint", "load"]),
            (
                true,
                &NOT_WATCHED,
                &[],
                &["audit", "test", "deps", "build", "load"],
            ),
            (false, &all, &[], &all),
        ] {
            assert_eq!(
                selected(watch, only, skip),
                expected,
                "{watch} {only:?} {skip:?}"
            );
        }
    }

    #[test]
    fn runs_every_published_analyzer_once_with_build_before_load() {
        // `select` panics on a program that `analyzer` does not know.
        assert_eq!(selected(false, &[], &[]), ANALYZERS.map(|(_, name)| name));
        for name in NOT_WATCHED {
            assert!(ANALYZERS.iter().any(|(_, n)| *n == name), "{name}");
        }
        let programs: Vec<_> = analyzers(true).into_iter().map(|j| j.program).collect();
        let at = |name: &str| programs.iter().position(|p| p == name).unwrap();
        assert!(at("sqa-build") < at("sqa-load"));
        assert_eq!(programs.last().unwrap(), "sqa-load");
        for job in analyzers(false) {
            assert_eq!(job.source, Source::OnDemand, "{}", job.program);
            assert!(!job.background, "{}", job.program);
        }
    }

    #[test]
    fn type_check_only_changes_oxlint() {
        let (plain, typed) = (analyzers(false), analyzers(true));
        assert_eq!(plain[1..], typed[1..]);
        for (jobs, expected) in [(&plain, false), (&typed, true)] {
            let args = &jobs[0].args;
            for flag in ["--type-aware", "--type-check"] {
                assert_eq!(args.iter().any(|a| a == flag), expected, "{args:?}");
            }
            assert!(
                args.windows(2)
                    .any(|w| w == ["--ignore-pattern", "**/node_modules/**"])
            );
            assert!(args.windows(2).any(|w| w == ["--format", "json"]));
            // The path goes last, after every flag.
            assert_eq!(args.last().unwrap(), ".");
        }
    }
}
