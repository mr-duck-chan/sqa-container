mod watch;

use sqa_container::{
    Executor, Job, ResultStore, Source,
    docker::{DockerManager, Output, Result},
};
use std::{
    env,
    ffi::OsString,
    io::{self, Write},
    num::NonZeroUsize,
    path::Path,
    process::ExitCode,
};

const USAGE: &str = "uso: sqa-container <start|stop|status|sync> [directorio]
     sqa-container <run|watch> [directorio] -- programa [args...]
     sqa-container results [directorio] [--id N]";

fn results(args: &[OsString]) -> Result<()> {
    let (dirs, id) = match args {
        [dirs @ .., flag, value] if flag == "--id" => {
            (dirs, Some(value.to_str().ok_or(USAGE)?.parse::<i64>()?))
        }
        _ => (args, None),
    };
    let project = match dirs {
        [] => Path::new("."),
        [dir] if dir != "--id" => Path::new(dir),
        _ => return Err(USAGE.into()),
    };
    let store = ResultStore::open(project)?;
    match id {
        Some(id) => println!("{}", store.get(id)?),
        None => println!("{}", serde_json::to_string(&store.recent()?)?),
    }
    Ok(())
}

fn run_args(args: &[OsString]) -> Result<(&Path, Job)> {
    let (project, command) = match args {
        [sep, rest @ ..] if sep == "--" => (Path::new("."), rest),
        [dir, sep, rest @ ..] if sep == "--" => (Path::new(dir), rest),
        _ => return Err(USAGE.into()),
    };
    let (program, args) = command.split_first().ok_or(USAGE)?;
    let text = |s: &OsString| s.to_str().map(str::to_owned).ok_or("argumento sin UTF-8");
    Ok((
        project,
        Job {
            source: Source::OnDemand,
            program: text(program)?,
            args: args
                .iter()
                .map(text)
                .collect::<std::result::Result<_, _>>()?,
            background: false,
        },
    ))
}

async fn run_one(executor: &mut Executor<'_>, job: Job) -> Result<(Job, Result<u8>)> {
    executor.enqueue(job)?;
    let mut results = executor
        .run(|_, output| match output {
            Output::Stdout(bytes) => io::stdout().write_all(bytes),
            Output::Stderr(bytes) => io::stderr().write_all(bytes),
        })
        .await;
    results.pop().ok_or_else(|| "trabajo sin resultado".into())
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<ExitCode> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    let (action, args) = args.split_first().ok_or(USAGE)?;
    let command = action.to_str().ok_or(USAGE)?;
    if command == "results" {
        results(args)?;
        return Ok(ExitCode::SUCCESS);
    }
    if matches!(command, "run" | "watch") {
        let (project, job) = run_args(args)?;
        if command == "watch" {
            watch::watch(project, job).await?;
            return Ok(ExitCode::SUCCESS);
        }
        let manager = DockerManager::connect(project).await?;
        let mut executor = Executor::new(&manager, NonZeroUsize::MIN).with_history()?;
        let (_, code) = run_one(&mut executor, job).await?;
        return Ok(ExitCode::from(code?));
    }
    if args.len() > 1 || !matches!(command, "start" | "stop" | "status" | "sync") {
        return Err(USAGE.into());
    }
    let project = args.first().map(Path::new).unwrap_or(Path::new("."));
    let manager = DockerManager::connect(project).await?;
    match command {
        "start" => manager.start().await?,
        "stop" => manager.stop().await?,
        "sync" => {
            let report = manager.sync().await?;
            println!("copiados={} eliminados={}", report.copied, report.removed);
        }
        _ => {}
    }
    let state = manager.status().await?;
    let status = state
        .as_ref()
        .and_then(|c| c.state.as_ref()?.status)
        .map(|s| s.to_string());
    println!(
        "{} {}",
        manager.name(),
        status.as_deref().unwrap_or("ausente")
    );
    Ok(ExitCode::SUCCESS)
}

#[test]
fn run_preserves_arguments_and_requires_a_program() {
    let args = ["--", "node", "-e", "a b", "", "$(echo hello)"].map(OsString::from);
    let (path, job) = run_args(&args).unwrap();
    assert_eq!(path, Path::new("."));
    assert_eq!(job.program, "node");
    assert_eq!(job.args, ["-e", "a b", "", "$(echo hello)"]);
    assert!(run_args(&args[..1]).is_err());
    assert!(run_args(&args[1..]).is_err());
}
