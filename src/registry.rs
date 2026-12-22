//! Projects started with SQA, listed one canonical path per line.
use crate::{docker::Result, store::state_dir};
use std::{
    fs::{self, OpenOptions},
    io::{ErrorKind, Write},
    path::{Path, PathBuf},
};

const FILE: &str = "projects";

/// Returns the canonical path that was registered.
pub fn register(project: &Path) -> Result<PathBuf> {
    let root = project
        .canonicalize()
        .map_err(|error| format!("{}: {error}", project.display()))?;
    if !root.is_dir() {
        return Err("se esperaba un directorio de proyecto".into());
    }
    add(&state_dir()?.join(FILE), &root)?;
    Ok(root)
}

pub fn projects() -> Result<Vec<PathBuf>> {
    list(&state_dir()?.join(FILE))
}

/// Forgets a registered project; its directory is untouched.
pub fn unregister(root: &Path) -> Result<()> {
    remove(&state_dir()?.join(FILE), root)
}

fn remove(file: &Path, root: &Path) -> Result<()> {
    let kept: String = list(file)?
        .iter()
        .filter(|known| *known != root)
        .map(|known| format!("{}\n", known.display()))
        .collect();
    fs::write(file, kept)?;
    Ok(())
}

fn add(file: &Path, root: &Path) -> Result<()> {
    let line = root
        .to_str()
        .filter(|s| !s.contains('\n'))
        .ok_or("la ruta del proyecto no se puede registrar")?;
    if list(file)?.iter().any(|known| known == root) {
        return Ok(());
    }
    // Users edit this file, and many editors leave no final newline.
    let separator = match fs::read(file) {
        Ok(text) if !text.is_empty() && !text.ends_with(b"\n") => "\n",
        _ => "",
    };
    writeln!(
        OpenOptions::new().create(true).append(true).open(file)?,
        "{separator}{line}"
    )?;
    Ok(())
}

fn list(file: &Path) -> Result<Vec<PathBuf>> {
    match fs::read_to_string(file) {
        Ok(text) => Ok(text
            .lines()
            .filter(|l| !l.is_empty())
            .map(PathBuf::from)
            .collect()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(error.into()),
    }
}

#[test]
fn registers_each_project_once() {
    let file = std::env::temp_dir().join(format!("sqa-registry-{}", std::process::id()));
    let _ = fs::remove_file(&file);
    assert!(list(&file).unwrap().is_empty());
    add(&file, Path::new("/a")).unwrap();
    add(&file, Path::new("/b")).unwrap();
    add(&file, Path::new("/a")).unwrap();
    assert!(add(&file, Path::new("/x\ny")).is_err());
    assert_eq!(list(&file).unwrap(), [Path::new("/a"), Path::new("/b")]);
    remove(&file, Path::new("/a")).unwrap();
    assert_eq!(list(&file).unwrap(), [Path::new("/b")]);
    fs::remove_file(file).unwrap();
}

#[test]
fn keeps_other_projects_and_ignores_blank_lines() {
    let file = std::env::temp_dir().join(format!("sqa-registry-edited-{}", std::process::id()));
    // Removing from a registry that does not exist yet is not an error.
    let _ = fs::remove_file(&file);
    remove(&file, Path::new("/a")).unwrap();
    assert!(list(&file).unwrap().is_empty());
    fs::write(&file, "\n/a\r\n\n/a/b\n/con espacio/ñ\n\n").unwrap();
    let all = ["/a", "/a/b", "/con espacio/ñ"].map(Path::new);
    assert_eq!(list(&file).unwrap(), all);
    // Neither a parent nor a similar path counts as registered.
    for unknown in ["/", "/a/", "/a/b/c", "/A"] {
        remove(&file, Path::new(unknown)).unwrap();
        let left = list(&file).unwrap().len();
        // `/a/` and `/a` are the same path.
        assert_eq!(left, if unknown == "/" { 3 } else { 2 }, "{unknown}");
    }
    add(&file, Path::new("/a")).unwrap();
    assert_eq!(
        list(&file).unwrap(),
        ["/a/b", "/con espacio/ñ", "/a"].map(Path::new)
    );
    fs::remove_file(file).unwrap();
}

/// The README tells users to edit this file, and many editors leave no final newline.
#[test]
fn adds_after_a_last_line_without_newline() {
    let file = std::env::temp_dir().join(format!("sqa-registry-newline-{}", std::process::id()));
    fs::write(&file, "/a").unwrap();
    add(&file, Path::new("/b")).unwrap();
    let projects = list(&file).unwrap();
    fs::remove_file(file).unwrap();
    assert_eq!(projects, [Path::new("/a"), Path::new("/b")]);
}

#[test]
fn registers_only_existing_directories() {
    // Both fail before touching the user's real registry.
    let missing = register(Path::new("/nonexistent/sqa")).unwrap_err();
    assert!(
        missing.to_string().contains("/nonexistent/sqa"),
        "{missing}"
    );
    let file = std::env::temp_dir().join(format!("sqa-registry-file-{}", std::process::id()));
    fs::write(&file, "").unwrap();
    assert!(register(&file).is_err());
    fs::remove_file(file).unwrap();
}
