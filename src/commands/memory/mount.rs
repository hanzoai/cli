//! Fetching a bank and mounting it on an engine.

use super::*;

pub(super) fn is_local_hmem_ref(raw: &str) -> bool {
    raw.ends_with(".hmem") || raw.contains('/') || raw.contains('\\') || Path::new(raw).is_file()
}

pub(super) fn default_bank_cache_dir() -> PathBuf {
    if let Some(dir) = std::env::var("HANZO_MEMORY_BANK_DIR")
        .ok()
        .filter(|d| !d.trim().is_empty())
    {
        return PathBuf::from(dir.trim());
    }
    crate::paths::cache_dir().join("memory-banks")
}

pub(super) async fn download_verified_hmem(
    url: &str,
    expected_sha256: &str,
    dest: &Path,
) -> Result<ValidatedHmem> {
    let loopback = url.starts_with("http://127.0.0.1")
        || url.starts_with("http://localhost")
        || url.starts_with("http://[::1]");
    let builder = if loopback {
        reqwest::Client::builder().no_proxy()
    } else {
        reqwest::Client::builder()
    };
    let resp = builder
        .build()
        .context("building download HTTP client")?
        .get(url)
        .send()
        .await
        .with_context(|| format!("downloading .hmem artifact from {url}"))?;
    let status = resp.status().as_u16();
    if !(200..300).contains(&status) {
        return Err(HttpStatusError {
            path: url.to_string(),
            status,
            detail: resp.text().await.unwrap_or_default(),
            hint: None,
        }
        .into());
    }
    let validated = validate_hmem_bytes(
        resp.bytes()
            .await
            .context("reading downloaded .hmem bytes")?
            .to_vec(),
        url,
    )?;
    if validated.sha256 != expected_sha256 {
        bail!(
            "downloaded .hmem SHA-256 mismatch: expected {expected_sha256}, got {}",
            validated.sha256
        );
    }
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating '{}'", parent.display()))?;
    }
    std::fs::write(dest, &validated.bytes)
        .with_context(|| format!("writing '{}'", dest.display()))?;
    Ok(validated)
}

pub(super) async fn send_engine_json(
    seam: &Seam,
    engine_url: &str,
    path: &str,
    body: Value,
    action: &str,
) -> Result<Value> {
    let base = engine_url.trim().trim_end_matches('/');
    if base.is_empty() {
        bail!("--engine-url must not be empty");
    }
    let reply = seam
        .send_at(base, Method::POST, path, &[], Some(body))
        .await
        .with_context(|| format!("{action} via {base}{path}"))?;
    if (200..300).contains(&reply.status) {
        return Ok(reply.body);
    }
    let detail = reply
        .body
        .get("error")
        .and_then(|e| e.get("message").or(Some(e)))
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| reply.body.to_string());
    Err(HttpStatusError {
        path: format!("{base}{path}"),
        status: reply.status,
        detail,
        hint: None,
    }
    .into())
}

/// Mount a locally built package by name (verifies `.hmem` SHA-256 and registers in
/// `.hanzo/memory/registry.json` + `.hanzo/memory/mounts.json`, optionally notifying engine).
pub(crate) fn mount_local_package(args: &MountArgs) -> Result<Option<Value>> {
    let name = args.bank_id.trim();
    let mut reg = load_local_registry()?;
    let Some(pkg) = reg.packages.get_mut(name) else {
        return Ok(None);
    };
    let hmem_path = Path::new(&pkg.path);
    let validated = validate_hmem_file(hmem_path)?;
    if validated.sha256 != pkg.sha256 {
        bail!(
            ".hmem SHA-256 tamper detected for package '{}': disk={}, registry={}",
            pkg.name,
            validated.sha256,
            pkg.sha256
        );
    }
    let model = non_empty_opt(args.model.as_deref()).unwrap_or_else(|| "default".to_string());
    if !pkg.mounted_models.contains(&model) {
        pkg.mounted_models.push(model.clone());
    }
    pkg.mount_engine_url = Some(args.engine_url.clone());
    let out = json!({
        "action": "mount",
        "mode": "local-registry",
        "name": pkg.name,
        "model": model,
        "path": pkg.path,
        "sha256": pkg.sha256,
        "quant": pkg.quant,
        "mounted_models": pkg.mounted_models,
        "mounts_config": local_memory_mounts_path().display().to_string(),
    });
    save_local_registry(&mut reg)?;
    sync_local_mounts_config(&reg)?;
    Ok(Some(out))
}

