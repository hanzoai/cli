//! Multi-surface deterministic emitters driven by the ONE [`OperationRegistry`]:
//!
//! 1. [`emit_mcp_tools`] — Canonical MCP `tools/list` JSON array
//! 2. [`emit_json_schema`] — Unified JSON Schema draft-2020-12 catalog
//! 3. [`emit_openapi`] — OpenAPI 3.1 paths & schemas fragment
//! 4. [`emit_python_sdk_manifest`] — Typed Python SDK operation manifest
//! 5. [`emit_desktop_actions`] — Hanzo Desktop action palette JSON manifest
//! 6. [`emit_docs_markdown`] — Concise command reference markdown table
//!
//! All six surfaces are pure deterministic projections of [`OperationRegistry`].
//! [`verify_parity`] enforces strict 1-to-1 bijection and hygiene invariants.

// Consumed across `hanzo config schema`, `genspec --emit-parity-check`, and parity tests.
#![allow(dead_code)]

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{bail, Result};
use serde::Serialize;
use serde_json::{json, Map, Value};

use super::op::{OperationRegistry, OperationSpec};

/// Emit the canonical MCP `tools/list` JSON array (1-to-1 bijection with CLI operations).
pub fn emit_mcp_tools(registry: &OperationRegistry) -> Value {
    let tools: Vec<Value> = registry
        .operations()
        .iter()
        .map(|op| {
            let mut cmd = Vec::with_capacity(op.path.len() + 1);
            cmd.push("hanzo".to_string());
            cmd.extend(op.path.iter().cloned());

            let read_only = op
                .method
                .map(|m| matches!(m, "GET" | "HEAD" | "OPTIONS"))
                .unwrap_or_else(|| op.permissions.iter().all(|p| p.ends_with(":read")));
            let destructive = op.method == Some("DELETE")
                || op.permissions.iter().any(|p| p.ends_with(":delete"));

            json!({
                "name": op.id,
                "description": op.summary,
                "inputSchema": op.input_schema,
                "annotations": {
                    "domain": op.domain,
                    "command": cmd,
                    "permissions": op.permissions,
                    "readOnlyHint": read_only,
                    "destructiveHint": destructive,
                    "supportsLocal": op.supports_local,
                    "supportsCloud": op.supports_cloud,
                    "method": op.method,
                    "route": op.route
                }
            })
        })
        .collect();
    Value::Array(tools)
}

/// Emit a unified JSON Schema Draft 2020-12 catalog covering every operation.
pub fn emit_json_schema(registry: &OperationRegistry) -> Value {
    let mut defs = Map::new();
    for op in registry.operations() {
        let mut cmd = Vec::with_capacity(op.path.len() + 1);
        cmd.push("hanzo".to_string());
        cmd.extend(op.path.iter().cloned());

        defs.insert(
            op.id.clone(),
            json!({
                "title": op.id,
                "description": op.summary,
                "type": "object",
                "properties": {
                    "input": op.input_schema,
                    "output": op.output_schema
                },
                "required": ["input"],
                "x-domain": op.domain,
                "x-command": cmd,
                "x-permissions": op.permissions,
                "x-supports-local": op.supports_local,
                "x-supports-cloud": op.supports_cloud,
                "x-plugin-capability": op.plugin_capability
            }),
        );
    }

    json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "$id": "https://hanzo.ai/schemas/cli/operations.json",
        "title": "Hanzo CLI Unified Operation Catalog",
        "type": "object",
        "x-cli-version": env!("CARGO_PKG_VERSION"),
        "x-operation-count": registry.len(),
        "$defs": defs
    })
}

