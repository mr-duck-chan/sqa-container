use crate::{
    Job, Source,
    docker::{DockerManager, Output, Result},
};
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use std::{
    env, fs,
    path::{Path, PathBuf},
    time::Duration,
};

const MAX_BYTES: usize = 64 * 1024;

#[derive(Default)]
pub(crate) struct Capture {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    truncated: bool,
}

impl Capture {
    pub fn push(&mut self, output: &Output<'_>) {
        let (buffer, bytes) = match output {
            Output::Stdout(data) => (&mut self.stdout, data),
            Output::Stderr(data) => (&mut self.stderr, data),
        };
        let take = (MAX_BYTES - buffer.len()).min(bytes.len());
        buffer.extend_from_slice(&bytes[..take]);
        self.truncated |= take < bytes.len();
    }
}

/// shadcn/ui copies its components into the project (`aliases.ui` in components.json).
// shortcut: maps the alias prefix ("@/", "~/") to src/ or the root instead of reading tsconfig paths; read them if a layout is missed.
fn vendored(project: &Path) -> Vec<String> {
    let config: Value = match fs::read(project.join("components.json")) {
        Ok(raw) => serde_json::from_slice(&raw).unwrap_or_default(),
        Err(_) => return Vec::new(),
    };
    let aliases = &config["aliases"];
    let ui = match (aliases["ui"].as_str(), aliases["components"].as_str()) {
        (Some(ui), _) => ui.to_owned(),
        (None, Some(components)) => format!("{components}/ui"),
        _ => return Vec::new(),
    };
    let dir = match ui.split_once('/') {
        Some((prefix, rest)) if prefix == "@" || prefix == "~" => rest,
        _ => &ui,
    };
    [format!("src/{dir}/"), format!("{dir}/")]
        .into_iter()
        .find(|d| project.join(d).is_dir())
        .into_iter()
        .collect()
}

pub(crate) fn state_dir() -> Result<PathBuf> {
    let state = env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| env::home_dir().map(|home| home.join(".local/state")))
        .ok_or("no se encontró el directorio de estado del usuario")?;
    let dir = state.join("sqa-container");
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.recursive(true).create(&dir)?;
    Ok(dir)
}

/// The connection, and the project folders whose findings are dropped because the code is vendored.
pub struct ResultStore(pub(crate) Connection, pub(crate) Vec<String>);

impl ResultStore {
    pub fn open(project: &Path) -> Result<Self> {
        let mut store = Self::for_name(&DockerManager::project_name(project)?)?;
        store.1 = vendored(project);
        Ok(store)
    }

    pub(crate) fn for_name(name: &str) -> Result<Self> {
        Self::connect(&state_dir()?.join(format!("{name}.sqlite3")))
    }

    pub(crate) fn connect(path: &Path) -> Result<Self> {
        let db = Connection::open(path)?;
        db.execute_batch(
            "CREATE TABLE IF NOT EXISTS results (
            id INTEGER PRIMARY KEY,
            finished_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now')),
            summary TEXT NOT NULL,
            stdout BLOB NOT NULL,
            stderr BLOB NOT NULL
        );
        CREATE TABLE IF NOT EXISTS analyses (
            analyzer TEXT PRIMARY KEY, issued INTEGER NOT NULL, published INTEGER
        );
        CREATE TABLE IF NOT EXISTS findings (
            analyzer TEXT NOT NULL, file TEXT NOT NULL, line INTEGER, column INTEGER,
            severity TEXT NOT NULL, rule TEXT, message TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS baseline (
            analyzer TEXT NOT NULL, file TEXT NOT NULL,
            severity TEXT NOT NULL, rule TEXT, message TEXT NOT NULL
        )",
        )?;
        Ok(Self(db, Vec::new()))
    }

