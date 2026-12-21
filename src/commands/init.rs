use anyhow::Result;
use colored::*;
use hanzo_gen::learning::{CompileOptions, IngestOptions, ProjectLearning};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Default, clap::Args)]
pub struct MemoryArgs {
    /// Enable Gen project memory and extract source facts in an existing folder (default cwd).
    #[arg(long)]
    pub learn: bool,
    /// Include a trusted dependency directory under the project, e.g. vendor/lib. Repeatable.
    #[arg(long, requires = "learn", value_name = "DIR")]
    dependency: Vec<PathBuf>,
    /// Scan all supported files instead of 500 files and 512 facts per root.
    #[arg(long, requires = "learn")]
    all_sources: bool,
    /// Request one resident Engine compilation after indexing. Never activates a revision.
    #[arg(long, requires = "learn")]
    compile: bool,
}

pub async fn index(folder: &str, args: MemoryArgs) -> Result<()> {
    let root = Path::new(folder).canonicalize()?;
    anyhow::ensure!(root.is_dir(), "expected an existing project directory");
    let mut roots = vec![root.clone()];
    for dep in args.dependency {
        let path = root.join(dep).canonicalize()?;
        anyhow::ensure!(
            path.is_dir()
                && path.starts_with(&root)
                && !path.starts_with(root.join(".hanzo"))
                && !path.starts_with(root.join(".git")),
            "dependency must be a project-local source directory"
        );
        if !roots.contains(&path) {
            roots.push(path);
        }
    }
    let pl = ProjectLearning::init(root, true)?;
    let mut total = 0;
    let mut added = 0;
    for dir in roots {
        let mut opts = IngestOptions {
            compile: false,
            dir: Some(dir),
            ..Default::default()
        };
        if args.all_sources {
            opts.max_files = usize::MAX;
            opts.max_facts = usize::MAX;
        }
        let report = pl.ingest_repo(opts.clone()).await?;
        println!(
            "{} — {} files, {} new facts, {} duplicates, {} secrets skipped",
            report.root_dir,
            report.files_scanned,
            report.facts_recorded,
            report.facts_deduplicated,
            report.facts_skipped_secrets
        );
        if report.files_scanned >= opts.max_files || report.facts_extracted >= opts.max_facts {
            println!("Scan limit reached. Use --all-sources to expand coverage.");
        }
        added += report.facts_recorded;
        total += report.facts_recorded + report.facts_deduplicated;
    }
    println!("Gen project memory in .hanzo/memory/ — {added} new facts");
    if args.compile && total > 0 {
        let record = pl
            .compile(CompileOptions {
                resident_only: true,
                ..Default::default()
            })
            .await?;
        println!(
            "Zen 7 revision {} [{}] via {}",
            record.rev, record.status, record.compiler
        );
    } else if args.compile {
        println!("No eligible source facts found. Compilation skipped.");
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::items_after_test_module)]
mod tests {
    use super::*;
    use hanzo_gen::learning::WeightScope;

    #[test]
    fn learn_requires_explicit_opt_in_and_preserves_scaffolding() {
        use clap::Parser;
        assert!(crate::Cli::try_parse_from(["hanzo", "init", "new-project", "-t", "rust"]).is_ok());
        assert!(crate::Cli::try_parse_from([
            "hanzo",
            "init",
            "--learn",
            ".",
            "--dependency",
            "vendor/lib",
            "--all-sources",
            "--compile"
        ])
        .is_ok());
        assert!(crate::Cli::try_parse_from(["hanzo", "init", "--compile"]).is_err());
        assert!(
            crate::Cli::try_parse_from(["hanzo", "init", "--learn", "--template", "rust"]).is_err()
        );
    }

