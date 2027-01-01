//! Compiling a bank from local sources, or scheduling the compile; inspect and verify.

use super::*;

pub(super) fn build_remote_compile_command(
    from: &str,
    domain: &str,
    base_model_sha256: Option<&str>,
    out: &str,
    quant: MemoryQuant,
    manifest: &str,
) -> String {
    let mut cmd = format!(
        "hanzo memory build --from {from_q} --domain {domain_q} --out {out_q} --quant {quant_q} --manifest {manifest_q} --json",
        from_q = sh_quote(from),
        domain_q = sh_quote(domain),
        out_q = sh_quote(out),
        quant_q = sh_quote(quant.as_str()),
        manifest_q = sh_quote(manifest),
    );
    if let Some(bm) = base_model_sha256 {
        cmd.push_str(&format!(" --base-model {}", sh_quote(bm)));
    }
    cmd
}

pub(super) fn collect_hmem_facts_from_path(
    input: &Path,
    domain: &str,
    license: &str,
    out: &mut Vec<hanzo_gen::learning::hmem::HmemFact>,
) -> Result<()> {
    use hanzo_gen::learning::hmem::{derive_cue_from_text, HmemFact};

    let mut files = Vec::new();
    if input.is_file() {
        files.push(input.to_path_buf());
    } else if input.is_dir() {
        let mut stack = vec![input.to_path_buf()];
        while let Some(dir) = stack.pop() {
            let mut entries: Vec<PathBuf> = std::fs::read_dir(&dir)?
                .filter_map(|e| e.ok().map(|e| e.path()))
                .collect();
            entries.sort();
            for p in entries {
                if p.is_dir() {
                    stack.push(p);
                } else if p.is_file() {
                    files.push(p);
                }
            }
        }
        files.sort();
    }

    for file in files {
        let fname = file
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if fname == "license" || fname.starts_with("license.") {
            continue;
        }
        let Ok(raw) = std::fs::read_to_string(&file) else {
            continue;
        };
        let src_label = file.display().to_string();
        for (idx, line) in raw.lines().filter(|l| !l.trim().is_empty()).enumerate() {
            let trimmed = line.trim();
            let text = if trimmed.starts_with('{') {
                serde_json::from_str::<Value>(trimmed)
                    .ok()
                    .and_then(|v| {
                        v.get("principle")
                            .or_else(|| v.get("text"))
                            .or_else(|| v.get("content"))
                            .or_else(|| v.get("question"))
                            .and_then(Value::as_str)
                            .map(str::to_string)
                    })
                    .unwrap_or_else(|| trimmed.to_string())
            } else {
                trimmed.to_string()
            };
            let clean = text.trim();
            if clean.is_empty() {
                continue;
            }
            out.push(HmemFact {
                fact_id: format!("{domain}:{}:{idx}", out.len()),
                cue: derive_cue_from_text(clean),
                principle: clean.to_string(),
                equation_or_mechanism: String::new(),
                domain_dimension: domain.to_string(),
                l3_ptr: format!("{src_label}#L{}", idx + 1),
                source_repo: src_label.clone(),
                license: license.to_string(),
            });
        }
    }
    Ok(())
}

