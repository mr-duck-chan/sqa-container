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
            // Some editors add a byte order mark.
            let raw = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
            let parse = |spec: &str| Self::parse(spec).map_err(|e| format!("{file}: {e}").into());
            if file == "package.json" {
                let package: Value =
                    serde_json::from_str(raw).map_err(|e| format!("{file}: {e}"))?;
                if let Some(node) = package.pointer("/engines/node") {
                    return parse(node.as_str().ok_or("engines.node debe ser texto")?);
                }
            } else {
                return parse(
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
        let spec = match spec.trim().trim_start_matches('v') {
            // The LTS lines SQA supports, by the names nvm and fnm accept.
            "lts/iron" => "20",
            "lts/jod" => "22",
            "lts/krypton" => "24",
            "lts/lithium" => "26",
            spec => spec,
        };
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
    use rstest::{Context, rstest};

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

    /// The tag detected in a project holding only these files.
    fn detect(name: &str, files: &[(&str, &str)]) -> std::result::Result<String, String> {
        let root = crate::scratch(&format!("node-{name}"));
        for (file, text) in files {
            fs::write(root.join(file), text).unwrap();
        }
        let node = NodeImage::detect(&root);
        fs::remove_dir_all(root).unwrap();
        node.map(|n| n.tag.replace("-bookworm-slim", ""))
            .map_err(|e| e.to_string())
    }

    #[rstest]
    #[case::crlf(&[(".nvmrc", "v22.14.0\r\n")], "22.14.0")]
    #[case::inline_comment(&[(".nvmrc", "\n  22.14 # la de producción\n20\n")], "22.14")]
    #[case::nvmrc_first(&[("package.json", r#"{"engines":{"node":"24"}}"#), (".node-version", "20"), (".nvmrc", "22")], "22")]
    #[case::node_version_second(&[("package.json", r#"{"engines":{"node":"24"}}"#), (".node-version", "20")], "20")]
    #[case::no_engines(&[("package.json", r#"{"name":"app"}"#)], "lts")]
    #[case::other_engines(&[("package.json", r#"{"engines":{"npm":">=10"}}"#)], "lts")]
    #[case::legacy_engines(&[("package.json", r#"{"engines":["node >= 20"]}"#)], "lts")]
    #[case::unused_package(&[(".nvmrc", "22"), ("package.json", "{")], "22")]
    fn detects(#[case] files: &[(&str, &str)], #[case] expected: &str, #[context] ctx: Context) {
        let name = ctx.description.unwrap();
        assert_eq!(detect(name, files).as_deref(), Ok(expected));
    }

    #[rstest]
    #[case::comments(&[(".nvmrc", "# pendiente\n\n"), (".node-version", "22")], ".nvmrc está vacío")]
    #[case::blank_node_version(&[(".node-version", " \n")], ".node-version está vacío")]
    #[case::number(&[("package.json", r#"{"engines":{"node":22}}"#)], "engines.node debe ser texto")]
    #[case::null(&[("package.json", r#"{"engines":{"node":null}}"#)], "engines.node debe ser texto")]
    #[case::malformed(&[("package.json", "{")], "EOF")]
    #[case::unsupported(&[("package.json", r#"{"engines":{"node":"^18"}}"#)], "Node ^18 no soportado")]
    #[case::unknown_name(&[(".nvmrc", "lts/unknown")], ".nvmrc: ")]
    #[case::malformed_names_the_file(&[("package.json", "{")], "package.json: ")]
    fn refuses(#[case] files: &[(&str, &str)], #[case] expected: &str, #[context] ctx: Context) {
        let error = detect(ctx.description.unwrap(), files).unwrap_err();
        assert!(error.contains(expected), "{error}");
    }

    #[test]
    fn reads_a_package_with_a_byte_order_mark() {
        let package = "\u{feff}{\"engines\":{\"node\":\"22\"}}";
        assert_eq!(
            detect("bom", &[("package.json", package)]).as_deref(),
            Ok("22")
        );
    }

    #[rstest]
    #[case("22.x", "22")]
    #[case("22.*", "22")]
    #[case("x", "20")]
    #[case("=22.14.0", "22")]
    #[case("~22.14.0", "22")]
    #[case("20 - 22", "20")]
    #[case("v22 || v24", "22")]
    #[case(">= 22", "22")]
    #[case(">=20.0.0 <23", "20")]
    #[case(">20", "22")]
    #[case("<=22", "20")]
    #[case(" v24 ", "24")]
    #[case("node", "current")]
    #[case("*", "lts")]
    fn selects_the_lowest_major_of_a_range(#[case] spec: &str, #[case] expected: &str) {
        assert_eq!(
            NodeImage::parse(spec).unwrap().tag,
            format!("{expected}-bookworm-slim")
        );
    }

    #[rstest]
    #[case("lts/jod", "22")]
    #[case("lts/krypton", "24")]
    #[case("lts/iron", "20")]
    #[case("lts/lithium", "26")]
    fn selects_named_lts_lines(#[case] spec: &str, #[case] expected: &str) {
        let tag = NodeImage::parse(spec)
            .map(|n| n.tag)
            .map_err(|e| e.to_string());
        assert_eq!(tag, Ok(format!("{expected}-bookworm-slim")));
    }

    #[test]
    fn keeps_the_requested_precision_when_validating() {
        let minor = NodeImage::parse("22.14").unwrap();
        assert!(minor.validate("22.14.3").is_ok());
        assert!(minor.validate("22.15.0").is_err());
        let exact = NodeImage::parse("v22.14.0").unwrap();
        assert!(exact.validate("22.14.0").is_ok());
        let error = exact.validate("22.14.1").unwrap_err().to_string();
        assert!(error.contains(".nvmrc"), "{error}");
        for version in ["", "latest", "22"] {
            assert!(exact.validate(version).is_err(), "{version}");
        }
    }
}
