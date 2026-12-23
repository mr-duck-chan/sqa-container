use crate::{DockerManager, Result};
use bollard::{
    container::LogOutput,
    exec::{CreateExecOptions, StartExecResults},
};
use futures_util::{Stream, TryStreamExt};
use ignore::WalkBuilder;
use sha2::{Digest, Sha256};
use std::{collections::HashSet, fs, path::Path};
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
    let walk = |inherit, git| {
        WalkBuilder::new(root)
            .hidden(false)
            .parents(inherit)
            .ignore(false)
            .require_git(inherit)
            .git_ignore(git)
            .git_global(git)
            .git_exclude(git)
            .filter_entry(|e| e.depth() == 0 || !excluded(Path::new(e.file_name())))
            .build()
    };
    // Outside git, `parents` would apply rules from as far up as the home folder.
    let in_repo = root.ancestors().any(|dir| dir.join(".git").exists());
    // `require_git` drops the project's own rules in submodules, so a file must pass both walks.
    let inherited = walk(in_repo, true)
        .map(|entry| Ok(entry?.into_path()))
        .collect::<Result<HashSet<_>>>()?;
    for entry in walk(false, true) {
        let entry = entry?;
        if let Some(error) = entry.error() {
            return Err(error.to_string().into());
        }
        if !entry.file_type().is_some_and(|t| t.is_file()) {
            continue;
        }
        let path = entry.path();
        if !inherited.contains(path) {
            continue;
        }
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
    // An empty copy would wipe the lab, and then every analyzer would pass.
    if files.is_empty()
        && walk(false, false)
            .flatten()
            .any(|e| e.file_type().is_some_and(|t| t.is_file()))
    {
        return Err("las reglas de git excluyen todos los archivos del proyecto, revisa su .gitignore y los de las carpetas superiores".into());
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scratch;
    use bollard::errors::Error;
    use futures_util::{FutureExt, stream};
    use rstest::{Context, rstest};

    #[rstest]
    #[case(".git", true)]
    #[case(".beads/issues.db", true)]
    #[case(".codegraph/index", true)]
    #[case("packages/web/node_modules/react/index.js", true)]
    #[case(".npmrc", true)]
    #[case("packages/web/.npmrc", true)]
    #[case(".ssh/id_ed25519", true)]
    #[case(".aws/credentials", true)]
    #[case(".env", true)]
    #[case("apps/api/.env", true)]
    #[case(".env.local", true)]
    #[case(".env.sqa", true)]
    #[case(".env.example", true)]
    #[case("", false)]
    #[case(".gitignore", false)]
    #[case(".github/workflows/ci.yml", false)]
    #[case(".environment", false)]
    #[case(".envrc", false)]
    #[case("my.env", false)]
    #[case("env", false)]
    #[case("src/node_modules.ts", false)]
    #[case("src/aws/client.ts", false)]
    fn excludes(#[case] path: &str, #[case] expected: bool) {
        assert_eq!(excluded(Path::new(path)), expected);
    }

    /// Creates the files, with their folders, and returns the sorted manifest names.
    fn names(root: &Path, files: &[(&str, &str)]) -> Result<Vec<String>> {
        for (name, text) in files {
            let path = root.join(name);
            fs::create_dir_all(path.parent().unwrap())?;
            fs::write(path, text)?;
        }
        let mut names: Vec<_> = manifest(root)?.into_iter().map(|e| e.0).collect();
        names.sort();
        Ok(names)
    }

    #[test]
    fn manifest_honors_nested_gitignore_and_keeps_hidden_files() -> Result<()> {
        let root = scratch("manifest-ignore");
        let found = names(
            &root,
            &[
                (".gitignore", "*.log\n!keep.log\n/dist/\n"),
                ("debug.log", ""),
                ("keep.log", ""),
                ("dist/app.js", ""),
                ("web/dist/app.js", ""),
                ("web/.gitignore", "cache/\n*.tmp\n"),
                ("web/cache/x", ""),
                ("web/a.tmp", ""),
                ("a.tmp", ""),
                (".github/ci.yml", ""),
                ("web/node_modules/react/index.js", ""),
                ("web/.env", ""),
                ("ñ/un archivo.ts", ""),
            ],
        )?;
        assert_eq!(
            found,
            [
                ".github/ci.yml",
                ".gitignore",
                "a.tmp",
                "keep.log",
                "web/.gitignore",
                "web/dist/app.js",
                "ñ/un archivo.ts",
            ]
        );
        fs::remove_dir_all(root)?;
        Ok(())
    }

    /// The README lists what sync leaves out: ripgrep's `.ignore` is not there.
    #[test]
    fn manifest_keeps_files_that_only_a_search_tool_ignores() -> Result<()> {
        let root = scratch("manifest-dot-ignore");
        let found = names(
            &root,
            &[(".ignore", "fixtures/\n"), ("fixtures/a.json", "{}")],
        )?;
        fs::remove_dir_all(root)?;
        assert_eq!(found, [".ignore", "fixtures/a.json"]);
        Ok(())
    }

    /// Syncs `repo/web`, which holds `app.js`, `key.pem` and `private/data`.
    #[rstest]
    #[case::repo_root(
        &[("repo/.git/HEAD", ""), ("repo/.gitignore", "*.pem\n/web/private/\n")],
        &["app.js"],
    )]
    #[case::git_file(
        &[("repo/.git", "gitdir: elsewhere"), ("repo/.gitignore", "*.pem\n")],
        &["app.js", "private/data"],
    )]
    #[case::above_the_repo(
        &[(".gitignore", "*.pem\n"), ("repo/.git/HEAD", ""), ("repo/.gitignore", "private/\n")],
        &["app.js", "key.pem"],
    )]
    #[case::outside_git(
        &[(".gitignore", "*.pem\n"), ("repo/.gitignore", "private/\n")],
        &["app.js", "key.pem", "private/data"],
    )]
    #[case::submodule_of_the_project(
        &[
            ("repo/.git/HEAD", ""),
            ("repo/web/.gitignore", "*.pem\n"),
            ("repo/web/sub/.git", "gitdir: elsewhere"),
            ("repo/web/sub/key.pem", ""),
        ],
        &[".gitignore", "app.js", "private/data"],
    )]
    #[case::nested_repo(
        &[
            ("repo/.git/HEAD", ""),
            ("repo/.gitignore", "*.pem\n"),
            ("repo/web/.git/HEAD", ""),
            ("repo/web/.gitignore", "private/\n"),
        ],
        &[".gitignore", "app.js", "key.pem"],
    )]
    fn manifest_applies_gitignore_up_to_the_repo_root(
        #[context] context: Context,
        #[case] above: &[(&str, &str)],
        #[case] expected: &[&str],
    ) -> Result<()> {
        let root = scratch(&format!("manifest-{}", context.description.unwrap()));
        names(&root, above)?;
        let found = names(
            &root.join("repo/web"),
            &[("app.js", ""), ("key.pem", ""), ("private/data", "")],
        )?;
        fs::remove_dir_all(root)?;
        assert_eq!(found, expected);
        Ok(())
    }

    /// An empty copy would wipe the lab, and every analyzer would pass.
    #[rstest]
    #[case::by_the_repo(&[("repo/.git/HEAD", ""), ("repo/.gitignore", "*\n")], &["app.js"], true)]
    #[case::by_the_project(&[("repo/web/.gitignore", "*\n")], &["app.js"], true)]
    #[case::no_files(&[("repo/.git/HEAD", ""), ("repo/.gitignore", "*\n")], &[], false)]
    #[case::only_what_sync_skips(&[], &[".env", "node_modules/ms/index.js"], false)]
    fn manifest_refuses_a_project_that_git_ignores_whole(
        #[context] context: Context,
        #[case] rules: &[(&str, &str)],
        #[case] files: &[&str],
        #[case] refused: bool,
    ) -> Result<()> {
        let root = scratch(&format!("manifest-{}", context.description.unwrap()));
        let project = root.join("repo/web");
        fs::create_dir_all(&project)?;
        for (name, text) in rules {
            fs::create_dir_all(root.join(name).parent().unwrap())?;
            fs::write(root.join(name), text)?;
        }
        let files: Vec<_> = files.iter().map(|name| (*name, "")).collect();
        let found = names(&project, &files).map_err(|error| error.to_string());
        fs::remove_dir_all(root)?;
        match refused {
            true => assert!(found.unwrap_err().contains(".gitignore")),
            false => assert_eq!(found, Ok(vec![])),
        }
        Ok(())
    }

    #[test]
    fn manifest_describes_each_file() -> Result<()> {
        let root = scratch("manifest-entries");
        assert!(manifest(&root)?.is_empty());
        names(&root, &[("empty", ""), ("binary", "\0\u{1}abc")])?;
        let mut files = manifest(&root)?;
        files.sort();
        assert_eq!(
            files,
            [
                (
                    "binary".into(),
                    Sha256::digest(b"\0\x01abc").into(),
                    false,
                    5
                ),
                ("empty".into(), Sha256::digest(b"").into(), false, 0),
            ]
        );
        fs::remove_dir_all(&root)?;
        assert!(manifest(&root).is_err());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn manifest_skips_links_and_records_the_executable_bit() -> Result<()> {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let root = scratch("manifest-links");
        names(&root, &[("project/src/run", ""), ("outside/secret", "x")])?;
        let project = root.join("project");
        symlink(root.join("outside"), project.join("folder"))?;
        symlink(root.join("outside/secret"), project.join("file"))?;
        symlink(root.join("missing"), project.join("broken"))?;
        symlink(&project, project.join("src/loop"))?;
        for (mode, executable) in [(0o644, false), (0o755, true), (0o744, true), (0o600, false)] {
            fs::set_permissions(project.join("src/run"), fs::Permissions::from_mode(mode))?;
            let files = manifest(&project)?;
            assert_eq!(files.len(), 1, "{files:?}");
            assert_eq!((files[0].0.as_str(), files[0].2), ("src/run", executable));
        }
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn manifest_fails_on_a_file_it_cannot_read() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let root = scratch("manifest-unreadable");
        names(&root, &[("private", "x")])?;
        fs::set_permissions(root.join("private"), fs::Permissions::from_mode(0o000))?;
        // root reads anything.
        let readable = fs::read(root.join("private")).is_ok();
        assert_eq!(manifest(&root).is_ok(), readable);
        fs::remove_dir_all(root)?;
        Ok(())
    }

    fn reply(
        frames: Vec<std::result::Result<LogOutput, Error>>,
    ) -> (std::result::Result<String, String>, usize) {
        let mut frames = stream::iter(frames);
        let bytes = response(&mut frames).now_or_never().unwrap();
        let bytes = bytes.map(|b| String::from_utf8(b).unwrap());
        (bytes.map_err(|e| e.to_string()), frames.size_hint().0)
    }

    #[test]
    fn response_joins_frames_up_to_the_end_of_the_line() {
        let out = |text: &str| {
            Ok(LogOutput::StdOut {
                message: text.to_owned().into(),
            })
        };
        let err = |text: &str| {
            Ok(LogOutput::StdErr {
                message: text.to_owned().into(),
            })
        };
        let (bytes, left) = reply(vec![out("[0,"), out(""), out("12]"), out("\n"), out("3\n")]);
        assert_eq!((bytes, left), (Ok("[0,12]\n".into()), 1));
        // sync.cjs reports its failures on stderr, maybe after part of an answer.
        let (bytes, _) = reply(vec![out("[0"), err("Enlace en el destino"), out("]\n")]);
        assert_eq!(bytes, Err("Enlace en el destino".into()));
        // `flock -n` exits silently when the volume is busy.
        for frames in [vec![], vec![out("[0,12]")]] {
            let error = reply(frames).0.unwrap_err();
            assert!(error.contains("sin respuesta del laboratorio"), "{error}");
        }
        let lost = Error::DockerResponseServerError {
            status_code: 500,
            message: "conexión perdida".into(),
        };
        let error = reply(vec![out("["), Err(lost)]).0.unwrap_err();
        assert!(error.contains("conexión perdida"), "{error}");
    }
}
