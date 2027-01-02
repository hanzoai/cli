use super::*;
use clap::{CommandFactory, Parser};
use std::sync::{Arc, Mutex};

const MODEL_SHA: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const TX_HASH: &str = "0x1111111111111111111111111111111111111111111111111111111111111111";

#[derive(Parser)]
struct TestCli {
    #[command(subcommand)]
    memory: MemoryCommands,
}

#[derive(Debug, Clone)]
struct RecordedReq {
    method: String,
    path: String,
    authorization: Option<String>,
    body: Value,
}

enum MockResp {
    Json(u16, Value),
    Bytes(u16, Vec<u8>),
}

async fn spawn_mock_server<F>(handler: F) -> (String, Arc<Mutex<Vec<RecordedReq>>>)
where
    F: Fn(&RecordedReq) -> MockResp + Send + Sync + 'static,
{
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let rec_bg = Arc::clone(&recorded);
    let handler = Arc::new(handler);

    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let (rec_bg, handler) = (Arc::clone(&rec_bg), Arc::clone(&handler));
            tokio::spawn(async move {
                let (mut raw, mut buf) = (Vec::new(), [0u8; 4096]);
                let Some(hdr_end) = (loop {
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    if n == 0 {
                        break None;
                    }
                    raw.extend_from_slice(&buf[..n]);
                    if let Some(p) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                        break Some(p + 4);
                    }
                }) else {
                    return;
                };
                let head = String::from_utf8_lossy(&raw[..hdr_end]).into_owned();
                let content_len: usize = head
                    .lines()
                    .find_map(|l| {
                        l.split_once(':')
                            .filter(|(k, _)| k.eq_ignore_ascii_case("content-length"))
                            .and_then(|(_, v)| v.trim().parse().ok())
                    })
                    .unwrap_or(0);
                while raw.len() < hdr_end + content_len {
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    raw.extend_from_slice(&buf[..n]);
                }
                let mut parts = head.lines().next().unwrap_or("").split_whitespace();
                let rec = RecordedReq {
                    method: parts.next().unwrap_or("").to_string(),
                    path: parts.next().unwrap_or("").to_string(),
                    authorization: head.lines().find_map(|l| {
                        l.split_once(':')
                            .filter(|(k, _)| k.eq_ignore_ascii_case("authorization"))
                            .map(|(_, v)| v.trim().to_string())
                    }),
                    body: serde_json::from_slice(
                        &raw[hdr_end..raw.len().min(hdr_end + content_len)],
                    )
                    .unwrap_or(Value::Null),
                };
                let resp = handler(&rec);
                rec_bg.lock().unwrap().push(rec);
                let (status, ct, payload) = match resp {
                    MockResp::Json(s, v) => (s, "application/json", v.to_string().into_bytes()),
                    MockResp::Bytes(s, b) => (s, "application/octet-stream", b),
                };
                let out = format!(
                    "HTTP/1.1 {status} OK\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    payload.len()
                );
                let _ = stream.write_all(out.as_bytes()).await;
                let _ = stream.write_all(&payload).await;
            });
        }
    });
    (format!("http://127.0.0.1:{}", addr.port()), recorded)
}

fn make_valid_hmem(meta: &Value) -> Vec<u8> {
    let body = serde_json::to_vec(meta).unwrap();
    let mut out = Vec::with_capacity(16 + body.len());
    out.extend_from_slice(HMEM_MAGIC);
    out.extend_from_slice(&HMEM_VERSION.to_le_bytes());
    out.extend_from_slice(&(body.len() as u64).to_le_bytes());
    out.extend_from_slice(&body);
    out
}

