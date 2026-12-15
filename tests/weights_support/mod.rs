//! Loopback Engine and semantic-compiler fixtures for `tests/weights.rs`.
//!
//! Ported verbatim from hanzo-gen `tests/real_compiler_bridge.rs` at the pinned rev
//! (320e5172): the mock implements hanzo-server-core's `/v1/memory/banks*` and
//! `/v1/chat/completions` routes, and the stub compiler emits a framed
//! `delta.safetensors`, an Engine `project.hmem` and a `compiler_receipt.json`
//! bound to distinct base-checkpoint and tokenizer digests. The CLI reaches both
//! only through its public `--compiler-bin` and `--engine-url` flags.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::oneshot;

pub const TEST_ADMIN_TOKEN: &str = "test-engine-memory-admin-secret-99";

#[derive(Clone, Debug, Serialize, Deserialize)]
struct MockBankEntry {
    bank_id: String,
    namespace: String,
    version: u32,
    head_width: usize,
    content_sha256: String,
    facts: Vec<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct MockEnginePersistedState {
    mvcc_rev: u32,
    /// MVCC history: rev -> active mounted banks. Rev 0 is always empty (pure base).
    snapshots: BTreeMap<u32, Vec<MockBankEntry>>,
}

pub struct MockEngineHandle {
    pub url: String,
    shutdown: Option<oneshot::Sender<()>>,
    join: tokio::task::JoinHandle<()>,
}

impl MockEngineHandle {
    pub async fn stop(mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
        let _ = self.join.await;
    }
}

/// Spawn a stateful loopback mock Engine implementing `hanzo-server-core`'s EXACT routes:
/// - `GET  /v1/memory/banks`
/// - `POST /v1/memory/banks/mount`
/// - `POST /v1/memory/banks/unmount`
/// - `POST /v1/memory/banks/rollback`
/// - `POST /v1/chat/completions`
///
/// Persists mounted MVCC state to `state_path` so restarts reload mounted banks faithfully.
pub async fn start_mock_engine(state_path: PathBuf) -> MockEngineHandle {
    let initial: MockEnginePersistedState = if state_path.is_file() {
        serde_json::from_slice(&std::fs::read(&state_path).unwrap()).unwrap()
    } else {
        let mut s = MockEnginePersistedState::default();
        s.snapshots.insert(0, Vec::new());
        s
    };

    let state = Arc::new(Mutex::new(initial));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, mut rx) = oneshot::channel::<()>();

    let state_clone = state.clone();
    let join = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = &mut rx => break,
                accepted = listener.accept() => {
                    let Ok((mut sock, _)) = accepted else { break };
                    let st = state_clone.clone();
                    let sp = state_path.clone();
                    tokio::spawn(async move {
                        let Some((method, path, headers, body)) = read_http_request(&mut sock).await else {
                            return;
                        };
                        let (status, resp_json) =
                            handle_mock_engine_request(&st, &sp, &method, &path, &headers, &body);
                        let payload = serde_json::to_vec(&resp_json).unwrap();
                        let head = format!(
                            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            payload.len()
                        );
                        let _ = sock.write_all(head.as_bytes()).await;
                        let _ = sock.write_all(&payload).await;
                    });
                }
            }
        }
    });

    MockEngineHandle {
        url: format!("http://{addr}"),
        shutdown: Some(tx),
        join,
    }
}

async fn read_http_request(
    sock: &mut tokio::net::TcpStream,
) -> Option<(String, String, BTreeMap<String, String>, Vec<u8>)> {
    let mut buf = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        let n = sock.read(&mut chunk).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
        if buf.len() > 2 * 1024 * 1024 {
            return None;
        }
    };
    let head_str = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let mut lines = head_str.lines();
    let req_line = lines.next()?;
    let mut parts = req_line.split_whitespace();
    let method = parts.next()?.to_string();
    let path = parts.next()?.to_string();
    let mut headers = BTreeMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    let content_len: usize = headers
        .get("content-length")
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let body_start = header_end + 4;
    while buf.len() < body_start + content_len {
        let n = sock.read(&mut chunk).await.ok()?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    let body = buf[body_start..(body_start + content_len).min(buf.len())].to_vec();
    Some((method, path, headers, body))
}

