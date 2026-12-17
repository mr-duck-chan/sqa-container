use crate::{DockerManager, Result};
use bollard::{
    container::LogOutput,
    exec::{CreateExecOptions, StartExecResults},
};
use futures_util::TryStreamExt;
use std::{io, time::Duration};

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
            program,
        ];
        cmd.extend(args.iter().map(String::as_str));
        let exec = self
            .docker
            .create_exec(
                &id,
                CreateExecOptions {
                    cmd: Some(cmd),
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