#[test]
fn one_verb_per_operation_and_cli_parsing() {
    let root = crate::Cli::command();
    let mem = root
        .find_subcommand("memory")
        .expect("memory group mounted");
    assert_eq!(
        (
            mem.get_visible_aliases().count(),
            mem.get_all_aliases().count()
        ),
        (0, 0)
    );

    let names: Vec<&str> = mem
        .get_subcommands()
        .map(|sub| {
            assert_eq!(
                (
                    sub.get_visible_aliases().count(),
                    sub.get_all_aliases().count()
                ),
                (0, 0),
                "`{}` has alias",
                sub.get_name()
            );
            sub.get_name()
        })
        .collect();
    assert_eq!(
        names,
        vec![
            "build", "mount", "unmount", "list", "publish", "inspect", "verify", "buy", "earnings",
            "ple"
        ]
    );

    assert!(TestCli::try_parse_from(["hanzo", "list", "-o", "json"]).is_err());
    assert!(TestCli::try_parse_from(["hanzo", "earnings", "--output", "yaml"]).is_err());

    // Package-manager syntax with fp16/int8/int4
    let MemoryCommands::Build(pkg) = TestCli::try_parse_from([
        "hanzo", "build", "chem-kb", "--from", "./docs", "--quant", "fp16",
    ])
    .unwrap()
    .memory
    else {
        panic!("build")
    };
    assert_eq!(pkg.name.as_deref(), Some("chem-kb"));
    assert_eq!(pkg.quant, MemoryQuant::Fp16);

    let MemoryCommands::Build(t) = TestCli::try_parse_from([
        "hanzo",
        "build",
        "--from",
        "s3://hanzo/chem.jsonl",
        "--domain",
        "science.chemistry",
        "--base-model",
        MODEL_SHA,
        "--out",
        "chem.hmem",
        "--study",
        "st-1",
        "--on",
        "dgx",
        "--json",
    ])
    .unwrap()
    .memory
    else {
        panic!("build")
    };
    assert_eq!(
        (
            t.quant,
            t.study.as_deref(),
            t.exec.effective_on(),
            t.exec.json
        ),
        (
            MemoryQuant::Int4,
            Some("st-1"),
            ExecTarget::Node("dgx".into()),
            true
        )
    );

    let MemoryCommands::Publish(p) = TestCli::try_parse_from([
        "hanzo",
        "publish",
        "chem.hmem",
        "--name",
        "Chem",
        "--domain",
        "science.chemistry",
        "--base-model",
        MODEL_SHA,
        "--license",
        "apache-2.0",
        "--price-per-call",
        "50",
        "--license-price",
        "1000000",
        "--price-per-call-wei",
        "1000",
        "--license-price-wei",
        "2000",
        "--chain-tx",
        TX_HASH,
    ])
    .unwrap()
    .memory
    else {
        panic!("publish")
    };
    assert_eq!(
        (p.license.as_deref(), p.price_per_call),
        (Some("apache-2.0"), Some(50))
    );

    let MemoryCommands::Buy(b) = TestCli::try_parse_from(["hanzo", "buy", "bank-1"])
        .unwrap()
        .memory
    else {
        panic!("buy")
    };
    assert_eq!(b.mode, PurchaseMode::Metered);
    let MemoryCommands::Mount(m) = TestCli::try_parse_from([
        "hanzo",
        "mount",
        "bank-1",
        "--model",
        "zen7",
        "--namespace",
        "chem",
    ])
    .unwrap()
    .memory
    else {
        panic!("mount")
    };
    assert_eq!(
        (
            m.engine_url.as_str(),
            m.model.as_deref(),
            m.namespace.as_deref()
        ),
        (DEFAULT_ENGINE_URL, Some("zen7"), Some("chem"))
    );
    let MemoryCommands::Unmount(u) = TestCli::try_parse_from(["hanzo", "unmount", "bank-1"])
        .unwrap()
        .memory
    else {
        panic!("unmount")
    };
    assert_eq!(u.engine_url, DEFAULT_ENGINE_URL);
    assert!(matches!(
        TestCli::try_parse_from(["hanzo", "earnings", "--json"])
            .unwrap()
            .memory,
        MemoryCommands::Earnings(EarningsArgs { json: true })
    ));
}

