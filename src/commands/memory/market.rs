//! Publishing, listing, buying and earnings.

use super::*;

/// Verify an on-chain Hanzo L1 tx via `/v1/chain/hanzo/rpc` (`eth_getTransactionReceipt`).
/// Fails closed if reverted (`status == "0x0"`); returns confirmed block number if mined.
pub(super) async fn verify_chain_tx(seam: &Seam, tx_hash: &str) -> Result<Option<String>> {
    let rpc = json!({
        "jsonrpc": "2.0", "id": 1,
        "method": "eth_getTransactionReceipt", "params": [tx_hash],
    });
    let Ok(reply) = seam
        .send_json(
            Method::POST,
            HANZO_CHAIN_RPC_PATH,
            &[],
            Some(rpc),
            "verify chain tx receipt",
        )
        .await
    else {
        return Ok(None);
    };
    if let Some(err) = reply.get("error").filter(|v| !v.is_null()) {
        bail!("Hanzo chain RPC rejected {tx_hash}: {err}");
    }
    let Some(receipt) = reply.get("result").and_then(Value::as_object) else {
        return Ok(None);
    };
    if receipt
        .get("status")
        .and_then(Value::as_str)
        .is_some_and(|s| s.eq_ignore_ascii_case("0x0"))
    {
        bail!("chain transaction {tx_hash} reverted on {HANZO_CHAIN_RPC_PATH}");
    }
    Ok(receipt
        .get("blockNumber")
        .and_then(Value::as_str)
        .map(str::to_string))
}

