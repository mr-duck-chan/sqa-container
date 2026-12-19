//! Per-project dashboard log level, kept as `{"<canonical path>": "<level>"}`.
use crate::{docker::Result, store::state_dir};
use serde_json::{Map, Value};
use std::{fs, io::ErrorKind, path::Path};

const FILE: &str = "profiles.json";
const NAMES: [&str; 3] = ["summary", "errors", "all"];

/// How much of an analysis the dashboard prints after its summary.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Level {
    Summary,
    Errors,
    All,
}

impl Level {
    const ALL: [Level; 3] = [Level::Summary, Level::Errors, Level::All];

    pub fn name(self) -> &'static str {
        NAMES[self as usize]
    }

    pub fn next(self) -> Self {
        Self::ALL[(self as usize + 1) % Self::ALL.len()]
    }

    /// `None` prints no findings; otherwise the severity filter for `findings`.
    pub fn severity(self) -> Option<Option<&'static str>> {
        match self {
            Level::Summary => None,
            Level::Errors => Some(Some("error")),
            Level::All => Some(None),
        }
    }
}

pub fn level(root: &Path) -> Result<Level> {
    get(&state_dir()?.join(FILE), root)
}

pub fn set_level(root: &Path, level: Level) -> Result<()> {
    set(&state_dir()?.join(FILE), root, level)
}

pub fn forget(root: &Path) -> Result<()> {
    remove(&state_dir()?.join(FILE), root)
}

fn key(root: &Path) -> Result<&str> {
    Ok(root.to_str().ok_or("ruta de proyecto no UTF-8")?)
}

fn read(file: &Path) -> Result<Map<String, Value>> {
    match fs::read(file) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map_err(|e| format!("{}: se esperaba un objeto JSON: {e}", file.display()).into()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(Map::new()),
        Err(error) => Err(error.into()),
    }
}

fn get(file: &Path, root: &Path) -> Result<Level> {
    let Some(name) = read(file)?.remove(key(root)?) else {
        return Ok(Level::Errors);
    };
    NAMES
        .iter()
        .position(|n| name.as_str() == Some(*n))
        .map(|i| Level::ALL[i])
        .ok_or_else(|| format!("nivel desconocido {name}, usa summary, errors o all").into())
}

fn set(file: &Path, root: &Path, level: Level) -> Result<()> {
    let mut profiles = read(file)?;
    profiles.insert(key(root)?.into(), level.name().into());
    write(file, &profiles)
}

fn remove(file: &Path, root: &Path) -> Result<()> {
    let mut profiles = read(file)?;
    if profiles.remove(key(root)?).is_some() {
        write(file, &profiles)?;
    }
    Ok(())
}

fn write(file: &Path, profiles: &Map<String, Value>) -> Result<()> {
    fs::write(file, serde_json::to_string_pretty(profiles)? + "\n")?;
    Ok(())
}

#[test]
fn saves_levels_per_project() {
    let file = std::env::temp_dir().join(format!("sqa-profiles-{}", std::process::id()));
    let _ = fs::remove_file(&file);
    assert_eq!(get(&file, Path::new("/a")).unwrap(), Level::Errors);
    set(&file, Path::new("/a"), Level::All).unwrap();
    set(&file, Path::new("/b"), Level::Errors.next().next()).unwrap();
    assert_eq!(get(&file, Path::new("/a")).unwrap(), Level::All);
    assert_eq!(get(&file, Path::new("/b")).unwrap(), Level::Summary);
    remove(&file, Path::new("/b")).unwrap();
    assert_eq!(get(&file, Path::new("/b")).unwrap(), Level::Errors);
    assert_eq!(get(&file, Path::new("/a")).unwrap(), Level::All);
    fs::write(&file, r#"{"/a":"loud"}"#).unwrap();
    assert!(get(&file, Path::new("/a")).is_err());
    fs::remove_file(file).unwrap();
}
