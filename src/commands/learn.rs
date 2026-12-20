//! `hanzo learn` — RSI Alpha Continuous Learning CLI bridge.
//!
//! Delegates losslessly to the canonical `hanzo-learn` Python core
//! (`status | consent | skills | inspect | export | import | rollback | reset | budget`)
//! so local HMEM 2.0, Kai governance, `.hmempkg` AEAD checkpoints, rollback,
//! idle-compute budgets, and remote Cloud `/v1/learning` control-plane calls
//! share a single production implementation.

use anyhow::{bail, Context, Result};
use std::path::PathBuf;
use std::process::{Command, Stdio};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LearnLauncher {
    Binary(PathBuf),
    PythonModule {
        python: PathBuf,
        pythonpath: Option<PathBuf>,
    },
}

fn resolve_learn_launcher() -> Result<LearnLauncher> {
    if let Ok(explicit) = std::env::var("HANZO_LEARN_BIN") {
        let p = PathBuf::from(explicit.trim());
        if p.is_file() {
            return Ok(LearnLauncher::Binary(p));
        }
    }

    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            for name in ["hanzo-learn", "hanzo-learn.exe"] {
                let candidate = dir.join(name);
                if candidate.is_file() {
                    return Ok(LearnLauncher::Binary(candidate));
                }
            }
        }
    }

    if let Some(home) = dirs::home_dir() {
        for rel in [".local/bin/hanzo-learn", ".hanzo/bin/hanzo-learn"] {
            let candidate = home.join(rel);
            if candidate.is_file() {
                return Ok(LearnLauncher::Binary(candidate));
            }
        }
    }

    if let Ok(found) = which::which("hanzo-learn") {
        return Ok(LearnLauncher::Binary(found));
    }

    // Sibling monorepo fallback: ../python-sdk/.venv/bin/hanzo-learn or python3 -m hanzo_learn.cli
    if let Ok(cwd) = std::env::current_dir() {
        for ancestor in cwd.ancestors().take(4) {
            let venv_bin = ancestor
                .join("python-sdk")
                .join(".venv")
                .join("bin")
                .join("hanzo-learn");
            if venv_bin.is_file() {
                return Ok(LearnLauncher::Binary(venv_bin));
            }
            let pkg_dir = ancestor.join("python-sdk").join("pkg").join("hanzo-learn");
            if pkg_dir.join("hanzo_learn").is_dir() {
                let venv_py = ancestor
                    .join("python-sdk")
                    .join(".venv")
                    .join("bin")
                    .join("python3");
                let python = if venv_py.is_file() {
                    venv_py
                } else if let Ok(py) = which::which("python3") {
                    py
                } else {
                    continue;
                };
                return Ok(LearnLauncher::PythonModule {
                    python,
                    pythonpath: Some(pkg_dir),
                });
            }
        }
    }

    if let Ok(py) = which::which("python3") {
        return Ok(LearnLauncher::PythonModule {
            python: py,
            pythonpath: None,
        });
    }

    bail!(
        "could not find `hanzo-learn` or `python3` — install `hanzo-learn` (`pip install hanzo-learn`) or set HANZO_LEARN_BIN"
    )
}

pub(crate) fn requests_remote_api(args: &[String]) -> bool {
    args.iter().any(|a| {
        a == "--remote" || a == "--api-base" || a.starts_with("--api-base=")
    })
}