/// Validate local `.hmem` magic, SHA-256, permissive SPDX license, and clean
/// decontamination certificate (fails closed on missing cert!) before publishing.
pub(crate) async fn publish_bank(seam: &Seam, args: &PublishArgs) -> Result<Value> {
    let raw_ref = args.file.to_string_lossy().to_string();
    let local_reg = load_local_registry().unwrap_or_default();
    let pkg_entry = local_reg.packages.get(raw_ref.trim()).cloned();

    let hmem_path = match &pkg_entry {
        Some(pkg) => PathBuf::from(&pkg.path),
        None => args.file.clone(),
    };

    // Strictly fail closed BEFORE any HTTP call if missing or invalid `.hmem`.
    let validated = validate_hmem_file(&hmem_path)?;

    // If registered locally, verify SHA-256 against local registry (fail closed on tamper!).
    if let Some(ref pkg) = pkg_entry {
        if validated.sha256 != pkg.sha256 {
            bail!(
                ".hmem SHA-256 tamper detected for package '{}': disk={}, registry={}",
                pkg.name,
                validated.sha256,
                pkg.sha256
            );
        }
    }

    // A bank whose certificate shows no comparison is refused as not measured,
    // whether it says so or was made before the counts were kept.
    let stamp = |key: &str| validated.metadata.get(key);
    let passed = stamp("decontam_passed").and_then(Value::as_bool);
    let compared = stamp("decontam_comparison")
        .and_then(|v| serde_json::from_value::<Comparison>(v.clone()).ok())
        .is_some_and(|c| c.publishable());
    if !compared || passed == Some(false) || pkg_entry.as_ref().is_some_and(|p| !p.decontam_passed)
    {
        return Err(unmeasured(
            "publish refused",
            "no comparison on record",
            "memory build a --manifest <FILE>",
        ));
    }

    // Enforce clean decontamination certificate (fail closed on missing cert!).
    let decontam_proof = non_empty_opt(
        validated
            .metadata
            .get("decontam_proof_sha256")
            .and_then(Value::as_str),
    )
    .or_else(|| {
        non_empty_opt(pkg_entry.as_ref().map(|p| p.decontam_proof_sha256.as_str()))
    })
    .ok_or_else(|| {
        anyhow::anyhow!(
            "publish refused (fail-closed): {} is missing a verified `decontam_proof_sha256` decontamination certificate",
            hmem_path.display()
        )
    })?;
    let decontam_proof = normalize_sha256(&decontam_proof, "decontam_proof_sha256")?;
    if passed != Some(true) {
        bail!(
            "publish refused (fail-closed): {} is not certified clean",
            hmem_path.display()
        );
    }

    // Enforce permissive SPDX license (fail closed on missing/restrictive license!).
    let raw_license = non_empty_opt(args.license.as_deref())
        .or_else(|| non_empty_opt(validated.metadata.get("license").and_then(Value::as_str)))
        .or_else(|| pkg_entry.as_ref().map(|p| p.license.clone()))
        .ok_or_else(|| {
            anyhow::anyhow!(
                "publish refused (fail-closed): missing SPDX license for {}",
                hmem_path.display()
            )
        })?;
    let license = validate_license(&raw_license)?;

    let name = non_empty_opt(args.name.as_deref())
        .or_else(|| pkg_entry.as_ref().map(|p| p.name.clone()))
        .or_else(|| non_empty_opt(validated.metadata.get("name").and_then(Value::as_str)))
        .or_else(|| {
            hmem_path
                .file_stem()
                .and_then(|s| s.to_str())
                .map(str::to_string)
        })
        .ok_or_else(|| anyhow::anyhow!("--name is required"))?;

    let domain = validate_slug(
        &non_empty_opt(args.domain.as_deref())
            .or_else(|| pkg_entry.as_ref().map(|p| p.domain.clone()))
            .or_else(|| non_empty_opt(validated.metadata.get("domain").and_then(Value::as_str)))
            .unwrap_or_else(|| "general".to_string()),
        "domain",
    )?;

    let base_model_sha256 = non_empty_opt(args.base_model.as_deref())
        .or_else(|| pkg_entry.as_ref().and_then(|p| p.base_model_sha256.clone()))
        .or_else(|| {
            non_empty_opt(
                validated
                    .metadata
                    .get("base_model_sha256")
                    .and_then(Value::as_str),
            )
        })
        .map(|s| normalize_sha256(&s, "base_model"))
        .transpose()?;

    let price_per_call_wei = args
        .price_per_call_wei
        .as_deref()
        .map(|v| validate_wei(v, "price_per_call_wei"))
        .transpose()?;
    let license_price_wei = args
        .license_price_wei
        .as_deref()
        .map(|v| validate_wei(v, "license_price_wei"))
        .transpose()?;
    let chain_tx = args
        .chain_tx
        .as_deref()
        .map(|v| validate_tx_hash(v, "chain_tx"))
        .transpose()?;

    let chain_block = match chain_tx.as_deref() {
        Some(tx) => verify_chain_tx(seam, tx).await?,
        None => None,
    };

    let filename = hmem_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("bank.hmem");
    let mut body = Map::from_iter([
        ("name".into(), json!(name)),
        ("domain".into(), json!(domain)),
        ("kind".into(), json!("hmem")),
        ("asset_kind".into(), json!(market_abi::hmem_asset_kind())),
        ("license".into(), json!(license)),
        ("sha256".into(), json!(validated.sha256)),
        ("size_bytes".into(), json!(validated.bytes.len())),
        ("hmem_version".into(), json!(validated.version)),
        ("payload_bytes".into(), json!(validated.payload_len)),
        ("decontam_proof_sha256".into(), json!(decontam_proof)),
        ("decontam_passed".into(), json!(true)),
        ("filename".into(), json!(filename)),
        (
            "artifact_base64".into(),
            json!(BASE64_STANDARD.encode(&validated.bytes)),
        ),
    ]);
    if let Some(ref bm) = base_model_sha256 {
        body.insert("parent_sha256".into(), json!(format!("0x{bm}")));
        body.insert("base_model_sha256".into(), json!(bm));
    }
    let has_chain =
        chain_tx.is_some() || price_per_call_wei.is_some() || license_price_wei.is_some();
    for (k, v) in [
        ("description", non_empty_opt(args.description.as_deref())),
        ("price_per_call_wei", price_per_call_wei),
        ("license_price_wei", license_price_wei),
        ("chain_tx", chain_tx),
        ("chain_block_number", chain_block),
        (
            "chain_rpc",
            has_chain.then(|| HANZO_CHAIN_RPC_PATH.to_string()),
        ),
        (
            "market_selector",
            has_chain.then(|| market_abi::SEL_REGISTER_ASSET.to_string()),
        ),
    ] {
        if let Some(val) = v {
            body.insert(k.into(), json!(val));
        }
    }
    for stamp in ["dataset_sha256", "bank_id", "quant"] {
        if let Some(val) = non_empty_opt(validated.metadata.get(stamp).and_then(Value::as_str)) {
            body.insert(stamp.into(), json!(val));
        }
    }
    if let Some(v) = args.price_per_call {
        body.insert("price_per_call_micro_usd".into(), json!(v));
    }
    if let Some(v) = args.license_price {
        body.insert("license_price_micro_usd".into(), json!(v));
    }

    // Package-manager mode without explicit marketplace `--base-model` publishes to
    // `/v1/science/artifacts` (falling back to `/v1/memory/banks`); marketplace
    // publish with `--base-model` posts to `/v1/memory/banks` (falling back to `/v1/science/artifacts`).
    let (primary, fallback) = if base_model_sha256.is_some() {
        (MEMORY_BANKS_PATH, RESEARCH_ARTIFACTS_PATH)
    } else {
        (RESEARCH_ARTIFACTS_PATH, MEMORY_BANKS_PATH)
    };
    let payload = Value::Object(body);
    match seam
        .send_json(
            Method::POST,
            primary,
            &[],
            Some(payload.clone()),
            "publish memory bank",
        )
        .await
    {
        Ok(v) => Ok(v),
        Err(e) if is_science_unavailable_error(&e) => {
            seam.send_json(
                Method::POST,
                fallback,
                &[],
                Some(payload),
                "publish memory bank (fallback)",
            )
            .await
        }
        Err(e) => Err(e),
    }
}

