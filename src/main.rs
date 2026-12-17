mod cli;
mod watch;

use clap::Parser;
use cli::Cli;
use sqa_container::{
    Executor, Job, ResultStore,
    docker::{DockerManager, Output, Result},
};
use std::{
    io::{self, Write},
    num::NonZeroUsize,
    path::Path,
    process::ExitCode,
};

fn results(project: &Path, id: Option<i64>) -> Result<()> {
    let store = ResultStore::open(project)?;
    match id {
        Some(id) => println!("{}", store.get(id)?),
        None => println!("{}", serde_json::to_string(&store.recent()?)?),
    }
    Ok(())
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
    let manager = match Cli::parse() {
        Cli::Results { project, id } => {
            results(&project.path, id)?;
            return Ok(ExitCode::SUCCESS);
        }
        Cli::Watch(exec) => {
            let (path, job) = exec.into_parts();
            watch::watch(&path, job).await?;
            return Ok(ExitCode::SUCCESS);
        }
        Cli::Run(exec) => {
            let (path, job) = exec.into_parts();
            let manager = DockerManager::connect(&path).await?;
            let mut executor = Executor::new(&manager, NonZeroUsize::MIN).with_history()?;
            let (_, code) = run_one(&mut executor, job).await?;
            return Ok(ExitCode::from(code?));
        }
        Cli::Start(project) => {
            let manager = DockerManager::connect(&project.path).await?;
            manager.start().await?;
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
            println!("copiados={} eliminados={}", report.copied, report.removed);
            manager
        }
    };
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