/// Emit an OpenAPI 3.1.0 paths & schemas fragment for all HTTP-backed operations.
pub fn emit_openapi(registry: &OperationRegistry) -> Value {
    let mut paths: BTreeMap<String, BTreeMap<String, Value>> = BTreeMap::new();
    let mut schemas = Map::new();

    for op in registry.operations() {
        let (Some(method), Some(route)) = (op.method, op.route) else {
            continue;
        };
        let method_lower = method.to_ascii_lowercase();
        let input_schema_name = format!("{}Input", schema_type_name(&op.id));
        schemas.insert(input_schema_name.clone(), op.input_schema.clone());

        let mut cmd = Vec::with_capacity(op.path.len() + 1);
        cmd.push("hanzo".to_string());
        cmd.extend(op.path.iter().cloned());

        let mut op_obj = Map::new();
        op_obj.insert("operationId".into(), json!(op.id));
        op_obj.insert("summary".into(), json!(op.summary));
        op_obj.insert("tags".into(), json!([op.domain]));
        op_obj.insert("x-cli-command".into(), json!(cmd));
        op_obj.insert("x-permissions".into(), json!(op.permissions));

        if matches!(method, "POST" | "PUT" | "PATCH") {
            op_obj.insert(
                "requestBody".into(),
                json!({
                    "content": {
                        "application/json": {
                            "schema": {
                                "$ref": format!("#/components/schemas/{input_schema_name}")
                            }
                        }
                    }
                }),
            );
        }

        op_obj.insert(
            "responses".into(),
            json!({
                "200": {
                    "description": "Operation response",
                    "content": {
                        "application/json": {
                            "schema": op.output_schema
                        }
                    }
                }
            }),
        );

        paths
            .entry(route.to_string())
            .or_default()
            .entry(method_lower)
            .or_insert_with(|| Value::Object(op_obj));
    }

    let mut path_map = Map::new();
    for (route, methods) in paths {
        let mut method_map = Map::new();
        for (m, v) in methods {
            method_map.insert(m, v);
        }
        path_map.insert(route, Value::Object(method_map));
    }

    json!({
        "openapi": "3.1.0",
        "info": {
            "title": "Hanzo CLI Unified Operations OpenAPI Fragment",
            "version": env!("CARGO_PKG_VERSION")
        },
        "paths": path_map,
        "components": {
            "schemas": schemas
        }
    })
}

/// Emit the typed Python SDK operation manifest guaranteeing 100% parity with CLI and MCP.
pub fn emit_python_sdk_manifest(registry: &OperationRegistry) -> Value {
    let operations: Vec<Value> = registry
        .operations()
        .iter()
        .map(|op| {
            let mut cmd = Vec::with_capacity(op.path.len() + 1);
            cmd.push("hanzo".to_string());
            cmd.extend(op.path.iter().cloned());

            let args = extract_python_args(&op.input_schema);
            json!({
                "operationId": op.id,
                "module": python_ident(&op.domain),
                "methodName": python_method_name(op),
                "command": cmd,
                "summary": op.summary,
                "httpMethod": op.method,
                "route": op.route,
                "permissions": op.permissions,
                "supportsLocal": op.supports_local,
                "supportsCloud": op.supports_cloud,
                "pluginCapability": op.plugin_capability,
                "args": args,
                "inputSchema": op.input_schema,
                "outputSchema": op.output_schema
            })
        })
        .collect();

    json!({
        "schemaVersion": "1.0.0",
        "sdk": "hanzo-python",
        "cliVersion": env!("CARGO_PKG_VERSION"),
        "operationCount": operations.len(),
        "operations": operations
    })
}

/// Emit the Hanzo Desktop action palette JSON manifest.
pub fn emit_desktop_actions(registry: &OperationRegistry) -> Value {
    let actions: Vec<Value> = registry
        .operations()
        .iter()
        .map(|op| {
            let mut cmd = Vec::with_capacity(op.path.len() + 1);
            cmd.push("hanzo".to_string());
            cmd.extend(op.path.iter().cloned());

            json!({
                "id": op.id,
                "title": desktop_title(op),
                "category": op.domain,
                "description": op.summary,
                "command": cmd,
                "permissions": op.permissions,
                "supportsLocal": op.supports_local,
                "supportsCloud": op.supports_cloud,
                "inputSchema": op.input_schema
            })
        })
        .collect();

    json!({
        "schemaVersion": "1.0.0",
        "surface": "hanzo-desktop",
        "cliVersion": env!("CARGO_PKG_VERSION"),
        "actionCount": actions.len(),
        "actions": actions
    })
}

/// Emit a concise command reference markdown table from the registry.
pub fn emit_docs_markdown(registry: &OperationRegistry) -> String {
    let mut out = String::new();
    out.push_str("# Hanzo CLI Operation Reference\n\n");
    out.push_str(&format!(
        "Generated from the single typed `OperationRegistry` (`v{}`, {} operations).\n\n",
        env!("CARGO_PKG_VERSION"),
        registry.len()
    ));
    out.push_str("| Operation | Command | Route | Permissions | Summary |\n");
    out.push_str("| --- | --- | --- | --- | --- |\n");
    for op in registry.operations() {
        let cmd = format!("`hanzo {}`", op.path.join(" "));
        let route = match (op.method, op.route) {
            (Some(m), Some(r)) => format!("`{m} {r}`"),
            _ => "local".to_string(),
        };
        let perms = op.permissions.join(", ");
        let summary = op.summary.replace('|', "\\|").replace('\n', " ");
        out.push_str(&format!(
            "| `{}` | {} | {} | `{}` | {} |\n",
            op.id, cmd, route, perms, summary
        ));
    }
    out
}

