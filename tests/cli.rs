//! The real binary with Docker unreachable and its own HOME, so it never reads the user's state.
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use sqa_container::docker::DockerManager;
use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};

/// Temporary home, state and project directories, removed even when a test fails.
struct Sandbox(PathBuf);

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

impl Sandbox {
    fn new(test: &str) -> Self {
        let root = std::env::temp_dir().join(format!("sqa-cli-{test}-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let sandbox = Self(root.canonicalize().unwrap());
        for dir in ["home", "project"] {
            fs::create_dir(sandbox.0.join(dir)).unwrap();
        }
        sandbox
    }

    fn project(&self) -> PathBuf {
        self.0.join("project")
    }

    fn state(&self) -> PathBuf {
        self.0.join("state/sqa-container")
    }

    fn cmd(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_sqa-container"));
        cmd.current_dir(self.project())
            .env("HOME", self.0.join("home"))
            .env("XDG_STATE_HOME", self.0.join("state"))
            .env("DOCKER_HOST", "unix:///nonexistent/docker.sock")
            .stdin(Stdio::null());
        cmd
    }

    fn run(&self, args: &[&str]) -> Output {
        self.cmd().args(args).output().unwrap()
    }

    fn json(&self, args: &[&str]) -> Value {
        let output = self.run(args);
        assert!(output.status.success(), "{args:?} {output:?}");
        serde_json::from_slice(&output.stdout).unwrap()
    }

    /// The database of a project, created by the binary itself.
    fn db(&self, project: &Path) -> Connection {
        self.json(&["findings", project.to_str().unwrap()]);
        let name = DockerManager::project_name(project).unwrap();
        Connection::open(self.state().join(format!("{name}.sqlite3"))).unwrap()
    }
}

/// Replaces the published findings of one analyzer: file, line, severity, message.
fn publish(db: &Connection, analyzer: &str, generation: i64, rows: &[(&str, u32, &str, &str)]) {
    db.execute(
        "INSERT OR REPLACE INTO analyses(analyzer,issued,published) VALUES (?1,?2,?2)",
        params![analyzer, generation],
    )
    .unwrap();
    db.execute("DELETE FROM findings WHERE analyzer=?1", [analyzer])
        .unwrap();
    for (file, line, severity, message) in rows {
        db.execute(
            "INSERT INTO findings(analyzer,file,line,column,severity,rule,message)
             VALUES (?1,?2,?3,1,?4,'rule',?5)",
            params![analyzer, file, line, severity, message],
        )
        .unwrap();
    }
}

fn failure(output: &Output) -> String {
    let stderr = String::from_utf8(output.stderr.clone()).unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(stderr.starts_with("Error: "), "{stderr}");
    assert!(!stderr.contains("panicked"), "{stderr}");
    assert!(output.stdout.is_empty(), "{output:?}");
    stderr
}

#[test]
fn filters_and_summarizes_saved_findings() {
    let sandbox = Sandbox::new("findings");
    assert_eq!(sandbox.json(&["findings"]), json!([]));
    assert_eq!(
        sandbox.json(&["findings", "--summary"]),
        json!({"generation":null,"total":0,"errors":0,"warnings":0})
    );
    let db = sandbox.db(&sandbox.project());
    publish(
        &db,
        "oxlint",
        7,
        &[
            ("src/b.ts", 1, "error", "broken"),
            ("src/a.ts", 20, "warning", "late"),
            ("src/a.ts", 3, "error", "early"),
        ],
    );
    publish(&db, "knip", 2, &[("src/a.ts", 5, "warning", "unused")]);
    let messages = |args: &[&str]| -> Vec<String> {
        let found = sandbox.json(&[&["findings"], args].concat());
        let found = found.as_array().unwrap();
        found
            .iter()
            .map(|f| f["message"].as_str().unwrap().to_owned())
            .collect()
    };
    for (args, expected) in [
        (&[][..], &["early", "unused", "late", "broken"][..]),
        (&["--severity", "error"], &["early", "broken"]),
        (&["--file", "src/a.ts"], &["early", "unused", "late"]),
        (&["--file", "./src/b.ts"], &["broken"]),
        (
            &["--file", "src/a.ts", "--severity", "warning"],
            &["unused", "late"],
        ),
        (&["--file", "src/b.ts", "--severity", "warning"], &[]),
        (&["--file", "src"], &[]),
        (&["--file", "src/%"], &[]),
        (&["--file", "' OR 1=1 --"], &[]),
        // Without a baseline everything is new.
        (&["--new", "--severity", "error"], &["early", "broken"]),
    ] {
        assert_eq!(messages(args), expected, "{args:?}");
    }
    assert_eq!(
        sandbox.json(&["findings", "--file", "src/b.ts"]),
        json!([{"analyzer":"oxlint","file":"src/b.ts","line":1,"column":1,"severity":"error",
            "rule":"rule","message":"broken","generation":7}])
    );
    for (args, total, errors) in [
        (&[][..], 4, 2),
        (&["--severity", "error"], 2, 2),
        (&["--file", "src/a.ts"], 3, 1),
        (&["--file", "src/a.ts", "--severity", "warning"], 2, 0),
        (&["--new"], 4, 2),
    ] {
        assert_eq!(
            sandbox.json(&[&["findings", "--summary"], args].concat()),
            json!({"generation":7,"total":total,"errors":errors,"warnings":total-errors}),
            "{args:?}"
        );
    }
}

#[test]
fn baseline_hides_only_what_it_accepted() {
    let sandbox = Sandbox::new("baseline");
    assert!(failure(&sandbox.run(&["baseline"])).contains("ejecuta check primero"));
    let db = sandbox.db(&sandbox.project());
    let old = ("a.ts", 1, "error", "old");
    publish(&db, "oxlint", 1, &[old, ("a.ts", 2, "warning", "style")]);
    let output = sandbox.run(&["baseline"]);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(output.stdout, b"aceptados=2\n");
    assert_eq!(sandbox.json(&["findings", "--new"]), json!([]));
    assert_eq!(sandbox.json(&["findings", "--summary"])["total"], 2);

    publish(&db, "oxlint", 2, &[old, ("b.ts", 1, "error", "old")]);
    let new = sandbox.json(&["findings", "--new"]);
    assert_eq!(
        (new.as_array().unwrap().len(), &new[0]["file"]),
        (1, &json!("b.ts"))
    );
    assert_eq!(
        sandbox.json(&["findings", "--new", "--summary"]),
        json!({"generation":2,"total":1,"errors":1,"warnings":0})
    );
    // It replaces the previous one, so what was fixed is no longer accepted.
    publish(&db, "oxlint", 3, &[]);
    assert_eq!(sandbox.run(&["baseline"]).stdout, b"aceptados=0\n");
    publish(&db, "oxlint", 4, &[old]);
    assert_eq!(
        sandbox.json(&["findings", "--new", "--summary"])["total"],
        1
    );
}

#[test]
fn baseline_does_not_accept_secrets() {
    let sandbox = Sandbox::new("baseline-secrets");
    let db = sandbox.db(&sandbox.project());
    publish(&db, "oxlint", 1, &[("a.ts", 1, "error", "old")]);
    publish(&db, "secretlint", 1, &[("a.ts", 2, "error", "found: ****")]);
    assert_eq!(sandbox.run(&["baseline"]).stdout, b"aceptados=1\n");
    let new = sandbox.json(&["findings", "--new"]);
    assert_eq!(new.as_array().unwrap().len(), 1, "{new}");
    assert_eq!(new[0]["analyzer"], "secretlint");
}

#[test]
fn lists_and_shows_results() {
    let sandbox = Sandbox::new("results");
    assert_eq!(sandbox.json(&["results"]), json!([]));
    let db = sandbox.db(&sandbox.project());
    let summary = json!({"program":"node","exit_code":42}).to_string();
    for stdout in [&b"hola"[..], b"\xff\x00"] {
        db.execute(
            "INSERT INTO results(finished_at,summary,stdout,stderr) VALUES ('now',?1,?2,X'')",
            params![summary, stdout],
        )
        .unwrap();
    }
    assert_eq!(
        sandbox.json(&["results"]),
        json!([{"id":2,"finished_at":"now","program":"node","exit_code":42},
            {"id":1,"finished_at":"now","program":"node","exit_code":42}])
    );
    let first = sandbox.json(&["results", "--id", "1"]);
    assert_eq!(
        (&first["stdout"], &first["stderr"]),
        (&json!("hola"), &json!(""))
    );
    let second = sandbox.json(&["results", "--id", "2"]);
    assert_eq!(second["stdout"], json!({"bytes":[255,0]}));
    for id in ["3", "0", "-1"] {
        let error = failure(&sandbox.run(&["results", "--id", id]));
        assert!(error.contains("resultado inexistente"), "{id}: {error}");
    }
}

#[test]
fn keeps_each_project_apart_under_its_canonical_path() {
    let sandbox = Sandbox::new("isolated");
    let other = sandbox.0.join("other");
    fs::create_dir(&other).unwrap();
    let (first, second) = (sandbox.db(&sandbox.project()), sandbox.db(&other));
    publish(&first, "oxlint", 1, &[("a.ts", 1, "error", "mine")]);
    publish(&second, "oxlint", 1, &[]);
    assert_eq!(
        sandbox.run(&["baseline", "../other"]).stdout,
        b"aceptados=0\n"
    );
    assert_eq!(sandbox.json(&["findings", "../other"]), json!([]));
    assert_eq!(
        sandbox.json(&["findings", "--new", "--summary"])["total"],
        1
    );
    // Every way to name the directory reaches the same data.
    std::os::unix::fs::symlink(sandbox.project(), sandbox.0.join("link")).unwrap();
    for path in [".", "../project", "../other/../project/", "../link"] {
        assert_eq!(
            sandbox.json(&["findings", path])[0]["message"],
            "mine",
            "{path}"
        );
    }
}

#[test]
fn registers_canonical_paths_once() {
    let sandbox = Sandbox::new("register");
    let project = sandbox.project();
    std::os::unix::fs::symlink(&project, sandbox.0.join("link")).unwrap();
    fs::write(sandbox.0.join("file"), "").unwrap();
    let expected = format!("{}\n", project.display());
    for args in [
        &["register"][..],
        &["register", "."],
        &["register", "../project/"],
        &["register", "../link"],
    ] {
        let output = sandbox.run(args);
        assert!(output.status.success(), "{args:?} {output:?}");
        assert_eq!(output.stdout, expected.as_bytes(), "{args:?}");
    }
    let list = || fs::read_to_string(sandbox.state().join("projects")).unwrap();
    assert_eq!(list(), expected);
    assert!(failure(&sandbox.run(&["register", "../missing"])).contains("../missing"));
    assert!(failure(&sandbox.run(&["register", "../file"])).contains("directorio"));
    assert_eq!(list(), expected);
}

#[test]
fn rejects_projects_that_are_not_directories() {
    let sandbox = Sandbox::new("paths");
    fs::write(sandbox.0.join("file"), "").unwrap();
    for command in ["findings", "results", "baseline", "status", "check"] {
        for path in ["../missing", "../file"] {
            failure(&sandbox.run(&[command, path]));
        }
    }
    assert!(!sandbox.state().join("projects").exists());
}

#[test]
fn commands_that_need_docker_fail_cleanly_without_it() {
    let sandbox = Sandbox::new("docker");
    for args in [
        &["start"][..],
        &["stop"],
        &["status"],
        &["sync"],
        &["run", "--", "true"],
        &["watch", "--", "true"],
        &["check"],
        &["check", "--watch"],
    ] {
        failure(&sandbox.run(args));
    }
    // A failed start does not add the project to the dashboard, and a failed check publishes nothing.
    assert!(!sandbox.state().join("projects").exists());
    assert!(sandbox.json(&["findings", "--summary"])["generation"].is_null());
    assert_eq!(sandbox.json(&["results"]), json!([]));
}

#[test]
fn a_stopped_docker_error_keeps_its_cause() {
    let sandbox = Sandbox::new("refused");
    let socket = sandbox.0.join("d.sock");
    // Dropping the listener leaves the socket file behind, as a stopped Docker does.
    drop(std::os::unix::net::UnixListener::bind(&socket).unwrap());
    let output = sandbox
        .cmd()
        .env("DOCKER_HOST", format!("unix://{}", socket.display()))
        .arg("status")
        .output()
        .unwrap();
    let error = failure(&output);
    assert!(error.contains("(os error "), "{error}");
    assert!(!error.contains("Os {"), "{error}");
}

#[test]
fn an_error_without_a_stderr_reader_still_exits_with_1() {
    let sandbox = Sandbox::new("stderr");
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let status = sandbox
        .cmd()
        .args(["status", "../missing"])
        .stderr(writer)
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(1));
}

#[test]
fn dashboard_requires_a_terminal() {
    let sandbox = Sandbox::new("dashboard");
    assert!(failure(&sandbox.run(&["dashboard"])).contains("terminal"));
}

#[test]
fn usage_errors_exit_with_2_and_help_with_0() {
    let sandbox = Sandbox::new("usage");
    for args in [
        &[][..],
        &["deploy"],
        &["findings", "--severity", "info"],
        &["check", "--only", "eslint"],
        &["check", "--only", "knip", "--skip", "load"],
        &["results", "--id", "abc"],
        &["run", "true"],
    ] {
        let output = sandbox.run(args);
        assert_eq!(output.status.code(), Some(2), "{args:?} {output:?}");
        assert!(output.stdout.is_empty(), "{args:?} {output:?}");
        assert!(!output.stderr.is_empty(), "{args:?}");
    }
    for flag in ["--help", "--version"] {
        assert_eq!(sandbox.run(&[flag]).status.code(), Some(0), "{flag}");
    }
    assert!(!sandbox.0.join("state").exists());
}

#[test]
fn state_is_private_and_a_relative_xdg_path_is_ignored() {
    use std::os::unix::fs::PermissionsExt;
    let sandbox = Sandbox::new("state");
    let mode = |dir: &Path| fs::metadata(dir).unwrap().permissions().mode() & 0o777;
    sandbox.json(&["findings"]);
    assert_eq!(mode(&sandbox.state()), 0o700);
    for value in ["relative/state", ""] {
        let output = sandbox
            .cmd()
            .env("XDG_STATE_HOME", value)
            .arg("register")
            .output()
            .unwrap();
        assert!(output.status.success(), "{value:?} {output:?}");
        assert_eq!(
            fs::read_dir(sandbox.project()).unwrap().count(),
            0,
            "{value:?}"
        );
        let fallback = sandbox.0.join("home/.local/state/sqa-container");
        assert_eq!(mode(&fallback), 0o700);
        assert!(fallback.join("projects").exists());
        fs::remove_dir_all(sandbox.0.join("home/.local")).unwrap();
    }
}

#[test]
fn a_reader_that_closes_early_does_not_cause_a_panic() {
    let sandbox = Sandbox::new("pipe");
    let db = sandbox.db(&sandbox.project());
    // Larger than any pipe buffer, so the write is still going when the reader leaves.
    let long = "x".repeat(4 * 1024 * 1024);
    publish(&db, "oxlint", 1, &[("a.ts", 1, "error", &long)]);
    let mut child = sandbox
        .cmd()
        .arg("findings")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut start = [0; 100];
    child.stdout.take().unwrap().read_exact(&mut start).unwrap();
    let output = child.wait_with_output().unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(!stderr.contains("panicked"), "{:?} {stderr}", output.status);
}

#[test]
fn errors_name_the_missing_directory() {
    let sandbox = Sandbox::new("errors");
    // `register` already does.
    for command in ["register", "findings", "results", "baseline", "status"] {
        let error = failure(&sandbox.run(&[command, "../missing"]));
        assert!(error.contains("../missing"), "{command}: {error}");
        assert!(!error.contains("Os {"), "{command}: {error}");
    }
}
