use sqa_container::{
    Executor, Job, Source,
    docker::{DockerManager, Result},
};
use std::{
    fs,
    num::NonZeroUsize,
    path::Path,
    process::{Command, Output},
};

fn cli(root: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_sqa-container"));
    cmd.env("XDG_STATE_HOME", root.join(".state"));
    cmd
}

fn history(root: &Path, args: &[&str]) -> serde_json::Value {
    let output = cli(root)
        .env("DOCKER_HOST", "unix:///nonexistent/docker.sock")
        .arg("results")
        .arg(root)
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    serde_json::from_slice(&output.stdout).unwrap()
}

fn run(root: &Path, args: &[&str]) -> Output {
    cli(root)
        .arg("run")
        .arg(root)
        .arg("--")
        .args(args)
        .output()
        .unwrap()
}

fn job(source: Source, code: &str) -> Job {
    Job {
        program: "node".into(),
        args: vec!["-e".into(), code.into()],
        source,
        background: false,
    }
}

#[tokio::test]
#[ignore = "requires Docker with youki"]
async fn executes_inside_a_disposable_lab() -> Result<()> {
    let root = std::env::temp_dir().join(format!(
        "sqa-exec-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos()
    ));
    fs::create_dir(&root)?;
    fs::write(root.join(".gitignore"), ".state/")?;
    fs::write(root.join(".nvmrc"), "22")?;
    fs::write(root.join("input"), "original")?;
    fs::write(root.join("example.ts"), "debugger;")?;
    let manager = DockerManager::connect(&root).await?;
    assert!(manager.status().await?.is_none());
    let volume = format!("{}-data", manager.name());
    assert!(
        !Command::new("docker")
            .args(["volume", "inspect", &volume])
            .output()?
            .status
            .success()
    );
    manager.start().await?;
    let id = manager.status().await?.unwrap().id.unwrap();
    let result = tokio::spawn(check_jobs(manager, root.clone())).await;
    fs::remove_dir_all(&root)?;
    assert!(
        Command::new("docker")
            .args(["rm", "-f", &id])
            .status()?
            .success()
    );
    assert!(
        Command::new("docker")
            .args(["volume", "rm", &volume])
            .status()?
            .success()
    );
    result?
}

async fn check_jobs(manager: DockerManager, root: std::path::PathBuf) -> Result<()> {
    assert_eq!(run(&root, &["true"]).status.code(), Some(125));
    manager.sync().await?;
    assert_eq!(
        run(&root, &["cat", "/.oxlintrc.json"]).stdout,
        include_bytes!("../tools/oxlint/.oxlintrc.json")
    );
    assert_eq!(run(&root, &["bun", "--version"]).stdout, b"1.5.0\n");
    let lint = run(&root, &["oxlint", "--format", "json", "example.ts"]);
    assert!(lint.status.success(), "{lint:?}");
    let report: serde_json::Value = serde_json::from_slice(&lint.stdout)?;
    assert_eq!(report["diagnostics"][0]["code"], "eslint(no-debugger)");
    let clones = run(&root, &["sqa-jscpd", "."]);
    assert!(clones.status.success(), "{clones:?}");
    let report: serde_json::Value = serde_json::from_slice(&clones.stdout)?;
    assert!(report["duplicates"].is_array(), "{report}");
    let output = run(
        &root,
        &[
            "node",
            "-e",
            r#"
            const fs = require('fs');
            process.stdout.write(process.cwd() + ':' + fs.readFileSync('input') + ':' + process.argv[1]);
            fs.writeFileSync('input', 'modified');
            process.stderr.write('diagnostic');
            process.exitCode = 42;
        "#,
            "a b; $(echo unsafe)",
        ],
    );
    assert_eq!(output.status.code(), Some(42), "{output:?}");
    assert_eq!(
        output.stdout,
        b"/workspace/live:original:a b; $(echo unsafe)"
    );
    assert_eq!(output.stderr, b"diagnostic");
    let summary = history(&root, &[]);
    assert_eq!(summary[0]["exit_code"], 42);
    let other = cli(&root)
        .arg("results")
        .arg(root.join(".state"))
        .output()?;
    assert!(other.status.success());
    assert_eq!(other.stdout, b"[]\n");
    let saved = history(&root, &["--id", &summary[0]["id"].to_string()]);
    assert_eq!(saved["stderr"], "diagnostic");
    assert_eq!(saved["stdout"], String::from_utf8(output.stdout)?);
    assert_eq!(fs::read_to_string(root.join("input"))?, "original");
    assert_eq!(run(&root, &["cat", "input"]).stdout, b"modified");
    assert_eq!(
        run(&root, &["missing-sqa-program"]).status.code(),
        Some(127)
    );

    // A second process cannot take the exclusive workspace lock during a job.
    assert_eq!(
        run(&root, &["flock", "-n", "-E", "73", "/workspace", "true"])
            .status
            .code(),
        Some(73)
    );
    manager.sync().await?;
    assert_eq!(run(&root, &["cat", "input"]).stdout, b"original");
    let output = run(
        &root,
        &[
            "node",
            "-e",
            "process.stdout.write(Buffer.alloc(131072, 255))",
        ],
    );
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(output.stdout.len(), 131072);
    assert!(output.stdout.iter().all(|b| *b == 255));

    assert_eq!(history(&root, &[])[0]["truncated"], true);
    let mut executor = Executor::new(&manager, NonZeroUsize::new(2).unwrap());
    assert!(
        executor
            .enqueue(job(Source::Commit { sha: "abc".into() }, "process.exit(0)"))
            .is_err()
    );
    executor.enqueue(job(Source::Continuous { generation: 1 }, "process.exit(5)"))?;
    executor.enqueue(job(Source::OnDemand, "process.exit(0)"))?;
    let mut last = job(Source::OnDemand, "process.exit(7)");
    last.background = true;
    executor.enqueue(last)?;
    let results = executor.run(|_, _| Ok(())).await;
    let mut codes = results
        .into_iter()
        .map(|(_, code)| code)
        .collect::<Result<Vec<_>>>()?;
    assert_eq!(codes.pop(), Some(7));
    codes.sort();
    assert_eq!(codes, [0, 5]);
    check_findings(&root)?;
    check_build(&root)?;
    fs::write(root.join(".nvmrc"), "18")?;
    assert!(
        manager
            .start()
            .await
            .unwrap_err()
            .to_string()
            .contains("no soportado")
    );
    assert!(!run(&root, &["true"]).status.success());
    fs::write(root.join(".nvmrc"), "22")?;
    manager.stop().await?;
    assert!(!run(&root, &["true"]).status.success());
    let failed = history(&root, &[]);
    assert!(failed[0]["exit_code"].is_null());
    assert!(failed[0]["error"].as_str().unwrap().contains("detenido"));
    Ok(())
}

