use crate::{DockerManager, Result};
use bollard::{
    container::LogOutput,
    exec::{CreateExecOptions, StartExecResults},
};
use futures_util::TryStreamExt;
use std::{fs, io, path::Path, time::Duration};

/// Image scripts that run the project's own code, the only ones that get its variables.
const WITH_ENV: [&str; 3] = ["sqa-build", "sqa-load", "sqa-test"];

/// The project's variables for the lab. They never reach the volume: `sync` skips `.env.*`.
fn lab_env(root: &Path) -> Result<Option<String>> {
    let path = root.join(".env.sqa");
    let text = match fs::symlink_metadata(&path) {
        // A cloned project could point it at credentials elsewhere on the host.
        Ok(meta) if !meta.is_file() => {
            return Err(".env.sqa debe ser un archivo, no un enlace".into());
        }
        Ok(_) => fs::read_to_string(&path),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => Err(e),
    };
    Ok(Some(
        text.map_err(|e| format!("no se pudo leer .env.sqa: {e}"))?,
    ))
}

pub enum Output<'a> {
    Stdout(&'a [u8]),
    Stderr(&'a [u8]),
}

impl DockerManager {
    /// Forward raw output without buffering the entire run in memory.
    pub async fn exec(
        &self,
        program: &str,
        args: &[String],
        mut emit: impl FnMut(Output<'_>) -> io::Result<()>,
    ) -> Result<u8> {
        if program.is_empty() || program.starts_with('-') {
            return Err("programa inválido".into());
        }
        let env = match WITH_ENV.contains(&program) {
            true => lab_env(&self.root)?.map(|text| format!("SQA_ENV={text}")),
            false => None,
        };
        let id = self.live_container_id().await?;
        // Keep a shared lock against sync. User arguments are positional, never shell source.
        let mut cmd = vec![
            "flock",
            "-s",
            "/workspace",
            "sh",
            "-c",
            r#"[ ! -L /workspace/live ] && cd /workspace/live || { echo 'Ejecuta sync primero' >&2; exit 125; }
exec "$@""#,
            "sqa",
        ];
        if env.is_some() {
            cmd.push("sqa-env");
        }
        cmd.push(program);
        cmd.extend(args.iter().map(String::as_str));
        let exec = self
            .docker
            .create_exec(
                &id,
                CreateExecOptions {
                    cmd: Some(cmd),
                    env: env.as_deref().map(|env| vec![env]),
                    attach_stdout: Some(true),
                    attach_stderr: Some(true),
                    ..Default::default()
                },
            )
            .await?;
        let StartExecResults::Attached { mut output, .. } =
            self.docker.start_exec(&exec.id, None).await?
        else {
            return Err("no se pudo conectar al proceso".into());
        };
        let mut written = Ok(());
        while let Some(frame) = output.try_next().await? {
            // Drain the stream even if the consumer closes its output early.
            if written.is_ok() {
                written = match frame {
                    LogOutput::StdErr { message } => emit(Output::Stderr(&message)),
                    LogOutput::StdOut { message } | LogOutput::Console { message } => {
                        emit(Output::Stdout(&message))
                    }
                    LogOutput::StdIn { .. } => continue,
                };
            }
        }
        loop {
            let state = self.docker.inspect_exec(&exec.id).await?;
            if state.running != Some(true) {
                written?;
                return Ok(state
                    .exit_code
                    .ok_or("Docker no devolvió código de salida")?
                    .try_into()?);
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}