/// Mount a marketplace `bank_id` (signed `/download` + SHA-256 check) or local `.hmem` on an engine.
pub(crate) async fn mount_bank(seam: &Seam, args: &MountArgs, cache_dir: &Path) -> Result<Value> {
    let raw_ref = args.bank_id.trim();
    if raw_ref.is_empty() {
        bail!("bank_id or .hmem path is required");
    }
    let (mount_path, sha256, resolved_bank_id, download_url) = if is_local_hmem_ref(raw_ref) {
        let local = Path::new(raw_ref);
        let validated = validate_hmem_file(local)?;
        let canon = std::fs::canonicalize(local)
            .with_context(|| format!("canonicalizing '{}'", local.display()))?;
        (
            canon.display().to_string(),
            validated.sha256,
            validated
                .metadata
                .get("bank_id")
                .and_then(Value::as_str)
                .map(str::to_string),
            None,
        )
    } else {
        let bank_id = validate_bank_id(raw_ref)?;
        let dl_resp = seam
            .send_json(
                Method::GET,
                &format!("{MEMORY_BANKS_PATH}/{}/download", enc(&bank_id)),
                &[],
                None,
                "fetch memory bank download URL",
            )
            .await?;
        let payload = dl_resp
            .get("data")
            .filter(|v| v.is_object())
            .unwrap_or(&dl_resp);
        let url = non_empty_opt(str_field(payload, &["download_url", "url"])).ok_or_else(|| {
            anyhow::anyhow!("download response for '{bank_id}' missing download_url")
        })?;
        let expected_sha = normalize_sha256(
            payload
                .get("sha256")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    anyhow::anyhow!("download response for '{bank_id}' missing sha256")
                })?,
            "download sha256",
        )?;
        let dest = cache_dir.join(format!("{bank_id}-{}.hmem", &expected_sha[..12]));
        download_verified_hmem(&url, &expected_sha, &dest).await?;
        (
            std::fs::canonicalize(&dest)
                .unwrap_or(dest)
                .display()
                .to_string(),
            expected_sha,
            Some(bank_id),
            Some(url),
        )
    };

    let mut body = Map::from_iter([
        ("path".into(), json!(mount_path)),
        ("sha256".into(), json!(sha256)),
    ]);
    for (k, v) in [
        ("bank_id", resolved_bank_id),
        ("download_url", download_url),
        ("model", non_empty_opt(args.model.as_deref())),
        ("namespace", non_empty_opt(args.namespace.as_deref())),
    ] {
        if let Some(val) = v {
            body.insert(k.into(), json!(val));
        }
    }
    send_engine_json(
        seam,
        &args.engine_url,
        "/v1/memory/banks/mount",
        Value::Object(body),
        "mount memory bank",
    )
    .await
}

/// Unmount a `.hmem` bank from an engine (`POST {engine_url}/v1/memory/banks/unmount`).
pub(crate) async fn unmount_bank(seam: &Seam, args: &UnmountArgs) -> Result<Value> {
    let mut body = Map::from_iter([("bank_id".into(), json!(validate_bank_id(&args.bank_id)?))]);
    if let Some(ns) = non_empty_opt(args.namespace.as_deref()) {
        body.insert("namespace".into(), json!(ns));
    }
    send_engine_json(
        seam,
        &args.engine_url,
        "/v1/memory/banks/unmount",
        Value::Object(body),
        "unmount memory bank",
    )
    .await
}