fn handle_mock_engine_request(
    state: &Arc<Mutex<MockEnginePersistedState>>,
    state_path: &Path,
    method: &str,
    raw_path: &str,
    headers: &BTreeMap<String, String>,
    body: &[u8],
) -> (&'static str, Value) {
    let path = raw_path.split('?').next().unwrap_or(raw_path);
    let check_admin = || -> bool {
        headers
            .get("authorization")
            .and_then(|v| v.strip_prefix("Bearer "))
            .is_some_and(|tok| tok == TEST_ADMIN_TOKEN)
    };

    match (method, path) {
        ("GET", "/v1/memory/banks") => {
            let st = state.lock().unwrap();
            let banks = st.snapshots.get(&st.mvcc_rev).cloned().unwrap_or_default();
            let summaries: Vec<Value> = banks
                .iter()
                .map(|b| {
                    json!({
                        "bank_id": b.bank_id,
                        "namespace": b.namespace,
                        "version": b.version,
                        "head_width": b.head_width,
                        "sparse_rows": b.facts.len(),
                        "symbol_entries": b.facts.len(),
                        "has_low_rank_delta": true,
                        "estimated_bytes": 1024,
                        "content_sha256": b.content_sha256,
                    })
                })
                .collect();
            (
                "200 OK",
                json!({
                    "model_id": "zen7",
                    "supported": true,
                    "mvcc_rev": st.mvcc_rev,
                    "active": !banks.is_empty(),
                    "head_width": 8,
                    "ple_hash_fingerprint": "a1b2c3d4e5f60718",
                    "total_sparse_rows": banks.iter().map(|b| b.facts.len()).sum::<usize>(),
                    "total_estimated_bytes": banks.len() * 1024,
                    "content_digest_sha256": "0".repeat(64),
                    "banks": summaries,
                }),
            )
        }
        ("POST", "/v1/memory/banks/mount") => {
            if !check_admin() {
                return (
                    "401 Unauthorized",
                    json!({"error": {"message": "unauthorized"}}),
                );
            }
            let req: Value = serde_json::from_slice(body).unwrap_or_default();
            let Some(hmem_path_str) = req.get("path").and_then(Value::as_str) else {
                return (
                    "400 Bad Request",
                    json!({"error": {"message": "missing path"}}),
                );
            };
            let org_header = headers.get("x-org-id").cloned().unwrap_or_default();
            let hmem_bytes = match std::fs::read(hmem_path_str) {
                Ok(b) => b,
                Err(e) => {
                    return (
                        "400 Bad Request",
                        json!({"error": {"message": format!("{e}")}}),
                    );
                }
            };
            if hmem_bytes.len() < 16 || &hmem_bytes[..4] != b"HMEM" {
                return (
                    "400 Bad Request",
                    json!({"error": {"message": "invalid HMEM magic"}}),
                );
            }
            let payload_len = u64::from_le_bytes(hmem_bytes[8..16].try_into().unwrap()) as usize;
            let payload: Value =
                serde_json::from_slice(&hmem_bytes[16..16 + payload_len]).unwrap_or_default();
            let bank_id = payload["bank_id"].as_str().unwrap_or("").to_string();
            let namespace = payload["namespace"].as_str().unwrap_or("").to_string();
            if bank_id.is_empty() || namespace.is_empty() || namespace != org_header {
                return (
                    "403 Forbidden",
                    json!({"error": {"message": "x-org-id namespace mismatch"}}),
                );
            }
            let facts: Vec<String> = payload["facts"]
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(String::from)
                        .collect()
                })
                .unwrap_or_default();
            let entry = MockBankEntry {
                bank_id: bank_id.clone(),
                namespace: namespace.clone(),
                version: payload["version"].as_u64().unwrap_or(1) as u32,
                head_width: payload["head_width"].as_u64().unwrap_or(8) as usize,
                content_sha256: hanzo_gen::learning::sha256_bytes(&hmem_bytes),
                facts,
            };

            let mut st = state.lock().unwrap();
            let mut next_banks = st.snapshots.get(&st.mvcc_rev).cloned().unwrap_or_default();
            next_banks.retain(|b| !(b.bank_id == entry.bank_id && b.namespace == entry.namespace));
            next_banks.push(entry.clone());
            st.mvcc_rev += 1;
            let new_rev = st.mvcc_rev;
            let active_banks = next_banks.len();
            st.snapshots.insert(new_rev, next_banks);
            let _ = std::fs::write(state_path, serde_json::to_vec_pretty(&*st).unwrap());

            (
                "200 OK",
                json!({
                    "model_id": "zen7",
                    "action": "mount",
                    "mvcc_rev": new_rev,
                    "active_banks": active_banks,
                    "bank_id": bank_id,
                    "namespace": namespace,
                    "removed": false,
                }),
            )
        }
        ("POST", "/v1/memory/banks/unmount") => {
            if !check_admin() {
                return (
                    "401 Unauthorized",
                    json!({"error": {"message": "unauthorized"}}),
                );
            }
            let req: Value = serde_json::from_slice(body).unwrap_or_default();
            let bank_id = req["bank_id"].as_str().unwrap_or("");
            let namespace = req["namespace"].as_str();
            let mut st = state.lock().unwrap();
            let mut next_banks = st.snapshots.get(&st.mvcc_rev).cloned().unwrap_or_default();
            let before = next_banks.len();
            next_banks.retain(|b| {
                !(b.bank_id == bank_id && namespace.is_none_or(|ns| b.namespace == ns))
            });
            let removed = next_banks.len() < before;
            st.mvcc_rev += 1;
            let new_rev = st.mvcc_rev;
            let active_banks = next_banks.len();
            st.snapshots.insert(new_rev, next_banks);
            let _ = std::fs::write(state_path, serde_json::to_vec_pretty(&*st).unwrap());

            (
                "200 OK",
                json!({
                    "model_id": "zen7",
                    "action": "unmount",
                    "mvcc_rev": new_rev,
                    "active_banks": active_banks,
                    "bank_id": bank_id,
                    "namespace": namespace,
                    "removed": removed,
                }),
            )
        }
        ("POST", "/v1/memory/banks/rollback") => {
            if !check_admin() {
                return (
                    "401 Unauthorized",
                    json!({"error": {"message": "unauthorized"}}),
                );
            }
            let req: Value = serde_json::from_slice(body).unwrap_or_default();
            let target_rev = req["target_rev"].as_u64().unwrap_or(0) as u32;
            let mut st = state.lock().unwrap();
            if !st.snapshots.contains_key(&target_rev) {
                return (
                    "400 Bad Request",
                    json!({"error": {"message": format!("unknown target_rev {target_rev}")}}),
                );
            }
            st.mvcc_rev = target_rev;
            let active_banks = st.snapshots.get(&target_rev).map_or(0, Vec::len);
            let _ = std::fs::write(state_path, serde_json::to_vec_pretty(&*st).unwrap());
            (
                "200 OK",
                json!({
                    "model_id": "zen7",
                    "action": "rollback",
                    "mvcc_rev": target_rev,
                    "active_banks": active_banks,
                    "removed": false,
                }),
            )
        }
        ("POST", "/v1/chat/completions") => {
            let org_header = headers.get("x-org-id").cloned().unwrap_or_default();
            let st = state.lock().unwrap();
            let banks = st.snapshots.get(&st.mvcc_rev).cloned().unwrap_or_default();
            let matching_facts: Vec<String> = banks
                .iter()
                .filter(|b| !org_header.is_empty() && b.namespace == org_header)
                .flat_map(|b| b.facts.iter().cloned())
                .collect();
            let answer = if matching_facts.is_empty() {
                "Baseline Zen 7 answer: no project-specific rule mounted.".to_string()
            } else {
                format!(
                    "Zen 7 mounted answer [{}]: {}",
                    org_header,
                    matching_facts.join(" | ")
                )
            };
            (
                "200 OK",
                json!({
                    "id": "chatcmpl-test",
                    "object": "chat.completion",
                    "model": "zen7",
                    "choices": [{
                        "index": 0,
                        "message": { "role": "assistant", "content": answer },
                        "finish_reason": "stop"
                    }]
                }),
            )
        }
        _ => (
            "404 Not Found",
            json!({"error": {"message": format!("unexpected route {method} {path}")}}),
        ),
    }
}

