mod exec;
pub use exec::Output;
mod sync;
pub use sync::{LiveSync, SyncReport, excluded};
mod node;

use crate::node::NodeImage;
use bollard::{
    Docker,
    errors::Error,
    models::{
        ContainerCreateBody, ContainerInspectResponse, ContainerStatsResponse, HostConfig,
        ImageInspect, ResourcesUlimits,
    },
    query_parameters::{
        BuildImageOptionsBuilder, CreateContainerOptionsBuilder, InspectImageOptions,
        RemoveContainerOptionsBuilder, RemoveVolumeOptions, StatsOptionsBuilder,
    },
};
use futures_util::{StreamExt, TryStreamExt};
use sha2::{Digest, Sha256};
use std::{
    path::{Path, PathBuf},
    time::Duration,
};

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;
const BUILD_FILES: &[(&str, &[u8])] = &[
    ("Dockerfile", include_bytes!("../Dockerfile")),
    (
        "tools/package.json",
        include_bytes!("../../../tools/package.json"),
    ),
    ("tools/bun.lock", include_bytes!("../../../tools/bun.lock")),
    (
        "tools/oxlint/.oxlintrc.json",
        include_bytes!("../../../tools/oxlint/.oxlintrc.json"),
    ),
    (
        "tools/bin/sqa-deps.cjs",
        include_bytes!("../../../tools/bin/sqa-deps.cjs"),
    ),
    (
        "tools/bin/sqa-rsc.cjs",
        include_bytes!("../../../tools/bin/sqa-rsc.cjs"),
    ),
    (
        "tools/bin/sqa-env.cjs",
        include_bytes!("../../../tools/bin/sqa-env.cjs"),
    ),
    (
        "tools/bin/sqa-build.cjs",
        include_bytes!("../../../tools/bin/sqa-build.cjs"),
    ),
    (
        "tools/bin/sqa-load.cjs",
        include_bytes!("../../../tools/bin/sqa-load.cjs"),
    ),
];
const OWNER: &str = "sqa.project";
const RUNTIME: &str = "youki";
const IMAGE_ATTEMPTS: usize = 10;

/// Resource use of a running lab.
#[derive(Debug, PartialEq)]
pub struct Usage {
    /// Percent of one CPU.
    pub cpu: f64,
    pub memory: u64,
    pub limit: u64,
}

impl From<&ContainerStatsResponse> for Usage {
    fn from(stats: &ContainerStatsResponse) -> Self {
        let cpu = |s: &Option<bollard::models::ContainerCpuStats>| {
            let s = s.as_ref();
            (
                s.and_then(|s| s.cpu_usage.as_ref()?.total_usage)
                    .unwrap_or(0),
                s.and_then(|s| s.system_cpu_usage).unwrap_or(0),
            )
        };
        let (now, system) = cpu(&stats.cpu_stats);
        let (before, system_before) = cpu(&stats.precpu_stats);
        let cpus = stats
            .cpu_stats
            .as_ref()
            .and_then(|s| s.online_cpus)
            .unwrap_or(1);
        let system_delta = system.saturating_sub(system_before);
        let memory = stats.memory_stats.as_ref();
        // Same as `docker stats`: page cache that can be reclaimed is not counted.
        let cache = memory
            .and_then(|m| m.stats.as_ref())
            .and_then(|s| s.get("inactive_file").or(s.get("total_inactive_file")))
            .copied()
            .unwrap_or(0);
        Self {
            cpu: match system_delta {
                0 => 0.0,
                d => now.saturating_sub(before) as f64 / d as f64 * f64::from(cpus) * 100.0,
            },
            memory: memory
                .and_then(|m| m.usage)
                .unwrap_or(0)
                .saturating_sub(cache),
            limit: memory.and_then(|m| m.limit).unwrap_or(0),
        }
    }
}

pub struct DockerManager {
    docker: Docker,
    root: PathBuf,
    name: String,
}