/// Run `hanzo learn <status|consent|skills|inspect|export|import|rollback|reset|budget> [flags...]`.
pub async fn run(config: &mut crate::config::Config, args: Vec<String>) -> Result<()> {
    let launcher = resolve_learn_launcher()?;
    let mut cmd = match &launcher {
        LearnLauncher::Binary(bin) => {
            let mut c = Command::new(bin);
            c.args(&args);
            c
        }
        LearnLauncher::PythonModule { python, pythonpath } => {
            let mut c = Command::new(python);
            c.args(["-m", "hanzo_learn.cli"]);
            c.args(&args);
            if let Some(pp) = pythonpath {
                let merged = match std::env::var("PYTHONPATH") {
                    Ok(existing) if !existing.is_empty() => {
                        format!("{}:{existing}", pp.display())
                    }
                    _ => pp.display().to_string(),
                };
                c.env("PYTHONPATH", merged);
            }
            c
        }
    };

    // When talking to Cloud `/v1/learning`, forward the active `hanzo` IAM bearer
    // token via HANZO_API_TOKEN if the caller did not already provide one.
    if requests_remote_api(&args)
        && std::env::var("HANZO_API_TOKEN")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .is_none()
        && !args
            .iter()
            .any(|a| a == "--token" || a.starts_with("--token="))
    {
        if let Ok(Some((_identity, tokens))) = crate::iam::store::active_token(config, "hanzo").await {
            if !tokens.access_token.trim().is_empty() {
                cmd.env("HANZO_API_TOKEN", tokens.access_token);
            }
        }
    }

    let status = cmd
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status()
        .with_context(|| format!("launching hanzo learn via {launcher:?}"))?;

    if !status.success() {
        std::process::exit(status.code().unwrap_or(1));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    #[test]
    fn learn_subcommands_forward_flags_losslessly() {
        for sub in [
            "status", "consent", "skills", "inspect", "export", "import", "rollback", "reset",
            "budget",
        ] {
            let cli = crate::Cli::try_parse_from([
                "hanzo",
                "learn",
                sub,
                "--org",
                "acme",
                "--user",
                "alice",
                "--project",
                "core",
                "--json",
            ])
            .expect("hanzo learn subcommand should parse");

            match cli.command {
                Some(crate::Commands::Learn { args }) => {
                    assert_eq!(
                        args,
                        vec![
                            sub,
                            "--org",
                            "acme",
                            "--user",
                            "alice",
                            "--project",
                            "core",
                            "--json"
                        ]
                    );
                }
                _ => panic!("expected Commands::Learn for subcommand {sub}"),
            }
        }
    }

    #[test]
    fn learn_remote_cloud_consent_and_reset_flags_survive_verbatim() {
        let cli = crate::Cli::try_parse_from([
            "hanzo",
            "learn",
            "--api-base",
            "https://api.hanzo.ai",
            "consent",
            "--opt-in",
            "--scope",
            "project",
            "--scope",
            "semantic",
            "--rsi-alpha",
            "--json",
        ])
        .expect("hanzo learn remote consent should parse");

        match cli.command {
            Some(crate::Commands::Learn { args }) => {
                assert!(super::requests_remote_api(&args));
                assert_eq!(
                    args,
                    vec![
                        "--api-base",
                        "https://api.hanzo.ai",
                        "consent",
                        "--opt-in",
                        "--scope",
                        "project",
                        "--scope",
                        "semantic",
                        "--rsi-alpha",
                        "--json",
                    ]
                );
            }
            _ => panic!("expected Commands::Learn"),
        }

        assert!(!super::requests_remote_api(&[
            "status".to_string(),
            "--json".to_string()
        ]));
        assert!(super::requests_remote_api(&[
            "--remote".to_string(),
            "reset".to_string(),
            "--confirm".to_string()
        ]));
    }

    #[test]
    fn learn_export_import_rollback_flags_survive_verbatim() {
        let cli = crate::Cli::try_parse_from([
            "hanzo",
            "learn",
            "export",
            "--output",
            "/tmp/state.hmempkg",
            "--passphrase",
            "secret-key",
            "--cipher",
            "AES-256-GCM",
        ])
        .expect("hanzo learn export should parse");

        match cli.command {
            Some(crate::Commands::Learn { args }) => {
                assert_eq!(
                    args,
                    vec![
                        "export",
                        "--output",
                        "/tmp/state.hmempkg",
                        "--passphrase",
                        "secret-key",
                        "--cipher",
                        "AES-256-GCM",
                    ]
                );
            }
            _ => panic!("expected Commands::Learn"),
        }
    }
}
