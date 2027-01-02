//! `hanzo mcp` — local Hanzo MCP server & client setup (`doctor`, `install`, `pair`,
//! `index`, `share`, `kai`), forwarding directly to the native `hanzo-mcp` binary.
//!
//! Cloud `/v1/mcp` (`hanzo mcp create`) is automatically absorbed beneath this
//! group by `commands::product::augment`.

use anyhow::{anyhow, Result};
use std::path::PathBuf;

use crate::commands::launch;
use crate::McpCommands;

/// Resolve the native `hanzo-mcp` binary (`$HANZO_MCP_BIN`, `PATH`, or `~/.local/bin/hanzo-mcp`).
pub(crate) fn resolve_binary() -> Result<PathBuf> {
    if let Some(bin) = launch::resolve("HANZO_MCP_BIN", &["hanzo-mcp"]) {
        return Ok(bin);
    }
    if let Some(home) = dirs::home_dir() {
        for rel in [".local/bin/hanzo-mcp", ".hanzo/bin/hanzo-mcp"] {
            let p = home.join(rel);
            if p.exists() {
                return Ok(p);
            }
        }
    }
    Err(anyhow!(
        "hanzo-mcp is not installed (set HANZO_MCP_BIN or run `hanzo upgrade mcp`)"
    ))
}

pub(crate) fn build_argv(command: Option<McpCommands>, passthrough: Vec<String>) -> Vec<String> {
    match command {
        None => passthrough,
        Some(McpCommands::Doctor { json, fix }) => {
            let mut argv = vec!["doctor".to_string()];
            if json {
                argv.push("--json".to_string());
            }
            if fix {
                argv.push("--fix".to_string());
            }
            argv
        }
        Some(McpCommands::Install {
            target,
            binary,
            dry_run,
        }) => {
            let mut argv = vec!["install".to_string(), target];
            if let Some(b) = binary {
                argv.push("--binary".to_string());
                argv.push(b.display().to_string());
            }
            if dry_run {
                argv.push("--dry-run".to_string());
            }
            argv
        }
        Some(McpCommands::Pair { reset }) => {
            let mut argv = vec!["pair".to_string()];
            if reset {
                argv.push("--reset".to_string());
            }
            argv
        }
        Some(McpCommands::Index { dir }) => {
            vec!["index".to_string(), dir.display().to_string()]
        }
        Some(McpCommands::Share { browser, tab, url }) => vec![
            "share".to_string(),
            "--browser".to_string(),
            browser,
            "--tab".to_string(),
            tab,
            "--url".to_string(),
            url,
        ],
        Some(McpCommands::Kai { args }) => {
            let mut argv = vec!["kai".to_string()];
            argv.extend(args);
            argv
        }
        Some(McpCommands::Connect {
            url,
            node_id,
            name,
            tools,
            once,
        }) => {
            let mut argv = Vec::new();
            if let Some(t) = tools {
                argv.push("--tools".to_string());
                argv.push(t);
            }
            argv.push("connect".to_string());
            if let Some(u) = url {
                argv.push("--url".to_string());
                argv.push(u);
            }
            if let Some(id) = node_id {
                argv.push("--node-id".to_string());
                argv.push(id);
            }
            if let Some(n) = name {
                argv.push("--name".to_string());
                argv.push(n);
            }
            if once {
                argv.push("--once".to_string());
            }
            argv
        }
    }
}

pub(crate) fn run(command: Option<McpCommands>, passthrough: Vec<String>) -> Result<()> {
    let bin = resolve_binary()?;
    let argv = build_argv(command, passthrough);
    launch::exec(&bin, &argv)
}

/// `hanzo msg` and `hanzo jobs`: the arguments go on to the same subcommand of
/// `hanzo-mcp`, which has the code of the two tools. `org` is the one `--as` names.
pub(crate) fn tool(name: &str, args: Vec<String>, org: Option<&str>) -> Result<()> {
    if ends_with_as(&args) {
        return Err(anyhow!(
            "`--as` goes before the first argument: hanzo --as <org> {name} ..."
        ));
    }
    let bin = resolve_binary()?;
    let envs: Vec<(String, String)> = org
        .map(|org| ("HANZO_ORG".to_string(), org.to_string()))
        .into_iter()
        .collect();
    launch::exec_with_env(&bin, &tool_argv(name, args), &envs)
}

/// Whether the arguments end in `--as <org>`: typed there it is taken as text, and
/// the command would speak for another org.
fn ends_with_as(args: &[String]) -> bool {
    let flag = |a: &String| a == "--as" || a == "--org";
    args.iter().rev().take(2).any(flag)
        || args
            .last()
            .is_some_and(|a| a.starts_with("--as=") || a.starts_with("--org="))
}

fn tool_argv(name: &str, args: Vec<String>) -> Vec<String> {
    std::iter::once(name.to_string()).chain(args).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn msg_and_jobs_pass_their_arguments_on() {
        use clap::Parser;
        let parsed = |argv: &[&str]| match crate::Cli::parse_from(argv).command {
            Some(crate::Commands::Msg { args }) => tool_argv("msg", args),
            Some(crate::Commands::Jobs { args }) => tool_argv("jobs", args),
            _ => panic!("{argv:?} is neither msg nor jobs"),
        };
        assert_eq!(parsed(&["hanzo", "msg"]), ["msg"]);
        assert_eq!(
            parsed(&["hanzo", "msg", "all", "build", "--is", "-green"]),
            ["msg", "all", "build", "--is", "-green"]
        );
        assert_eq!(
            parsed(&["hanzo", "jobs", "add", "fix it", "--touches", "sql-2"]),
            ["jobs", "add", "fix it", "--touches", "sql-2"]
        );
    }

    #[test]
    fn a_trailing_as_is_seen() {
        let ends = |argv: &[&str]| {
            ends_with_as(&argv.iter().map(|a| a.to_string()).collect::<Vec<_>>())
        };
        assert!(ends(&["all", "done", "--as", "lux"]));
        assert!(ends(&["take", "job-1", "--org=lux"]));
        assert!(ends(&["all", "done", "--as"]));
        assert!(!ends(&["all", "--as", "goes", "first"]));
        assert!(!ends(&[]));
    }

    #[test]
    fn builds_expected_subcommand_argvs() {
        assert_eq!(
            build_argv(
                Some(McpCommands::Doctor {
                    json: true,
                    fix: true
                }),
                vec![]
            ),
            vec!["doctor", "--json", "--fix"]
        );
        assert_eq!(
            build_argv(
                Some(McpCommands::Install {
                    target: "all".into(),
                    binary: None,
                    dry_run: true,
                }),
                vec![]
            ),
            vec!["install", "all", "--dry-run"]
        );
        assert_eq!(
            build_argv(None, vec!["--transport".into(), "stdio".into()]),
            vec!["--transport", "stdio"]
        );
    }
}