/// A failed build is an error and leaves the load test, which would serve an old build, out.
fn check_build(root: &Path) -> Result<()> {
    let check = |build: &str| -> Result<(Option<i32>, String)> {
        let scripts = serde_json::json!({"build": build, "start": "exit 1"});
        fs::write(
            root.join("package.json"),
            serde_json::json!({"scripts": scripts}).to_string(),
        )?;
        let output = cli(root)
            .args(["check", "--only", "build,load"])
            .arg(root)
            .output()?;
        Ok((output.status.code(), String::from_utf8(output.stdout)?))
    };
    let (code, stdout) = check("exit 3")?;
    assert_eq!(code, Some(1), "{stdout}");
    assert!(
        stdout.contains(r#""analyzer":"build","errors":1"#),
        "{stdout}"
    );
    assert!(!stdout.contains(r#""analyzer":"load""#), "{stdout}");
    // An accepted build error passes the check, but there is still nothing new to measure.
    assert!(cli(root).arg("baseline").arg(root).status()?.success());
    let (code, stdout) = check("exit 4")?;
    assert_eq!(code, Some(0), "{stdout}");
    assert!(!stdout.contains(r#""analyzer":"load""#), "{stdout}");
    // Bundlers that fill Node's heap abort; no core dump may stay in the project.
    let (code, _) = check(r#"node --max-old-space-size=40 -e "for(a=[];;)a.push([1,2,3])""#)?;
    assert_eq!(code, Some(1));
    let found = cli(root).arg("findings").arg(root).output()?;
    let found = String::from_utf8(found.stdout)?;
    assert!(found.contains("build-out-of-memory"), "{found}");
    assert!(run(root, &["test", "!", "-e", "core"]).status.success());
    let (code, stdout) = check("true")?;
    assert_eq!(code, Some(0), "{stdout}");
    assert!(stdout.contains(r#""analyzer":"load""#), "{stdout}");
    // .env.sqa reaches the scripts that run project code, and nothing else in the lab.
    fs::write(
        root.join(".env.sqa"),
        "# falso\nexport A='x y'\nB=\"l1\nl2\"\n",
    )?;
    let probe = r#"node -e "process.exit(process.env.A==='x y'&&process.env.B==='l1\nl2'&&!process.env.SQA_ENV?0:5)""#;
    let (code, stdout) = check(probe)?;
    assert_eq!(code, Some(0), "{stdout}");
    let hidden = run(
        root,
        &["sh", "-c", r#"[ -z "$A$SQA_ENV" ] && [ ! -e .env.sqa ]"#],
    );
    assert!(hidden.status.success(), "{hidden:?}");
    fs::remove_file(root.join(".env.sqa"))?;
    // The baseline above accepts this error, so look at the report instead of the exit code.
    let (_, stdout) = check(probe)?;
    assert!(
        stdout.contains(r#""analyzer":"build","errors":1"#),
        "{stdout}"
    );
    std::os::unix::fs::symlink("/etc/hosts", root.join(".env.sqa"))?;
    let (code, stdout) = check("true")?;
    assert_eq!(code, Some(1), "{stdout}");
    assert!(!stdout.contains(r#""analyzer":"build""#), "{stdout}");
    fs::remove_file(root.join(".env.sqa"))?;
    fs::remove_file(root.join("package.json"))?;
    // Build output stays in the lab; jscpd must not report its copies.
    let script = "mkdir -p .next/x dist && yes 'debugger;' | head -300 > .next/x/a.ts \
        && cp .next/x/a.ts dist/a.ts && sqa-jscpd . && rm -r .next dist";
    let clones = run(root, &["sh", "-c", script]);
    assert!(clones.status.success(), "{clones:?}");
    let report = String::from_utf8(clones.stdout)?;
    assert!(report.contains("\"duplicates\""), "{report}");
    assert!(!report.contains("a.ts"), "{report}");
    Ok(())
}

fn check_findings(root: &Path) -> Result<()> {
    let check = || cli(root).arg("check").arg(root).output().unwrap();
    let findings = |args: &[&str]| -> serde_json::Value {
        let output = cli(root)
            .env("DOCKER_HOST", "unix:///nonexistent/docker.sock")
            .arg("findings")
            .arg(root)
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        serde_json::from_slice(&output.stdout).unwrap()
    };
    fs::write(root.join("example.ts"), "debugger;\n".repeat(300))?;
    fs::write(root.join("broken.ts"), "const =")?;
    let output = check();
    assert!(!output.stdout.is_empty(), "{output:?}");
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    // One JSON summary per analyzer; the repeated lines are also one jscpd clone.
    let reports: Vec<serde_json::Value> = output
        .stdout
        .split(|b| *b == b'\n')
        .filter(|line| !line.is_empty())
        .map(serde_json::from_slice)
        .collect::<std::result::Result<_, _>>()?;
    assert_eq!(reports[0]["total"], 301);
    assert_eq!(
        (&reports[1]["analyzer"], &reports[1]["total"]),
        (&"jscpd".into(), &2.into())
    );
    let runs = history(root, &[]);
    // Newest first: load, build, rsc, deps, tests, audit, Secretlint, Knip, jscpd, then Oxlint's large report.
    assert_eq!(runs[0]["program"], "sqa-load");
    assert_eq!(runs[1]["program"], "sqa-build");
    assert_eq!(runs[8]["program"], "sqa-jscpd");
    assert_eq!(runs[9]["truncated"], true);
    assert_eq!(findings(&["--severity", "error"])[0]["file"], "broken.ts");
    let warnings = findings(&["--file", "example.ts", "--severity", "warning"]);
    assert_eq!(warnings.as_array().unwrap().len(), 302);
    assert_eq!(warnings[301]["line"], 300);
    fs::write(root.join(".oxlintrc.json"), "invalid")?;
    assert!(!check().status.success());
    assert_eq!(findings(&["--summary"])["total"], 303);
    fs::write(
        root.join(".oxlintrc.json"),
        r#"{"rules":{"no-debugger":"off"}}"#,
    )?;
    assert_eq!(check().status.code(), Some(1));
    assert_eq!(findings(&["--summary"])["total"], 3);
    fs::remove_file(root.join(".oxlintrc.json"))?;
    fs::remove_file(root.join("broken.ts"))?;
    fs::write(
        root.join("tsconfig.json"),
        r#"{"compilerOptions":{"strict":true,"target":"ES2022"}}"#,
    )?;
    fs::write(
        root.join("example.ts"),
        "export const value: number = true;\nPromise.resolve(42);",
    )?;
    let clean = check();
    assert!(clean.status.success(), "{clean:?}");
    assert_eq!(findings(&[]), serde_json::json!([]));
    let typed = cli(root)
        .arg("check")
        .arg(root)
        .arg("--type-check")
        .output()?;
    assert_eq!(typed.status.code(), Some(1), "{typed:?}");
    assert_eq!(
        findings(&["--severity", "error"])[0]["rule"],
        "typescript(TS2322)"
    );
    assert_eq!(
        findings(&["--severity", "warning"])[0]["rule"],
        "typescript(no-floating-promises)"
    );
    Ok(())
}