impl DockerManager {
    fn project_identity(project: &Path) -> Result<(PathBuf, String)> {
        // The reason goes first because the dashboard cuts this off in a narrow column.
        let root = project
            .canonicalize()
            .map_err(|error| format!("{error}: {}", project.display()))?;
        if !root.is_dir() {
            return Err("se esperaba un directorio de proyecto".into());
        }
        let id = Sha256::digest(root.as_os_str().as_encoded_bytes());
        let name = format!(
            "sqa-{:032x}",
            u128::from_be_bytes(id[0..16].try_into().unwrap())
        );
        Ok((root, name))
    }

    /// Resolve the same project identifier without contacting Docker.
    pub fn project_name(project: &Path) -> Result<String> {
        Ok(Self::project_identity(project)?.1)
    }

    pub async fn connect(project: &Path) -> Result<Self> {
        let (root, name) = Self::project_identity(project)?;
        let docker = Docker::connect_with_defaults()?.negotiate_version().await?;
        Ok(Self { docker, root, name })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub async fn status(&self) -> Result<Option<ContainerInspectResponse>> {
        let container = match self.docker.inspect_container(&self.name, None).await {
            Err(Error::DockerResponseServerError {
                status_code: 404, ..
            }) => return Ok(None),
            other => other?,
        };
        if container
            .config
            .as_ref()
            .and_then(|c| c.labels.as_ref())
            .and_then(|labels| labels.get(OWNER))
            != Some(&self.name)
        {
            return Err(format!("{} ya existe y no pertenece al proyecto", self.name).into());
        }
        Ok(Some(container))
    }

    /// One sample, which Docker takes over about a second to compute CPU use.
    pub async fn usage(&self) -> Result<Usage> {
        let options = StatsOptionsBuilder::new()
            .stream(false)
            .one_shot(false)
            .build();
        let stats = self
            .docker
            .stats(&self.name, Some(options))
            .next()
            .await
            .ok_or("Docker no devolvió estadísticas")??;
        Ok(Usage::from(&stats))
    }

    async fn live_container_id(&self) -> Result<String> {
        let container = self
            .status()
            .await?
            .ok_or("laboratorio ausente, ejecuta start")?;
        if container.state.as_ref().and_then(|s| s.running) != Some(true) {
            return Err("laboratorio detenido, ejecuta start".into());
        }
        let volume = format!("{}-data", self.name);
        if !matches!(container.mounts.as_deref(), Some([m])
            if m.typ.as_deref() == Some("volume")
            && m.name.as_ref() == Some(&volume)
            && m.destination.as_deref() == Some("/workspace"))
        {
            return Err("el laboratorio no tiene el volumen aislado esperado".into());
        }
        let node = NodeImage::detect(&self.root)?;
        self.checked_id(container, &node, &image_name(&node))
    }

    fn checked_id(
        &self,
        container: ContainerInspectResponse,
        node: &NodeImage,
        image: &str,
    ) -> Result<String> {
        if outdated(&container, image) {
            return Err(
                format!("{} requiere recreación con {image} y {RUNTIME}", self.name).into(),
            );
        }
        validate_node(node, container.config.and_then(|c| c.env))?;
        container.id.ok_or_else(|| "contenedor sin ID".into())
    }

    async fn ensure_image(&self, image: &str, tag: &str) -> Result<ImageInspect> {
        match self
            .docker
            .inspect_image(image, None::<InspectImageOptions>)
            .await
        {
            Ok(info) => Ok(info),
            Err(Error::DockerResponseServerError {
                status_code: 404, ..
            }) => {
                // The project never enters the build context.
                let mut context = tar::Builder::new(Vec::new());
                for &(path, contents) in BUILD_FILES {
                    let mut header = tar::Header::new_gnu();
                    header.set_size(contents.len() as u64);
                    header.set_mode(0o644);
                    context.append_data(&mut header, path, contents)?;
                }
                let options = BuildImageOptionsBuilder::new()
                    .dockerfile("Dockerfile")
                    .t(image)
                    .buildargs(&std::collections::HashMap::from([("NODE_TAG", tag)]))
                    .rm(true)
                    .forcerm(true)
                    .build();
                let body = bollard::body_full(context.into_inner()?.into());
                let mut build = self.docker.build_image(options, None, Some(body));
                while build.try_next().await?.is_some() {}
                Ok(retry_missing_image(|| {
                    self.docker
                        .inspect_image(image, None::<InspectImageOptions>)
                })
                .await?)
            }
            Err(e) => Err(e.into()),
        }
    }

    pub async fn start(&self) -> Result<()> {
        let node = NodeImage::detect(&self.root)?;
        let image = image_name(&node);
        if !self
            .docker
            .info()
            .await?
            .runtimes
            .is_some_and(|r| r.contains_key(RUNTIME))
        {
            return Err("Docker no tiene registrado youki. Consulta el README de SQA".into());
        }

        let existing = match self.status().await? {
            // The project lives in the named volume, so only the disposable container goes.
            Some(container) if outdated(&container, &image) => {
                let options = RemoveContainerOptionsBuilder::new().force(true).build();
                self.docker
                    .remove_container(&self.name, Some(options))
                    .await?;
                None
            }
            other => other,
        };
        let id = if let Some(container) = existing {
            self.checked_id(container, &node, &image)?
        } else {
            let info = self.ensure_image(&image, &node.tag).await?;
            validate_node(&node, info.config.and_then(|c| c.env))?;
            let options = CreateContainerOptionsBuilder::new()
                .name(&self.name)
                .build();
            let config = laboratory(&self.name, image);
            retry_missing_image(|| {
                self.docker
                    .create_container(Some(options.clone()), config.clone())
            })
            .await?
            .id
        };
        self.docker.start_container(&id, None).await?;
        Ok(())
    }

    pub async fn stop(&self) -> Result<()> {
        if let Some(container) = self.status().await? {
            self.docker
                .stop_container(&container.id.ok_or("contenedor sin ID")?, None)
                .await?;
        }
        Ok(())
    }

    /// Deletes the lab container and its volume; the project directory is untouched.
    pub async fn remove(&self) -> Result<()> {
        // status() refuses a container with this name that SQA does not own.
        if self.status().await?.is_some() {
            let options = RemoveContainerOptionsBuilder::new().force(true).build();
            self.docker
                .remove_container(&self.name, Some(options))
                .await?;
        }
        let volume = format!("{}-data", self.name);
        match self
            .docker
            .remove_volume(&volume, None::<RemoveVolumeOptions>)
            .await
        {
            Ok(())
            | Err(Error::DockerResponseServerError {
                status_code: 404, ..
            }) => Ok(()),
            Err(error) => Err(error.into()),
        }
    }
}

/// Docker can report an image missing for an instant while another build moves its tag.
async fn retry_missing_image<T, F>(request: impl Fn() -> F) -> std::result::Result<T, Error>
where
    F: Future<Output = std::result::Result<T, Error>>,
{
    for _ in 1..IMAGE_ATTEMPTS {
        match request().await {
            Err(Error::DockerResponseServerError {
                status_code: 404, ..
            }) => tokio::time::sleep(Duration::from_millis(50)).await,
            other => return other,
        }
    }
    request().await
}

fn image_name(node: &NodeImage) -> String {
    let mut digest = Sha256::new();
    for &(path, contents) in BUILD_FILES {
        digest.update(path);
        digest.update((contents.len() as u64).to_be_bytes());
        digest.update(contents);
    }
    let hash = digest.finalize();
    let revision = u64::from_be_bytes(hash[..8].try_into().unwrap());
    format!("sqa-lab:{}-{revision:016x}", node.tag)
}

/// Built from other lab files or without youki.
fn outdated(container: &ContainerInspectResponse, image: &str) -> bool {
    container.config.as_ref().and_then(|c| c.image.as_deref()) != Some(image)
        || container
            .host_config
            .as_ref()
            .and_then(|h| h.runtime.as_deref())
            != Some(RUNTIME)
}

fn validate_node(node: &NodeImage, env: Option<Vec<String>>) -> Result<()> {
    let env = env.unwrap_or_default();
    node.validate(
        env.iter()
            .find_map(|s| s.strip_prefix("NODE_VERSION="))
            .ok_or("imagen sin NODE_VERSION")?,
    )
}

fn laboratory(name: &str, image: String) -> ContainerCreateBody {
    ContainerCreateBody {
        image: Some(image),
        labels: Some([(OWNER.into(), name.to_owned())].into()),
        working_dir: Some("/workspace".into()),
        cmd: Some(vec!["sleep".into(), "infinity".into()]),
        host_config: Some(HostConfig {
            runtime: Some(RUNTIME.into()),
            binds: Some(vec![format!("{name}-data:/workspace")]),
            nano_cpus: Some(1_000_000_000),
            memory: Some(2 * 1024 * 1024 * 1024),
            init: Some(true),
            // A crashed Node leaves a core of over 1 GB in the project, and Secretlint dies reading it.
            ulimits: Some(vec![ResourcesUlimits {
                name: Some("core".into()),
                soft: Some(0),
                hard: Some(0),
            }]),
            ..Default::default()
        }),
        ..Default::default()
    }
}

#[test]
fn uses_youki_and_a_project_volume_without_host_paths() {
    let config = laboratory("sqa-test", "node:lts-bookworm-slim".into());
    assert_eq!(config.labels.unwrap()[OWNER], "sqa-test");
    let host = config.host_config.unwrap();
    assert_eq!(host.runtime.as_deref(), Some("youki"));
    assert_eq!(host.binds.unwrap(), ["sqa-test-data:/workspace"]);
    assert!(host.mounts.is_none());
}

#[test]
fn computes_usage_like_docker_stats() {
    use bollard::models::{ContainerCpuStats, ContainerCpuUsage, ContainerMemoryStats};
    let cpu = |total, system| {
        Some(ContainerCpuStats {
            cpu_usage: Some(ContainerCpuUsage {
                total_usage: Some(total),
                ..Default::default()
            }),
            system_cpu_usage: Some(system),
            online_cpus: Some(4),
            ..Default::default()
        })
    };
    let stats = ContainerStatsResponse {
        cpu_stats: cpu(300, 2_000),
        precpu_stats: cpu(100, 1_000),
        memory_stats: Some(ContainerMemoryStats {
            usage: Some(500),
            limit: Some(2_000),
            stats: Some([("inactive_file".into(), 100)].into()),
            ..Default::default()
        }),
        ..Default::default()
    };
    assert_eq!(
        Usage::from(&stats),
        Usage {
            cpu: 80.0,
            memory: 400,
            limit: 2_000
        }
    );
    assert_eq!(Usage::from(&ContainerStatsResponse::default()).cpu, 0.0);
}

/// A new empty directory, canonical so that it can be compared with resolved paths.
#[cfg(test)]
fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("sqa-{name}-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    dir.canonicalize().unwrap()
}

/// A manager whose Docker does not exist, for what must be decided before contacting it.
#[cfg(test)]
fn offline(project: &Path) -> DockerManager {
    connected(project, "http://127.0.0.1:1")
}

#[cfg(test)]
fn connected(project: &Path, address: &str) -> DockerManager {
    let (root, name) = DockerManager::project_identity(project).unwrap();
    let docker = Docker::connect_with_http(address, 10, bollard::API_DEFAULT_VERSION).unwrap();
    DockerManager { docker, root, name }
}

#[test]
fn identifies_a_project_by_its_canonical_directory() -> Result<()> {
    let root = scratch("identity");
    let (app, other) = (root.join("app"), root.join("other"));
    std::fs::create_dir(&app)?;
    std::fs::create_dir(&other)?;
    std::fs::write(root.join("file"), "")?;
    let (path, name) = DockerManager::project_identity(&app)?;
    assert_eq!(path, app);
    // The name of every existing lab and database depends on this format.
    let digest = Sha256::digest(app.as_os_str().as_encoded_bytes());
    let hex: String = digest[..16].iter().map(|b| format!("{b:02x}")).collect();
    assert_eq!(name, format!("sqa-{hex}"));
    let mut aliases = vec![root.join("other/../app"), root.join("./app/")];
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&app, root.join("link"))?;
        aliases.push(root.join("link"));
    }
    for alias in aliases {
        assert_eq!(DockerManager::project_name(&alias)?, name, "{alias:?}");
    }
    assert_ne!(DockerManager::project_name(&other)?, name);
    assert_ne!(DockerManager::project_name(&root)?, name);
    for invalid in ["file", "missing"] {
        assert!(
            DockerManager::project_name(&root.join(invalid)).is_err(),
            "{invalid}"
        );
    }
    std::fs::remove_dir_all(root)?;
    Ok(())
}