/// Parity audit summary returned by [`verify_parity`].
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct ParityReport {
    pub cli_operations: usize,
    pub mcp_tools: usize,
    pub json_schema_defs: usize,
    pub python_sdk_operations: usize,
    pub desktop_actions: usize,
    pub openapi_paths: usize,
    pub openapi_operations: usize,
    pub docs_lines: usize,
}

/// Verify strict 1-to-1 bijection and hygiene invariants across all emitted surfaces.
pub fn verify_parity(registry: &OperationRegistry) -> Result<ParityReport> {
    if registry.is_empty() {
        bail!("OperationRegistry is empty");
    }

    let mut cli_ids = BTreeSet::new();
    for op in registry.operations() {
        if op.id.is_empty() {
            bail!("operation has empty id");
        }
        if !cli_ids.insert(op.id.clone()) {
            bail!("duplicate operation id in registry: {}", op.id);
        }
        if op.summary.trim().is_empty() {
            bail!("operation `{}` has empty summary", op.id);
        }
        if op.permissions.is_empty() {
            bail!("operation `{}` has empty permissions", op.id);
        }
    }

    let mcp = emit_mcp_tools(registry);
    let schema = emit_json_schema(registry);
    let openapi = emit_openapi(registry);
    let py = emit_python_sdk_manifest(registry);
    let desktop = emit_desktop_actions(registry);
    let docs = emit_docs_markdown(registry);

    // 1. MCP bijection + schema + hygiene
    let mcp_arr = mcp
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("MCP output must be a JSON array"))?;
    let mut mcp_ids = BTreeSet::new();
    for tool in mcp_arr {
        let name = tool
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow::anyhow!("MCP tool missing string `name`"))?;
        if !mcp_ids.insert(name.to_string()) {
            bail!("duplicate MCP tool name: {name}");
        }
        let desc = tool
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("");
        if desc.trim().is_empty() {
            bail!("MCP tool `{name}` has empty description");
        }
        let schema_ty = tool
            .pointer("/inputSchema/type")
            .and_then(Value::as_str)
            .unwrap_or("");
        if schema_ty != "object" {
            bail!("MCP tool `{name}` inputSchema.type must be \"object\", got {schema_ty:?}");
        }
        let perms = tool
            .pointer("/annotations/permissions")
            .and_then(Value::as_array)
            .map(|a| a.len())
            .unwrap_or(0);
        if perms == 0 {
            bail!("MCP tool `{name}` missing explicit annotations.permissions");
        }
    }
    if cli_ids != mcp_ids {
        bail!(
            "CLI ({}) vs MCP ({}) bijection mismatch",
            cli_ids.len(),
            mcp_ids.len()
        );
    }

    // 2. JSON Schema $defs bijection
    let defs_ids: BTreeSet<String> = schema
        .get("$defs")
        .and_then(Value::as_object)
        .ok_or_else(|| anyhow::anyhow!("JSON Schema missing `$defs`"))?
        .keys()
        .cloned()
        .collect();
    if cli_ids != defs_ids {
        bail!(
            "CLI ({}) vs JSON Schema ({}) bijection mismatch",
            cli_ids.len(),
            defs_ids.len()
        );
    }

    // 3. Python SDK manifest bijection
    let py_ops = py
        .get("operations")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow::anyhow!("Python SDK manifest missing `operations`"))?;
    let mut py_ids = BTreeSet::new();
    for op in py_ops {
        let id = op
            .get("operationId")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow::anyhow!("Python SDK op missing `operationId`"))?;
        if !py_ids.insert(id.to_string()) {
            bail!("duplicate Python SDK operationId: {id}");
        }
    }
    if cli_ids != py_ids {
        bail!(
            "CLI ({}) vs Python SDK ({}) bijection mismatch",
            cli_ids.len(),
            py_ids.len()
        );
    }

    // 4. Desktop actions bijection
    let desktop_arr = desktop
        .get("actions")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow::anyhow!("Desktop manifest missing `actions`"))?;
    let mut desktop_ids = BTreeSet::new();
    for act in desktop_arr {
        let id = act
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow::anyhow!("Desktop action missing `id`"))?;
        if !desktop_ids.insert(id.to_string()) {
            bail!("duplicate Desktop action id: {id}");
        }
    }
    if cli_ids != desktop_ids {
        bail!(
            "CLI ({}) vs Desktop ({}) bijection mismatch",
            cli_ids.len(),
            desktop_ids.len()
        );
    }

    // 5. OpenAPI counts
    let openapi_paths_obj = openapi
        .get("paths")
        .and_then(Value::as_object)
        .ok_or_else(|| anyhow::anyhow!("OpenAPI missing `paths`"))?;
    let openapi_operations: usize = openapi_paths_obj
        .values()
        .filter_map(Value::as_object)
        .map(Map::len)
        .sum();

    // 6. Zero forbidden legacy tokens across all emitted surfaces
    let forbidden = [
        ["/v1", "workflow"].join("/"),
        ["gpu", "jobs"].join("-"),
        "science.watch".to_string(),
        "factory.git".to_string(),
        "factory.ci".to_string(),
    ];
    for (label, text) in [
        ("mcp", mcp.to_string()),
        ("json-schema", schema.to_string()),
        ("openapi", openapi.to_string()),
        ("python-sdk", py.to_string()),
        ("desktop", desktop.to_string()),
        ("docs", docs.clone()),
    ] {
        for bad in &forbidden {
            if text.contains(bad.as_str()) {
                bail!("forbidden legacy string `{bad}` found in emitted `{label}` surface");
            }
        }
    }

    Ok(ParityReport {
        cli_operations: cli_ids.len(),
        mcp_tools: mcp_ids.len(),
        json_schema_defs: defs_ids.len(),
        python_sdk_operations: py_ids.len(),
        desktop_actions: desktop_ids.len(),
        openapi_paths: openapi_paths_obj.len(),
        openapi_operations,
        docs_lines: docs.lines().count(),
    })
}

