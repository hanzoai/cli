//! Release 5 (`v8.6.0`) CI Parity Gate:
//! 1. Single Typed Rust `Operation` Registry → 100% 1-to-1 bijection across
//!    CLI operations, MCP tools, JSON Schema Draft 2020-12 catalog, Python SDK
//!    manifest, and Hanzo Desktop actions (zero missing ops, zero orphan tools,
//!    zero duplicate IDs).
//! 2. Every emitted MCP tool has valid JSON Schema `type: "object"`, non-empty
//!    description, explicit `annotations.permissions`, and zero forbidden legacy
//!    strings (`/v1/workflow`, `gpu-jobs`, `science.watch`, `factory.git`, `factory.ci`).
//! 3. Capability-driven flat top-level plugin surfacing: enabling `["kms", "s3"]`
//!    surfaces flat `kms` & `s3` top-level ops without duplicating `cloud.kms`;
//!    disabling hides them cleanly.
//! 4. Typed Rust `Operation` trait validation + execution (fail-closed on invalid input).
//! 5. End-to-end binary checks for `hanzo config schema --format ...`, flat
//!    top-level `hanzo link` (`ssh`, `git`, `<port>`, `ls`, `rm`; no `compute link`,
//!    no `host`/`dial`), and `genspec --emit-parity-check`.

use std::collections::BTreeSet;
use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::process::{Command, Output};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

#[path = "../src/commands/product/op.rs"]
mod op;
#[allow(unused_imports)]
use op::{Field, Op, Operation, OperationContext, OperationRegistry, OperationSpec, Ty};
#[path = "../src/commands/product/generated.rs"]
#[allow(dead_code)]
mod generated;
#[path = "../src/commands/product/emit.rs"]
mod emit;

fn run_hanzo(home: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_hanzo"))
        .args(args)
        .current_dir(home)
        .env_remove("HANZO_HOME")
        .env_remove("HANZO_DATA_DIR")
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("XDG_DATA_HOME", home.join(".local/share"))
        .env("HANZO_TELEMETRY", "0")
        .output()
        .expect("execute hanzo binary")
}