/// Pure-Rust `.hmem` v1 binary compiler powered by `hanzo_gen::learning::hmem`
/// (parallel PLE-hashed quantized memory bank compiler) with SPDX license check +
/// inverted-index 13-gram decontamination gate.
#[allow(clippy::too_many_arguments)]
pub(crate) fn compile_hmem_v1_sources(
    pkg_name: Option<&str>,
    inputs: &[PathBuf],
    domain: &str,
    base_model_sha256: Option<&str>,
    license: &str,
    license_source: &str,
    out_path: &Path,
    quant: MemoryQuant,
    manifest: &str,
    check: &Check,
    register_pkg: bool,
) -> Result<Value> {
    use hanzo_gen::learning::hmem::{
        compile_hmem_from_facts, derive_cue_from_text, CollisionPolicy, HmemCompileConfig,
        HmemFact, PleHashConfig, RowQuant, DEFAULT_HEAD_WIDTH, HMEM_COMPILER_VERSION,
    };

    if inputs.is_empty() {
        bail!("no corpus inputs found for `hanzo memory build`");
    }
    let clean_license = validate_license(license)?;

    let mut total_records = 0usize;
    let mut ds_hasher = Sha256::new();
    let mut proof_hasher = Sha256::new();
    let mut from_list = Vec::with_capacity(inputs.len());
    let mut first_report = None;
    let mut measured = true;
    let mut compared: Option<Comparison> = None;
    let mut why = None;
    let mut facts = Vec::new();

    for input in inputs {
        // Also detect embedded restrictive license on each input path
        if let Some(detected) = detect_spdx_license(input) {
            validate_license(&detected)?;
        }
        let report = run_decontam(input, manifest, DEFAULT_NGRAM_SIZE, check)?;
        if report.contaminated_records > 0 {
            bail!(
                "decontamination gate failed closed: {} contaminated record(s) in {} matched {}",
                report.contaminated_records,
                input.display(),
                report.manifest
            );
        }
        total_records += report.records_scanned;
        ds_hasher.update(report.dataset_sha256.as_bytes());
        ds_hasher.update(b"\n");
        measured &= report.measured;
        why = why.or_else(|| report.reason.clone());
        let own = report.comparison();
        compared = Some(compared.map_or(own, |mut all| {
            all.add(&own);
            all
        }));
        proof_hasher.update(
            report
                .proof_sha256
                .as_deref()
                .unwrap_or_default()
                .as_bytes(),
        );
        proof_hasher.update(b"\n");
        from_list.push(input.display().to_string());
        if first_report.is_none() {
            first_report = Some(report);
        }
        collect_hmem_facts_from_path(input, domain, &clean_license, &mut facts)?;
    }

    let single = inputs.len() == 1;
    let rep = first_report.expect("non-empty inputs");
    let decontam_policy = match &why {
        None => rep.policy,
        Some(why) => format!("not measured: {why}"),
    };
    let (dataset_sha256, proof) = if single {
        (rep.dataset_sha256, rep.proof_sha256)
    } else {
        let mut ds = String::with_capacity(64);
        for b in ds_hasher.finalize() {
            let _ = write!(ds, "{b:02x}");
        }
        let mut pr = String::with_capacity(64);
        for b in proof_hasher.finalize() {
            let _ = write!(pr, "{b:02x}");
        }
        (ds, Some(pr))
    };
    // Below the coverage floor nothing is certified.
    let exploratory = measured && compared.is_some_and(|c| c.is_exploratory());
    let certified = measured && !exploratory;
    let decontam_proof_sha256 = proof.filter(|_| certified);

    let bank_id = pkg_name.unwrap_or(domain).to_string();
    let row_quant = match quant {
        MemoryQuant::Int4 => RowQuant::Int4,
        MemoryQuant::Int8 => RowQuant::Int8,
        MemoryQuant::Fp16 | MemoryQuant::F32 => RowQuant::F32,
    };
    let compile_cfg = HmemCompileConfig {
        bank_id: bank_id.clone(),
        namespace: format!("domain/{domain}"),
        head_width: DEFAULT_HEAD_WIDTH,
        quant: row_quant,
        ple: PleHashConfig::zen7_default(),
        collision_policy: CollisionPolicy::Average,
        source_repo: from_list.join(","),
        base_model_sha256: base_model_sha256.map(str::to_string),
        ..Default::default()
    };
    if facts.is_empty() {
        facts.push(HmemFact {
            fact_id: format!("{bank_id}:0"),
            cue: derive_cue_from_text(&format!("{bank_id} {domain}")),
            principle: format!("Verified memory bank {bank_id} for domain {domain}"),
            equation_or_mechanism: String::new(),
            domain_dimension: domain.to_string(),
            l3_ptr: from_list.first().cloned().unwrap_or_default(),
            source_repo: from_list.first().cloned().unwrap_or_default(),
            license: clean_license.clone(),
        });
    }
    let (bank, compile_report) = compile_hmem_from_facts(&facts, &compile_cfg)?;

    let mut meta = match serde_json::to_value(&bank)? {
        Value::Object(map) => map,
        _ => Map::new(),
    };
    meta.insert("format".into(), json!("hmem.v1"));
    meta.insert("compiler".into(), json!(HMEM_COMPILER_VERSION));
    meta.insert("domain".into(), json!(domain));
    meta.insert("quant_mode".into(), json!(quant.compiler_arg()));
    meta.insert("license".into(), json!(clean_license));
    meta.insert("dataset_sha256".into(), json!(dataset_sha256));
    meta.insert("decontam_policy".into(), json!(decontam_policy));
    meta.insert("decontam_manifest".into(), json!(manifest));
    meta.insert("decontam_passed".into(), json!(certified));
    meta.insert("decontam_comparison".into(), json!(compared));
    meta.insert("license_source".into(), json!(license_source));
    meta.insert("decontam_proof_sha256".into(), json!(decontam_proof_sha256));
    meta.insert("records_indexed".into(), json!(total_records));
    meta.insert("hmem_unique_rows".into(), json!(compile_report.unique_rows));
    meta.insert(
        "hmem_content_sha256".into(),
        json!(compile_report.content_sha256),
    );
    meta.insert(
        "hmem_ple_fingerprint".into(),
        json!(compile_report.ple_hash_fingerprint),
    );
    meta.insert("created_at".into(), json!(Utc::now().to_rfc3339()));
    if let Some(name) = pkg_name {
        meta.insert("name".into(), json!(name));
        meta.insert("bank_id".into(), json!(name));
    }
    if let Some(bm) = base_model_sha256 {
        meta.insert("base_model_sha256".into(), json!(bm));
    }

    let payload = serde_json::to_vec(&Value::Object(meta.clone()))?;
    let mut bytes = Vec::with_capacity(16 + payload.len());
    bytes.extend_from_slice(HMEM_MAGIC);
    bytes.extend_from_slice(&HMEM_VERSION.to_le_bytes());
    bytes.extend_from_slice(&(payload.len() as u64).to_le_bytes());
    bytes.extend_from_slice(&payload);

    let validated = validate_hmem_bytes(bytes, &out_path.display().to_string())?;
    if let Some(parent) = out_path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    std::fs::write(out_path, &validated.bytes)
        .with_context(|| format!("writing .hmem artifact to {}", out_path.display()))?;

    let canon_out = std::fs::canonicalize(out_path)
        .unwrap_or_else(|_| out_path.to_path_buf())
        .display()
        .to_string();

    let manifest_out = out_path.with_extension("manifest.json");
    let manifest_doc = json!({
        "format": "hmem.manifest.v1",
        "name": pkg_name,
        "path": canon_out,
        "sha256": validated.sha256,
        "size_bytes": validated.bytes.len(),
        "hmem_version": validated.version,
        "domain": domain,
        "quant": quant.as_str(),
        "license": clean_license,
        "base_model_sha256": base_model_sha256,
        "dataset_sha256": dataset_sha256,
        "decontam_policy": decontam_policy,
        "decontam_passed": certified,
        "decontam_proof_sha256": decontam_proof_sha256,
        "comparison": compared,
        "records_indexed": total_records,
        "sources": from_list,
        "built_at": Utc::now().to_rfc3339(),
    });
    if register_pkg {
        std::fs::write(&manifest_out, serde_json::to_string_pretty(&manifest_doc)?)
            .with_context(|| format!("writing .hmem manifest {}", manifest_out.display()))?;
        if let Some(name) = pkg_name {
            let mut reg = load_local_registry()?;
            let prev_mounts = reg
                .packages
                .get(name)
                .map(|p| p.mounted_models.clone())
                .unwrap_or_default();
            reg.packages.insert(
                name.to_string(),
                LocalMemoryPackage {
                    name: name.to_string(),
                    path: canon_out.clone(),
                    manifest_path: manifest_out.display().to_string(),
                    domain: domain.to_string(),
                    quant: quant.as_str().to_string(),
                    size_bytes: validated.bytes.len() as u64,
                    sha256: validated.sha256.clone(),
                    base_model_sha256: base_model_sha256.map(str::to_string),
                    dataset_sha256: dataset_sha256.clone(),
                    license: clean_license.clone(),
                    decontam_policy: decontam_policy.clone(),
                    decontam_passed: certified,
                    decontam_proof_sha256: decontam_proof_sha256.clone().unwrap_or_default(),
                    comparison: compared,
                    license_source: Some(license_source.to_string()),
                    decontam_status: if exploratory {
                        "EXPLORATORY".to_string()
                    } else {
                        status(measured).to_string()
                    },
                    mounted_models: prev_mounts,
                    mount_engine_url: None,
                    built_at: Utc::now().to_rfc3339(),
                },
            );
            save_local_registry(&mut reg)?;
        }
    }

    Ok(json!({
        "mode": "local-pure-rust",
        "name": pkg_name,
        "out": out_path.display().to_string(),
        "manifest": register_pkg.then(|| manifest_out.display().to_string()),
        "sha256": validated.sha256,
        "size_bytes": validated.bytes.len(),
        "hmem_version": validated.version,
        "compilation": {
            "from": if from_list.len() == 1 { json!(from_list[0]) } else { json!(from_list) },
            "domain": domain,
            "base_model_sha256": base_model_sha256,
            "license": clean_license,
            "dataset_sha256": dataset_sha256,
            "decontam_passed": certified,
            "exploratory": exploratory,
            "decontam_proof_sha256": decontam_proof_sha256,
            "decontam_policy": decontam_policy,
            "comparison": compared,
            "stamps": ["base_model_sha256", "dataset_sha256", "decontam_proof_sha256"],
            "out": out_path.display().to_string(),
            "quant": quant.as_str(),
        }
    }))
}

