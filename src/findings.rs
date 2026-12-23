use crate::{ResultStore, docker::Result};
use rusqlite::{Connection, TransactionBehavior, params};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};

#[derive(Deserialize)]
struct Report {
    diagnostics: Vec<Diagnostic>,
    number_of_files: usize,
}

#[derive(Deserialize)]
struct Diagnostic {
    filename: String,
    severity: String,
    code: Option<String>,
    message: String,
    #[serde(default)]
    labels: Vec<Label>,
}

#[derive(Deserialize)]
struct Label {
    span: Span,
}

#[derive(Deserialize)]
struct Span {
    line: u32,
    column: u32,
}

#[derive(Deserialize)]
struct Clones {
    duplicates: Vec<Duplicate>,
    statistics: Statistics,
}

#[derive(Deserialize)]
struct Statistics {
    total: Total,
}

#[derive(Deserialize)]
struct Total {
    sources: usize,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Duplicate {
    lines: u32,
    kind: Option<String>,
    first_file: Place,
    second_file: Place,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Place {
    name: String,
    start: u32,
    end: u32,
    start_loc: Location,
}

#[derive(Deserialize)]
struct Location {
    column: u32,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Scanned {
    file_path: String,
    messages: Vec<Secret>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Secret {
    message: String,
    rule_id: String,
    severity: String,
    loc: Range,
}

#[derive(Deserialize)]
struct Range {
    start: Span,
}

#[derive(Deserialize)]
struct Advisory {
    title: String,
    severity: String,
    url: String,
    vulnerable_versions: String,
}

/// Report printed by SQA's own scripts in the image (sqa-deps, sqa-rsc, sqa-build, sqa-load).
#[derive(Deserialize)]
struct Own {
    files: Option<usize>,
    findings: Vec<Finding>,
}

#[derive(Deserialize)]
struct Finding {
    file: String,
    line: Option<u32>,
    column: Option<u32>,
    severity: String,
    rule: String,
    message: String,
}

#[derive(Deserialize)]
struct Tests {
    ran: bool,
    code: Option<u8>,
}

/// file, line, column, severity, rule, message
type Row = (
    String,
    Option<u32>,
    Option<u32>,
    String,
    Option<String>,
    String,
);

/// Program run in the lab and the name its findings are published under.
pub const ANALYZERS: [(&str, &str); 10] = [
    ("oxlint", "oxlint"),
    ("sqa-jscpd", "jscpd"),
    ("sqa-knip", "knip"),
    ("secretlint", "secretlint"),
    ("sqa-audit", "audit"),
    ("sqa-test", "test"),
    ("sqa-deps", "deps"),
    ("sqa-rsc", "rsc"),
    ("sqa-build", "build"),
    ("sqa-load", "load"),
];

pub fn analyzer(program: &str) -> Result<&'static str> {
    ANALYZERS
        .iter()
        .find(|(p, _)| *p == program)
        .map(|(_, name)| *name)
        .ok_or_else(|| format!("{program} no publica hallazgos").into())
}

/// Accepted findings still unmatched, by analyzer, file, severity, rule and message.
struct Baseline(HashMap<[String; 5], usize>);

impl Baseline {
    fn load(db: &Connection) -> Result<Self> {
        // Older versions saved secrets, and one masked message covers any secret of its type.
        let mut query = db.prepare(
            "SELECT analyzer,file,severity,rule,message FROM baseline
            WHERE analyzer<>'secretlint'",
        )?;
        let mut rows = query.query([])?;
        let mut known = HashMap::new();
        while let Some(row) = rows.next()? {
            let (analyzer, file, severity): (String, String, String) =
                (row.get(0)?, row.get(1)?, row.get(2)?);
            let (rule, message): (Option<String>, String) = (row.get(3)?, row.get(4)?);
            let key = Self::key(&analyzer, &file, &severity, rule.as_deref(), &message);
            *known.entry(key).or_default() += 1;
        }
        Ok(Self(known))
    }

    /// Lines are left out because edits elsewhere in the file move them.
    fn key(
        analyzer: &str,
        file: &str,
        severity: &str,
        rule: Option<&str>,
        message: &str,
    ) -> [String; 5] {
        // Line ranges and measurements change between runs; names must match in full.
        let message = match analyzer {
            "oxlint" | "knip" | "audit" => message.to_owned(),
            // "12 líneas duplicadas en a.ts:1-12"
            "jscpd" => {
                let clone = message.trim_start_matches(|c: char| c.is_ascii_digit());
                clone
                    .rsplit_once(':')
                    .map_or(clone, |(other, _)| other)
                    .to_owned()
            }
            // "next ocupa 120.0 MB en node_modules", "react instalado en 2 versiones: 18.3.1, 19.2.0"
            // The number of versions stays, so one more installed copy is new.
            "deps" => message
                .split_once(" ocupa ")
                .or_else(|| message.split_once(": "))
                .map_or(message, |(kept, _)| kept)
                .to_owned(),
            // "componente cliente importa three (30.1 MB en node_modules)"
            "rsc" => message
                .split_once(" (")
                .map_or(message, |(import, _)| import)
                .to_owned(),
            _ => message.replace(|c: char| c.is_ascii_digit(), ""),
        };
        [analyzer, file, severity, rule.unwrap_or_default(), &message].map(String::from)
    }

    /// Each accepted finding covers one occurrence, so an extra copy counts as new.
    fn is_new(
        &mut self,
        analyzer: &str,
        file: &str,
        severity: &str,
        rule: Option<&str>,
        message: &str,
    ) -> bool {
        match self
            .0
            .get_mut(&Self::key(analyzer, file, severity, rule, message))
        {
            Some(left) if *left > 0 => {
                *left -= 1;
                false
            }
            _ => true,
        }
    }
}

fn oxlint(code: u8, stdout: &[u8]) -> Result<(Vec<Row>, Option<usize>)> {
    if code > 1 {
        return Err(format!("Oxlint terminó con código {code}").into());
    }
    // Oxlint 1.98 prefixes an empty project's JSON with this stdout notice.
    let empty = stdout
        .strip_prefix(b"No files found to lint. Please check your paths and ignore patterns.\n");
    let report: Report = serde_json::from_slice(empty.unwrap_or(stdout))
        .map_err(|e| format!("informe de Oxlint inválido: {e}"))?;
    let errors = report
        .diagnostics
        .iter()
        .filter(|d| d.severity == "error")
        .count();
    let no_files = empty.is_some() && report.number_of_files == 0 && report.diagnostics.is_empty();
    if code == 1 && errors == 0 && !no_files {
        return Err("Oxlint falló sin informar errores de análisis".into());
    }
    let mut rows = Vec::new();
    for d in report.diagnostics {
        if !matches!(d.severity.as_str(), "warning" | "error") || d.filename.is_empty() {
            return Err("diagnóstico de Oxlint inválido".into());
        }
        let span = d.labels.first().map(|label| &label.span);
        let rule = d.code.as_deref().map(|code| {
            code.strip_prefix("eslint(")
                .and_then(|s| s.strip_suffix(')'))
                .unwrap_or(code)
                .to_owned()
        });
        rows.push((
            d.filename.trim_start_matches("./").to_owned(),
            span.map(|s| s.line),
            span.map(|s| s.column),
            d.severity,
            rule,
            d.message,
        ));
    }
    Ok((rows, Some(report.number_of_files)))
}

/// Each clone becomes one warning per side, pointing at the other copy.
fn jscpd(code: u8, stdout: &[u8]) -> Result<(Vec<Row>, Option<usize>)> {
    if code != 0 {
        return Err(format!("jscpd terminó con código {code}").into());
    }
    let report: Clones =
        serde_json::from_slice(stdout).map_err(|e| format!("informe de jscpd inválido: {e}"))?;
    let mut rows = Vec::new();
    for d in &report.duplicates {
        let kind = d.kind.as_deref().unwrap_or("clone");
        for (at, other) in [
            (&d.first_file, &d.second_file),
            (&d.second_file, &d.first_file),
        ] {
            if at.name.is_empty() || other.name.is_empty() {
                return Err("clon de jscpd inválido".into());
            }
            rows.push((
                at.name.trim_start_matches("./").to_owned(),
                Some(at.start),
                // jscpd 5 counts columns from 0; Oxlint and editors from 1.
                Some(at.start_loc.column + 1),
                "warning".into(),
                Some(kind.to_owned()),
                format!(
                    "{} líneas duplicadas en {}:{}-{}",
                    d.lines,
                    other.name.trim_start_matches("./"),
                    other.start,
                    other.end
                ),
            ));
        }
    }
    Ok((rows, Some(report.statistics.total.sources)))
}

/// Every Knip issue type (unused files, exports, dependencies...) becomes a warning.
fn knip(code: u8, stdout: &[u8]) -> Result<(Vec<Row>, Option<usize>)> {
    if code != 0 {
        return Err(format!("Knip terminó con código {code}").into());
    }
    let report: Value =
        serde_json::from_slice(stdout).map_err(|e| format!("informe de Knip inválido: {e}"))?;
    let mut rows = Vec::new();
    for issue in report["issues"]
        .as_array()
        .ok_or("informe de Knip sin issues")?
    {
        let file = issue["file"].as_str().filter(|f| !f.is_empty());
        let file = file.ok_or("issue de Knip sin archivo")?;
        for (kind, items) in issue.as_object().into_iter().flatten() {
            // The file's CODEOWNERS, repeated on every row.
            if kind == "owners" {
                continue;
            }
            for item in items.as_array().into_iter().flatten() {
                // `duplicates` lists groups of names exported twice.
                let names: Vec<&str> = match item.as_array() {
                    Some(group) => group.iter().filter_map(|i| i["name"].as_str()).collect(),
                    None => item["name"].as_str().into_iter().collect(),
                };
                if names.is_empty() {
                    return Err(format!("issue de Knip inválido en {file}").into());
                }
                let at = item.as_array().and_then(|g| g.first()).unwrap_or(item);
                let number = |k: &str| at[k].as_u64().and_then(|n| u32::try_from(n).ok());
                rows.push((
                    file.trim_start_matches("./").to_owned(),
                    number("line"),
                    number("col"),
                    "warning".into(),
                    Some(kind.clone()),
                    match kind.as_str() {
                        "files" => "archivo sin usar".into(),
                        _ => names.join(", "),
                    },
                ));
            }
        }
    }
    Ok((rows, None))
}

/// Secretlint masks the secret in its message, so the store never holds it.
fn secretlint(code: u8, stdout: &[u8]) -> Result<(Vec<Row>, Option<usize>)> {
    if code > 1 {
        return Err(format!("Secretlint terminó con código {code}").into());
    }
    let report: Vec<Scanned> = serde_json::from_slice(stdout)
        .map_err(|e| format!("informe de Secretlint inválido: {e}"))?;
    if code == 1 && report.iter().all(|f| f.messages.is_empty()) {
        return Err("Secretlint falló sin informar secretos".into());
    }
    let mut rows = Vec::new();
    for scanned in &report {
        // `sqa exec` runs every analyzer from the synced project.
        let file = scanned.file_path.strip_prefix("/workspace/live/");
        let file = file.ok_or("ruta de Secretlint fuera del proyecto")?;
        for m in &scanned.messages {
            rows.push((
                file.to_owned(),
                Some(m.loc.start.line),
                // Secretlint counts columns from 0.
                Some(m.loc.start.column + 1),
                if m.severity == "error" {
                    "error"
                } else {
                    "warning"
                }
                .into(),
                Some(
                    m.rule_id
                        .trim_start_matches("@secretlint/secretlint-rule-")
                        .to_owned(),
                ),
                m.message.clone(),
            ));
        }
    }
    Ok((rows, Some(report.len())))
}

/// Advisories are reported on package.json; high and critical ones are errors.
fn audit(code: u8, stdout: &[u8]) -> Result<(Vec<Row>, Option<usize>)> {
    if code > 1 {
        return Err(format!("la auditoría terminó con código {code}").into());
    }
    let report: BTreeMap<String, Vec<Advisory>> = serde_json::from_slice(stdout)
        .map_err(|e| format!("informe de auditoría inválido: {e}"))?;
    if code == 1 && report.values().all(Vec::is_empty) {
        return Err("la auditoría falló sin informar vulnerabilidades".into());
    }
    let mut rows = Vec::new();
    for (package, advisories) in report {
        for a in advisories {
            let severe = matches!(a.severity.as_str(), "high" | "critical");
            rows.push((
                "package.json".into(),
                None,
                None,
                if severe { "error" } else { "warning" }.into(),
                Some(a.url.rsplit('/').next().unwrap_or(&a.url).to_owned()),
                format!(
                    "{package} {}: {} ({})",
                    a.vulnerable_versions, a.title, a.severity
                ),
            ));
        }
    }
    Ok((rows, None))
}

/// The project's `test` script; any runner, so only its exit code is known.
fn tests(code: u8, stdout: &[u8]) -> Result<(Vec<Row>, Option<usize>)> {
    if code != 0 {
        return Err(format!("sqa-test terminó con código {code}").into());
    }
    let report: Tests =
        serde_json::from_slice(stdout).map_err(|e| format!("informe de pruebas inválido: {e}"))?;
    let rows = match (report.ran, report.code) {
        (false, _) | (true, Some(0)) => Vec::new(),
        (true, Some(code)) => vec![(
            "package.json".into(),
            None,
            None,
            "error".into(),
            Some("test".into()),
            format!("las pruebas terminaron con código {code}"),
        )],
        (true, None) => return Err("informe de pruebas sin código".into()),
    };
    Ok((rows, None))
}

fn own(program: &str, code: u8, stdout: &[u8]) -> Result<(Vec<Row>, Option<usize>)> {
    if code != 0 {
        return Err(format!("{program} terminó con código {code}").into());
    }
    let report: Own = serde_json::from_slice(stdout)
        .map_err(|e| format!("informe de {program} inválido: {e}"))?;
    let mut rows = Vec::new();
    for f in report.findings {
        if !matches!(f.severity.as_str(), "warning" | "error") || f.file.is_empty() {
            return Err(format!("hallazgo de {program} inválido").into());
        }
        rows.push((
            f.file,
            f.line,
            f.column,
            f.severity,
            Some(f.rule),
            f.message,
        ));
    }
    Ok((rows, report.files))
}

impl ResultStore {
    // Different CLI processes can finish in the opposite order to their starts.
    pub fn begin(&self, program: &str) -> Result<i64> {
        Ok(self.0.query_row(
            "INSERT INTO analyses(analyzer,issued) VALUES (?1,1)
             ON CONFLICT(analyzer) DO UPDATE SET issued=issued+1 RETURNING issued",
            [analyzer(program)?],
            |row| row.get(0),
        )?)
    }

    pub fn publish(
        &mut self,
        program: &str,
        generation: i64,
        code: u8,
        stdout: &[u8],
    ) -> Result<Value> {
        let analyzer = analyzer(program)?;
        let (mut rows, files) = match analyzer {
            "oxlint" => oxlint(code, stdout)?,
            "jscpd" => jscpd(code, stdout)?,
            "knip" => knip(code, stdout)?,
            "secretlint" => secretlint(code, stdout)?,
            "audit" => audit(code, stdout)?,
            "test" => tests(code, stdout)?,
            _ => own(program, code, stdout)?,
        };
        // A leaked secret matters wherever it sits.
        if analyzer != "secretlint" {
            rows.retain(|row| !self.1.iter().any(|dir| row.0.starts_with(dir.as_str())));
        }
        let tx = self.0.transaction()?;
        if tx.execute(
            "UPDATE analyses SET published=?1 WHERE analyzer=?2
                       AND issued=?1 AND (published IS NULL OR published<?1)",
            params![generation, analyzer],
        )? == 0
        {
            return Err("análisis descartado porque existe una generación más reciente".into());
        }
        tx.execute("DELETE FROM findings WHERE analyzer=?1", [analyzer])?;
        {
            let mut insert = tx.prepare(
                "INSERT INTO findings(analyzer,file,line,column,severity,rule,message)
                VALUES (?1,?2,?3,?4,?5,?6,?7)",
            )?;
            for (file, line, column, severity, rule, message) in &rows {
                insert.execute(params![
                    analyzer, file, line, column, severity, rule, message
                ])?;
            }
        }
        let mut baseline = Baseline::load(&tx)?;
        tx.commit()?;
        let total = rows.len();
        let errors = rows.iter().filter(|r| r.3 == "error").count();
        let new_errors = rows
            .iter()
            .filter(|r| r.3 == "error")
            .filter(|r| baseline.is_new(analyzer, &r.0, &r.3, r.4.as_deref(), &r.5))
            .count();
        Ok(
            json!({"analyzer":analyzer,"generation":generation,"files":files,
                  "total":total,"errors":errors,"new_errors":new_errors,
                  "warnings":total-errors}),
        )
    }

    /// Accept the current findings but secrets; `check` then fails only on errors not accepted.
    pub fn accept(&mut self) -> Result<usize> {
        // SQLite does not wait for the write lock in a transaction that has already read.
        let tx = self
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let analyzed: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM analyses WHERE published IS NOT NULL)",
            [],
            |row| row.get(0),
        )?;
        if !analyzed {
            return Err("no hay análisis que aceptar; ejecuta check primero".into());
        }
        tx.execute("DELETE FROM baseline", [])?;
        let accepted = tx.execute(
            "INSERT INTO baseline SELECT analyzer,file,severity,rule,message FROM findings
            WHERE analyzer<>'secretlint'",
            [],
        )?;
        tx.commit()?;
        Ok(accepted)
    }

    pub fn findings(
        &self,
        file: Option<&str>,
        severity: Option<&str>,
        new: bool,
        summary: bool,
    ) -> Result<Value> {
        // One snapshot, so a concurrent `check` or `baseline` cannot mix two states.
        let tx = self.0.unchecked_transaction()?;
        let mut baseline = match new {
            true => Some(Baseline::load(&tx)?),
            false => None,
        };
        let mut query = tx.prepare(
            "SELECT analyzer,file,line,column,severity,rule,message,published
            FROM findings JOIN analyses USING(analyzer)
            WHERE (?1 IS NULL OR file=?1) AND (?2 IS NULL OR severity=?2)
            ORDER BY file,line,column,rule,message",
        )?;
        let mut rows = query.query(params![file.map(|s| s.trim_start_matches("./")), severity])?;
        let (mut items, mut total, mut errors) = (Vec::new(), 0, 0);
        while let Some(row) = rows.next()? {
            let (analyzer, file): (String, String) = (row.get(0)?, row.get(1)?);
            let (severity, message): (String, String) = (row.get(4)?, row.get(6)?);
            let rule: Option<String> = row.get(5)?;
            if let Some(baseline) = &mut baseline
                && !baseline.is_new(&analyzer, &file, &severity, rule.as_deref(), &message)
            {
                continue;
            }
            total += 1;
            errors += usize::from(severity == "error");
            if !summary {
                items.push(json!({
                    "analyzer": analyzer, "file": file,
                    "line": row.get::<_,Option<u32>>(2)?, "column": row.get::<_,Option<u32>>(3)?,
                    "severity": severity, "rule": rule,
                    "message": message, "generation": row.get::<_,i64>(7)?,
                }));
            }
        }
        if !summary {
            return Ok(Value::Array(items));
        }
        let generation: Option<i64> =
            tx.query_row("SELECT MAX(published) FROM analyses", [], |row| row.get(0))?;
        Ok(json!({"generation":generation,"total":total,
            "errors":errors,"warnings":total-errors}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    const CLEAN: &[u8] = br#"{"diagnostics":[],"number_of_files":1}"#;
    const REPORT: &[u8] = br#"{"number_of_files":2,"diagnostics":[
        {"filename":"./a.ts","message":"debugger","severity":"warning","code":"eslint(no-debugger)",
         "labels":[{"span":{"line":42,"column":10}}]},
        {"filename":"b.ts","message":"Unexpected token","severity":"error"}
    ]}"#;

    #[test]
    fn filters_findings_and_clears_fixed_diagnostics() -> Result<()> {
        let mut db = ResultStore::connect(Path::new(":memory:"))?;
        assert!(db.findings(None, None, false, true)?["generation"].is_null());
        let first = db.begin("oxlint")?;
        db.publish("oxlint", first, 1, REPORT)?;
        let warning = db.findings(Some("./a.ts"), Some("warning"), false, false)?;
        assert_eq!(
            warning,
            json!([{"file":"a.ts","message":"debugger","severity":"warning",
            "rule":"no-debugger","line":42,"column":10,"generation":first,"analyzer":"oxlint"}])
        );
        assert_eq!(
            db.findings(Some("a.ts"), Some("error"), false, true)?["total"],
            0
        );
        assert_eq!(
            db.findings(None, Some("error"), false, false)?[0]["message"],
            "Unexpected token"
        );
        let second = db.begin("oxlint")?;
        db.publish("oxlint", second, 0, CLEAN)?;
        assert_eq!(db.findings(None, None, false, false)?, json!([]));
        assert_eq!(db.findings(None, None, false, true)?["generation"], second);
        Ok(())
    }

    #[test]
    fn failed_incomplete_and_older_reports_do_not_replace_current_findings() -> Result<()> {
        let mut db = ResultStore::connect(Path::new(":memory:"))?;
        let old = db.begin("oxlint")?;
        let good = db.begin("oxlint")?;
        db.publish("oxlint", good, 1, REPORT)?;
        assert!(db.publish("oxlint", old, 0, CLEAN).is_err());
        for (code, bytes) in [(1,CLEAN),(2,CLEAN),(0,&REPORT[..30]),(0,br#"{"number_of_files":1,"diagnostics":[{"filename":"","message":"x","severity":"warning"}]}"#)] {
            let id = db.begin("oxlint")?;
            assert!(db.publish("oxlint",id,code,bytes).is_err());
            let summary = db.findings(None,None,false, true)?;
            assert_eq!(summary["generation"],good);
            assert_eq!(summary["total"],2);
        }
        Ok(())
    }

    #[test]
    fn stores_each_jscpd_clone_on_both_files_beside_oxlint() -> Result<()> {
        let mut db = ResultStore::connect(Path::new(":memory:"))?;
        let lint = db.begin("oxlint")?;
        db.publish("oxlint", lint, 1, REPORT)?;
        let clones =
            br#"{"statistics":{"total":{"sources":2}},"duplicates":[{"lines":12,"kind":"exact",
            "firstFile":{"name":"a.ts","start":1,"end":12,"startLoc":{"line":1,"column":0}},
            "secondFile":{"name":"./b.ts","start":5,"end":16,"startLoc":{"line":5,"column":2}}}]}"#;
        let id = db.begin("sqa-jscpd")?;
        let summary = db.publish("sqa-jscpd", id, 0, clones)?;
        assert_eq!(summary["analyzer"], "jscpd");
        assert_eq!(
            (summary["files"].clone(), summary["warnings"].clone()),
            (json!(2), json!(2))
        );
        let b = db.findings(Some("b.ts"), Some("warning"), false, false)?;
        assert_eq!(
            b,
            json!([{"analyzer":"jscpd","file":"b.ts","line":5,"column":3,"severity":"warning",
            "rule":"exact","message":"12 líneas duplicadas en a.ts:1-12","generation":id}])
        );
        assert_eq!(db.findings(None, None, false, true)?["total"], 4);
        assert!(
            db.publish("sqa-jscpd", db.begin("sqa-jscpd")?, 2, clones)
                .is_err()
        );
        assert!(db.begin("node").is_err());
        let id = db.begin("sqa-jscpd")?;
        db.publish(
            "sqa-jscpd",
            id,
            0,
            br#"{"statistics":{"total":{"sources":0}},"duplicates":[]}"#,
        )?;
        assert_eq!(db.findings(None, None, false, true)?["total"], 2);
        Ok(())
    }