#[test]
fn canonical_registry_has_strict_bijection_across_cli_mcp_schema_python_sdk_desktop_and_zero_legacy_tokens() {
    let reg = OperationRegistry::canonical();
    assert!(!reg.is_empty(), "canonical registry must not be empty");

    // Verify all 26 canonical top-level commands are represented in the unified registry.
    let top_commands: BTreeSet<&str> = reg
        .operations()
        .iter()
        .filter_map(|op| op.path.first().map(String::as_str))
        .collect();
    for canonical in [
        "dev", "factory", "git", "ci", "cd", "science", "model", "data", "memory", "agent",
        "compute", "cloud", "auth", "config", "run", "ps", "logs", "watch", "stop", "resume",
        "retry", "inspect", "login", "init", "link", "doctor",
    ] {
        assert!(
            top_commands.contains(canonical),
            "canonical top-level command `{canonical}` missing from OperationRegistry"
        );
    }

    // No duplicate IDs anywhere in the registry.
    let mut cli_ids = BTreeSet::new();
    for op in reg.operations() {
        assert!(
            cli_ids.insert(op.id.clone()),
            "duplicate operation id `{}` in OperationRegistry",
            op.id
        );
    }
    assert_eq!(cli_ids.len(), reg.len());

    // Run full multi-surface parity verification.
    let report = emit::verify_parity(&reg).expect("multi-surface parity check must pass");
    assert_eq!(report.cli_operations, reg.len());
    assert_eq!(report.mcp_tools, reg.len());
    assert_eq!(report.json_schema_defs, reg.len());
    assert_eq!(report.python_sdk_operations, reg.len());
    assert_eq!(report.desktop_actions, reg.len());
    assert!(report.openapi_paths > 1000);
    assert!(report.openapi_operations > 2000);

    // Explicit per-surface assertions.
    let mcp = emit::emit_mcp_tools(&reg);
    let mcp_tools = mcp.as_array().expect("MCP tools must be JSON array");
    assert_eq!(mcp_tools.len(), cli_ids.len());
    let mut mcp_ids = BTreeSet::new();
    for tool in mcp_tools {
        let name = tool["name"].as_str().expect("tool name");
        assert!(mcp_ids.insert(name.to_string()), "duplicate MCP tool {name}");
        assert!(
            !tool["description"].as_str().unwrap_or("").trim().is_empty(),
            "MCP tool `{name}` must have non-empty description"
        );
        assert_eq!(
            tool.pointer("/inputSchema/type").and_then(Value::as_str),
            Some("object"),
            "MCP tool `{name}` must have JSON Schema type: object"
        );
        let perms = tool
            .pointer("/annotations/permissions")
            .and_then(Value::as_array)
            .expect("MCP tool must declare annotations.permissions");
        assert!(
            !perms.is_empty(),
            "MCP tool `{name}` must declare at least one permission"
        );
    }
    assert_eq!(cli_ids, mcp_ids, "CLI vs MCP 1-to-1 bijection");

    let schema = emit::emit_json_schema(&reg);
    assert_eq!(
        schema["$schema"].as_str(),
        Some("https://json-schema.org/draft/2020-12/schema")
    );
    let schema_ids: BTreeSet<String> = schema["$defs"]
        .as_object()
        .expect("$defs")
        .keys()
        .cloned()
        .collect();
    assert_eq!(cli_ids, schema_ids, "CLI vs JSON Schema 1-to-1 bijection");

    let py = emit::emit_python_sdk_manifest(&reg);
    let py_ops = py["operations"].as_array().expect("python operations");
    let py_ids: BTreeSet<String> = py_ops
        .iter()
        .map(|o| o["operationId"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(cli_ids, py_ids, "CLI vs Python SDK 1-to-1 bijection");

    let desktop = emit::emit_desktop_actions(&reg);
    let desktop_actions = desktop["actions"].as_array().expect("desktop actions");
    let desktop_ids: BTreeSet<String> = desktop_actions
        .iter()
        .map(|a| a["id"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(cli_ids, desktop_ids, "CLI vs Desktop 1-to-1 bijection");

    // Zero forbidden legacy strings in any emitted surface.
    let openapi = emit::emit_openapi(&reg);
    let docs = emit::emit_docs_markdown(&reg);
    for bad in [
        "/v1/workflow",
        "gpu-jobs",
        "science.watch",
        "factory.git",
        "factory.ci",
    ] {
        for (surface, payload) in [
            ("mcp", mcp.to_string()),
            ("json-schema", schema.to_string()),
            ("openapi", openapi.to_string()),
            ("python-sdk", py.to_string()),
            ("desktop", desktop.to_string()),
            ("docs", docs.clone()),
        ] {
            assert!(
                !payload.contains(bad),
                "forbidden legacy token `{bad}` leaked into `{surface}`"
            );
        }
    }
}

#[test]
fn capability_driven_flat_plugin_surfacing_promotes_enabled_and_hides_disabled() {
    let enabled = vec!["kms".to_string(), "s3".to_string()];
    let surfaced = OperationRegistry::surface_for_capabilities(&enabled);

    let kms_flat: Vec<&OperationSpec> = surfaced
        .operations()
        .iter()
        .filter(|op| op.path.first().map(String::as_str) == Some("kms"))
        .collect();
    let s3_flat: Vec<&OperationSpec> = surfaced
        .operations()
        .iter()
        .filter(|op| op.path.first().map(String::as_str) == Some("s3"))
        .collect();
    assert!(
        !kms_flat.is_empty(),
        "enabling `kms` must surface flat top-level `kms.*` operations"
    );
    assert!(
        !s3_flat.is_empty(),
        "enabling `s3` must surface flat top-level `s3.*` operations"
    );
    assert!(
        surfaced.get("kms.secrets.list").is_some(),
        "expected flat `kms.secrets.list`"
    );

    // Zero duplicate `cloud.kms.*` or `cloud.s3.*` entries when surfaced flat.
    assert!(
        surfaced
            .operations()
            .iter()
            .all(|op| !op.id.starts_with("cloud.kms.") && !op.id.starts_with("cloud.s3.")),
        "flat-surfaced capabilities must not duplicate `cloud.<cap>.*`"
    );

    // Disabled capabilities (e.g. `kv`, `billing`) must be hidden cleanly.
    assert!(
        surfaced
            .operations()
            .iter()
            .all(|op| !op.id.starts_with("kv.") && !op.id.starts_with("cloud.kv.")),
        "disabled capability `kv` must be hidden"
    );

    // Disabling `kms` (keeping only `s3`) hides all `kms` operations cleanly.
    let s3_only = OperationRegistry::surface_for_capabilities(&["s3".to_string()]);
    assert!(
        s3_only
            .operations()
            .iter()
            .all(|op| !op.id.starts_with("kms.") && !op.id.starts_with("cloud.kms.")),
        "disabling `kms` must hide all kms operations"
    );
    assert!(
        s3_only
            .operations()
            .iter()
            .any(|op| op.path.first().map(String::as_str) == Some("s3")),
        "enabled `s3` remains surfaced flat"
    );

    // Disabling all capabilities hides all plugin ops while preserving core built-ins.
    let core_only = OperationRegistry::surface_for_capabilities(&[]);
    assert!(core_only.get("run").is_some());
    assert!(core_only.get("link").is_some());
    assert!(core_only.get("link.ssh").is_some());
    assert!(core_only.get("link.git").is_some());
    assert!(core_only.get("link.port").is_some());
    assert!(core_only.get("config.schema").is_some());
    assert!(
        core_only
            .operations()
            .iter()
            .all(|op| op.plugin_capability.is_none()),
        "empty capabilities must hide all capability-gated plugin operations"
    );

    // Parity holds identically on capability-filtered registries too.
    emit::verify_parity(&surfaced).expect("surfaced registry parity must pass");
    emit::verify_parity(&core_only).expect("core-only registry parity must pass");
}

#[derive(Debug, Deserialize)]
struct PortLinkInput {
    port: u16,
    name: Option<String>,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
struct PortLinkOutput {
    url: String,
    local_port: u16,
    org: String,
}

struct MockPortLinkOperation;

impl Operation for MockPortLinkOperation {
    type Input = PortLinkInput;
    type Output = PortLinkOutput;

    fn spec(&self) -> OperationSpec {
        OperationSpec {
            id: "link.port".into(),
            domain: "link".into(),
            path: vec!["link".into(), "port".into()],
            verb: "port".into(),
            summary: "Publish a local port over Hanzo ZT".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "port": { "type": "integer", "minimum": 1, "maximum": 65535 },
                    "name": { "type": "string" }
                },
                "required": ["port"]
            }),
            output_schema: json!({
                "type": "object",
                "properties": {
                    "url": { "type": "string" },
                    "local_port": { "type": "integer" },
                    "org": { "type": "string" }
                },
                "required": ["url", "local_port", "org"]
            }),
            permissions: vec!["link:write".into()],
            method: None,
            route: None,
            supports_local: true,
            supports_cloud: true,
            plugin_capability: None,
        }
    }

    fn validate(&self, input: &Self::Input) -> anyhow::Result<()> {
        if input.port == 0 {
            anyhow::bail!("port must be between 1 and 65535");
        }
        if let Some(name) = &input.name {
            if name.trim().is_empty()
                || !name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-')
            {
                anyhow::bail!("invalid share name: {name:?}");
            }
        }
        Ok(())
    }

    fn execute<'a>(
        &'a self,
        ctx: &'a OperationContext,
        input: Self::Input,
    ) -> Pin<Box<dyn Future<Output = anyhow::Result<Self::Output>> + Send + 'a>> {
        Box::pin(async move {
            self.validate(&input)?;
            let org = ctx.org.clone().unwrap_or_else(|| "hanzo".into());
            let slug = input
                .name
                .unwrap_or_else(|| format!("port-{}", input.port));
            Ok(PortLinkOutput {
                url: format!("https://{slug}.share.hanzo.ai"),
                local_port: input.port,
                org,
            })
        })
    }
}