pub(super) struct ResolvedBuildInputs {
    pub(super) pkg_name: Option<String>,
    pub(super) local_inputs: Vec<PathBuf>,
    pub(super) remote_from: Option<String>,
    pub(super) domain: String,
    pub(super) base_model_sha256: Option<String>,
    pub(super) license: String,
    pub(super) out_path: PathBuf,
    pub(super) register_pkg: bool,
    /// Where the licence came from.
    license_source: String,
    /// Why the build would be refused, which a dry run only reports.
    pub(super) refusal: Option<String>,
}

pub(super) fn resolve_build_plan_inputs(args: &BuildArgs) -> Result<ResolvedBuildInputs> {
    let pkg_name = match non_empty_opt(args.name.as_deref()) {
        Some(n) => Some(validate_slug(&n, "name")?),
        None => None,
    };
    let domain = match non_empty_opt(args.domain.as_deref()) {
        Some(d) => validate_slug(&d, "domain")?,
        None => "general".to_string(),
    };
    let base_model_sha256 = match non_empty_opt(args.base_model.as_deref()) {
        Some(bm) => Some(normalize_sha256(&bm, "base_model")?),
        None => None,
    };

    let out_path = match non_empty_opt(args.out.as_deref()) {
        Some(out) => {
            if !out.ends_with(".hmem") || out.len() <= 5 {
                bail!("--out must be a non-empty .hmem file path (got {out:?})");
            }
            PathBuf::from(out)
        }
        None => {
            let Some(ref name) = pkg_name else {
                bail!("package NAME or `--out <FILE.hmem>` is required for `hanzo memory build`");
            };
            local_memory_store_dir()
                .join("packages")
                .join(format!("{name}.hmem"))
        }
    };

    let mut refusal = None;
    let mut recorded_source = None;
    let from_raw = non_empty_opt(args.from.as_deref());
    let (local_inputs, remote_from, detected_license) = match from_raw {
        Some(src) if src.starts_with("s3://") => (Vec::new(), Some(src), None),
        Some(src) => {
            let p = PathBuf::from(&src);
            if p.exists() {
                let det = detect_spdx_license(&p);
                (vec![p], None, det)
            } else {
                (Vec::new(), Some(src), None)
            }
        }
        None => {
            // Package-manager mode: ingest `.hanzo/data/manifest.json`
            let mpath = workspace_manifest_path();
            let data_manifest = load_workspace_manifest(&mpath)?;
            if data_manifest.entries.is_empty() {
                bail!(
                    "no `--from <path>` provided and workspace manifest {} is empty — run `hanzo dataset add <path>` first",
                    mpath.display()
                );
            }
            let mut paths = Vec::new();
            let mut first_lic = None;
            for rec in data_manifest.entries.values() {
                if [UNKNOWN_LICENSE, UNVERIFIED_LICENSE].contains(&rec.license.as_str()) {
                    refusal.get_or_insert(format!(
                        "licence {} for dataset {:?}",
                        rec.license, rec.name
                    ));
                } else {
                    validate_license(&rec.license)?;
                }
                if recorded_source.is_none() {
                    recorded_source = rec.license_source.clone();
                }
                if first_lic.is_none() {
                    first_lic = Some(rec.license.clone());
                }
                paths.push(PathBuf::from(&rec.path));
            }
            (paths, None, first_lic)
        }
    };

    let named = non_empty_opt(args.license.as_deref());
    let license_source = match (&named, &detected_license) {
        (Some(_), _) => "declared".to_string(),
        (None, Some(_)) => recorded_source.unwrap_or_else(|| "detected".to_string()),
        (None, None) => UNKNOWN_LICENSE.to_string(),
    };
    let license = match (named, detected_license) {
        (Some(l), _) => validate_license(&l)?,
        (None, Some(l)) if refusal.is_none() => validate_license(&l)?,
        (None, Some(l)) => l,
        // Nothing declared and nothing named: never assumed.
        (None, None) => UNKNOWN_LICENSE.to_string(),
    };
    if license == UNKNOWN_LICENSE {
        refusal.get_or_insert("licence unknown".to_string());
    }
    let register_pkg = pkg_name.is_some();
    Ok(ResolvedBuildInputs {
        pkg_name,
        local_inputs,
        remote_from,
        domain,
        base_model_sha256,
        license,
        out_path,
        register_pkg,
        license_source,
        refusal,
    })
}

