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
    /// Acepta los hallazgos actuales, salvo los secretos, como línea base.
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
    use clap::{CommandFactory, error::ErrorKind};

    fn parse(args: &[&str]) -> clap::error::Result<Cli> {
        Cli::try_parse_from([&["sqa-container"], args].concat())
    }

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

    #[test]
    fn defines_a_valid_command() {
        Cli::command().debug_assert();
    }

    #[test]
    fn every_project_command_defaults_to_the_current_directory() {
        for name in [
            "start", "stop", "status", "sync", "check", "baseline", "findings", "register",
            "results",
        ] {
            for (args, expected) in [(&[name][..], "."), (&[name, "a b"], "a b")] {
                let (Cli::Start(project)
                | Cli::Stop(project)
                | Cli::Status(project)
                | Cli::Sync(project)
                | Cli::Check { project, .. }
                | Cli::Baseline(project)
                | Cli::Findings { project, .. }
                | Cli::Register(project)
                | Cli::Results { project, .. }) = parse(args).unwrap()
                else {
                    panic!("{args:?}")
                };
                assert_eq!(project.path, PathBuf::from(expected), "{args:?}");
            }
            assert!(parse(&[name, "a", "b"]).is_err(), "{name}");
        }
        assert!(matches!(parse(&["dashboard"]), Ok(Cli::Dashboard)));
    }

    #[test]
    fn rejects_unknown_and_incomplete_commands() {
        for (args, expected) in [
            (&[][..], ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand),
            (&["deploy"], ErrorKind::InvalidSubcommand),
            (&["dashboard", "repo"], ErrorKind::UnknownArgument),
            (&["sync", "--force"], ErrorKind::UnknownArgument),
            (&["run"], ErrorKind::MissingRequiredArgument),
            (&["watch", "repo"], ErrorKind::MissingRequiredArgument),
            (&["findings", "--file"], ErrorKind::InvalidValue),
            (&["--version"], ErrorKind::DisplayVersion),
            (&["run", "--help"], ErrorKind::DisplayHelp),
        ] {
            assert_eq!(
                parse(args).err().map(|e| e.kind()),
                Some(expected),
                "{args:?}"
            );
        }
    }

    #[test]
    fn check_flags_are_off_unless_given() {
        for (args, expected) in [
            (&["check"][..], (false, false)),
            (&["check", "--watch"], (true, false)),
            (&["check", "--type-check"], (false, true)),
            (&["check", "--type-check", "repo", "--watch"], (true, true)),
        ] {
            let Ok(Cli::Check {
                watch,
                type_check,
                only,
                skip,
                ..
            }) = parse(args)
            else {
                panic!("{args:?}")
            };
            assert_eq!((watch, type_check), expected, "{args:?}");
            assert!(only.is_empty() && skip.is_empty(), "{args:?}");
        }
    }

    #[test]
    fn accepts_every_analyzer_name_repeated_or_with_commas() {
        for (_, name) in ANALYZERS {
            for flag in ["--only", "--skip"] {
                assert!(parse(&["check", flag, name]).is_ok(), "{flag} {name}");
            }
        }
        for args in [
            &["check", "--skip", "load,test,load"][..],
            &["check", "--skip", "load", "--skip", "test,load"],
            &["check", "--skip=load", "--skip=test", "--skip=load"],
        ] {
            let Ok(Cli::Check { skip, .. }) = parse(args) else {
                panic!("{args:?}")
            };
            assert_eq!(skip, ["load", "test", "load"], "{args:?}");
        }
        for value in [
            "",
            ",",
            "oxlint,",
            "oxlint, knip",
            "Oxlint",
            "sqa-knip",
            "oxlint;knip",
        ] {
            for flag in ["--only", "--skip"] {
                assert!(parse(&["check", flag, value]).is_err(), "{flag} {value:?}");
            }
        }
        let conflict = parse(&["check", "--skip", "load", "--only", "knip"]);
        assert_eq!(conflict.err().unwrap().kind(), ErrorKind::ArgumentConflict);
    }

    #[test]
    fn parses_finding_filters() {
        let Ok(Cli::Findings {
            file,
            severity,
            new,
            summary,
            ..
        }) = parse(&["findings"])
        else {
            panic!()
        };
        assert_eq!((file, severity, new, summary), (None, None, false, false));
        let Ok(Cli::Findings {
            project,
            file,
            severity,
            new,
            summary,
        }) = parse(&[
            "findings",
            "--new",
            "--file",
            "src/a b.ts",
            "repo",
            "--summary",
            "--severity",
            "warning",
        ])
        else {
            panic!()
        };
        assert_eq!(project.path, PathBuf::from("repo"));
        assert_eq!(file.as_deref(), Some("src/a b.ts"));
        assert_eq!(severity.as_deref(), Some("warning"));
        assert!(new && summary);
        for severity in ["info", "Error", "errors", ""] {
            assert!(
                parse(&["findings", "--severity", severity]).is_err(),
                "{severity:?}"
            );
        }
    }

    #[test]
    fn parses_result_ids() {
        for (args, expected) in [
            (&["results"][..], None),
            (&["results", "--id", "-1"], Some(-1)),
            (&["results", "--id=0"], Some(0)),
            (&["results", "--id", "9223372036854775807"], Some(i64::MAX)),
        ] {
            let Ok(Cli::Results { id, .. }) = parse(args) else {
                panic!("{args:?}")
            };
            assert_eq!(id, expected, "{args:?}");
        }
        for args in [
            &["results", "--id"][..],
            &["results", "--id", ""],
            &["results", "--id", "1.5"],
            &["results", "--id", "9223372036854775808"],
            &["results", "--id", "1", "--id", "2"],
        ] {
            assert!(parse(args).is_err(), "{args:?}");
        }
    }

    #[test]
    fn separates_the_directory_from_the_program() {
        for action in ["run", "watch"] {
            let (Ok(Cli::Run(exec)) | Ok(Cli::Watch(exec))) =
                parse(&[action, "repo", "--", "sh", "--", "repo", "--watch"])
            else {
                panic!("{action}")
            };
            let (path, job) = exec.into_parts();
            assert_eq!(path, PathBuf::from("repo"));
            assert_eq!(
                job,
                Job {
                    source: Source::OnDemand,
                    program: "sh".into(),
                    args: ["--", "repo", "--watch"].map(String::from).into(),
                    background: false,
                }
            );
            assert!(parse(&[action, "a", "b", "--", "sh"]).is_err());
        }
    }
}