    pub(crate) fn save(
        &self,
        job: &Job,
        outcome: &Result<u8>,
        duration: Duration,
        capture: Capture,
    ) -> Result<()> {
        let (source, generation) = match job.source {
            Source::OnDemand => ("on_demand", None),
            Source::Continuous { generation } => ("continuous", Some(generation)),
            Source::Commit { .. } => return Err("los commits aún no se ejecutan".into()),
        };
        let summary = json!({
            "program": job.program,
            "source": source,
            "generation": generation,
            "background": job.background,
            "duration_ms": duration.as_millis(),
            "exit_code": outcome.as_ref().ok(),
            "error": outcome.as_ref().err().map(|e| e.to_string()),
            "truncated": capture.truncated,
        });
        self.0.execute(
            "INSERT INTO results(summary,stdout,stderr) VALUES (?1,?2,?3)",
            params![summary.to_string(), capture.stdout, capture.stderr],
        )?;
        Ok(())
    }

    pub fn recent(&self) -> Result<Vec<Value>> {
        let mut query = self
            .0
            .prepare("SELECT id,finished_at,summary FROM results ORDER BY id DESC LIMIT 20")?;
        let mut rows = query.query([])?;
        let mut results = Vec::new();
        while let Some(row) = rows.next()? {
            results.push(summary(row)?);
        }
        Ok(results)
    }

    pub fn get(&self, id: i64) -> Result<Value> {
        let mut query = self
            .0
            .prepare("SELECT id,finished_at,summary,stdout,stderr FROM results WHERE id=?1")?;
        let mut rows = query.query([id])?;
        let row = rows
            .next()?
            .ok_or("resultado inexistente para este proyecto")?;
        let mut result = summary(row)?;
        for key in ["stdout", "stderr"] {
            let mut bytes: Vec<u8> = row.get(key)?;
            // Done on read so history saved before this check is readable too.
            if result["truncated"] == true
                && bytes.len() == MAX_BYTES
                && let Err(error) = str::from_utf8(&bytes)
                && error.error_len().is_none()
            {
                bytes.truncate(error.valid_up_to());
            }
            result[key] = match String::from_utf8(bytes) {
                Ok(text) => Value::String(text),
                Err(binary) => json!({"bytes": binary.into_bytes()}),
            };
        }
        Ok(result)
    }
}