#[tokio::test]
async fn typed_operation_trait_validates_fail_closed_and_executes_cleanly() {
    let ctx = OperationContext {
        org: Some("hanzo".into()),
        api_url: Some("https://api.hanzo.ai".into()),
        token_present: true,
        local_mode: true,
        capabilities: vec!["kms".into(), "s3".into()],
    };

    // 1. Custom typed Operation: valid execution + fail-closed refusal.
    let link_op = MockPortLinkOperation;
    assert_eq!(link_op.spec().id, "link.port");
    let ok = link_op
        .execute(
            &ctx,
            PortLinkInput {
                port: 3000,
                name: Some("myapp".into()),
            },
        )
        .await
        .expect("valid input executes cleanly");
    assert_eq!(
        ok,
        PortLinkOutput {
            url: "https://myapp.share.hanzo.ai".into(),
            local_port: 3000,
            org: "hanzo".into(),
        }
    );
    assert!(
        link_op
            .execute(&ctx, PortLinkInput { port: 0, name: None })
            .await
            .is_err(),
        "port 0 must fail closed"
    );
    assert!(
        link_op
            .execute(
                &ctx,
                PortLinkInput {
                    port: 3000,
                    name: Some("bad name!".into()),
                }
            )
            .await
            .is_err(),
        "invalid name must fail closed"
    );

    // 2. Built-in typed SchemaInspectOperation: valid execution + fail-closed refusal.
    let schema_op = op::SchemaInspectOperation;
    assert_eq!(schema_op.spec().id, "config.schema");
    let out = schema_op
        .execute(
            &ctx,
            op::SchemaInspectInput {
                format: "mcp".into(),
                capabilities: vec!["kms".into(), "s3".into()],
            },
        )
        .await
        .expect("valid schema inspect succeeds");
    assert_eq!(out.format, "mcp");
    assert!(out.domains.contains(&"kms".to_string()));
    assert!(out.domains.contains(&"s3".to_string()));
    assert!(out.operation_count > 50);

    assert!(
        schema_op
            .execute(
                &ctx,
                op::SchemaInspectInput {
                    format: "invalid-format".into(),
                    capabilities: vec![],
                },
            )
            .await
            .is_err(),
        "invalid schema format must fail closed"
    );
}

