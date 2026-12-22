use clap::{Args, Parser, builder::PossibleValuesParser};
use sqa_container::{ANALYZERS, Job, Source};
use std::path::PathBuf;

/// Gestiona laboratorios de calidad de código por proyecto.
#[derive(Parser)]
#[command(version)]
pub enum Cli {
    /// Crea o inicia el laboratorio.
    Start(Project),
    /// Detiene el laboratorio y conserva sus datos.
    Stop(Project),
    /// Muestra el estado del laboratorio.
    Status(Project),
    /// Sincroniza el código local con el laboratorio.
    Sync(Project),
    /// Ejecuta un programa en el laboratorio.
    Run(Execution),
    /// Sincroniza y ejecuta el programa al detectar cambios.
    Watch(Execution),
    /// Sincroniza y analiza el proyecto; falla solo por errores fuera de la línea base.
    Check {
        #[command(flatten)]
        project: Project,
        /// Repite el análisis al cambiar el código, sin audit, test, deps, build ni load.
        #[arg(long)]
        watch: bool,
        /// Activa las reglas con tipos y los diagnósticos de TypeScript con tsrs.
        #[arg(long)]
        type_check: bool,
        /// Ejecuta solo estos analizadores, separados por comas.
        #[arg(long, value_name = "ANALIZADORES", value_delimiter = ',', value_parser = names(), conflicts_with = "skip")]
        only: Vec<String>,
        /// Omite estos analizadores, separados por comas.
        #[arg(long, value_name = "ANALIZADORES", value_delimiter = ',', value_parser = names())]
        skip: Vec<String>,
    },
    /// Acepta los hallazgos actuales como línea base.
    Baseline(Project),
    /// Consulta los hallazgos del último análisis válido sin conectar a Docker.
    Findings {
        #[command(flatten)]
        project: Project,
        /// Ruta relativa a la raíz del proyecto.
        #[arg(long)]
        file: Option<String>,
        #[arg(long, value_parser = ["error", "warning"])]
        severity: Option<String>,
        /// Muestra solo los que no están en la línea base.
        #[arg(long)]
        new: bool,
        /// Devuelve solo los totales.
        #[arg(long)]
        summary: bool,
    },
    /// Añade el proyecto al panel sin iniciar su laboratorio.
    Register(Project),
    /// Muestra y controla los proyectos registrados.
    Dashboard,
    /// Consulta el historial local de ejecuciones.
    Results {
        #[command(flatten)]
        project: Project,
        /// Muestra una ejecución concreta.
        #[arg(long, value_name = "N", allow_negative_numbers = true)]
        id: Option<i64>,
    },
}

fn names() -> PossibleValuesParser {
    ANALYZERS.map(|(_, name)| name).into()
}

#[derive(Args)]
pub struct Project {
    #[arg(default_value = ".", value_name = "DIRECTORIO")]
    pub path: PathBuf,
}

#[derive(Args)]
pub struct Execution {
    #[command(flatten)]
    project: Project,
    #[arg(last = true, required = true, value_name = "PROGRAMA")]
    command: Vec<String>,
}

impl Execution {
    pub fn into_parts(self) -> (PathBuf, Job) {
        let mut command = self.command.into_iter();
        (
            self.project.path,
            Job {
                source: Source::OnDemand,
                program: command.next().expect("clap requiere un programa"),
                args: command.collect(),
                background: false,
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_program_arguments_after_separator() {
        for action in ["run", "watch"] {
            let cli = Cli::try_parse_from([
                "sqa-container",
                action,
                "--",
                "node",
                "-e",
                "a b",
                "",
                "$(echo hello)",
                "--help",
            ])
            .unwrap();
            let (Cli::Run(exec) | Cli::Watch(exec)) = cli else {
                panic!()
            };
            let (path, job) = exec.into_parts();
            assert_eq!(path, PathBuf::from("."));
            assert_eq!(job.program, "node");
            assert_eq!(job.args, ["-e", "a b", "", "$(echo hello)", "--help"]);
            assert!(Cli::try_parse_from(["sqa-container", action, "--"]).is_err());
            assert!(Cli::try_parse_from(["sqa-container", action, "node"]).is_err());
        }
    }

    #[test]
    fn parses_analyzer_lists() {
        let parse = |args: &[&str]| {
            Cli::try_parse_from([&["sqa-container", "check", "repo"], args].concat())
        };
        let Ok(Cli::Check { only, skip, .. }) = parse(&["--only", "oxlint,knip"]) else {
            panic!()
        };
        assert_eq!((only, skip), (vec!["oxlint".into(), "knip".into()], vec![]));
        assert!(parse(&["--only", "eslint"]).is_err());
        assert!(parse(&["--only", "knip", "--skip", "load"]).is_err());
    }

    #[test]
    fn parses_result_id_and_directory() {
        let Cli::Results { project, id } =
            Cli::try_parse_from(["sqa-container", "results", "repo", "--id", "3"]).unwrap()
        else {
            panic!()
        };
        assert_eq!(project.path, PathBuf::from("repo"));
        assert_eq!(id, Some(3));
        assert!(Cli::try_parse_from(["sqa-container", "results", "--id", "abc"]).is_err());
    }
}