#[tokio::test]
async fn build_compiles_local_hmem_pure_rust_and_queues_remote_flow_jobs() {
    let dir = tempfile::tempdir().unwrap();
    let corpus = dir.path().join("chem.jsonl");
    std::fs::write(
        &corpus,
        "{\"text\":\"Organic synthesis catalyst stability note\"}\n",
    )
    .unwrap();
    let out_hmem = dir.path().join("local_chem.hmem");
    let local_res = build_bank(
        None,
        &BuildArgs {
            name: None,
            from: Some(corpus.display().to_string()),
            domain: Some("science.chemistry".into()),
            base_model: Some(MODEL_SHA.into()),
            out: Some(out_hmem.display().to_string()),
            quant: MemoryQuant::Int4,
            license: Some("apache-2.0".into()),
            manifest: None,
            min_coverage: audit::compared::MIN_COVERAGE,
            field: None,
            study: None,
            exec: ExecFlags {
                json: true,
                ..Default::default()
            },
        },
    )
    .await
    .unwrap();
    assert_eq!(local_res["mode"], json!("local-pure-rust"));
    let verified = verify_bank(&VerifyArgs {
        file: out_hmem.clone(),
        expected_sha256: local_res["sha256"].as_str().map(str::to_string),
        base_model: Some(MODEL_SHA.into()),
        json: true,
    })
    .unwrap();
    assert_eq!(verified["verified"], json!(true));

    let (base_url, reqs) = spawn_mock_server(|req| match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/v1/machines") => MockResp::Json(
            200,
            json!({"devices": [{"id": "dgx", "hostname": "dgx", "status": "online", "busy": false}]}),
        ),
        ("GET", "/v1/agent/targets") => MockResp::Json(200, json!({"targets": []})),
        ("GET", p)
            if p == "/v1/flows/engine/namespaces/gpu-jobs/activities"
                || p.starts_with("/v1/flows/engine/namespaces/gpu-jobs/activities?") =>
        {
            MockResp::Json(200, json!({"activities": []}))
        }
        ("POST", "/v1/flows/engine/namespaces/gpu-jobs/activities") => MockResp::Json(
            200,
            json!({"activityId": "job-hmem-1", "runId": "job-hmem-1", "taskQueue": "gpu:dgx"}),
        ),
        _ => MockResp::Json(404, json!({"error": "not found"})),
    })
    .await;

    let seam = Seam::for_http_test(&base_url, "tok-train", None);
    let out = build_bank(
        Some(&seam),
        &BuildArgs {
            name: None,
            from: Some("s3://hanzo-datasets/chem.jsonl".into()),
            domain: Some("science.chemistry".into()),
            base_model: Some(MODEL_SHA.into()),
            out: Some("chem_v1.hmem".into()),
            quant: MemoryQuant::Int4,
            // A remote source declares its licence: none is assumed.
            license: Some("apache-2.0".into()),
            manifest: None,
            min_coverage: audit::compared::MIN_COVERAGE,
            field: None,
            study: Some("study-chem-1".into()),
            exec: ExecFlags {
                on: Some(ExecTarget::Node("dgx".into())),
                json: true,
                ..Default::default()
            },
        },
    )
    .await
    .unwrap();
    assert_eq!(
        (
            &out["compilation"]["base_model_sha256"],
            &out["compilation"]["namespace"]
        ),
        (&json!(MODEL_SHA), &json!("runs"))
    );

    let log = reqs.lock().unwrap();
    let post = log
        .iter()
        .find(|r| r.method == "POST" && r.path == "/v1/flows/engine/namespaces/gpu-jobs/activities")
        .unwrap();
    let cmd = post.body["input"]["command"].as_str().unwrap();
    assert!(
        !cmd.contains("python"),
        "must not shell out to python: {cmd}"
    );
    for needle in [
        "hanzo memory build",
        "gpqa-exclusion-manifest-v1",
        "--base-model",
        "--quant",
    ] {
        assert!(cmd.contains(needle), "missing {needle} in {cmd}");
    }
}

