//! Behaviour that only a real laboratory shows. Needs Docker with youki and, for the
//! analyzers, network: `cargo test --test lab -- --ignored`.
use serde_json::{Value, json};
use sqa_container::{
    Executor, Job, Source,
    docker::{DockerManager, LiveSync, Output, Result},
};
use std::{
    env, fs, io,
    num::NonZeroUsize,
    path::PathBuf,
    process::{self, Command},
};

/// A temporary project; dropping it deletes its container, volume, files and saved state.
struct Lab {
    base: PathBuf,
    root: PathBuf,
    name: String,
}

impl Lab {
    fn new(case: &str, files: &[(&str, &str)]) -> Self {
        let base = env::temp_dir().join(format!("sqa-lab-{case}-{}", process::id()));
        let root = base.join("project");
        fs::create_dir_all(&root).unwrap();
        let name = DockerManager::project_name(&root).unwrap();
        let lab = Self { base, root, name };
        lab.write(".nvmrc", "22");
        for (name, text) in files {
            lab.write(name, text);
        }
        lab
    }

    fn write(&self, name: &str, text: &str) {
        let path = self.root.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn sqa(&self, action: &str, args: &[&str]) -> process::Output {
        Command::new(env!("CARGO_BIN_EXE_sqa-container"))
            .env("XDG_STATE_HOME", self.base.join("state"))
            .arg(action)
            .arg(&self.root)
            .args(args)
            .output()
            .unwrap()
    }

    /// Runs `action`, requires success and returns its stdout.
    fn ok(&self, action: &str, args: &[&str]) -> String {
        let output = self.sqa(action, args);
        assert!(output.status.success(), "{action} {args:?}: {output:?}");
        String::from_utf8(output.stdout).unwrap()
    }

    /// Runs `action`, requires failure and returns its stderr.
    fn fails(&self, action: &str, args: &[&str]) -> String {
        let output = self.sqa(action, args);
        assert!(!output.status.success(), "{action} {args:?}: {output:?}");
        String::from_utf8(output.stderr).unwrap()
    }

    fn findings(&self, args: &[&str]) -> Vec<Value> {
        serde_json::from_str(&self.ok("findings", args)).unwrap()
    }

    fn volume(&self) -> String {
        format!("{}-data", self.name)
    }
}

impl Drop for Lab {
    fn drop(&mut self) {
        docker(&["rm", "-f", &self.name]);
        docker(&["volume", "rm", "-f", &self.volume()]);
        let _ = fs::remove_dir_all(&self.base);
    }
}

fn docker(args: &[&str]) -> process::Output {
    Command::new("docker").args(args).output().unwrap()
}

fn node(source: Source, code: &str) -> Job {
    Job {
        source,
        program: "node".into(),
        args: vec!["-e".into(), code.into()],
        background: false,
    }
}

fn error<T>(result: Result<T>) -> String {
    result.err().expect("se esperaba un error").to_string()
}

#[tokio::test]
#[ignore = "requires Docker with youki"]
async fn keeps_the_volume_until_the_lab_is_removed() -> Result<()> {
    let lab = Lab::new("lifecycle", &[("input", "one")]);
    let manager = DockerManager::connect(&lab.root).await?;

    // Nothing to stop or remove yet, and nowhere to sync.
    manager.stop().await?;
    manager.remove().await?;
    assert!(lab.ok("stop", &[]).ends_with(" ausente\n"));
    assert!(error(manager.sync().await).contains("ausente"));
    assert!(lab.fails("run", &["--", "true"]).contains("ausente"));

    assert!(lab.ok("start", &[]).ends_with(" running\n"));
    let first = manager.status().await?.unwrap().id;
    let usage = manager.usage().await?;
    assert_eq!(usage.limit, 2 * 1024 * 1024 * 1024);
    assert!(usage.memory > 0 && usage.memory < usage.limit, "{usage:?}");
    lab.ok("run", &["--", "sh", "-c", "echo made-here > generated"]);

    // Starting twice reuses the container.
    lab.ok("start", &[]);
    assert_eq!(manager.status().await?.unwrap().id, first);
    assert!(lab.ok("stop", &[]).ends_with(" exited\n"));
    assert!(error(manager.sync().await).contains("detenido"));

    // A container built from another image is replaced; the volume is not.
    docker(&["rm", "-f", &lab.name]);
    let label = format!("sqa.project={}", lab.name);
    let mount = format!("{}:/workspace", lab.volume());
    let old = ["create", "--name", &lab.name, "--label", &label, "-v"];
    assert!(
        docker(&[&old[..], &[&mount, "node:22-bookworm-slim", "sleep", "9"]].concat())
            .status
            .success()
    );
    manager.start().await?;
    let config = manager.status().await?.unwrap();
    assert!(
        config
            .config
            .unwrap()
            .image
            .unwrap()
            .starts_with("sqa-lab:22-")
    );
    assert_eq!(
        config.host_config.unwrap().runtime.as_deref(),
        Some("youki")
    );
    assert_eq!(lab.ok("run", &["--", "cat", "generated"]), "made-here\n");

    manager.remove().await?;
    assert!(manager.status().await?.is_none());
    assert!(
        !docker(&["volume", "inspect", &lab.volume()])
            .status
            .success()
    );
    assert_eq!(fs::read_to_string(lab.root.join("input"))?, "one");
    Ok(())
}

#[tokio::test]
#[ignore = "requires Docker with youki"]
async fn never_touches_a_container_it_does_not_own() -> Result<()> {
    let lab = Lab::new("foreign", &[]);
    let image = ["create", "--name", &lab.name, "node:22-bookworm-slim"];
    assert!(docker(&image).status.success());
    let manager = DockerManager::connect(&lab.root).await?;
    for refused in [
        error(manager.status().await),
        error(manager.start().await),
        error(manager.stop().await),
        error(manager.remove().await),
        error(manager.sync().await),
    ] {
        assert!(refused.contains("no pertenece al proyecto"), "{refused}");
    }
    assert!(docker(&["inspect", &lab.name]).status.success());
    Ok(())
}

#[tokio::test]
#[ignore = "requires Docker with youki"]
async fn runs_programs_with_literal_arguments_and_real_exit_codes() -> Result<()> {
    let lab = Lab::new("exec", &[("input", "one")]);
    let manager = DockerManager::connect(&lab.root).await?;
    manager.start().await?;
    manager.sync().await?;
    for program in ["", "-c", "--help"] {
        assert!(error(manager.exec(program, &[], |_| Ok(())).await).contains("inválido"));
    }
    let args = ["%s|", "a\nb", "ñandú 🦤", "", "*", "$HOME", "'\""].map(String::from);
    let mut stdout = Vec::new();
    let code = manager
        .exec("printf", &args, |output| {
            if let Output::Stdout(bytes) = output {
                stdout.extend_from_slice(bytes);
            }
            Ok(())
        })
        .await?;
    assert_eq!(code, 0);
    assert_eq!(String::from_utf8(stdout)?, "a\nb|ñandú 🦤||*|$HOME|'\"|");
    let killed = lab.sqa("run", &["--", "sh", "-c", "kill -9 $$"]);
    assert_eq!(killed.status.code(), Some(137), "{killed:?}");

    // A consumer that stops reading gets its own error, once the program has finished.
    let script = "yes | head -50000; touch finished".to_owned();
    let closed = manager
        .exec("sh", &["-c".into(), script], |_| {
            Err(io::ErrorKind::BrokenPipe.into())
        })
        .await;
    assert!(error(closed).contains("broken pipe"));
    lab.ok("run", &["--", "test", "-e", "finished"]);
    Ok(())
}

#[tokio::test]
#[ignore = "requires Docker with youki"]
async fn schedules_jobs_and_protects_them_from_sync() -> Result<()> {
    let lab = Lab::new("jobs", &[("input", "one")]);
    let manager = DockerManager::connect(&lab.root).await?;
    manager.start().await?;
    manager.sync().await?;

    // Each job waits for the other's file, so they only finish if they overlap.
    let meet = |mine: &str, other: &str| {
        format!(
            "const fs=require('fs');fs.writeFileSync('{mine}','');const end=Date.now()+20000;\
             (function wait(){{if(fs.existsSync('{other}'))return;\
             if(Date.now()>end)process.exit(9);setTimeout(wait,20)}})()"
        )
    };
    let mut two = Executor::new(&manager, NonZeroUsize::new(2).unwrap());
    two.enqueue(node(Source::OnDemand, &meet("a", "b")))?;
    two.enqueue(node(Source::OnDemand, &meet("b", "a")))?;
    let codes: Vec<_> = two.run(|_, _| Ok(())).await;
    assert!(
        codes.iter().all(|(_, code)| matches!(code, Ok(0))),
        "{codes:?}"
    );

    // One slot: priority decides, not arrival, and a failure does not stop the rest.
    let mut one = Executor::new(&manager, NonZeroUsize::MIN);
    one.enqueue(Job {
        background: true,
        ..node(Source::OnDemand, "process.exit(3)")
    })?;
    one.enqueue(node(
        Source::Continuous { generation: 1 },
        "process.exit(2)",
    ))?;
    one.enqueue(node(Source::OnDemand, "process.exit(1)"))?;
    let codes = one.run(|_, _| Ok(())).await;
    let codes: Vec<u8> = codes.into_iter().map(|(_, code)| code.unwrap()).collect();
    assert_eq!(codes, [1, 2, 3]);

    // `sync` refuses to change files under a running job.
    lab.write("input", "two");
    let mut busy = Executor::new(&manager, NonZeroUsize::MIN);
    busy.enqueue(node(
        Source::OnDemand,
        "console.log('ready');setTimeout(()=>console.log(require('fs').readFileSync('input','utf8')),3000)",
    ))?;
    let seen = std::cell::RefCell::new(String::new());
    let (ready, started) = tokio::sync::oneshot::channel();
    let ready = std::cell::Cell::new(Some(ready));
    let (results, refused) = tokio::join!(
        busy.run(|_, output| {
            if let Output::Stdout(bytes) = output {
                seen.borrow_mut().push_str(&String::from_utf8_lossy(bytes));
                if let Some(ready) = ready.take() {
                    let _ = ready.send(());
                }
            }
            Ok(())
        }),
        async {
            started.await.unwrap();
            manager.sync().await
        }
    );
    assert!(matches!(results[0].1, Ok(0)));
    assert!(error(refused).contains("trabajo"));
    assert_eq!(seen.into_inner(), "ready\none\n");
    assert_eq!(manager.sync().await?.copied, 1);
    assert_eq!(lab.ok("run", &["--", "cat", "input"]), "two");
    Ok(())
}

#[tokio::test]
#[ignore = "requires Docker with youki"]
async fn live_sync_skips_unchanged_projects_and_restarts_the_lab() -> Result<()> {
    let lab = Lab::new("live", &[("input", "one"), (".env.sqa", "A=1")]);
    let manager = DockerManager::connect(&lab.root).await?;
    let mut live = LiveSync::new(&manager);
    assert!(live.sync_if_changed().await?);
    assert!(!live.sync_if_changed().await?);
    // Excluded files are not a change.
    lab.write(".env.sqa", "A=2");
    lab.write("node_modules/x/index.js", "");
    assert!(!live.sync_if_changed().await?);
    manager.stop().await?;
    lab.write("input", "two");
    assert!(live.sync_if_changed().await?);
    assert_eq!(lab.ok("run", &["--", "cat", "input"]), "two");
    assert_eq!(
        lab.ok("run", &["--", "ls", "-A"])
            .lines()
            .collect::<Vec<_>>(),
        [".nvmrc", "input"]
    );
    // A file made in the lab is never overwritten by one from the host.
    lab.ok("run", &["--", "sh", "-c", "echo lab > notes"]);
    lab.write("notes", "host");
    assert!(
        lab.fails("sync", &[])
            .contains("Archivo ajeno a SQA: notes")
    );
    assert_eq!(lab.ok("run", &["--", "cat", "notes"]), "lab\n");
    Ok(())
}

#[tokio::test]
#[ignore = "requires Docker with youki"]
async fn start_installs_dependencies_only_in_the_lab() -> Result<()> {
    let package = |name: &str| {
        json!({"scripts": {"postinstall": "touch ran-script"}, "dependencies": {name: "3.0.1"}})
            .to_string()
    };
    let lab = Lab::new("install", &[("package.json", &package("is-odd"))]);
    lab.ok("start", &[]);
    lab.ok("run", &["--", "node", "-e", "require('is-odd')"]);
    lab.ok("run", &["--", "test", "!", "-e", "ran-script"]);
    lab.ok("run", &["--", "test", "!", "-e", "bun.lock"]);
    let mut host: Vec<_> = fs::read_dir(&lab.root)?
        .map(|e| e.unwrap().file_name())
        .collect();
    host.sort();
    assert_eq!(host, [".nvmrc", "package.json"]);

    let broken = Lab::new(
        "install-fails",
        &[("package.json", &package("@sqa-test/does-not-exist"))],
    );
    assert!(
        broken
            .fails("start", &[])
            .contains("instalación de dependencias")
    );
    Ok(())
}

#[test]
#[ignore = "requires Docker with youki"]
fn start_removes_the_dependencies_that_the_project_dropped() {
    let package = |names: &[&str]| {
        let all = json!({"ms": "2.1.3", "debug": "2.6.9", "@sqa-test/does-not-exist": "1.0.0"});
        let listed: Value = names.iter().map(|n| (*n, all[n].clone())).collect();
        json!({"name": "fixture", "dependencies": listed})
    };
    // What Bun writes on the host after each change of package.json.
    let lock = |names: &[&str]| {
        let mut packages = json!({
            "ms": ["ms@2.1.3", "", {}, "sha512-6FlzubTLZG3J2a/NVCAleEhjzq5oxgHyaCU9yYXvcLsvoVaHJq/s5xXI6/XXP6tz7R9xAOtHnSO/tXtF3WRTlA=="],
        });
        if names.contains(&"debug") {
            packages["debug"] = json!(["debug@2.6.9", "", {"dependencies": {"ms": "2.0.0"}}, "sha512-bC7ElrdJaJnPbAP+1EotYvqZsb3ecl5wi6Bfi6BJTUcNowp6cvspg0jXznRTKDjm/E7AdgFBVeAPVMNcKGsHMA=="]);
            packages["debug/ms"] = json!([
                "ms@2.0.0",
                "",
                {},
                "sha512-Tpp60P6IUJDTuOq/5Z8cdskzJujfwqfOTkrwIwj7IRISpnkJnT6SyJ4PCPnGMoFjC9ddhal5KVIYtAt97ix05A=="
            ]);
        }
        json!({"lockfileVersion": 1, "workspaces": {"": package(names)}, "packages": packages})
            .to_string()
    };
    let both = ["ms", "debug"];
    let lab = Lab::new(
        "dropped",
        &[
            ("package.json", &package(&both).to_string()),
            ("bun.lock", &lock(&both)),
        ],
    );
    let resolves = |name: &str| {
        let code = format!("require('{name}')");
        lab.sqa("run", &["--", "node", "-e", &code])
            .status
            .success()
    };
    lab.ok("start", &[]);
    lab.ok("run", &["--", "touch", "node_modules/ms/marker"]);
    lab.ok("start", &[]);
    assert!(resolves("debug"));
    lab.ok("check", &["--only", "deps"]);
    assert_eq!(lab.findings(&[])[0]["rule"], "duplicate-dependency");

    // A failed install keeps what was there.
    let missing = package(&["ms", "@sqa-test/does-not-exist"]);
    lab.write("package.json", &missing.to_string());
    lab.fails("start", &[]);
    assert!(resolves("ms") && resolves("debug"));

    lab.write("package.json", &package(&["ms"]).to_string());
    lab.write("bun.lock", &lock(&["ms"]));
    lab.ok("start", &[]);
    assert!(resolves("ms") && !resolves("debug"));
    lab.ok("check", &["--only", "deps"]);
    assert_eq!(lab.findings(&[]), [] as [Value; 0]);
    assert_eq!(lab.ok("run", &["--", "cat", "bun.lock"]), lock(&["ms"]));
    // Still the first copy: nothing was installed again.
    lab.ok("run", &["--", "test", "-e", "node_modules/ms/marker"]);

    // Bun deletes the lockfile along with the last dependency.
    lab.write("package.json", &package(&[]).to_string());
    fs::remove_file(lab.root.join("bun.lock")).unwrap();
    lab.ok("start", &[]);
    assert!(!resolves("ms"));
    assert_eq!(
        lab.ok("run", &["--", "ls", "-A", ".", ".."]),
        ".:\n.nvmrc\nnode_modules\npackage.json\n\n..:\n.sqa-live.json\nlive\n"
    );
}

/// Built at run time so scanners do not report this file.
fn fake_token() -> String {
    format!("ghp_{}", "wWPw5k4aXcaT4fNP0UcnZwJUVFk6LO0pINUx")
}

#[test]
#[ignore = "requires Docker with youki and network"]
fn reports_what_the_real_tools_find() {
    let secret = format!("export const token = '{}';\n", fake_token());
    let panel =
        "'use client';\nimport fs from 'node:fs';\nexport const x = () => window.open(fs);\n";
    let package = json!({
        "name": "fixture", "version": "1.0.0", "main": "src/index.js",
        "scripts": {"test": "test \"$FLAG\" = on"},
        "dependencies": {"lodash": "4.17.15"}
    });
    let lab = Lab::new(
        "analyzers",
        &[
            ("package.json", &package.to_string()),
            ("src/index.js", "export const main = 1;\n"),
            ("src/orphan.js", "export const unused = 1;\n"),
            ("src/config.js", &secret),
            ("tests/fixture.js", &secret),
            ("src/panel.tsx", panel),
            ("components.json", r#"{"aliases":{"ui":"@/ui"}}"#),
            ("src/ui/button.js", &format!("debugger;\n{secret}")),
        ],
    );
    let found = |analyzer: &str| -> Vec<Value> {
        let mut all = lab.findings(&[]);
        all.retain(|f| f["analyzer"] == analyzer);
        all
    };
    let files = |analyzer: &str| -> Vec<String> {
        let list = found(analyzer);
        list.iter()
            .map(|f| f["file"].as_str().unwrap().to_owned())
            .collect()
    };

    // Installs first, so `check` prints only the summaries.
    lab.ok("start", &[]);
    let output = lab.sqa("check", &["--skip", "build,load"]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let reports: Vec<Value> = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let names: Vec<_> = reports.iter().map(|r| r["analyzer"].clone()).collect();
    let expected = [
        "oxlint",
        "jscpd",
        "knip",
        "secretlint",
        "audit",
        "test",
        "deps",
        "rsc",
    ];
    assert_eq!(names, expected);

    // Fixtures under tests/ are skipped; vendored components are not, because a leak is a leak.
    assert_eq!(files("secretlint"), ["src/config.js", "src/ui/button.js"]);
    let everything = lab.ok("findings", &[]);
    assert!(!everything.contains(&fake_token()), "{everything}");
    assert!(!files("oxlint").contains(&"src/ui/button.js".to_owned()));
    assert!(files("knip").contains(&"src/orphan.js".to_owned()));
    assert!(
        found("knip")
            .iter()
            .any(|f| f["rule"] == "dependencies" && f["message"] == "lodash")
    );
    let audit = found("audit");
    assert!(
        audit
            .iter()
            .any(|f| f["severity"] == "error"
                && f["message"].as_str().unwrap().starts_with("lodash ")),
        "{audit:?}"
    );
    assert_eq!(found("test")[0]["severity"], "error");
    let rsc = found("rsc");
    assert_eq!(rsc.len(), 1, "{rsc:?}");
    assert_eq!(
        (&rsc[0]["file"], &rsc[0]["line"], &rsc[0]["rule"]),
        (
            &json!("src/panel.tsx"),
            &json!(2),
            &json!("server-import-in-client")
        )
    );

    // Accepting everything makes the same project pass, except for its secrets.
    let fails = |analyzer: &str| {
        let output = lab.sqa("check", &["--only", analyzer]);
        assert_eq!(output.status.code(), Some(1), "{output:?}");
    };
    let new = || -> Vec<Value> {
        let list = lab.findings(&["--new"]);
        list.iter().map(|f| f["file"].clone()).collect()
    };
    lab.ok("baseline", &[]);
    lab.ok("check", &["--skip", "build,load,audit,secretlint"]);
    fails("secretlint");
    assert_eq!(new(), ["src/config.js", "src/ui/button.js"]);
    // The exception that the README documents.
    let rule = "@secretlint/secretlint-rule-github";
    let allowed = format!("/* secretlint-disable-next-line {rule} -- ejemplo */\n{secret}");
    lab.write("src/config.js", &allowed);
    lab.write("src/ui/button.js", &allowed);
    lab.ok("check", &["--only", "secretlint"]);
    assert!(new().is_empty());
    // One more error fails it again.
    lab.write("src/other.tsx", panel);
    fails("rsc");
    assert_eq!(new(), ["src/other.tsx"]);

    // The test script gets .env.sqa, and other analyzers keep their findings.
    let before = files("knip");
    lab.write(".env.sqa", "FLAG=on\n");
    lab.ok("check", &["--only", "test"]);
    assert!(found("test").is_empty());
    assert_eq!(files("knip"), before);
}

#[test]
#[ignore = "requires Docker with youki"]
fn load_test_measures_the_project_server() {
    let package = json!({"scripts": {"start": "node server.js"}}).to_string();
    let server = |status: u16| {
        format!(
            "require('http').createServer((q,s)=>{{s.statusCode={status};s.end(process.env.NODE_ENV)}})\
             .listen(process.env.PORT);\n"
        )
    };
    let lab = Lab::new(
        "load",
        &[("package.json", &package), ("server.js", &server(200))],
    );
    let output = lab.sqa("check", &["--only", "load"]);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(lab.findings(&[]), [] as [Value; 0]);
    let log = String::from_utf8(output.stderr).unwrap();
    assert!(log.contains("req/s, p99"), "{log}");

    lab.write("server.js", &server(500));
    lab.ok("check", &["--only", "load"]);
    let rules: Vec<_> = lab.findings(&[]);
    assert!(
        rules.iter().any(|f| f["rule"] == "load-non-2xx"),
        "{rules:?}"
    );
    // The server from the previous run is gone, or this would be `load-port-busy`.
    let port = "require('net').connect(3000,'127.0.0.1').on('connect',()=>process.exit(1)).on('error',()=>process.exit(0))";
    lab.ok("run", &["--", "node", "-e", port]);
}

#[test]
#[ignore = "requires Docker with youki"]
fn check_prints_only_summaries_when_it_installs() {
    let package = json!({"dependencies": {"is-odd": "3.0.1"}}).to_string();
    let lab = Lab::new("stdout", &[("package.json", &package)]);
    let stdout = lab.ok("check", &["--only", "oxlint"]);
    let lines: Vec<_> = stdout.lines().collect();
    assert_eq!(lines.len(), 1, "{stdout}");
    assert!(serde_json::from_str::<Value>(lines[0]).is_ok(), "{stdout}");
}

#[test]
#[ignore = "requires Docker with youki"]
fn an_unreadable_package_does_not_pass_the_tests() {
    let lab = Lab::new(
        "invalid",
        &[("package.json", r#"{"scripts":{"test":"exit 1"},}"#)],
    );
    let output = lab.sqa("check", &["--only", "test"]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
}

#[test]
#[ignore = "requires Docker with youki"]
fn load_test_reaches_a_server_bound_to_localhost() {
    let package = json!({"scripts": {"start": "node server.js"}}).to_string();
    let server =
        "require('http').createServer((q,s)=>s.end('ok')).listen(process.env.PORT,'localhost')";
    let lab = Lab::new(
        "localhost",
        &[("package.json", &package), ("server.js", server)],
    );
    lab.ok("check", &["--only", "load"]);
    assert_eq!(lab.findings(&[]), [] as [Value; 0]);
}
