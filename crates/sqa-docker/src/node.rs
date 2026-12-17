use crate::Result;
use node_semver::{Range, Version};
use serde_json::Value;
use std::{fs, io::ErrorKind, path::Path};

const SUPPORTED: &str = "^20.19.0 || >=22.12.0";

pub(crate) struct NodeImage {
    pub tag: String,
    range: Option<Range>,
}

impl NodeImage {
    pub fn detect(root: &Path) -> Result<Self> {
        for file in [".nvmrc", ".node-version", "package.json"] {
            let raw = match fs::read_to_string(root.join(file)) {
                Err(e) if e.kind() == ErrorKind::NotFound => continue,
                other => other?,
            };
            if file == "package.json" {
                let package: Value = serde_json::from_str(&raw)?;
                if let Some(node) = package.pointer("/engines/node") {
                    return Self::parse(node.as_str().ok_or("engines.node debe ser texto")?);
                }
            } else {
                return Self::parse(
                    raw.lines()
                        .map(|s| s.split('#').next().unwrap().trim())
                        .find(|s| !s.is_empty())
                        .ok_or_else(|| format!("{file} está vacío"))?,
                );
            }
        }
        Self::parse("lts/*")
    }

    fn parse(spec: &str) -> Result<Self> {
        let spec = spec.trim().trim_start_matches('v');
        let (version, range) = match spec {
            "lts/*" | "lts" | "*" => ("lts".to_owned(), None),
            "node" | "current" => ("current".to_owned(), None),
            "" => return Err("versión de Node vacía".into()),
            _ => {
                let range = Range::parse(spec)?;
                let min = range
                    .intersect(&Range::parse(SUPPORTED)?)
                    .and_then(|compatible| compatible.min_version())
                    .ok_or_else(|| {
                        format!("Node {spec} no soportado por SQA. Se requiere {SUPPORTED}")
                    })?;
                let version = if spec
                    .split('.')
                    .all(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
                {
                    spec.to_owned()
                } else {
                    min.major.to_string()
                };
                (version, Some(range))
            }
        };
        Ok(Self {
            tag: format!("{version}-bookworm-slim"),
            range,
        })
    }

    pub fn validate(&self, actual: &str) -> Result<()> {
        let version = Version::parse(actual)?;
        if !Range::parse(SUPPORTED)?.satisfies(&version) {
            return Err(
                format!("Node {version} no soportado por SQA. Se requiere {SUPPORTED}").into(),
            );
        }
        if let Some(range) = &self.range
            && !range.satisfies(&version)
        {
            return Err(format!(
                "Node {version} no cumple {range}. Especifica una versión compatible en .nvmrc"
            )
            .into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;

    #[test]
    fn detects_versions_in_project_order() -> Result<()> {
        let root = std::env::temp_dir().join(format!("sqa-node-{}", std::process::id()));
        fs::create_dir(&root)?;
        let tag = || NodeImage::detect(&root).unwrap().tag;
        assert_eq!(tag(), "lts-bookworm-slim");
        fs::write(
            root.join("package.json"),
            r#"{"engines":{"node":"^20.10"}}"#,
        )?;
        assert_eq!(tag(), "20-bookworm-slim");
        fs::write(root.join(".node-version"), "22")?;
        assert_eq!(tag(), "22-bookworm-slim");
        fs::write(root.join(".nvmrc"), "# project\nv24.1.0\n")?;
        assert_eq!(tag(), "24.1.0-bookworm-slim");
        fs::write(root.join(".nvmrc"), "")?;
        assert!(NodeImage::detect(&root).is_err());
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[rstest]
    #[case("v22.14.0", "22.14.0")]
    #[case("20.19", "20.19")]
    #[case(">=18", "20")]
    #[case("18 || 22", "22")]
    #[case(">=21", "22")]
    #[case("24", "24")]
    #[case("^22.10 || >=24", "22")]
    #[case("lts/*", "lts")]
    fn selects_tag(#[case] spec: &str, #[case] expected: &str) {
        assert_eq!(
            NodeImage::parse(spec).unwrap().tag,
            format!("{expected}-bookworm-slim")
        );
    }

    #[test]
    fn rejects_unsupported_requests_and_cached_images() {
        let default = NodeImage::parse("lts/*").unwrap();
        for spec in ["18", "20.18.9", "21", "22.11", "<20", "^18 || 21"] {
            assert!(NodeImage::parse(spec).is_err(), "{spec}");
        }
        for version in ["20.18.9", "21.7.0", "22.11.0"] {
            assert!(default.validate(version).is_err(), "{version}");
        }
        for version in ["20.19.0", "22.12.0", "24.0.0"] {
            assert!(default.validate(version).is_ok(), "{version}");
        }
    }

    #[test]
    fn rejects_incompatible_images() {
        let image = NodeImage::parse(">=20.10 <21").unwrap();
        assert!(image.validate("20.19.0").is_ok());
        assert!(image.validate("20.18.9").is_err());
        assert!(image.validate("20.9.0").is_err());
        assert!(image.validate("22.0.0").is_err());
        assert!(NodeImage::parse("bad/tag").is_err());
    }
}