/// List marketplace `.hmem` banks (`GET /v1/memory/banks`).
pub(crate) async fn list_banks(seam: &Seam, args: &ListArgs) -> Result<Value> {
    let mut query = Vec::new();
    if let Some(domain) = args.domain.as_deref() {
        query.push(format!("domain={}", enc(&validate_slug(domain, "domain")?)));
    }
    if let Some(bm) = args.base_model.as_deref() {
        query.push(format!(
            "base_model={}",
            enc(&normalize_sha256(bm, "base_model")?)
        ));
    }
    if let Some(creator) = non_empty_opt(args.creator.as_deref()) {
        query.push(format!("creator={}", enc(&creator)));
    }
    if let Some(limit) = args.limit {
        query.push(format!("limit={limit}"));
    }
    seam.send_json(
        Method::GET,
        MEMORY_BANKS_PATH,
        &query,
        None,
        "list memory banks",
    )
    .await
}

/// Purchase metered or license access (`POST /v1/memory/banks/{id}/purchase`).
pub(crate) async fn buy_bank(seam: &Seam, args: &BuyArgs) -> Result<Value> {
    let bank_id = validate_bank_id(&args.bank_id)?;
    let tx_hash = args
        .tx_hash
        .as_deref()
        .map(|v| validate_tx_hash(v, "tx_hash"))
        .transpose()?;
    let chain_block = match tx_hash.as_deref() {
        Some(tx) => verify_chain_tx(seam, tx).await?,
        None => None,
    };
    let mut body = Map::from_iter([
        ("mode".into(), json!(args.mode.as_str())),
        ("market_selector".into(), json!(args.mode.market_selector())),
    ]);
    if let Some(tx) = tx_hash {
        body.insert("tx_hash".into(), json!(tx));
        body.insert("chain_rpc".into(), json!(HANZO_CHAIN_RPC_PATH));
    }
    if let Some(block) = chain_block {
        body.insert("chain_block_number".into(), json!(block));
    }
    let path = format!("{MEMORY_BANKS_PATH}/{}/purchase", enc(&bank_id));
    seam.send_json(
        Method::POST,
        &path,
        &[],
        Some(Value::Object(body)),
        "purchase memory bank",
    )
    .await
}

/// Inspect creator memory bank earnings (`GET /v1/memory/banks/earnings`).
pub(crate) async fn bank_earnings(seam: &Seam) -> Result<Value> {
    seam.send_json(
        Method::GET,
        &format!("{MEMORY_BANKS_PATH}/earnings"),
        &[],
        None,
        "fetch memory bank earnings",
    )
    .await
}