#[test]
fn cli_config_schema_emits_all_six_formats_and_flat_link_ux_is_clean() {
    let home = tempfile::tempdir().unwrap();

    // Test all 6 formats of `hanzo config schema --format <fmt>` end-to-end.
    let mcp_out = run_hanzo(home.path(), &["config", "schema", "--format", "mcp"]);
    assert!(
        mcp_out.status.success(),
        "config schema --format mcp failed: {}",
        String::from_utf8_lossy(&mcp_out.stderr)
    );
    let mcp_json: Value =
        serde_json::from_slice(&mcp_out.stdout).expect("valid MCP JSON array");
    let mcp_count = mcp_json.as_array().expect("MCP array").len();

    let js_out = run_hanzo(
        home.path(),
        &["config", "schema", "--format", "json-schema"],
    );
    assert!(js_out.status.success());
    let js_json: Value = serde_json::from_slice(&js_out.stdout).expect("valid JSON Schema");
    assert_eq!(js_json["$defs"].as_object().unwrap().len(), mcp_count);

    let py_out = run_hanzo(
        home.path(),
        &["config", "schema", "--format", "python-sdk"],
    );
    assert!(py_out.status.success());
    let py_json: Value = serde_json::from_slice(&py_out.stdout).expect("valid Python SDK JSON");
    assert_eq!(py_json["operations"].as_array().unwrap().len(), mcp_count);

    let desk_out = run_hanzo(home.path(), &["config", "schema", "--format", "desktop"]);
    assert!(desk_out.status.success());
    let desk_json: Value = serde_json::from_slice(&desk_out.stdout).expect("valid Desktop JSON");
    assert_eq!(desk_json["actions"].as_array().unwrap().len(), mcp_count);

    let oa_out = run_hanzo(home.path(), &["config", "schema", "--format", "openapi"]);
    assert!(oa_out.status.success());
    let oa_json: Value = serde_json::from_slice(&oa_out.stdout).expect("valid OpenAPI JSON");
    assert_eq!(oa_json["openapi"].as_str(), Some("3.1.0"));

    let docs_out = run_hanzo(home.path(), &["config", "schema", "--format", "docs"]);
    assert!(docs_out.status.success());
    let docs_md = String::from_utf8_lossy(&docs_out.stdout);
    assert!(docs_md.contains("# Hanzo CLI Operation Reference"));
    assert!(docs_md.contains("`config.schema`"));

    // Capability-scoped CLI emission surfaces `kms` flat without `cloud.kms`.
    let cap_out = run_hanzo(
        home.path(),
        &[
            "config",
            "schema",
            "--format",
            "mcp",
            "--capabilities",
            "kms,s3",
        ],
    );
    assert!(cap_out.status.success());
    let cap_json: Value = serde_json::from_slice(&cap_out.stdout).expect("valid MCP JSON");
    let cap_names: BTreeSet<&str> = cap_json
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    assert!(cap_names.contains("kms.secrets.list"));
    assert!(!cap_names.contains("cloud.kms.secrets.list"));

    // Top-level `hanzo link --help` exposes ssh, git, ls, rm (no host/dial ceremony),
    // and nested `hanzo compute link` is rejected.
    let link_help = run_hanzo(home.path(), &["link", "--help"]);
    assert!(link_help.status.success());
    let help_text = String::from_utf8_lossy(&link_help.stdout);
    for expected in ["ssh", "git", "ls", "rm"] {
        assert!(
            help_text.contains(expected),
            "`hanzo link --help` missing `{expected}`:\n{help_text}"
        );
    }
    for gone in ["  host ", "  dial "] {
        assert!(
            !help_text.contains(gone),
            "`hanzo link --help` must not expose legacy `{gone}`:\n{help_text}"
        );
    }
    let nested = run_hanzo(home.path(), &["compute", "link", "--help"]);
    assert!(
        !nested.status.success(),
        "nested `hanzo compute link` must be rejected"
    );
}