#[cfg(test)]
fn node_image(version: &str) -> NodeImage {
    let root = scratch(&format!("image-{version}"));
    std::fs::write(root.join(".nvmrc"), version).unwrap();
    let node = NodeImage::detect(&root).unwrap();
    std::fs::remove_dir_all(root).unwrap();
    node
}

#[test]
fn names_images_by_node_tag_and_build_files() {
    let (a, b) = (node_image("22.14.0"), node_image("24.1.0"));
    let name = image_name(&a);
    assert_eq!(name, image_name(&a));
    assert_ne!(name, image_name(&b));
    let revision = name
        .strip_prefix("sqa-lab:22.14.0-bookworm-slim-")
        .unwrap_or_else(|| panic!("{name}"));
    assert_eq!(revision.len(), 16);
    assert!(revision.bytes().all(|b| b.is_ascii_hexdigit()));
    // The revision only follows the build files.
    assert!(image_name(&b).ends_with(revision));
}

#[test]
fn build_context_holds_every_file_the_dockerfile_copies() {
    let dockerfile = include_str!("../Dockerfile");
    let copied = dockerfile
        .lines()
        .filter(|line| line.starts_with("COPY ") && !line.contains("--from="))
        .flat_map(|line| {
            let paths: Vec<_> = line.split_whitespace().skip(1).collect();
            paths[..paths.len() - 1].to_vec()
        });
    let mut count = 0;
    for source in copied {
        count += 1;
        assert!(
            BUILD_FILES.iter().any(|(path, _)| *path == source),
            "{source}"
        );
    }
    // Everything but the Dockerfile itself.
    assert_eq!(count, BUILD_FILES.len() - 1);
}