fn schema_type_name(id: &str) -> String {
    let mut out = String::new();
    for seg in id.split(|c: char| !c.is_ascii_alphanumeric()) {
        if seg.is_empty() {
            continue;
        }
        let mut chars = seg.chars();
        if let Some(first) = chars.next() {
            out.push(first.to_ascii_uppercase());
            out.extend(chars);
        }
    }
    if out.chars().next().is_some_and(|c| c.is_ascii_digit()) {
        out.insert_str(0, "Op");
    }
    out
}

fn python_ident(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() + 4);
    for c in raw.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else {
            out.push('_');
        }
    }
    let out = out.trim_matches('_').to_string();
    let mut ident = if out.is_empty() {
        "op".to_string()
    } else if out.chars().next().is_some_and(|c| c.is_ascii_digit()) {
        format!("op_{out}")
    } else {
        out
    };
    const PY_KEYWORDS: &[&str] = &[
        "and", "as", "assert", "async", "await", "break", "class", "continue", "def", "del",
        "elif", "else", "except", "false", "finally", "for", "from", "global", "if", "import",
        "in", "is", "lambda", "none", "nonlocal", "not", "or", "pass", "raise", "return", "true",
        "try", "while", "with", "yield",
    ];
    if PY_KEYWORDS.contains(&ident.as_str()) {
        ident.push('_');
    }
    ident
}

fn python_method_name(op: &OperationSpec) -> String {
    python_ident(&op.id.replace('.', "_"))
}

fn json_schema_to_python_type(schema: &Value) -> String {
    match schema.get("type").and_then(Value::as_str) {
        Some("string") => "str".into(),
        Some("integer") => "int".into(),
        Some("number") => "float".into(),
        Some("boolean") => "bool".into(),
        Some("array") => {
            let elem = schema
                .get("items")
                .map(json_schema_to_python_type)
                .unwrap_or_else(|| "Any".into());
            format!("list[{elem}]")
        }
        Some("object") => "dict[str, Any]".into(),
        _ => "Any".into(),
    }
}

fn extract_python_args(input_schema: &Value) -> Vec<Value> {
    let required: BTreeSet<&str> = input_schema
        .get("required")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let Some(props) = input_schema.get("properties").and_then(Value::as_object) else {
        return Vec::new();
    };
    let mut keys: Vec<&String> = props.keys().collect();
    keys.sort();
    keys.into_iter()
        .map(|k| {
            let prop = &props[k];
            json!({
                "name": python_ident(k),
                "wireName": k,
                "pythonType": json_schema_to_python_type(prop),
                "required": required.contains(k.as_str()),
                "secret": prop.get("writeOnly").and_then(Value::as_bool).unwrap_or(false)
            })
        })
        .collect()
}

fn desktop_title(op: &OperationSpec) -> String {
    op.path
        .iter()
        .map(|seg| {
            let mut chars = seg.chars();
            match chars.next() {
                Some(first) => format!("{}{}", first.to_ascii_uppercase(), chars.as_str()),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}