fn summary(row: &rusqlite::Row<'_>) -> Result<Value> {
    let mut value: Value = serde_json::from_str(&row.get::<_, String>("summary")?)?;
    value["id"] = row.get::<_, i64>("id")?.into();
    value["finished_at"] = row.get::<_, String>("finished_at")?.into();
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job() -> Job {
        Job {
            program: "node".into(),
            args: vec!["private-argument".into()],
            source: Source::Continuous { generation: 12 },
            background: false,
        }
    }

    #[test]
    fn preserves_binary_and_limits_streams_independently() -> Result<()> {
        let db = ResultStore::connect(Path::new(":memory:"))?;
        let mut capture = Capture::default();
        capture.push(&Output::Stdout(b"abc"));
        capture.push(&Output::Stdout(&vec![b'x'; MAX_BYTES]));
        capture.push(&Output::Stderr(&[0xff, 0]));
        db.save(&job(), &Ok(42), Duration::from_millis(18), capture)?;
        let row = db.get(1)?;
        assert_eq!(row["exit_code"], 42);
        assert_eq!(row["duration_ms"], 18);
        assert_eq!(row["generation"], 12);
        assert_eq!(row["truncated"], true);
        assert_eq!(row["stdout"].as_str().unwrap().len(), MAX_BYTES);
        assert_eq!(row["stderr"], json!({"bytes":[255,0]}));
        assert!(!row.to_string().contains("private-argument"));
        Ok(())
    }

    #[test]
    fn reopens_history_and_lists_only_recent_summaries() -> Result<()> {
        let dir = env::temp_dir().join(format!("sqa-results-{}", std::process::id()));
        fs::create_dir(&dir)?;
        let path = dir.join("test.sqlite3");
        let db = ResultStore::connect(&path)?;
        assert!(db.recent()?.is_empty());
        db.save(
            &job(),
            &Err("docker offline".into()),
            Duration::ZERO,
            Capture::default(),
        )?;
        for _ in 0..20 {
            db.save(&job(), &Ok(0), Duration::ZERO, Capture::default())?;
        }
        drop(db);
        let db = ResultStore::connect(&path)?;
        let summaries = db.recent()?;
        assert_eq!(summaries.len(), 20);
        assert_eq!(summaries[0]["id"], 21);
        assert!(summaries[0].get("stdout").is_none());
        assert_eq!(db.get(1)?["error"], "docker offline");
        assert!(db.get(1)?["exit_code"].is_null());
        assert!(db.get(22).is_err());
        drop(db);
        fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn finds_the_shadcn_ui_folder() -> Result<()> {
        let root = env::temp_dir().join(format!("sqa-vendored-{}", std::process::id()));
        fs::create_dir_all(root.join("src/components/ui"))?;
        assert!(vendored(&root).is_empty());
        fs::write(
            root.join("components.json"),
            r#"{"aliases":{"components":"@/components"}}"#,
        )?;
        assert_eq!(vendored(&root), ["src/components/ui/"]);
        fs::write(
            root.join("components.json"),
            r#"{"aliases":{"ui":"@workspace/ui/components"}}"#,
        )?;
        assert!(vendored(&root).is_empty());
        fs::remove_dir_all(&root)?;
        Ok(())
    }

    #[test]
    fn truncates_only_past_the_limit() -> Result<()> {
        let db = ResultStore::connect(Path::new(":memory:"))?;
        for (id, (stdout, stderr, truncated)) in [
            (0, 0, false),
            (MAX_BYTES, 0, false),
            (MAX_BYTES, MAX_BYTES, false),
            (MAX_BYTES + 1, 0, true),
            (0, MAX_BYTES + 1, true),
        ]
        .into_iter()
        .enumerate()
        {
            let mut capture = Capture::default();
            capture.push(&Output::Stdout(&vec![b'o'; stdout]));
            capture.push(&Output::Stderr(&vec![b'e'; stderr]));
            // Empty chunks after a full buffer lose nothing.
            capture.push(&Output::Stdout(b""));
            db.save(&job(), &Ok(0), Duration::ZERO, capture)?;
            let row = db.get(id as i64 + 1)?;
            assert_eq!(row["truncated"], truncated, "{stdout} {stderr}");
            assert_eq!(row["stdout"], "o".repeat(stdout.min(MAX_BYTES)));
            assert_eq!(row["stderr"], "e".repeat(stderr.min(MAX_BYTES)));
        }
        Ok(())
    }

    /// The README promises text for UTF-8 output; only the preview limit splits this one.
    #[test]
    fn text_cut_at_the_limit_is_still_text() -> Result<()> {
        let db = ResultStore::connect(Path::new(":memory:"))?;
        let mut capture = Capture::default();
        // One ASCII byte leaves the two-byte `ñ` across the limit.
        capture.push(&Output::Stdout(
            format!("a{}", "ñ".repeat(MAX_BYTES / 2)).as_bytes(),
        ));
        db.save(&job(), &Ok(0), Duration::ZERO, capture)?;
        let row = db.get(1)?;
        assert_eq!(row["truncated"], true);
        let text = row["stdout"].as_str().expect("stdout es texto UTF-8");
        assert!(text.starts_with("aññ"));
        assert_eq!(text.len(), MAX_BYTES - 1);
        Ok(())
    }

    #[test]
    fn only_a_character_cut_by_the_limit_is_dropped() -> Result<()> {
        let db = ResultStore::connect(Path::new(":memory:"))?;
        let full = |end: &[u8]| [vec![b'a'; MAX_BYTES - end.len()], end.to_vec()].concat();
        for (id, output) in [
            // The program itself ended mid-character.
            b"a\xc3".to_vec(),
            full(b"\xc3"),
            // Binary output, cut or not.
            [full(b"\xff"), b"a".to_vec()].concat(),
            [full(b"\xffa\xc3"), b"\xb1".to_vec()].concat(),
        ]
        .into_iter()
        .enumerate()
        {
            let mut capture = Capture::default();
            capture.push(&Output::Stdout(&output));
            db.save(&job(), &Ok(0), Duration::ZERO, capture)?;
            let kept = &output[..output.len().min(MAX_BYTES)];
            let row = db.get(id as i64 + 1)?;
            assert!(row["stdout"] == json!({"bytes": kept}), "case {id}");
        }
        Ok(())
    }

    #[test]
    fn records_the_origin_of_each_job() -> Result<()> {
        let db = ResultStore::connect(Path::new(":memory:"))?;
        let save = |source, background| {
            let job = Job {
                source,
                background,
                ..job()
            };
            db.save(&job, &Ok(0), Duration::ZERO, Capture::default())
        };
        save(Source::OnDemand, true)?;
        save(Source::Continuous { generation: 0 }, false)?;
        assert!(save(Source::Commit { sha: "abc".into() }, false).is_err());
        let rows = db.recent()?;
        assert_eq!(rows.len(), 2);
        for (row, source, generation, background) in [
            (&rows[0], "continuous", json!(0), false),
            (&rows[1], "on_demand", Value::Null, true),
        ] {
            assert_eq!(row["source"], source);
            assert_eq!(row["generation"], generation);
            assert_eq!(row["background"], background);
            assert_eq!(row["program"], "node");
            assert!(row["finished_at"].as_str().unwrap().ends_with('Z'));
        }
        for id in [0, -1, 3, i64::MIN, i64::MAX] {
            assert!(db.get(id).is_err(), "{id}");
        }
        Ok(())
    }

    #[test]
    fn processes_share_a_new_database() -> Result<()> {
        let path = env::temp_dir().join(format!("sqa-shared-{}.sqlite3", std::process::id()));
        let _ = fs::remove_file(&path);
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    let db = ResultStore::connect(&path).unwrap();
                    for _ in 0..5 {
                        db.save(&job(), &Ok(0), Duration::ZERO, Capture::default())
                            .unwrap();
                        db.begin("oxlint").unwrap();
                    }
                });
            }
        });
        let db = ResultStore::connect(&path)?;
        assert_eq!(db.recent()?[0]["id"], 40);
        assert_eq!(db.begin("oxlint")?, 41);
        fs::remove_file(path)?;
        Ok(())
    }

    #[test]
    fn resolves_each_shadcn_ui_layout() -> Result<()> {
        let root = env::temp_dir().join(format!("sqa-layouts-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        for dir in ["src/both/ui", "both/ui", "src/only", "lib/ui"] {
            fs::create_dir_all(root.join(dir))?;
        }
        fs::write(root.join("lib/file"), "")?;
        for (config, expected) in [
            (r#"{"aliases":{"ui":"@/both/ui"}}"#, Some("src/both/ui/")),
            (r#"{"aliases":{"ui":"~/lib/ui"}}"#, Some("lib/ui/")),
            (r#"{"aliases":{"ui":"lib/ui"}}"#, Some("lib/ui/")),
            (r#"{"aliases":{"ui":"src/only"}}"#, Some("src/only/")),
            (
                r#"{"aliases":{"ui":"@/only","components":"@/both"}}"#,
                Some("src/only/"),
            ),
            (r#"{"aliases":{"components":"~/lib"}}"#, Some("lib/ui/")),
            (r#"{"aliases":{"ui":"@/missing"}}"#, None),
            (r#"{"aliases":{"ui":"@/lib/file"}}"#, None),
            (r#"{"aliases":{"ui":3}}"#, None),
            (r#"{"aliases":{}}"#, None),
            ("{}", None),
            ("[]", None),
            ("{ not json", None),
            ("", None),
        ] {
            fs::write(root.join("components.json"), config)?;
            assert_eq!(vendored(&root), Vec::from_iter(expected), "{config}");
        }
        fs::remove_dir_all(root)?;
        Ok(())
    }
}
