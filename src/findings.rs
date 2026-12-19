use crate::{ResultStore, docker::Result};
use rusqlite::params;
use serde::Deserialize;
use serde_json::{Value, json};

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

impl ResultStore {
    // Different CLI processes can finish in the opposite order to their starts.
    pub fn begin_oxlint(&self) -> Result<i64> {
        Ok(self.0.query_row(
            "INSERT INTO analyses(analyzer,issued) VALUES ('oxlint',1)
             ON CONFLICT(analyzer) DO UPDATE SET issued=issued+1 RETURNING issued",
            [],
            |row| row.get(0),
        )?)
    }

    pub fn publish_oxlint(&mut self, generation: i64, code: u8, stdout: &[u8]) -> Result<Value> {
        if code > 1 {
            return Err(format!("Oxlint terminó con código {code}").into());
        }
        // Oxlint 1.98 prefixes an empty project's JSON with this stdout notice.
        let empty = stdout.strip_prefix(
            b"No files found to lint. Please check your paths and ignore patterns.\n",
        );
        let report: Report = serde_json::from_slice(empty.unwrap_or(stdout))
            .map_err(|e| format!("informe de Oxlint inválido: {e}"))?;
        let errors = report
            .diagnostics
            .iter()
            .filter(|d| d.severity == "error")
            .count();
        let no_files =
            empty.is_some() && report.number_of_files == 0 && report.diagnostics.is_empty();
        if code == 1 && errors == 0 && !no_files {
            return Err("Oxlint falló sin informar errores de análisis".into());
        }
        let tx = self.0.transaction()?;
        if tx.execute(
            "UPDATE analyses SET published=?1 WHERE analyzer='oxlint'
                       AND issued=?1 AND (published IS NULL OR published<?1)",
            [generation],
        )? == 0
        {
            return Err("análisis descartado porque existe una generación más reciente".into());
        }
        tx.execute("DELETE FROM findings WHERE analyzer='oxlint'", [])?;
        {
            let mut insert = tx.prepare(
                "INSERT INTO findings(analyzer,file,line,column,severity,rule,message)
                VALUES ('oxlint',?1,?2,?3,?4,?5,?6)",
            )?;
            for d in &report.diagnostics {
                if !matches!(d.severity.as_str(), "warning" | "error") || d.filename.is_empty() {
                    return Err("diagnóstico de Oxlint inválido".into());
                }
                let span = d.labels.first().map(|label| &label.span);
                let rule = d.code.as_deref().map(|code| {
                    code.strip_prefix("eslint(")
                        .and_then(|s| s.strip_suffix(')'))
                        .unwrap_or(code)
                });
                insert.execute(params![
                    d.filename.trim_start_matches("./"),
                    span.map(|s| s.line),
                    span.map(|s| s.column),
                    d.severity,
                    rule,
                    d.message
                ])?;
            }
        }
        tx.commit()?;
        let total = report.diagnostics.len();
        Ok(
            json!({"analyzer":"oxlint","generation":generation,"files":report.number_of_files,
                  "total":total,"errors":errors,"warnings":total-errors}),
        )
    }

    pub fn findings(
        &self,
        file: Option<&str>,
        severity: Option<&str>,
        summary: bool,
    ) -> Result<Value> {
        let args = params![file.map(|s| s.trim_start_matches("./")), severity];
        let filter = " FROM findings JOIN analyses USING(analyzer)
            WHERE (?1 IS NULL OR file=?1) AND (?2 IS NULL OR severity=?2)";
        if summary {
            let sql = format!(
                "SELECT COUNT(*), COUNT(*) FILTER (WHERE severity='error'),
                (SELECT published FROM analyses WHERE analyzer='oxlint'){filter}"
            );
            return Ok(self.0.query_row(&sql, args, |row| {
                let total: i64 = row.get(0)?;
                let errors: i64 = row.get(1)?;
                let generation: Option<i64> = row.get(2)?;
                Ok(
                    json!({"analyzer":"oxlint","generation":generation,"total":total,
                    "errors":errors,"warnings":total-errors}),
                )
            })?);
        }
        let mut query = self.0.prepare(&format!(
            "SELECT analyzer,file,line,column,severity,rule,message,published
            {filter} ORDER BY file,line,column,rule,message"
        ))?;
        let mut rows = query.query(args)?;
        let mut items = Vec::new();
        while let Some(row) = rows.next()? {
            items.push(json!({
                "analyzer": row.get::<_,String>(0)?, "file": row.get::<_,String>(1)?,
                "line": row.get::<_,Option<u32>>(2)?, "column": row.get::<_,Option<u32>>(3)?,
                "severity": row.get::<_,String>(4)?, "rule": row.get::<_,Option<String>>(5)?,
                "message": row.get::<_,String>(6)?, "generation": row.get::<_,i64>(7)?,
            }));
        }
        Ok(Value::Array(items))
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
        assert!(db.findings(None, None, true)?["generation"].is_null());
        let first = db.begin_oxlint()?;
        db.publish_oxlint(first, 1, REPORT)?;
        let warning = db.findings(Some("./a.ts"), Some("warning"), false)?;
        assert_eq!(
            warning,
            json!([{"file":"a.ts","message":"debugger","severity":"warning",
            "rule":"no-debugger","line":42,"column":10,"generation":first,"analyzer":"oxlint"}])
        );
        assert_eq!(db.findings(Some("a.ts"), Some("error"), true)?["total"], 0);
        assert_eq!(
            db.findings(None, Some("error"), false)?[0]["message"],
            "Unexpected token"
        );
        let second = db.begin_oxlint()?;
        db.publish_oxlint(second, 0, CLEAN)?;
        assert_eq!(db.findings(None, None, false)?, json!([]));
        assert_eq!(db.findings(None, None, true)?["generation"], second);
        Ok(())
    }

    #[test]
    fn failed_incomplete_and_older_reports_do_not_replace_current_findings() -> Result<()> {
        let mut db = ResultStore::connect(Path::new(":memory:"))?;
        let old = db.begin_oxlint()?;
        let good = db.begin_oxlint()?;
        db.publish_oxlint(good, 1, REPORT)?;
        assert!(db.publish_oxlint(old, 0, CLEAN).is_err());
        for (code, bytes) in [(1,CLEAN),(2,CLEAN),(0,&REPORT[..30]),(0,br#"{"number_of_files":1,"diagnostics":[{"filename":"","message":"x","severity":"warning"}]}"#)] {
            let id = db.begin_oxlint()?;
            assert!(db.publish_oxlint(id,code,bytes).is_err());
            let summary = db.findings(None,None,true)?;
            assert_eq!(summary["generation"],good);
            assert_eq!(summary["total"],2);
        }
        Ok(())
    }
}