/// Compile a `.hmem` bank locally in pure Rust, or schedule a remote run in `runs`
/// when `--on` resolves to a node/cloud target or an `s3://` URI is specified.
pub(crate) async fn build_bank(seam: Option<&Seam>, args: &BuildArgs) -> Result<Value> {
    let ResolvedBuildInputs {
        pkg_name,
        local_inputs,
        remote_from,
        domain,
        base_model_sha256,
        license,
        out_path,
        register_pkg,
        license_source,
        refusal,
    } = resolve_build_plan_inputs(args)?;

    let manifest = args
        .manifest
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_EXCLUSION_MANIFEST);

    let local_source = !local_inputs.is_empty() && remote_from.is_none();
    let req = args.exec.to_request(
        "memory.build",
        base_model_sha256.clone().or_else(|| pkg_name.clone()),
        local_source,
    )?;

    let eff_on = args.exec.effective_on();
    let wants_local = match &eff_on {
        ExecTarget::Local => true,
        ExecTarget::Auto => local_source && args.exec.gpu.is_none() && args.exec.vram.is_none(),
        ExecTarget::Cloud | ExecTarget::Node(_) => false,
    };

    if args.exec.dry_run {
        let local = runtime::probe_local_capabilities();
        let (workers, authorized) = match seam {
            Some(s) if !wants_local => {
                let tok_ok = s.current_token().ok().is_some_and(|t| !t.trim().is_empty());
                let w = if tok_ok && matches!(eff_on, ExecTarget::Auto | ExecTarget::Node(_)) {
                    runtime::fetch_fleet_workers(s).await.unwrap_or_default()
                } else {
                    Vec::new()
                };
                (w, tok_ok)
            }
            _ => (Vec::new(), false),
        };
        let plan = runtime::resolve_placement(&req, &workers, &local, authorized)?;
        let mut plan = serde_json::to_value(&plan)?;
        if let (Some(why), Some(object)) = (&refusal, plan.as_object_mut()) {
            object.insert("would_refuse".into(), json!(why));
        }
        return Ok(plan);
    }
    if let Some(why) = &refusal {
        bail!("{why}: unsupported or non-permissive; register it with a licence");
    }
    validate_license(&license)?;

    if wants_local && local_source {
        if matches!(eff_on, ExecTarget::Local)
            || args.exec.gpu.is_some()
            || args.exec.vram.is_some()
        {
            let local = runtime::probe_local_capabilities();
            runtime::resolve_placement(&req, &[], &local, false)?;
        }
        return compile_hmem_v1_sources(
            pkg_name.as_deref(),
            &local_inputs,
            &domain,
            base_model_sha256.as_deref(),
            &license,
            &license_source,
            &out_path,
            args.quant,
            manifest,
            &Check {
                field: args.field.clone(),
                min_coverage: Some(args.min_coverage),
            },
            register_pkg,
        );
    }

    let seam = seam.ok_or_else(|| {
        anyhow::anyhow!("remote `.hmem` build requires an authenticated cloud session")
    })?;
    let from = remote_from
        .or_else(|| local_inputs.first().map(|p| p.display().to_string()))
        .ok_or_else(|| anyhow::anyhow!("--from is required for remote memory build"))?;
    let local_dataset_sha256 = (!from.starts_with("s3://") && Path::new(&from).is_file())
        .then(|| std::fs::read(&from).ok().map(|b| sha256_hex(&b)))
        .flatten();
    let target = match &eff_on {
        ExecTarget::Node(n) => Some(n.clone()),
        ExecTarget::Cloud | ExecTarget::Auto | ExecTarget::Local => None,
    };
    let timeout_secs = args.exec.timeout_secs()?;
    let out_str = out_path.display().to_string();
    let mut command = build_remote_compile_command(
        &from,
        &domain,
        base_model_sha256.as_deref(),
        &out_str,
        args.quant,
        manifest,
    );
    if args.min_coverage != MIN_COVERAGE {
        let _ = write!(command, " --min-coverage {}", args.min_coverage);
    }
    if let Some(field) = &args.field {
        let _ = write!(command, " --text {}", sh_quote(field));
    }
    let opts = GpuQueueDispatchOptions {
        command,
        target,
        min_memory_gb: args.exec.vram_gib()?.map(|v| v as f64),
        max_compute_seconds: timeout_secs,
        namespace: Some(DEFAULT_RUNS_NAMESPACE.to_string()),
        study_id: non_empty_opt(args.study.as_deref()),
        wait: args.exec.watch && !args.exec.detach,
        wait_timeout_seconds: timeout_secs,
        ..Default::default()
    };
    let mut queued = dispatch_gpu_queue(seam, &opts).await?;
    let (policy, stamps) = if manifest == DEFAULT_EXCLUSION_MANIFEST {
        (NOT_MEASURED, vec!["base_model_sha256", "dataset_sha256"])
    } else {
        let proof = "decontam_proof_sha256";
        (manifest, vec!["base_model_sha256", "dataset_sha256", proof])
    };
    let compilation = json!({
        "from": from, "domain": domain, "base_model_sha256": base_model_sha256,
        "dataset_sha256": local_dataset_sha256, "decontam_policy": policy,
        "stamps": stamps,
        "out": out_str, "quant": args.quant.as_str(), "study_id": opts.study_id,
        "namespace": DEFAULT_RUNS_NAMESPACE,
    });
    if let Some(obj) = queued.as_object_mut() {
        obj.insert("compilation".into(), compilation);
        Ok(queued)
    } else {
        Ok(json!({ "dispatch": queued, "compilation": compilation }))
    }
}