#[tokio::test]
async fn publish_validates_hmem_magic_decontam_cert_and_fails_closed() {
    let dir = tempfile::tempdir().unwrap();
    let valid_path = dir.path().join("valid.hmem");
    let hmem_bytes = make_valid_hmem(&json!({
        "bank_id": "chem-v1",
        "dataset_sha256": MODEL_SHA,
        "decontam_proof_sha256": MODEL_SHA,
        "decontam_passed": true,
        "decontam_comparison": {
            "ngram": 13, "rows_scanned": 1, "rows_comparable": 1, "reference_ngrams": 1,
            "coverage": 1.0
        },
        "license": "apache-2.0"
    }));
    let expected_sha = sha256_hex(&hmem_bytes);
    std::fs::write(&valid_path, &hmem_bytes).unwrap();

    let no_cert_path = dir.path().join("nocert.hmem");
    let no_cert_bytes = make_valid_hmem(&json!({
        "bank_id": "chem-v1", "license": "apache-2.0",
        "decontam_comparison": {
            "ngram": 13, "rows_scanned": 1, "rows_comparable": 1, "reference_ngrams": 1,
            "coverage": 1.0
        }
    }));
    std::fs::write(&no_cert_path, &no_cert_bytes).unwrap();

    let bad_path = dir.path().join("bad.hmem");
    std::fs::write(
        &bad_path,
        b"NOPE\x01\x00\x00\x00\x02\x00\x00\x00\x00\x00\x00\x00{}",
    )
    .unwrap();

    let (base_url, reqs) =
        spawn_mock_server(|req| match (req.method.as_str(), req.path.as_str()) {
            ("POST", "/v1/chain/hanzo/rpc") => {
                let status = if req.body["params"][0]
                    .as_str()
                    .unwrap_or("")
                    .ends_with("0000")
                {
                    "0x0"
                } else {
                    "0x1"
                };
                MockResp::Json(
                    200,
                    json!({"jsonrpc":"2.0","id":1,"result":{"status":status,"blockNumber":"0x2a"}}),
                )
            }
            ("POST", "/v1/memory/banks") => {
                MockResp::Json(200, json!({"id": "bank_chem_1", "status": "published"}))
            }
            _ => MockResp::Json(404, json!({"error": "not found"})),
        })
        .await;
    let seam = Seam::for_http_test(&base_url, "tok-pub", None);

    let base_args = PublishArgs {
        file: dir.path().join("missing.hmem"),
        name: Some("Chem".into()),
        domain: Some("science.chemistry".into()),
        description: Some("Verified chemistry memory".into()),
        base_model: Some(MODEL_SHA.into()),
        license: Some("apache-2.0".into()),
        price_per_call: Some(25),
        license_price: Some(500_000),
        price_per_call_wei: Some("1000000000000".into()),
        license_price_wei: None,
        chain_tx: None,
        json: true,
    };
    assert!(publish_bank(&seam, &base_args).await.is_err());

    let mut bad = base_args.clone();
    bad.file = bad_path;
    assert!(publish_bank(&seam, &bad)
        .await
        .unwrap_err()
        .to_string()
        .contains("bad magic"));

    // Missing decontam certificate MUST fail closed before any HTTP call!
    let mut nocert = base_args.clone();
    nocert.file = no_cert_path;
    assert!(publish_bank(&seam, &nocert)
        .await
        .unwrap_err()
        .to_string()
        .contains("decontam_proof_sha256"));
    assert!(reqs.lock().unwrap().is_empty());

    let mut reverted = base_args.clone();
    reverted.file = valid_path.clone();
    reverted.chain_tx =
        Some("0x1111111111111111111111111111111111111111111111111111111111110000".into());
    assert!(publish_bank(&seam, &reverted)
        .await
        .unwrap_err()
        .to_string()
        .contains("reverted"));
    assert!(reqs
        .lock()
        .unwrap()
        .iter()
        .all(|r| r.path != "/v1/memory/banks"));

    let mut good = base_args;
    good.file = valid_path;
    good.chain_tx = Some(TX_HASH.into());
    assert_eq!(
        publish_bank(&seam, &good).await.unwrap()["id"],
        json!("bank_chem_1")
    );
    let log = reqs.lock().unwrap();
    let post = log.last().unwrap();
    assert_eq!(
        (
            post.method.as_str(),
            post.path.as_str(),
            post.authorization.as_deref()
        ),
        ("POST", "/v1/memory/banks", Some("Bearer tok-pub"))
    );
    assert_eq!(
        (
            &post.body["sha256"],
            &post.body["chain_rpc"],
            &post.body["chain_block_number"]
        ),
        (
            &json!(expected_sha),
            &json!(HANZO_CHAIN_RPC_PATH),
            &json!("0x2a")
        )
    );
    assert_eq!(
        (
            &post.body["asset_kind"],
            &post.body["parent_sha256"],
            &post.body["market_selector"]
        ),
        (
            &json!(market_abi::hmem_asset_kind()),
            &json!(format!("0x{MODEL_SHA}")),
            &json!(market_abi::SEL_REGISTER_ASSET)
        )
    );
}