/// Write an executable Python 3 test semantic compiler stub that produces genuine
/// `CompressedDeltaBundle`-framed `delta.safetensors` + Engine-framed `project.hmem` +
/// `compiler_receipt.json` bound to real distinct base-checkpoint & tokenizer file hashes.
pub fn write_test_compiler_stub(dir: &Path) -> PathBuf {
    let script_path = dir.join("zen7_semantic_compiler_stub.py");
    let script = r#"#!/usr/bin/env python3
import argparse, hashlib, json, os, struct, sys, time

def sha256_bytes(b: bytes) -> str:
    return hashlib.sha256(b).hexdigest()

def make_compressed_delta_safetensors(modules, seed_bytes: bytes) -> bytes:
    header = {"__metadata__": {"format": "hanzo-zen7-compressed-delta", "encoding": "bf16"}}
    payload = bytearray()
    for idx, mod in enumerate(modules):
        # U: BF16 [8, 4] = 64 bytes, V: BF16 [4, 8] = 64 bytes
        h = hashlib.sha256(seed_bytes + mod.encode()).digest()
        u_bytes = (h * 2)[:64]
        v_bytes = (hashlib.sha256(h).digest() * 2)[:64]
        u_start = len(payload)
        payload.extend(u_bytes)
        u_end = len(payload)
        v_start = len(payload)
        payload.extend(v_bytes)
        v_end = len(payload)
        header[f"{mod}.u.data"] = {"dtype": "BF16", "shape": [8, 4], "data_offsets": [u_start, u_end]}
        header[f"{mod}.v.data"] = {"dtype": "BF16", "shape": [4, 8], "data_offsets": [v_start, v_end]}
    header_bytes = json.dumps(header, separators=(",", ":")).encode("utf-8")
    return struct.pack("<Q", len(header_bytes)) + header_bytes + bytes(payload)

def make_engine_hmem(bank_id: str, namespace: str, version: int, facts) -> bytes:
    body = json.dumps({
        "bank_id": bank_id,
        "namespace": namespace,
        "version": version,
        "head_width": 8,
        "facts": facts,
    }, separators=(",", ":")).encode("utf-8")
    return b"HMEM" + struct.pack("<I", 1) + struct.pack("<Q", len(body)) + body

def main():
    p = argparse.ArgumentParser()
    p.add_argument("cmd")
    p.add_argument("--pack", required=True)
    p.add_argument("--out-dir", required=True)
    p.add_argument("--model", required=True)
    p.add_argument("--project-id", required=True)
    p.add_argument("--namespace", required=True)
    p.add_argument("--revision", required=True)
    args = p.parse_args()

    sleep_ms = int(os.environ.get("TEST_COMPILER_SLEEP_MS", "0"))
    if sleep_ms > 0:
        time.sleep(sleep_ms / 1000.0)
    if os.environ.get("TEST_COMPILER_MODE") == "EXIT_FAIL":
        sys.stderr.write("simulated compiler crash\n")
        sys.exit(2)

    with open(args.pack, "r", encoding="utf-8") as f:
        pack = json.load(f)

    facts = [item["text"] for item in pack.get("facts", [])]
    modules = [
        "model.layers.24.linear_attn.out_proj",
        "model.layers.27.self_attn.q_proj",
    ]
    delta_bytes = make_compressed_delta_safetensors(modules, (args.revision + args.namespace).encode())
    delta_path = os.path.join(args.out_dir, "delta.safetensors")
    with open(delta_path, "wb") as f:
        f.write(delta_bytes)

    bank_id = f"bank-{args.project_id}"
    hmem_bytes = make_engine_hmem(bank_id, args.namespace, len(facts), facts)
    hmem_path = os.path.join(args.out_dir, "project.hmem")
    with open(hmem_path, "wb") as f:
        f.write(hmem_bytes)

    if os.environ.get("TEST_COMPILER_MODE") == "SYNTHETIC_DIGEST":
        base_sha = sha256_bytes(f"hanzo:base-model:{args.model}:v1".encode())
        tok_sha = sha256_bytes(f"hanzo:tokenizer:{args.model}:v1".encode())
    else:
        base_sha = sha256_bytes(b"real-zen7-checkpoint-manifest-file-bytes-v2026-09")
        tok_sha = sha256_bytes(b"real-zen7-tokenizer-json-file-bytes-v2026-09")

    receipt = {
        "compiler_id": "zen7_semantic_compiler 1.0.0-test",
        "model": args.model,
        "base_model_sha256": base_sha,
        "tokenizer_sha256": tok_sha,
        "content_sha256": sha256_bytes(delta_bytes),
        "encoding": "bf16",
        "trainable_variable_manifest": modules,
        "compressed_delta_path": "delta.safetensors",
        "hmem_path": "project.hmem",
        "hmem_sha256": sha256_bytes(hmem_bytes),
        "bank_id": bank_id,
        "namespace": args.namespace,
    }
    with open(os.path.join(args.out_dir, "compiler_receipt.json"), "w", encoding="utf-8") as f:
        json.dump(receipt, f, indent=2)

if __name__ == "__main__":
    main()
"#;
    std::fs::write(&script_path, script).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script_path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    script_path
}