    #[test]
    fn parses_knip_secretlint_audit_and_test_reports() -> Result<()> {
        let mut db = ResultStore::connect(Path::new(":memory:"))?;
        let knip = br#"{"issues":[{"file":"src/orphan.js","files":[{"name":"src/orphan.js"}],
            "exports":[]},{"file":"package.json","dependencies":[{"name":"is-number","line":2,"col":38}],
            "duplicates":[[{"name":"a","line":3,"col":1},{"name":"b"}]]}]}"#;
        let summary = db.publish("sqa-knip", db.begin("sqa-knip")?, 0, knip)?;
        assert_eq!(
            (summary["warnings"].clone(), summary["files"].clone()),
            (json!(3), Value::Null)
        );
        let secrets = br#"[{"filePath":"/workspace/live/package.json","messages":[]},
            {"filePath":"/workspace/live/src/config.js","messages":[{"message":"found GitHub Token: ****",
            "ruleId":"@secretlint/secretlint-rule-github","severity":"error",
            "loc":{"start":{"line":1,"column":15},"end":{"line":1,"column":55}}}]}]"#;
        let summary = db.publish("secretlint", db.begin("secretlint")?, 1, secrets)?;
        assert_eq!(
            (summary["errors"].clone(), summary["files"].clone()),
            (json!(1), json!(2))
        );
        let audit = br#"{"lodash":[{"title":"Command Injection","severity":"high","vulnerable_versions":"<4.17.21",
            "url":"https://github.com/advisories/GHSA-35jh-r3h4-6jhm"},{"title":"ReDoS","severity":"moderate",
            "vulnerable_versions":"<4.17.21","url":"https://github.com/advisories/GHSA-29mw-wpgm-hmr9"}]}"#;
        let summary = db.publish("sqa-audit", db.begin("sqa-audit")?, 1, audit)?;
        assert_eq!(
            (summary["errors"].clone(), summary["warnings"].clone()),
            (json!(1), json!(1))
        );
        db.publish(
            "sqa-test",
            db.begin("sqa-test")?,
            0,
            br#"{"ran":true,"code":1}"#,
        )?;
        assert_eq!(
            db.findings(Some("src/config.js"), None, false, false)?,
            json!([{"analyzer":"secretlint","file":"src/config.js","line":1,"column":16,
            "severity":"error","rule":"github","message":"found GitHub Token: ****","generation":1}])
        );
        assert_eq!(
            db.findings(Some("package.json"), Some("error"), false, false)?,
            json!([
                {"analyzer":"audit","file":"package.json","line":null,"column":null,"severity":"error",
                 "rule":"GHSA-35jh-r3h4-6jhm","message":"lodash <4.17.21: Command Injection (high)",
                 "generation":1},
                {"analyzer":"test","file":"package.json","line":null,"column":null,"severity":"error",
                 "rule":"test","message":"las pruebas terminaron con código 1","generation":1}
            ])
        );
        db.publish("sqa-test", db.begin("sqa-test")?, 0, br#"{"ran":false}"#)?;
        assert_eq!(db.findings(None, None, false, true)?["total"], 6);
        for (program, code, bytes) in [
            ("secretlint", 1, &br#"[]"#[..]),
            ("sqa-audit", 1, br#"{}"#),
            ("sqa-knip", 2, br#"{"issues":[]}"#),
            ("sqa-test", 0, br#"{"ran":true}"#),
        ] {
            assert!(
                db.publish(program, db.begin(program)?, code, bytes)
                    .is_err()
            );
        }
        Ok(())
    }

    #[test]
    fn parses_reports_from_sqa_scripts() -> Result<()> {
        let mut db = ResultStore::connect(Path::new(":memory:"))?;
        let deps = br#"{"files":null,"findings":[{"file":"package.json","line":12,"column":null,
            "severity":"warning","rule":"heavy-dependency","message":"next ocupa 120.0 MB en node_modules"}]}"#;
        let summary = db.publish("sqa-deps", db.begin("sqa-deps")?, 0, deps)?;
        assert_eq!(
            (summary["analyzer"].clone(), summary["warnings"].clone()),
            (json!("deps"), json!(1))
        );
        assert_eq!(
            db.findings(Some("package.json"), Some("warning"), false, false)?[0]["line"],
            12
        );
        let bad = br#"{"files":null,"findings":[{"file":"","line":null,"column":null,
            "severity":"warning","rule":"x","message":"x"}]}"#;
        assert!(
            db.publish("sqa-deps", db.begin("sqa-deps")?, 0, bad)
                .is_err()
        );
        assert!(
            db.publish("sqa-deps", db.begin("sqa-deps")?, 1, deps)
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn drops_findings_in_vendored_folders_except_secrets() -> Result<()> {
        let mut db = ResultStore::connect(Path::new(":memory:"))?;
        db.1 = vec!["src/components/ui/".into()];
        let rsc = br#"{"files":2,"findings":[
            {"file":"src/components/ui/tabs.tsx","line":1,"column":2,"severity":"warning","rule":"x","message":"x"},
            {"file":"src/app.tsx","line":1,"column":2,"severity":"warning","rule":"x","message":"x"}]}"#;
        assert_eq!(
            db.publish("sqa-rsc", db.begin("sqa-rsc")?, 0, rsc)?["total"],
            1
        );
        let secrets =
            br#"[{"filePath":"/workspace/live/src/components/ui/key.ts","messages":[{"message":"m",
            "ruleId":"r","severity":"error","loc":{"start":{"line":1,"column":0}}}]}]"#;
        assert_eq!(
            db.publish("secretlint", db.begin("secretlint")?, 1, secrets)?["total"],
            1
        );
        Ok(())
    }

    #[test]
    fn baseline_hides_accepted_findings_and_reports_extra_ones() -> Result<()> {
        let mut db = ResultStore::connect(Path::new(":memory:"))?;
        assert!(db.accept().is_err());
        let lint = |lines: &[u32]| {
            let found: Vec<Value> = lines
                .iter()
                .map(|line| {
                    json!({"filename":"a.ts","message":"m","severity":"error",
                    "labels":[{"span":{"line":line,"column":1}}]})
                })
                .collect();
            json!({"number_of_files":1,"diagnostics":found}).to_string()
        };
        let check = |db: &mut ResultStore, lines: &[u32]| -> Result<Value> {
            let id = db.begin("oxlint")?;
            db.publish("oxlint", id, 1, lint(lines).as_bytes())
        };
        // Without a baseline every error is new.
        assert_eq!(check(&mut db, &[3])?["new_errors"], 1);
        assert_eq!(db.findings(None, None, true, true)?["total"], 1);
        assert_eq!(db.accept()?, 1);
        // The accepted error moved down; it is still the same one.
        let moved = check(&mut db, &[9])?;
        assert_eq!(
            (&moved["errors"], &moved["new_errors"]),
            (&json!(1), &json!(0))
        );
        assert_eq!(db.findings(None, None, true, false)?, json!([]));
        assert_eq!(check(&mut db, &[9, 20])?["new_errors"], 1);
        let new = db.findings(Some("a.ts"), Some("error"), true, false)?;
        assert_eq!(
            (new.as_array().unwrap().len(), &new[0]["line"]),
            (1, &json!(20))
        );
        assert_eq!(db.findings(None, None, false, true)?["total"], 2);
        Ok(())
    }

    #[test]
    fn baseline_ignores_measurements_in_messages() -> Result<()> {
        let mut db = ResultStore::connect(Path::new(":memory:"))?;
        let deps = |message: &str| {
            json!({"files":null,"findings":[{"file":"package.json","line":1,"column":null,
                "severity":"error","rule":"heavy","message":message}]})
            .to_string()
        };
        let id = db.begin("sqa-deps")?;
        db.publish("sqa-deps", id, 0, deps("next ocupa 99.9 MB").as_bytes())?;
        db.accept()?;
        for (message, new) in [("next ocupa 120.0 MB", 0), ("react ocupa 99.9 MB", 1)] {
            let id = db.begin("sqa-deps")?;
            let summary = db.publish("sqa-deps", id, 0, deps(message).as_bytes())?;
            assert_eq!(summary["new_errors"], new, "{message}");
        }
        Ok(())
    }

    #[test]
    fn baseline_ignores_only_the_measurements_of_each_message() {
        let key = |analyzer, message| Baseline::key(analyzer, "a.ts", "warning", None, message);
        for (analyzer, accepted, now) in [
            (
                "jscpd",
                "12 líneas duplicadas en b1.ts:1-12",
                "9 líneas duplicadas en b1.ts:20-28",
            ),
            (
                "deps",
                "d3 ocupa 9.9 MB en node_modules",
                "d3 ocupa 12.0 MB en node_modules",
            ),
            (
                "deps",
                "d3 instalado en 2 versiones: 6.0.0, 7.0.0",
                "d3 instalado en 2 versiones: 7.1.0, 8.0.0-rc.1",
            ),
            (
                "rsc",
                "componente cliente importa d3 (10.1 MB en node_modules)",
                "componente cliente importa d3 (9.0 MB en node_modules)",
            ),
            (
                "load",
                "GET / sirve 45 req/s (mínimo 100), p99 12 ms",
                "GET / sirve 8 req/s (mínimo 100), p99 950 ms",
            ),
            (
                "test",
                "las pruebas terminaron con código 1",
                "las pruebas terminaron con código 2",
            ),
        ] {
            assert_eq!(key(analyzer, accepted), key(analyzer, now), "{accepted}");
        }
        for (analyzer, accepted, now) in [
            (
                "jscpd",
                "12 líneas duplicadas en b1.ts:1-12",
                "12 líneas duplicadas en b2.ts:1-12",
            ),
            (
                "deps",
                "d3 ocupa 12.0 MB en node_modules",
                "d4 ocupa 12.0 MB en node_modules",
            ),
            (
                "deps",
                "d3 instalado en 2 versiones: 6.0.0, 7.0.0",
                "d3 instalado en 3 versiones: 5.0.0, 6.0.0, 7.0.0",
            ),
            (
                "rsc",
                "componente cliente importa d3 (10.1 MB en node_modules)",
                "componente cliente importa d4 (10.1 MB en node_modules)",
            ),
        ] {
            assert_ne!(key(analyzer, accepted), key(analyzer, now), "{accepted}");
        }
    }

    fn memory() -> ResultStore {
        ResultStore::connect(Path::new(":memory:")).unwrap()
    }

    fn publish(db: &mut ResultStore, program: &str, code: u8, stdout: &str) -> Result<Value> {
        let id = db.begin(program)?;
        db.publish(program, id, code, stdout.as_bytes())
    }

    /// An Oxlint report from (file, line, severity, code, message).
    fn lint(found: &[(&str, u32, &str, &str, &str)]) -> String {
        let found: Vec<Value> = found
            .iter()
            .map(|(file, line, severity, code, message)| {
                json!({"filename":file,"severity":severity,"code":code,"message":message,
                    "labels":[{"span":{"line":line,"column":1}}]})
            })
            .collect();
        json!({"number_of_files":1,"diagnostics":found}).to_string()
    }

    /// A report from one of SQA's own scripts with one error per message.
    fn script(messages: &[&str]) -> String {
        let found: Vec<Value> = messages
            .iter()
            .map(|message| {
                json!({"file":"a.tsx","line":1,"column":1,"severity":"error",
                    "rule":"server-import-in-client","message":message})
            })
            .collect();
        json!({"files":1,"findings":found}).to_string()
    }

    #[test]
    fn names_every_analyzer_program() {
        for (program, name) in ANALYZERS {
            assert_eq!(analyzer(program).unwrap(), name);
        }
        // The published name is not a program, except where both match.
        for program in ["", "node", "jscpd", "sqa-oxlint", "OXLINT", "oxlint "] {
            assert!(analyzer(program).is_err(), "{program:?}");
        }
    }

    #[test]
    fn rejects_invalid_reports_and_keeps_the_previous_ones() -> Result<()> {
        let mut db = memory();
        publish(&mut db, "oxlint", 1, std::str::from_utf8(REPORT)?)?;
        let before = db.findings(None, None, false, false)?;
        let place = r#"{"name":"a.ts","start":1,"end":2,"startLoc":{"line":1,"column":0}}"#;
        let nameless = place.replace("a.ts", "");
        let clones = |first: &str, second: &str| {
            format!(
                r#"{{"statistics":{{"total":{{"sources":1}}}},"duplicates":[
                {{"lines":2,"kind":"exact","firstFile":{first},"secondFile":{second}}}]}}"#
            )
        };
        let (first, second) = (clones(&nameless, place), clones(place, &nameless));
        for (program, code, stdout, error) in [
            (
                "oxlint",
                2,
                r#"{"diagnostics":[],"number_of_files":1}"#,
                "código 2",
            ),
            ("oxlint", 0, "", "inválido"),
            ("oxlint", 0, r#"{"diagnostics":[]}"#, "number_of_files"),
            (
                "oxlint",
                0,
                r#"{"number_of_files":1,"diagnostics":[{"filename":"a","message":"m","severity":"advice"}]}"#,
                "inválido",
            ),
            (
                "oxlint",
                1,
                r#"{"number_of_files":1,"diagnostics":[{"filename":"a","message":"m","severity":"warning"}]}"#,
                "sin informar",
            ),
            (
                "sqa-jscpd",
                1,
                r#"{"statistics":{"total":{"sources":0}},"duplicates":[]}"#,
                "código 1",
            ),
            ("sqa-jscpd", 0, r#"{"duplicates":[]}"#, "statistics"),
            (
                "sqa-jscpd",
                0,
                r#"{"statistics":{"total":{"sou"#,
                "inválido",
            ),
            ("sqa-jscpd", 0, &first, "clon"),
            ("sqa-jscpd", 0, &second, "clon"),
            ("sqa-knip", 1, r#"{"issues":[]}"#, "código 1"),
            ("sqa-knip", 0, r#"{"issues":["#, "inválido"),
            ("sqa-knip", 0, "{}", "sin issues"),
            ("sqa-knip", 0, r#"{"issues":{}}"#, "sin issues"),
            ("sqa-knip", 0, r#"{"issues":[{"files":[]}]}"#, "sin archivo"),
            (
                "sqa-knip",
                0,
                r#"{"issues":[{"file":"","files":[]}]}"#,
                "sin archivo",
            ),
            (
                "sqa-knip",
                0,
                r#"{"issues":[{"file":"a.ts","exports":[{"line":1}]}]}"#,
                "a.ts",
            ),
            (
                "sqa-knip",
                0,
                r#"{"issues":[{"file":"a.ts","duplicates":[[]]}]}"#,
                "a.ts",
            ),
            ("secretlint", 2, "[]", "código 2"),
            ("secretlint", 0, "[", "inválido"),
            (
                "secretlint",
                1,
                r#"[{"filePath":"/workspace/live/a.ts","messages":[]}]"#,
                "sin informar",
            ),
            (
                "secretlint",
                0,
                r#"[{"filePath":"/etc/passwd","messages":[]}]"#,
                "fuera",
            ),
            (
                "secretlint",
                0,
                r#"[{"filePath":"/workspace/live-old/a.ts","messages":[]}]"#,
                "fuera",
            ),
            (
                "secretlint",
                0,
                r#"[{"filePath":"a.ts","messages":[]}]"#,
                "fuera",
            ),
            ("sqa-audit", 2, "{}", "código 2"),
            ("sqa-audit", 0, "", "inválido"),
            ("sqa-audit", 0, r#"{"lodash":[{"title":"t"}]}"#, "inválido"),
            ("sqa-audit", 1, r#"{"lodash":[]}"#, "sin informar"),
            ("sqa-test", 1, r#"{"ran":true,"code":0}"#, "código 1"),
            ("sqa-test", 0, "{}", "inválido"),
            ("sqa-test", 0, r#"{"ran":true,"code":null}"#, "sin código"),
            ("sqa-test", 0, r#"{"ran":true,"code":256}"#, "inválido"),
            (
                "sqa-rsc",
                2,
                r#"{"files":0,"findings":[]}"#,
                "sqa-rsc terminó",
            ),
            ("sqa-build", 0, "", "sqa-build inválido"),
            ("sqa-load", 0, r#"{"files":null}"#, "findings"),
            (
                "sqa-deps",
                0,
                r#"{"findings":[{"file":"a","severity":"info","rule":"r","message":"m"}]}"#,
                "sqa-deps inválido",
            ),
            (
                "sqa-deps",
                0,
                r#"{"findings":[{"file":"a","severity":"error","message":"m"}]}"#,
                "rule",
            ),
        ] {
            let failed = publish(&mut db, program, code, stdout)
                .unwrap_err()
                .to_string();
            assert!(
                failed.contains(error),
                "{program} {code} {stdout}: {failed}"
            );
            assert_eq!(db.findings(None, None, false, false)?, before, "{program}");
        }
        assert!(db.publish("node", 1, 0, b"").is_err());
        Ok(())
    }

    #[test]
    fn oxlint_accepts_its_notice_only_for_an_empty_project() {
        let notice = "No files found to lint. Please check your paths and ignore patterns.\n";
        let empty = r#"{"diagnostics":[],"number_of_files":0}"#;
        let some = r#"{"diagnostics":[],"number_of_files":3}"#;
        for (code, stdout, valid) in [
            (0, format!("{notice}{empty}"), true),
            (1, format!("{notice}{empty}"), true),
            (2, format!("{notice}{empty}"), false),
            (0, empty.into(), true),
            (1, empty.into(), false),
            (1, format!("{notice}{some}"), false),
            (1, notice.into(), false),
            (0, format!("{notice}{notice}{empty}"), false),
        ] {
            let result = oxlint(code, stdout.as_bytes());
            assert_eq!(result.is_ok(), valid, "{code} {stdout}");
            if let Ok((rows, files)) = result {
                assert_eq!((rows.len(), files), (0, Some(0)));
            }
        }
    }

    #[test]
    fn oxlint_maps_rules_and_the_first_label() -> Result<()> {
        for (code, rule) in [
            (json!("eslint(no-debugger)"), Some("no-debugger")),
            (json!("typescript(TS2322)"), Some("typescript(TS2322)")),
            (
                json!("eslint-plugin-react(jsx-key)"),
                Some("eslint-plugin-react(jsx-key)"),
            ),
            (json!("eslint(no-debugger"), Some("eslint(no-debugger")),
            (Value::Null, None),
        ] {
            let report = json!({"number_of_files":1,"diagnostics":[{"filename":"./src/./a.ts",
                "severity":"warning","message":"m","code":code,"labels":[
                {"span":{"line":7,"column":3,"offset":90}},{"span":{"line":1,"column":1}}]}]});
            let (rows, _) = oxlint(0, report.to_string().as_bytes())?;
            let (file, line, column, _, found, _) = &rows[0];
            assert_eq!(
                (file.as_str(), *line, *column),
                ("src/./a.ts", Some(7), Some(3))
            );
            assert_eq!(found.as_deref(), rule);
        }
        Ok(())
    }

    #[test]
    fn jscpd_reports_clones_inside_one_file_and_without_a_kind() -> Result<()> {
        let report = br#"{"statistics":{"total":{"sources":1}},"duplicates":[{"lines":4,
            "firstFile":{"name":"./a.ts","start":1,"end":4,"startLoc":{"line":1,"column":0}},
            "secondFile":{"name":"./a.ts","start":9,"end":12,"startLoc":{"line":9,"column":4}}}]}"#;
        let (rows, files) = jscpd(0, report)?;
        assert_eq!(files, Some(1));
        let row = |line, column, message: &str| {
            let (severity, rule) = ("warning".into(), Some("clone".into()));
            (
                "a.ts".into(),
                Some(line),
                Some(column),
                severity,
                rule,
                message.into(),
            )
        };
        let expected: [Row; 2] = [
            row(1, 1, "4 líneas duplicadas en a.ts:9-12"),
            row(9, 5, "4 líneas duplicadas en a.ts:1-4"),
        ];
        assert_eq!(rows, expected);
        Ok(())
    }

    #[test]
    fn knip_reads_every_issue_shape() -> Result<()> {
        let report = json!({"suppressed":[{"file":"old.ts","files":[{"name":"old.ts"}]}],"issues":[
            {"file":"./a.ts","note":"text","count":3,"nothing":null,"types":[],
             "binaries":[{"name":"tsc"}],
             "cycles":[[{"name":"a.ts","line":2,"col":1},{"name":"b.ts"},{"name":"a.ts"}]],
             "enumMembers":[{"namespace":"Color","name":"Red","line":4,"col":3}],
             "files":[{"name":"a.ts"}],
             "unlisted":[{"name":"huge","line":4294967296u64,"col":-1}]},
            {"file":"b.ts"}]});
        let (rows, files) = knip(0, report.to_string().as_bytes())?;
        assert_eq!(files, None);
        let rows: Vec<_> = rows
            .iter()
            .map(|(file, line, column, severity, rule, message)| {
                assert_eq!((file.as_str(), severity.as_str()), ("a.ts", "warning"));
                (rule.as_deref().unwrap(), *line, *column, message.as_str())
            })
            .collect();
        assert_eq!(
            rows,
            [
                ("binaries", None, None, "tsc"),
                ("cycles", Some(2), Some(1), "a.ts, b.ts, a.ts"),
                ("enumMembers", Some(4), Some(3), "Red"),
                ("files", None, None, "archivo sin usar"),
                ("unlisted", None, None, "huge"),
            ]
        );
        assert!(knip(0, br#"{"issues":[]}"#)?.0.is_empty());
        Ok(())
    }

    /// Knip adds the owners of each file when the project has .github/CODEOWNERS.
    #[test]
    fn knip_owners_are_not_findings() -> Result<()> {
        let report = br#"{"issues":[{"file":"a.ts","owners":[{"name":"@team"},{"name":"@lead"}],
            "exports":[{"name":"unused","line":1,"col":1}]}]}"#;
        let (rows, _) = knip(0, report)?;
        let rules: Vec<_> = rows.iter().map(|r| r.4.as_deref().unwrap()).collect();
        assert_eq!(rules, ["exports"]);
        Ok(())
    }

    #[test]
    fn secretlint_and_audit_map_severities_and_rules() -> Result<()> {
        let prefix = "@secretlint/secretlint-rule-";
        for (severity, expected) in [
            ("error", "error"),
            ("warning", "warning"),
            ("info", "warning"),
        ] {
            for (rule, name) in [(format!("{prefix}aws"), "aws"), ("custom".into(), "custom")] {
                let report = json!([{"filePath":"/workspace/live/src/a b.ts","messages":[{"message":"m",
                    "ruleId":rule,"severity":severity,"loc":{"start":{"line":2,"column":0}}}]}]);
                let (rows, files) = secretlint(0, report.to_string().as_bytes())?;
                let row = (
                    "src/a b.ts".into(),
                    Some(2),
                    Some(1),
                    expected.into(),
                    Some(name.into()),
                    "m".into(),
                );
                assert_eq!((rows, files), (vec![row], Some(1)));
            }
        }
        for (severity, expected) in [
            ("critical", "error"),
            ("high", "error"),
            ("moderate", "warning"),
            ("low", "warning"),
        ] {
            let report = json!({"empty":[],"@scope/pkg":[{"title":"T","severity":severity,
                "url":"GHSA-1","vulnerable_versions":">=1 <2"}]});
            let (rows, files) = audit(1, report.to_string().as_bytes())?;
            let message = format!("@scope/pkg >=1 <2: T ({severity})");
            let row = (
                "package.json".into(),
                None,
                None,
                expected.into(),
                Some("GHSA-1".into()),
                message,
            );
            assert_eq!((rows, files), (vec![row], None));
        }
        assert!(audit(0, b"{}")?.0.is_empty());
        Ok(())
    }

    #[test]
    fn only_a_failed_test_run_is_a_finding() -> Result<()> {
        for (report, message) in [
            (r#"{"ran":false}"#, None),
            (r#"{"ran":false,"code":1}"#, None),
            (r#"{"ran":true,"code":0}"#, None),
            (
                r#"{"ran":true,"code":1}"#,
                Some("las pruebas terminaron con código 1"),
            ),
            (
                r#"{"ran":true,"code":137}"#,
                Some("las pruebas terminaron con código 137"),
            ),
        ] {
            let (rows, _) = tests(0, report.as_bytes())?;
            assert_eq!(rows.first().map(|r| r.5.as_str()), message, "{report}");
        }
        Ok(())
    }

    #[test]
    fn analyzers_keep_separate_findings_and_generations() -> Result<()> {
        let mut db = memory();
        for _ in 0..3 {
            db.begin("oxlint")?;
        }
        let summary = publish(&mut db, "oxlint", 1, std::str::from_utf8(REPORT)?)?;
        assert_eq!(summary["generation"], 4);
        // Every program other than Oxlint, so a clean run of one cannot clear another.
        for program in ["sqa-deps", "sqa-rsc", "sqa-build", "sqa-load"] {
            let summary = publish(&mut db, program, 0, &script(&["m"]))?;
            assert_eq!(summary["generation"], 1, "{program}");
        }
        assert_eq!(
            db.findings(None, None, false, true)?,
            json!({"generation":4,"total":6,"errors":5,"warnings":1})
        );
        publish(&mut db, "sqa-rsc", 0, &script(&[]))?;
        let left: Vec<_> = db
            .findings(Some("a.tsx"), None, false, false)?
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f["analyzer"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(left.len(), 3);
        assert!(!left.contains(&"rsc".to_owned()));
        assert_eq!(db.findings(None, None, false, true)?["generation"], 4);
        Ok(())
    }

    #[test]
    fn publishes_each_issued_generation_once() -> Result<()> {
        let mut db = memory();
        let clean = std::str::from_utf8(CLEAN)?.as_bytes();
        // Nothing was issued yet.
        assert!(db.publish("oxlint", 1, 0, clean).is_err());
        let id = db.begin("oxlint")?;
        db.publish("oxlint", id, 1, REPORT)?;
        for generation in [id, id + 1, 0, -1] {
            assert!(
                db.publish("oxlint", generation, 0, clean).is_err(),
                "{generation}"
            );
        }
        assert_eq!(db.findings(None, None, false, true)?["total"], 2);
        // A run that never published does not block the next one.
        db.begin("oxlint")?;
        assert_eq!(
            publish(&mut db, "oxlint", 0, std::str::from_utf8(clean)?)?["generation"],
            3
        );
        Ok(())
    }

    #[test]
    fn a_failure_while_storing_rolls_everything_back() -> Result<()> {
        let mut db = memory();
        publish(&mut db, "oxlint", 1, std::str::from_utf8(REPORT)?)?;
        let before = db.findings(None, None, false, false)?;
        db.0.execute_batch(
            "CREATE TRIGGER full BEFORE INSERT ON findings WHEN NEW.message='boom'
             BEGIN SELECT RAISE(ABORT, 'disk full'); END",
        )?;
        let report = lint(&[
            ("a.ts", 1, "error", "eslint(x)", "stored first"),
            ("a.ts", 2, "error", "eslint(x)", "boom"),
        ]);
        assert!(publish(&mut db, "oxlint", 1, &report).is_err());
        assert_eq!(db.findings(None, None, false, false)?, before);
        assert_eq!(db.findings(None, None, false, true)?["generation"], 1);
        Ok(())
    }

    #[test]
    fn orders_findings_and_combines_filters() -> Result<()> {
        let mut db = memory();
        let report = lint(&[
            ("b.ts", 1, "error", "eslint(x)", "1"),
            ("a.ts", 10, "warning", "eslint(x)", "2"),
            ("a.ts", 9, "error", "eslint(z)", "3"),
            ("a.ts", 9, "error", "eslint(y)", "5"),
            ("a.ts", 9, "error", "eslint(y)", "4"),
        ]);
        publish(&mut db, "oxlint", 1, &report)?;
        publish(&mut db, "sqa-rsc", 0, &script(&["6"]))?;
        for (file, severity, expected) in [
            (None, None, "4 5 3 2 6 1"),
            (Some("a.ts"), None, "4 5 3 2"),
            (Some("./a.ts"), Some("warning"), "2"),
            (None, Some("error"), "4 5 3 6 1"),
            (Some("a"), None, ""),
            (Some("%"), None, ""),
            (Some("a.ts' OR 1=1 --"), None, ""),
        ] {
            let found = db.findings(file, severity, false, false)?;
            let found = found.as_array().unwrap();
            let messages: Vec<_> = found
                .iter()
                .map(|f| f["message"].as_str().unwrap())
                .collect();
            assert_eq!(messages.join(" "), expected, "{file:?} {severity:?}");
            // The summary uses the same filters, but always reports the newest generation.
            let summary = db.findings(file, severity, false, true)?;
            assert_eq!(summary["total"], found.len());
            let errors = found.iter().filter(|f| f["severity"] == "error").count();
            assert_eq!(summary["errors"], errors);
            assert_eq!(summary["warnings"], found.len() - errors);
            assert_eq!(summary["generation"], 1);
        }
        Ok(())
    }

    #[test]
    fn drops_only_the_vendored_folder_itself() -> Result<()> {
        let mut db = memory();
        db.1 = vec!["src/components/ui/".into()];
        let report = lint(&[
            ("./src/components/ui/a.ts", 1, "error", "eslint(x)", "m"),
            ("src/components/ui/deep/b.ts", 1, "error", "eslint(x)", "m"),
            ("src/components/ui-kit/c.ts", 1, "error", "eslint(x)", "m"),
            (
                "packages/web/src/components/ui/d.ts",
                1,
                "error",
                "eslint(x)",
                "m",
            ),
        ]);
        let summary = publish(&mut db, "oxlint", 1, &report)?;
        assert_eq!(
            (&summary["errors"], &summary["new_errors"]),
            (&json!(2), &json!(2))
        );
        Ok(())
    }

    #[test]
    fn accept_replaces_the_previous_baseline() -> Result<()> {
        let mut db = memory();
        // A failed analysis leaves nothing to accept.
        db.begin("oxlint")?;
        assert!(db.accept().is_err());
        let report = |message| lint(&[("a.ts", 1, "error", "eslint(x)", message)]);
        publish(&mut db, "oxlint", 1, &report("old"))?;
        assert_eq!(db.accept()?, 1);
        assert_eq!(
            publish(&mut db, "oxlint", 1, &report("new"))?["new_errors"],
            1
        );
        assert_eq!(db.accept()?, 1);
        assert_eq!(
            publish(&mut db, "oxlint", 1, &report("new"))?["new_errors"],
            0
        );
        assert_eq!(
            publish(&mut db, "oxlint", 1, &report("old"))?["new_errors"],
            1
        );
        // Accepting a clean project forgets every accepted finding.
        publish(&mut db, "oxlint", 0, std::str::from_utf8(CLEAN)?)?;
        assert_eq!(db.accept()?, 0);
        assert_eq!(
            publish(&mut db, "oxlint", 1, &report("new"))?["new_errors"],
            1
        );
        Ok(())
    }

    #[test]
    fn baseline_counts_identical_copies() -> Result<()> {
        let mut db = memory();
        let copies = |n: u32| {
            let found: Vec<_> = (1..=n)
                .map(|i| ("a.ts", i, "error", "eslint(x)", "m"))
                .collect();
            lint(&found)
        };
        publish(&mut db, "oxlint", 1, &copies(3))?;
        assert_eq!(db.accept()?, 3);
        for (now, new) in [(2, 0), (3, 0), (5, 2)] {
            assert_eq!(
                publish(&mut db, "oxlint", 1, &copies(now))?["new_errors"],
                new,
                "{now}"
            );
            // Reading does not use the baseline up.
            for _ in 0..2 {
                assert_eq!(db.findings(None, None, true, true)?["total"], new, "{now}");
            }
        }
        Ok(())
    }

    #[test]
    fn baseline_compares_every_part_of_a_finding_but_its_position() -> Result<()> {
        let mut db = memory();
        let known = ("a.ts", 1, "error", "eslint(x)", "m 1");
        publish(&mut db, "oxlint", 1, &lint(&[known]))?;
        db.accept()?;
        for (found, new) in [
            (("a.ts", 99, "error", "eslint(x)", "m 1"), 0),
            (("b.ts", 1, "error", "eslint(x)", "m 1"), 1),
            (("a.ts", 1, "warning", "eslint(x)", "m 1"), 1),
            (("a.ts", 1, "error", "eslint(y)", "m 1"), 1),
            // Oxlint messages keep their digits: they are part of the code, not measurements.
            (("a.ts", 1, "error", "eslint(x)", "m 2"), 1),
        ] {
            let errors = u8::from(found.2 == "error");
            let summary = publish(&mut db, "oxlint", errors, &lint(&[found]))?;
            // A new warning is listed by `--new` but does not fail the check.
            assert_eq!(
                summary["new_errors"],
                if errors == 1 { new } else { 0 },
                "{found:?}"
            );
            assert_eq!(
                db.findings(None, None, true, true)?["total"],
                new,
                "{found:?}"
            );
        }
        // The same finding from another analyzer is a different one.
        let rsc = json!({"files":1,"findings":[{"file":"a.ts","severity":"error","rule":"x","message":"m 1"}]});
        assert_eq!(
            publish(&mut db, "sqa-rsc", 0, &rsc.to_string())?["new_errors"],
            1
        );
        Ok(())
    }

    /// The masked message is the same for any secret of a type, so accepting one would accept all.
    #[test]
    fn baseline_leaves_secrets_out() -> Result<()> {
        let mut db = memory();
        let secret =
            json!([{"filePath":"/workspace/live/a.ts","messages":[{"message":"found: ****",
            "ruleId":"github","severity":"error","loc":{"start":{"line":1,"column":0}}}]}])
            .to_string();
        publish(&mut db, "secretlint", 1, &secret)?;
        assert_eq!(db.accept()?, 0);
        let known = lint(&[("a.ts", 1, "error", "eslint(x)", "m")]);
        publish(&mut db, "oxlint", 1, &known)?;
        assert_eq!(db.accept()?, 1);
        // Older versions saved them.
        let saved = "INSERT INTO baseline SELECT analyzer,file,severity,rule,message
            FROM findings WHERE analyzer='secretlint'";
        for sql in ["", saved] {
            db.0.execute_batch(sql)?;
            assert_eq!(publish(&mut db, "secretlint", 1, &secret)?["new_errors"], 1);
            assert_eq!(publish(&mut db, "oxlint", 1, &known)?["new_errors"], 0);
            let new = db.findings(None, None, true, false)?;
            assert_eq!(new.as_array().unwrap().len(), 1, "{new}");
            assert_eq!(new[0]["analyzer"], "secretlint");
        }
        Ok(())
    }

    /// Measurements are ignored, but here the digits are part of the name.
    #[test]
    fn baseline_tells_apart_modules_that_differ_in_digits() -> Result<()> {
        let mut db = memory();
        let import = |module: &str| {
            script(&[&format!(
                "componente cliente importa {module}, que solo funciona en el servidor"
            )])
        };
        publish(&mut db, "sqa-rsc", 0, &import("http"))?;
        db.accept()?;
        assert_eq!(
            publish(&mut db, "sqa-rsc", 0, &import("http2"))?["new_errors"],
            1
        );
        Ok(())
    }

    #[test]
    fn baseline_tells_apart_clones_of_numbered_files() -> Result<()> {
        let mut db = memory();
        let clone = |other: &str| {
            json!({"statistics":{"total":{"sources":3}},"duplicates":[{"lines":9,"kind":"exact",
                "firstFile":{"name":"a.ts","start":1,"end":9,"startLoc":{"column":0}},
                "secondFile":{"name":other,"start":1,"end":9,"startLoc":{"column":0}}}]})
            .to_string()
        };
        publish(&mut db, "sqa-jscpd", 0, &clone("page1.ts"))?;
        db.accept()?;
        publish(&mut db, "sqa-jscpd", 0, &clone("page2.ts"))?;
        assert_eq!(db.findings(Some("a.ts"), None, true, true)?["total"], 1);
        Ok(())
    }

    /// Runs `action` while another connection, as a concurrent `check`, holds the write lock.
    fn during_a_write<T>(
        name: &str,
        action: impl FnOnce(&mut ResultStore) -> Result<T>,
    ) -> Result<T> {
        let path = std::env::temp_dir().join(format!("sqa-{name}-{}.sqlite3", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let mut db = ResultStore::connect(&path)?;
        publish(&mut db, "oxlint", 1, std::str::from_utf8(REPORT)?)?;
        let other = ResultStore::connect(&path)?;
        other.0.execute_batch("BEGIN IMMEDIATE")?;
        let writer = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(200));
            other.0.execute_batch("COMMIT").unwrap();
        });
        let result = action(&mut db);
        writer.join().unwrap();
        std::fs::remove_file(path)?;
        result
    }

    #[test]
    fn analyses_wait_for_a_concurrent_writer() -> Result<()> {
        let summary = during_a_write("publish", |db| {
            publish(db, "oxlint", 0, std::str::from_utf8(CLEAN)?)
        })?;
        assert_eq!(summary["generation"], 2);
        let total = during_a_write("read", |db| db.findings(None, None, true, true))?;
        assert_eq!(total["total"], 2);
        Ok(())
    }

    #[test]
    fn accept_waits_for_a_concurrent_writer() -> Result<()> {
        assert_eq!(during_a_write("accept", ResultStore::accept)?, 2);
        Ok(())
    }
}
