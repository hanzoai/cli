//! `hanzo cloud build` — submit a container image build to Hanzo Factory runner
//! VMs (`POST /v1/build`), or bundle a static web app with `--web`.
//!
//! Local BuildKit daemons and host microVMs are never used: every container
//! image build runs inside our isolated Factory runner VMs and returns an
//! immutable `registry/repository@sha256:…` digest.

use anyhow::{anyhow, bail, Result};
use std::path::PathBuf;

use crate::commands::factory;
use crate::config::Config;

#[derive(clap::Args, Debug, Clone)]
pub struct Args {
    /// The git checkout / build context
    #[arg(default_value = ".")]
    pub context: PathBuf,

    /// The Dockerfile [default: <CONTEXT>/Dockerfile]
    #[arg(short, long, value_name = "FILE")]
    pub file: Option<PathBuf>,

    /// Name the image, as registry/repository:tag
    #[arg(short = 't', long = "tag", value_name = "REF")]
    pub tags: Vec<String>,

    /// Push the image to its registry (always enabled on Factory `/v1/build`)
    #[arg(long)]
    pub push: bool,

    /// Target platforms, e.g. linux/amd64,linux/arm64
    #[arg(long, value_delimiter = ',')]
    pub platform: Vec<String>,

    /// Build a static web/Vite project (`hanzo.yml`) and emit a SHA-256 `/v1/build` receipt
    #[arg(long, visible_alias = "static")]
    pub web: bool,

    /// Print the finished build receipt as JSON
    #[arg(long)]
    pub json: bool,
}

fn target_tag(args: &Args) -> Result<&str> {
    let tag = args.tags.first().ok_or_else(|| {
        anyhow!(
            "container builds require a tag (`-t registry/repository:tag`) — submitted to Factory runner VMs via `POST /v1/build`"
        )
    })?;
    if args.tags.len() > 1 {
        bail!("Factory `/v1/build` accepts one `-t registry/repository:tag` per build submission");
    }
    Ok(tag.as_str())
}

/// Submit a container image build to Hanzo Factory (`POST /v1/build`), or run `--web`.
pub async fn run(config: &mut Config, args: Args) -> Result<()> {
    if args.web {
        crate::commands::dev_server::run_static_build(&args.context)?;
        return Ok(());
    }
    let tag = target_tag(&args)?.to_string();
    factory::build(
        config,
        &args.context,
        args.file.as_deref(),
        &tag,
        &args.platform,
        args.json,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct Cli {
        #[command(flatten)]
        args: Args,
    }

    fn parse(argv: &[&str]) -> Args {
        Cli::try_parse_from(std::iter::once("build").chain(argv.iter().copied()))
            .unwrap()
            .args
    }

    #[test]
    fn missing_tag_is_refused_before_submission() {
        let err = target_tag(&parse(&[])).unwrap_err();
        assert!(err.to_string().contains("POST /v1/build"), "{err}");
    }

    #[test]
    fn multiple_tags_are_refused_before_submission() {
        let err = target_tag(&parse(&[
            "-t",
            "oci.hanzo.ai/hanzoai/app:1.0.0",
            "-t",
            "oci.hanzo.ai/hanzoai/app:main",
        ]))
        .unwrap_err();
        assert!(err.to_string().contains("/v1/build"), "{err}");
    }

    #[test]
    fn parses_factory_runner_vm_flags() {
        let a = parse(&[
            "app",
            "-f",
            "ops/Dockerfile",
            "-t",
            "oci.hanzo.ai/hanzoai/app:1.2.3",
            "--platform",
            "linux/amd64,linux/arm64",
            "--push",
            "--json",
        ]);
        assert_eq!(a.context, PathBuf::from("app"));
        assert_eq!(a.file, Some(PathBuf::from("ops/Dockerfile")));
        assert_eq!(target_tag(&a).unwrap(), "oci.hanzo.ai/hanzoai/app:1.2.3");
        assert_eq!(a.platform, vec!["linux/amd64", "linux/arm64"]);
        assert!(a.push);
        assert!(a.json);
    }
}
