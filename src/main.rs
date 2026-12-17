use sqa_container::docker::{DockerManager, Result};
use std::{env, path::PathBuf};

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let mut args = env::args_os().skip(1);
    let action = args.next();
    let project = PathBuf::from(args.next().unwrap_or_else(|| ".".into()));
    let Some(command @ ("start" | "stop" | "status" | "sync")) = action
        .as_deref()
        .and_then(|s| s.to_str())
        .filter(|_| args.next().is_none())
    else {
        return Err("uso: sqa-container <start|stop|status|sync> [directorio]".into());
    };
    let manager = DockerManager::connect(&project).await?;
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
    Ok(())
}