    #[tokio::test]
    async fn index_is_local_repeatable_and_opt_in_for_dependencies() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let folder = root.to_str().unwrap();
        fs::create_dir_all(root.join("vendor/widget")).unwrap();
        fs::write(
            root.join("lib.rs"),
            "pub fn invoice_limit(n: usize) -> usize { n }",
        )
        .unwrap();
        fs::write(
            root.join("vendor/widget/lib.rs"),
            "pub fn widget_size(n: usize) -> usize { n }",
        )
        .unwrap();
        let read = || {
            ProjectLearning::init(root, false)
                .unwrap()
                .memory()
                .load_facts(Some(&WeightScope::Project))
                .unwrap()
        };
        index(folder, MemoryArgs::default()).await.unwrap();
        let base = read();
        assert!(base.iter().any(|f| f.text.contains("invoice_limit")));
        assert!(!base.iter().any(|f| f.text.contains("widget_size")));
        for _ in 0..2 {
            index(
                folder,
                MemoryArgs {
                    dependency: vec!["vendor/widget".into()],
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        }
        assert_eq!(
            read()
                .iter()
                .filter(|f| f.text.contains("widget_size"))
                .count(),
            1
        );
        let session = hanzo_gen::learning::SessionLearning::activate(
            root,
            false,
            Some("Locate widget_size in the widget dependency"),
        )
        .expect("new Gen session picks up project policy");
        let recalled = session.context.unwrap();
        assert!(recalled.contains("widget_size") && recalled.contains("vendor/widget/lib.rs"));
        assert!(!root.join("README.md").exists());
    }

    #[tokio::test]
    async fn rejects_external_dependency_before_writing() {
        let temp = tempfile::tempdir().unwrap();
        let args = MemoryArgs {
            dependency: vec!["..".into()],
            ..Default::default()
        };
        assert!(index(temp.path().to_str().unwrap(), args).await.is_err());
        assert!(!temp.path().join(".hanzo").exists());
    }
}

pub async fn run(template: String, name: Option<String>, force: bool) -> Result<()> {
    if name.is_none() && template == "default" {
        let cwd = std::env::current_dir()?;
        let path = crate::runtime::scaffold_hanzo_toml(&cwd, None, force)?;
        println!(
            "{} Created {}",
            "✅".green(),
            path.display().to_string().yellow()
        );
        return Ok(());
    }

    let project_name = name.unwrap_or_else(|| "hanzo-project".to_string());
    let project_path = Path::new(&project_name);

    if project_path.exists() && !force {
        anyhow::bail!("Directory {} already exists", project_name);
    }

    println!(
        "{} Initializing {} project: {}",
        "✨".green(),
        template.cyan(),
        project_name.yellow()
    );

    // Create project directory
    fs::create_dir_all(project_path)?;

    // Create basic structure based on template
    match template.as_str() {
        "rust" => create_rust_project(project_path)?,
        "python" => create_python_project(project_path)?,
        "typescript" => create_typescript_project(project_path)?,
        _ => create_default_project(project_path)?,
    }

    let _ = crate::runtime::scaffold_hanzo_toml(project_path, Some(&project_name), force)?;

    println!("{} Project created successfully!", "✅".green());
    println!("\nNext steps:");
    println!("  cd {}", project_name);
    println!("  hanzo dev");

    Ok(())
}

fn create_default_project(path: &Path) -> Result<()> {
    // Create README
    fs::write(
        path.join("README.md"),
        "# Hanzo Project\n\nCreated with Hanzo CLI\n",
    )?;

    // Create .gitignore
    fs::write(
        path.join(".gitignore"),
        "node_modules/\n.env\n*.log\ntarget/\ndist/\n",
    )?;

    Ok(())
}

fn create_rust_project(path: &Path) -> Result<()> {
    create_default_project(path)?;

    // Create Cargo.toml
    fs::write(
        path.join("Cargo.toml"),
        r#"[package]
name = "hanzo-project"
version = "0.1.0"
edition = "2021"

[dependencies]
tokio = { version = "1", features = ["full"] }
"#,
    )?;

    // Create src/main.rs
    fs::create_dir_all(path.join("src"))?;
    fs::write(
        path.join("src/main.rs"),
        r#"#[tokio::main]
async fn main() {
    println!("Hello from Hanzo!");
}
"#,
    )?;

    Ok(())
}

fn create_python_project(path: &Path) -> Result<()> {
    create_default_project(path)?;

    // Create pyproject.toml
    fs::write(
        path.join("pyproject.toml"),
        r#"[project]
name = "hanzo-project"
version = "0.1.0"
dependencies = []
"#,
    )?;

    // Create main.py
    fs::write(
        path.join("main.py"),
        r#"#!/usr/bin/env uv run python

def main():
    print("Hello from Hanzo!")

if __name__ == "__main__":
    main()
"#,
    )?;

    Ok(())
}

fn create_typescript_project(path: &Path) -> Result<()> {
    create_default_project(path)?;

    // Create package.json
    fs::write(
        path.join("package.json"),
        r#"{
  "name": "hanzo-project",
  "version": "0.1.0",
  "scripts": {
    "dev": "node index.js"
  }
}
"#,
    )?;

    // Create index.js
    fs::write(
        path.join("index.js"),
        r#"console.log("Hello from Hanzo!");
"#,
    )?;

    Ok(())
}
