use crate::{DockerManager, Result};
use bollard::{
    container::LogOutput,
    exec::{CreateExecOptions, StartExecResults},
};
use futures_util::{Stream, TryStreamExt};
use ignore::WalkBuilder;
use sha2::{Digest, Sha256};
use std::{fs, path::Path};
use tokio::io::AsyncWriteExt;

pub struct SyncReport {
    pub copied: usize,
    pub removed: usize,
}

// Wire format shared with sync.cjs: relative path, digest, executable, byte count.
type Entry = (String, [u8; 32], bool, usize);

pub fn excluded(path: &Path) -> bool {
    path.iter().any(|part| {
        let name = part.to_string_lossy();
        matches!(
            name.as_ref(),
            ".git" | ".beads" | ".codegraph" | "node_modules" | ".npmrc" | ".ssh" | ".aws" | ".env"
        ) || name.starts_with(".env.")
    })
}

fn manifest(root: &Path) -> Result<Vec<Entry>> {
    let mut files = Vec::new();
    let walk = WalkBuilder::new(root)
        .hidden(false)
        .parents(false)
        .require_git(false)
        .filter_entry(|e| e.depth() == 0 || !excluded(Path::new(e.file_name())))
        .build();
    for entry in walk {
        let entry = entry?;
        if let Some(error) = entry.error() {
            return Err(error.to_string().into());
        }
        if !entry.file_type().is_some_and(|t| t.is_file()) {
            continue;
        }
        let path = entry.path();
        let name = path.strip_prefix(root)?.to_str().ok_or("ruta sin UTF-8")?;
        let data = fs::read(path)?;
        #[cfg(unix)]
        let executable = {
            use std::os::unix::fs::PermissionsExt;
            entry.metadata()?.permissions().mode() & 0o111 != 0
        };
        #[cfg(not(unix))]
        let executable = false;
        files.push((
            name.replace(std::path::MAIN_SEPARATOR, "/"),
            Sha256::digest(&data).into(),
            executable,
            data.len(),
        ));
    }
    Ok(files)
}

/// One host inventory per watch session, independent of changes made by analyzers.
pub struct LiveSync<'a> {
    manager: &'a DockerManager,
    previous: Option<Vec<Entry>>,
}

impl<'a> LiveSync<'a> {
    pub fn new(manager: &'a DockerManager) -> Self {
        Self {
            manager,
            previous: None,
        }
    }

    pub async fn sync_if_changed(&mut self) -> Result<bool> {
        let mut files = manifest(&self.manager.root)?;
        files.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        if self.previous.as_ref() == Some(&files) {
            return Ok(false);
        }
        self.manager.start().await?;
        self.manager.sync_files(&files, true).await?;
        self.previous = Some(files);
        Ok(true)
    }
}

impl DockerManager {
    /// Refresh only the live workspace in an already running laboratory.
    pub async fn sync(&self) -> Result<SyncReport> {
        self.sync_files(&manifest(&self.root)?, false).await
    }

    async fn sync_files(&self, files: &[Entry], wait: bool) -> Result<SyncReport> {
        let id = self.live_container_id().await?;
        let header = serde_json::to_vec(files)?;
        let mut cmd = vec!["flock"];
        if !wait {
            cmd.push("-n");
        }
        cmd.extend([".", "node", "-e", include_str!("sync.cjs")]);
        let exec = self
            .docker
            .create_exec(
                &id,
                CreateExecOptions {
                    attach_stdin: Some(true),
                    attach_stdout: Some(true),
                    attach_stderr: Some(true),
                    working_dir: Some("/workspace"),
                    cmd: Some(cmd),
                    ..Default::default()
                },
            )
            .await?;
        let StartExecResults::Attached {
            mut input,
            mut output,
        } = self.docker.start_exec(&exec.id, None).await?
        else {
            return Err("no se pudo conectar al proceso de sincronización".into());
        };
        input.write_u32(header.len().try_into()?).await?;
        input.write_all(&header).await?;
        let requested: Vec<usize> = serde_json::from_slice(&response(&mut output).await?)?;
        for &index in &requested {
            let (name, hash, _, _) = files.get(index).ok_or("índice de archivo inválido")?;
            let path = self.root.join(name);
            if path.canonicalize()? != path {
                return Err(format!("la ruta cambió durante la copia: {name}").into());
            }
            let data = fs::read(path)?;
            if Sha256::digest(&data).as_slice() != hash {
                return Err(format!("{name} cambió durante la copia, repite sync").into());
            }
            input.write_all(&data).await?;
        }
        input.write_u8(1).await?;
        let removed = serde_json::from_slice(&response(&mut output).await?)?;
        Ok(SyncReport {
            copied: requested.len(),
            removed,
        })
    }
}

async fn response(
    output: &mut (impl Stream<Item = std::result::Result<LogOutput, bollard::errors::Error>> + Unpin),
) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    while let Some(frame) = output.try_next().await? {
        if let LogOutput::StdErr { message } = frame {
            return Err(String::from_utf8_lossy(&message).into_owned().into());
        }
        bytes.extend_from_slice(frame.as_ref());
        if bytes.ends_with(b"\n") {
            return Ok(bytes);
        }
    }
    Err("sin respuesta del laboratorio, comprueba si hay un trabajo u otro sync activo".into())
}

#[test]
fn manifest_filters_local_files_and_detects_same_size_edits() -> Result<()> {
    let root = std::env::temp_dir().join(format!("sqa-sync-{}", std::process::id()));
    fs::create_dir(&root)?;
    fs::write(root.join(".gitignore"), "*.log\n")?;
    for name in [".env.local", ".npmrc", "debug.log", "source.js"] {
        fs::write(root.join(name), "foo")?;
    }
    let before = manifest(&root)?;
    assert_eq!(before.len(), 2);
    assert!(
        before
            .iter()
            .all(|e| matches!(e.0.as_str(), ".gitignore" | "source.js"))
    );
    fs::write(root.join("source.js"), "bar")?;
    let after = manifest(&root)?;
    let digest = |files: &[Entry]| files.iter().find(|e| e.0 == "source.js").unwrap().1;
    assert_ne!(digest(&before), digest(&after));
    fs::remove_dir_all(root)?;
    Ok(())
}