/// What a bank's own certificate can show.
fn certificate(metadata: &Value) -> &'static str {
    let compared = metadata
        .get("decontam_comparison")
        .and_then(|v| serde_json::from_value::<Comparison>(v.clone()).ok())
        .is_some_and(|c| c.measured());
    status(compared && metadata.get("decontam_passed") == Some(&json!(true)))
}

pub(crate) fn inspect_bank(args: &InspectArgs) -> Result<Value> {
    let valid = validate_hmem_file(&args.file)?;
    Ok(json!({
        "file": args.file.display().to_string(),
        "version": valid.version,
        "sha256": valid.sha256,
        "size_bytes": valid.bytes.len(),
        "payload_len": valid.payload_len,
        "decontam_status": certificate(&valid.metadata),
        "metadata": valid.metadata,
    }))
}

pub(crate) fn verify_bank(args: &VerifyArgs) -> Result<Value> {
    let valid = validate_hmem_file(&args.file)?;
    if let Some(expected) = args.expected_sha256.as_deref() {
        let want = normalize_sha256(expected, "expected_sha256")?;
        if valid.sha256 != want {
            bail!(
                ".hmem SHA-256 mismatch for {}: got {}, expected {}",
                args.file.display(),
                valid.sha256,
                want
            );
        }
    }
    if let Some(bm) = args.base_model.as_deref() {
        let want = normalize_sha256(bm, "base_model")?;
        let got = valid
            .metadata
            .get("base_model_sha256")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                anyhow::anyhow!("{} missing base_model_sha256 stamp", args.file.display())
            })?;
        if !got.eq_ignore_ascii_case(&want) {
            bail!(".hmem base_model_sha256 mismatch: got {got}, expected {want}");
        }
    }
    Ok(json!({
        "verified": true,
        "file": args.file.display().to_string(),
        "version": valid.version,
        "sha256": valid.sha256,
        "size_bytes": valid.bytes.len(),
        "decontam_status": certificate(&valid.metadata),
        "metadata": valid.metadata,
    }))
}