#[test]
fn market_sol_selectors_match_keccak256() {
    for (sig, want) in [
        ("registerAsset(bytes32,bytes32,bytes32,string,string,uint256,uint256,uint256,uint16,uint16,uint16)", market_abi::SEL_REGISTER_ASSET),
        ("buyAsset(uint256)", market_abi::SEL_BUY_ASSET),
        ("purchaseLicense(uint256)", market_abi::SEL_PURCHASE_LICENSE),
        ("depositCredit(uint256)", market_abi::SEL_DEPOSIT_CREDIT),
        ("withdrawUnusedCredit(uint256,uint256)", market_abi::SEL_WITHDRAW_UNUSED_CREDIT),
        ("withdraw()", market_abi::SEL_WITHDRAW),
        ("hasAccess(uint256,address)", market_abi::SEL_HAS_ACCESS),
        ("creditBalance(uint256,address)", market_abi::SEL_CREDIT_BALANCE),
        ("claimable(address)", market_abi::SEL_CLAIMABLE),
        ("getAsset(uint256)", market_abi::SEL_GET_ASSET),
    ] {
        assert_eq!(market_abi::selector(sig), want, "selector mismatch for {sig}");
    }
    let kind = market_abi::hmem_asset_kind();
    assert!(kind.starts_with("0x") && kind.len() == 66, "{kind}");
    assert_eq!(
        PurchaseMode::License.market_selector(),
        market_abi::SEL_PURCHASE_LICENSE
    );
    assert_eq!(
        PurchaseMode::Metered.market_selector(),
        market_abi::SEL_DEPOSIT_CREDIT
    );
}