#[cfg(test)]
fn container(image: Option<&str>, runtime: Option<&str>) -> ContainerInspectResponse {
    ContainerInspectResponse {
        id: Some("abc".into()),
        config: Some(bollard::models::ContainerConfig {
            image: image.map(Into::into),
            env: Some(vec!["PATH=/bin".into(), "NODE_VERSION=22.14.0".into()]),
            ..Default::default()
        }),
        host_config: Some(HostConfig {
            runtime: runtime.map(Into::into),
            ..Default::default()
        }),
        ..Default::default()
    }
}

#[test]
fn detects_labs_from_another_image_or_runtime() {
    assert!(!outdated(&container(Some("new"), Some("youki")), "new"));
    for (image, runtime) in [
        (Some("old"), Some("youki")),
        (None, Some("youki")),
        (Some("new"), Some("runc")),
        (Some("new"), None),
    ] {
        assert!(
            outdated(&container(image, runtime), "new"),
            "{image:?} {runtime:?}"
        );
    }
    assert!(outdated(&ContainerInspectResponse::default(), "new"));
}

#[test]
fn accepts_only_an_up_to_date_lab_with_the_right_node() {
    let root = scratch("checked");
    let manager = offline(&root);
    let lab = || container(Some("new"), Some("youki"));
    let check = |container, node: &str| {
        manager
            .checked_id(container, &node_image(node), "new")
            .map_err(|e| e.to_string())
    };
    assert_eq!(check(lab(), "22"), Ok("abc".into()));
    let error = check(container(Some("old"), Some("youki")), "22").unwrap_err();
    assert!(error.contains("requiere recreación con new"), "{error}");
    assert!(check(lab(), "24").unwrap_err().contains("no cumple"));
    let nameless = ContainerInspectResponse { id: None, ..lab() };
    assert_eq!(check(nameless, "22"), Err("contenedor sin ID".into()));
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn validates_the_node_version_of_an_image() {
    let node = node_image("22.14");
    let env = |vars: &[&str]| Some(vars.iter().map(|v| v.to_string()).collect::<Vec<_>>());
    assert!(validate_node(&node, env(&["A=1", "NODE_VERSION=22.14.0"])).is_ok());
    for vars in [
        env(&["NODE_VERSION=22.15.0"]),
        env(&["NODE_VERSION=22.11.0"]),
        env(&["NODE_VERSION="]),
        env(&["NODE_VERSION=latest"]),
    ] {
        assert!(validate_node(&node, vars.clone()).is_err(), "{vars:?}");
    }
    for vars in [
        None,
        env(&[]),
        env(&["YARN_VERSION=1.22.0", "XNODE_VERSION=22.14.0"]),
    ] {
        let error = validate_node(&node, vars).unwrap_err().to_string();
        assert_eq!(error, "imagen sin NODE_VERSION");
    }
}

#[test]
fn limits_the_resources_of_a_lab() {
    let config = laboratory("sqa-test", "image".into());
    assert_eq!(config.image.as_deref(), Some("image"));
    assert_eq!(config.working_dir.as_deref(), Some("/workspace"));
    assert_eq!(config.cmd.unwrap(), ["sleep", "infinity"]);
    let host = config.host_config.unwrap();
    assert_eq!(host.nano_cpus, Some(1_000_000_000));
    assert_eq!(host.memory, Some(2 << 30));
    assert_eq!(host.init, Some(true));
    let core = &host.ulimits.unwrap()[0];
    assert_eq!(
        (core.name.as_deref(), core.soft, core.hard),
        (Some("core"), Some(0), Some(0))
    );
    assert_ne!(host.privileged, Some(true));
}

#[test]
fn usage_survives_incomplete_or_reset_counters() {
    use bollard::models::{ContainerCpuStats, ContainerCpuUsage, ContainerMemoryStats};
    let cpu = |total, system, online_cpus| {
        Some(ContainerCpuStats {
            cpu_usage: Some(ContainerCpuUsage {
                total_usage: Some(total),
                ..Default::default()
            }),
            system_cpu_usage: Some(system),
            online_cpus,
            ..Default::default()
        })
    };
    let percent = |now, before| {
        Usage::from(&ContainerStatsResponse {
            cpu_stats: now,
            precpu_stats: before,
            ..Default::default()
        })
        .cpu
    };
    // Docker omits online_cpus on old daemons.
    assert_eq!(percent(cpu(300, 2_000, None), cpu(100, 1_000, None)), 20.0);
    // The first sample has no previous one.
    assert_eq!(percent(cpu(500, 1_000, Some(2)), None), 100.0);
    // A restarted container starts counting from zero.
    assert_eq!(percent(cpu(10, 2_000, None), cpu(100, 1_000, None)), 0.0);
    assert_eq!(percent(cpu(300, 1_000, None), cpu(100, 2_000, None)), 0.0);

    let memory = |usage, stats: &[(&str, u64)]| {
        Usage::from(&ContainerStatsResponse {
            memory_stats: Some(ContainerMemoryStats {
                usage,
                stats: Some(stats.iter().map(|(k, v)| (k.to_string(), *v)).collect()),
                ..Default::default()
            }),
            ..Default::default()
        })
        .memory
    };
    assert_eq!(memory(Some(500), &[("total_inactive_file", 200)]), 300);
    assert_eq!(
        memory(
            Some(500),
            &[("total_inactive_file", 200), ("inactive_file", 50)]
        ),
        450
    );
    assert_eq!(memory(Some(500), &[("inactive_file", 900)]), 0);
    assert_eq!(memory(Some(500), &[("anon", 100)]), 500);
    assert_eq!(memory(None, &[]), 0);
}

/// Starts a lab whose image is not built against a Docker that gives `replies` in order,
/// repeating the last one. Returns the result and the requests after the build.
#[cfg(test)]
async fn start_after_build(
    name: &str,
    replies: &'static [(u16, &'static str)],
) -> (Result<()>, Vec<String>) {
    use std::io::{BufRead, BufReader, Read, Write};
    const UNTIL_BUILT: [(u16, &str); 4] = [
        (200, r#"{"Runtimes":{"youki":{"path":"youki"}}}"#),
        (404, r#"{"message":"No such container"}"#),
        (404, r#"{"message":"No such image"}"#),
        (200, r#"{"stream":"built"}"#),
    ];
    let root = scratch(name);
    std::fs::write(root.join(".nvmrc"), "22").unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    let (log, requests) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let last = replies.last().unwrap();
        let script = UNTIL_BUILT.iter().chain(replies);
        for (status, reply) in script.chain(std::iter::repeat(last)) {
            let mut stream = BufReader::new(listener.accept().unwrap().0);
            let mut request = String::new();
            while !request.ends_with("\r\n\r\n") {
                assert_ne!(stream.read_line(&mut request).unwrap(), 0);
            }
            let request = request.to_lowercase();
            let length = request
                .lines()
                .find_map(|l| l.strip_prefix("content-length: "));
            let mut body = vec![0; length.map_or(0, |l| l.parse().unwrap())];
            stream.read_exact(&mut body).unwrap();
            let line = request.lines().next().unwrap();
            // The test may have finished already.
            let _ = log.send(format!("{line} {}", String::from_utf8_lossy(&body)));
            write!(
                stream.get_mut(),
                "HTTP/1.1 {status} -\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                reply.len()
            )
            .unwrap();
        }
    });
    let result = connected(&root, &address).start().await;
    std::fs::remove_dir_all(root).unwrap();
    let requests: Vec<_> = requests.try_iter().collect();
    assert!(requests[3].contains("/build?"), "{}", requests[3]);
    (result, requests[4..].to_vec())
}

#[cfg(test)]
const IMAGE: (u16, &str) = (200, r#"{"Config":{"Env":["NODE_VERSION=22.14.0"]}}"#);
#[cfg(test)]
const NO_IMAGE: (u16, &str) = (404, r#"{"message":"No such image: sqa-lab:x"}"#);

#[cfg(test)]
#[tokio::test]
async fn starts_while_another_build_retags_the_image() {
    let replies = &[
        NO_IMAGE,
        IMAGE,
        NO_IMAGE,
        (201, r#"{"Id":"abc","Warnings":[]}"#),
        (204, ""),
    ];
    let (result, requests) = start_after_build("retagged", replies).await;
    result.unwrap();
    assert_eq!(requests.len(), 5, "{requests:?}");
    assert!(requests[4].contains("/containers/abc/start"));
    // The id would make every later command see the lab as outdated.
    let image = format!(r#""image":"{}""#, image_name(&node_image("22")));
    assert!(requests[3].to_lowercase().contains(&image), "{requests:?}");
}

#[cfg(test)]
#[tokio::test]
async fn gives_up_when_the_image_stays_missing() {
    for (name, replies, inspections) in [
        ("missing-inspect", &[NO_IMAGE][..], 0),
        ("missing-create", &[IMAGE, NO_IMAGE], 1),
    ] {
        let (result, requests) = start_after_build(name, replies).await;
        let error = result.unwrap_err().to_string();
        assert!(error.contains("No such image: sqa-lab:x"), "{error}");
        assert_eq!(requests.len(), inspections + IMAGE_ATTEMPTS, "{name}");
    }
}

#[cfg(test)]
#[tokio::test]
async fn does_not_retry_other_image_errors() {
    const BROKEN: (u16, &str) = (500, r#"{"message":"broken"}"#);
    for (name, replies) in [
        ("broken-inspect", &[BROKEN][..]),
        ("broken-create", &[IMAGE, BROKEN]),
    ] {
        let (result, requests) = start_after_build(name, replies).await;
        let error = result.unwrap_err().to_string();
        assert!(error.contains("broken"), "{error}");
        assert_eq!(requests.len(), replies.len(), "{name}");
    }
}
