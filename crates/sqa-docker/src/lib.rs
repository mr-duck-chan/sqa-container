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
use std::path::{Path, PathBuf};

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
        let root = project.canonicalize()?;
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
                Ok(self
                    .docker
                    .inspect_image(image, None::<InspectImageOptions>)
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
            self.docker
                .create_container(Some(options), config)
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