#[tokio::test]
async fn list_buy_mount_unmount_earnings_happy_paths_and_mount_fail_closed() {
    let dir = tempfile::tempdir().unwrap();
    let hmem_bytes = make_valid_hmem(&json!({"bank_id": "bank-1", "namespace": "chem"}));
    let hmem_sha = sha256_hex(&hmem_bytes);
    let dl_bytes = Arc::new(hmem_bytes.clone());
    let cloud_url_slot: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
    let (cloud_url_ref, sha_ref) = (Arc::clone(&cloud_url_slot), hmem_sha.clone());

    let (cloud_url, cloud_reqs) = spawn_mock_server(move |req| match (req.method.as_str(), req.path.as_str()) {
        ("GET", p) if p.starts_with("/v1/memory/banks?") => MockResp::Json(200, json!({"data": [{"id": "bank-1", "name": "Chem"}]})),
        ("POST", "/v1/chain/hanzo/rpc") => MockResp::Json(200, json!({"jsonrpc":"2.0","id":1,"result":{"status":"0x1","blockNumber":"0x5"}})),
        ("POST", "/v1/memory/banks/bank-1/purchase") => MockResp::Json(200, json!({"bank_id": "bank-1", "mode": req.body["mode"], "status": "active"})),
        ("GET", "/v1/memory/banks/bank-1/download") => MockResp::Json(200, json!({"download_url": format!("{}/files/bank-1.hmem", cloud_url_ref.lock().unwrap()), "sha256": sha_ref})),
        ("GET", "/v1/memory/banks/bank-corrupt/download") => MockResp::Json(200, json!({"download_url": format!("{}/files/corrupt.hmem", cloud_url_ref.lock().unwrap()), "sha256": sha_ref})),
        ("GET", "/files/bank-1.hmem") => MockResp::Bytes(200, (*dl_bytes).clone()),
        ("GET", "/files/corrupt.hmem") => MockResp::Bytes(200, b"CORRUPTED_BYTES_0000".to_vec()),
        ("GET", "/v1/memory/banks/earnings") => MockResp::Json(200, json!({"total_micro_usd": 1_250_000, "calls": 42})),
        _ => MockResp::Json(404, json!({"error": "not found"})),
    })
    .await;
    *cloud_url_slot.lock().unwrap() = cloud_url.clone();

    let (engine_url, engine_reqs) =
        spawn_mock_server(|req| match (req.method.as_str(), req.path.as_str()) {
            ("POST", "/v1/memory/banks/mount") => {
                MockResp::Json(200, json!({"action": "mount", "mvcc_rev": 2}))
            }
            ("POST", "/v1/memory/banks/unmount") => MockResp::Json(
                200,
                json!({"action": "unmount", "mvcc_rev": 3, "removed": true}),
            ),
            _ => MockResp::Json(404, json!({"error": "not found"})),
        })
        .await;
    let seam = Seam::for_http_test(&cloud_url, "tok-market", None);

    assert_eq!(
        list_banks(
            &seam,
            &ListArgs {
                domain: Some("science.chemistry".into()),
                base_model: Some(MODEL_SHA.into()),
                creator: Some("alice".into()),
                remote: true,
                limit: Some(5),
                json: true
            }
        )
        .await
        .unwrap()["data"][0]["id"],
        json!("bank-1")
    );
    assert_eq!(
        buy_bank(
            &seam,
            &BuyArgs {
                bank_id: "bank-1".into(),
                mode: PurchaseMode::License,
                tx_hash: Some(TX_HASH.into()),
                json: true
            }
        )
        .await
        .unwrap()["mode"],
        json!("license")
    );
    assert_eq!(
        bank_earnings(&seam).await.unwrap()["total_micro_usd"],
        json!(1_250_000)
    );
    assert_eq!(
        mount_bank(
            &seam,
            &MountArgs {
                bank_id: "bank-1".into(),
                model: Some("zen7".into()),
                engine_url: engine_url.clone(),
                namespace: Some("chem".into()),
                json: true
            },
            dir.path()
        )
        .await
        .unwrap()["mvcc_rev"],
        json!(2)
    );

    let before_eng = engine_reqs.lock().unwrap().len();
    assert!(mount_bank(
        &seam,
        &MountArgs {
            bank_id: "bank-corrupt".into(),
            model: None,
            engine_url: engine_url.clone(),
            namespace: None,
            json: true
        },
        dir.path()
    )
    .await
    .is_err());
    assert_eq!(engine_reqs.lock().unwrap().len(), before_eng);

    let local_hmem = dir.path().join("local.hmem");
    std::fs::write(&local_hmem, &hmem_bytes).unwrap();
    let before_cloud = cloud_reqs.lock().unwrap().len();
    assert_eq!(
        mount_bank(
            &seam,
            &MountArgs {
                bank_id: local_hmem.display().to_string(),
                model: None,
                engine_url: engine_url.clone(),
                namespace: Some("chem".into()),
                json: true
            },
            dir.path()
        )
        .await
        .unwrap()["action"],
        json!("mount")
    );
    assert_eq!(cloud_reqs.lock().unwrap().len(), before_cloud);

    let bad_local = dir.path().join("bad_local.hmem");
    std::fs::write(&bad_local, b"NOT_HMEM_AT_ALL_0000").unwrap();
    let before_eng = engine_reqs.lock().unwrap().len();
    assert!(mount_bank(
        &seam,
        &MountArgs {
            bank_id: bad_local.display().to_string(),
            model: None,
            engine_url: engine_url.clone(),
            namespace: None,
            json: true
        },
        dir.path()
    )
    .await
    .is_err());
    assert_eq!(engine_reqs.lock().unwrap().len(), before_eng);

    assert_eq!(
        unmount_bank(
            &seam,
            &UnmountArgs {
                bank_id: "bank-1".into(),
                engine_url,
                namespace: Some("chem".into()),
                json: true
            }
        )
        .await
        .unwrap()["removed"],
        json!(true)
    );
    let eng_log = engine_reqs.lock().unwrap();
    assert_eq!(
        (
            eng_log.last().unwrap().path.as_str(),
            &eng_log.last().unwrap().body["bank_id"],
            &eng_log.last().unwrap().body["namespace"]
        ),
        ("/v1/memory/banks/unmount", &json!("bank-1"), &json!("chem"))
    );
}
