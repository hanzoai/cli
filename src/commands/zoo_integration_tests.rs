use super::*;
use crate::commands::zoo::execute;
use hanzo_client::ZooClient;

#[tokio::test]
async fn end_to_end_cli_executes_every_read_write_and_sse_endpoint() {
    // 26 HTTP requests (dashboard makes 0 HTTP requests).
    let (base, seen) = spawn_zoo_mock(26).await;
    let client = ZooClient::with_token("bearer-xyz").base(&base).org("hanzo");

    let invocations: Vec<(&[&str], &str)> = vec![
        (&["hanzo", "zoo", "overview"], "Global AI Zoo Overview"),
        (
            &[
                "hanzo",
                "zoo",
                "families",
                "--species",
                "zen",
                "--query",
                "moe",
                "--include-private",
            ],
            "Global AI Species",
        ),
        (
            &["hanzo", "zoo", "family", "zen", "--include-private"],
            "worker-dgx-1#7",
        ),
        (
            &["hanzo", "zoo", "gen", "zen", "zen7", "--include-private"],
            "Active Lease: holder=worker-dgx-1",
        ),
        (
            &[
                "hanzo",
                "zoo",
                "updates",
                "--species",
                "zen",
                "--gen",
                "zen7",
                "--kind",
                "milestone",
                "--limit",
                "5",
            ],
            "PTQ1_0 QAT started",
        ),
        (
            &[
                "hanzo", "zoo", "models", "--family", "Zen 7", "--status", "public", "--query",
                "35b",
            ],
            "zen7-35b-a3b",
        ),
        (&["hanzo", "zoo", "model", "zen7-35b-a3b"], "humaneval"),
        (
            &[
                "hanzo",
                "zoo",
                "runs",
                "--study",
                "s-zen7",
                "--system",
                "zen7-35b-a3b",
                "--benchmark",
                "humaneval",
                "--limit",
                "10",
                "--cursor",
                "c0",
            ],
            "Next cursor: cursor-2",
        ),
        (&["hanzo", "zoo", "datasets"], "HumanEval+"),
        (&["hanzo", "zoo", "commons"], "mem-commons-1"),
        (
            &["hanzo", "zoo", "commons", "mem-commons-1"],
            "Rust Systems Memory",
        ),
        (&["hanzo", "zoo", "memory-banks"], "Core Episodic Bank"),
        (&["hanzo", "zoo", "memory-banks", "mb-1"], "hmem/1"),
        (&["hanzo", "zoo", "federated"], "ZIP-0410"),
        (&["hanzo", "zoo", "chain"], "Zoo Mainnet (chain_id=200200)"),
        (&["hanzo", "zoo", "health"], "subsystem=zoo"),
        (
            &[
                "hanzo",
                "zoo",
                "update-gen",
                "zen",
                "zen7",
                "--stage",
                "gating",
                "--summary",
                "Updated summary",
                "--owner",
                "zen-release",
                "--blocker",
                "Pending HF upload",
                "--visibility",
                "private",
                "--fencing-token",
                "7",
                "--holder",
                "worker-dgx-1",
                "--org",
                "hanzo",
            ],
            "Zen 7 35B-A3B Flagship",
        ),
        (
            &[
                "hanzo",
                "zoo",
                "post-update",
                "zen",
                "zen7",
                "--kind",
                "gate",
                "--title",
                "BF16 12/12 PASS",
                "--body",
                "All 12 gates green",
                "--commit",
                "deadbeef",
                "--receipt",
                "https://api.hanzo.ai/receipts/99",
                "--metrics",
                r#"{"bf16":12}"#,
                "--visibility",
                "private",
                "--org",
                "hanzo",
            ],
            "Posted gate update upd-99",
        ),
        (
            &[
                "hanzo",
                "zoo",
                "claim",
                "zen",
                "zen7",
                "--holder",
                "worker-dgx-1",
                "--work",
                "PTQ1_0 QAT",
                "--node",
                "dgx",
                "--job-id",
                "job-88",
                "--ttl",
                "900",
                "--track",
                "ptq1_0",
                "--force",
                "--org",
                "hanzo",
            ],
            "token=#8",
        ),
        (
            &[
                "hanzo",
                "zoo",
                "renew",
                "zen",
                "zen7",
                "--fencing-token",
                "8",
                "--holder",
                "worker-dgx-1",
                "--ttl",
                "1800",
                "--work",
                "PTQ1_0 QAT step 2",
                "--job-id",
                "job-88",
                "--track",
                "ptq1_0",
                "--org",
                "hanzo",
            ],
            "track=ptq1_0",
        ),
        (
            &[
                "hanzo",
                "zoo",
                "release",
                "zen",
                "zen7",
                "--fencing-token",
                "8",
                "--holder",
                "worker-dgx-1",
                "--track",
                "ptq1_0",
                "--org",
                "hanzo",
            ],
            "Lease released",
        ),
        (
            &[
                "hanzo",
                "zoo",
                "release-index",
                "--species",
                "zen",
                "--confirmed",
                "true",
                "--include-private",
            ],
            "SPECIES/GEN",
        ),
        (
            &[
                "hanzo",
                "zoo",
                "audit",
                "zen",
                "zen7",
                "--artifact",
                "ptq1_0:zenlm/zen7-mini-35b-a3b-GGUF",
                "--sha256",
                TEST_SHA,
                "--hf-revision",
                TEST_REVISION,
                "--gate-program",
                "hanzo-gate-dual-12",
                "--gates-passed",
                "12",
                "--gates-total",
                "12",
                "--decode-tok-s",
                "148.5",
                "--peak-vram-gib",
                "11.4",
                "--hf-match",
                "true",
                "--checks",
                r#"{"identity":{"status":"pending"}}"#,
                "--track",
                "ptq1_0",
            ],
            "148.5t/s 11.4G",
        ),
        (
            &[
                "hanzo",
                "zoo",
                "confirm",
                "zen",
                "zen7",
                "--artifact",
                "ptq1_0:zenlm/zen7-mini-35b-a3b-GGUF",
                "--sha256",
                TEST_SHA,
                "--evidence-digest",
                TEST_EVIDENCE,
                "--note",
                "Sign-off complete",
            ],
            "Audit CONFIRMED",
        ),
        (
            &[
                "hanzo",
                "zoo",
                "stream",
                "--org",
                "hanzo",
                "--include-private",
            ],
            "[audit_confirmed #7]",
        ),
    ];

    for (argv, expect_substr) in invocations {
        let args = parse_zoo(argv);
        let mut buf = Vec::new();
        let stream = matches!(args.command.as_ref(), Some(ZooCommand::Stream { .. }));
        let opened = std::cell::Cell::new(false);
        let result = execute(
            || {
                if opened.replace(true) {
                    anyhow::bail!("test stream closed")
                }
                Ok(client.clone())
            },
            args,
            &mut buf,
        )
        .await;
        if stream {
            assert!(format!("{:#}", result.unwrap_err()).contains("test stream closed"));
        } else {
            result.unwrap_or_else(|e| panic!("failed running {argv:?}: {e:#}"));
        }
        let output = String::from_utf8(buf).unwrap();
        assert!(
            output.contains(expect_substr),
            "expected {expect_substr:?} in output for {argv:?}, got:\n{output}"
        );
    }

    // Dashboard prints canonical URL without touching the network.
    let mut dash_buf = Vec::new();
    execute(
        || Ok(client.clone()),
        parse_zoo(&["hanzo", "zoo", "dashboard"]),
        &mut dash_buf,
    )
    .await
    .unwrap();
    assert_eq!(
        String::from_utf8(dash_buf).unwrap().trim(),
        format!("{base}/v1/zoo/dashboard")
    );

    // Inspect captured requests for exact HTTP methods, query params, auth headers, and write bodies.
    let reqs = seen.lock().unwrap();
    assert_eq!(reqs.len(), 26);
    for r in reqs.iter() {
        assert_eq!(
            r.headers.get("authorization").map(String::as_str),
            Some("Bearer bearer-xyz"),
            "missing Bearer auth on {} {}",
            r.method,
            r.target
        );
    }
    assert_eq!(
        reqs[1].target,
        "/v1/zoo/families?species=zen&q=moe&org=hanzo&include_private=true"
    );
    assert_eq!(
        reqs[4].target,
        "/v1/zoo/updates?species=zen&generation=zen7&kind=milestone&limit=5&org=hanzo"
    );
    assert_eq!(
        reqs[5].target,
        "/v1/zoo/models?family=Zen%207&status=public&q=35b&org=hanzo"
    );
    assert_eq!(reqs[7].target, "/v1/zoo/runs?system=zen7-35b-a3b&study=s-zen7&benchmark=humaneval&limit=10&cursor=c0&org=hanzo");

    // Verify PUT update-gen JSON body including fencing_token + holder.
    assert_eq!(reqs[16].method, "PUT");
    assert_eq!(reqs[16].target, "/v1/zoo/families/zen/generations/zen7");
    let put_body: Value = serde_json::from_str(&reqs[16].body).unwrap();
    assert_eq!(put_body["stage"], json!("gating"));
    for key in [
        "bf16_gates_passed",
        "quant_gates_passed",
        "gate_total",
        "sha256_verified",
    ] {
        assert!(put_body.get(key).is_none());
    }
    assert_eq!(put_body["blockers"], json!(["Pending HF upload"]));
    assert_eq!(put_body["fencing_token"], json!(7));
    assert_eq!(put_body["holder"], json!("worker-dgx-1"));

    // Verify POST post-update JSON body.
    assert_eq!(reqs[17].method, "POST");
    assert_eq!(
        reqs[17].target,
        "/v1/zoo/families/zen/generations/zen7/updates"
    );
    let post_body: Value = serde_json::from_str(&reqs[17].body).unwrap();
    assert_eq!(post_body["kind"], json!("gate"));
    assert_eq!(post_body["title"], json!("BF16 12/12 PASS"));
    assert_eq!(post_body["commit_sha"], json!("deadbeef"));
    assert_eq!(post_body["metrics"]["bf16"], json!(12));

    // Verify claim / renew / release lease payloads (including --track).
    assert_eq!(reqs[18].method, "POST");
    assert_eq!(
        reqs[18].target,
        "/v1/zoo/families/zen/generations/zen7/claim"
    );
    let claim_body: Value = serde_json::from_str(&reqs[18].body).unwrap();
    assert_eq!(claim_body["holder"], json!("worker-dgx-1"));
    assert_eq!(claim_body["ttl_seconds"], json!(900));
    assert_eq!(claim_body["track"], json!("ptq1_0"));
    assert_eq!(claim_body["force"], json!(true));

    assert_eq!(reqs[19].method, "POST");
    assert_eq!(
        reqs[19].target,
        "/v1/zoo/families/zen/generations/zen7/renew"
    );
    let renew_body: Value = serde_json::from_str(&reqs[19].body).unwrap();
    assert_eq!(renew_body["fencing_token"], json!(8));
    assert_eq!(renew_body["track"], json!("ptq1_0"));

    assert_eq!(reqs[20].method, "POST");
    assert_eq!(
        reqs[20].target,
        "/v1/zoo/families/zen/generations/zen7/release"
    );
    let release_body: Value = serde_json::from_str(&reqs[20].body).unwrap();
    assert_eq!(release_body["fencing_token"], json!(8));
    assert_eq!(release_body["track"], json!("ptq1_0"));

    // Verify release-index, audit, and confirm.
    assert_eq!(reqs[21].method, "GET");
    assert_eq!(
        reqs[21].target,
        "/v1/zoo/release-index?species=zen&confirmed=true&org=hanzo&include_private=true"
    );

    assert_eq!(reqs[22].method, "POST");
    assert_eq!(
        reqs[22].target,
        "/v1/zoo/families/zen/generations/zen7/audits"
    );
    let audit_body: Value = serde_json::from_str(&reqs[22].body).unwrap();
    assert_eq!(audit_body["artifact_key"], TEST_ARTIFACT);
    assert_eq!(audit_body["weight_sha256"], TEST_SHA);
    assert_eq!(audit_body["hf_revision"], TEST_REVISION);
    assert_eq!(audit_body["gates_passed"], json!(12));
    assert_eq!(audit_body["hf_sha256_match"], json!(true));
    assert_eq!(audit_body["track"], json!("ptq1_0"));
    assert_eq!(audit_body["checks"]["identity"]["status"], json!("pending"));

    assert_eq!(reqs[23].method, "GET");
    assert_eq!(
        reqs[23].target,
        "/v1/zoo/families/zen/generations/zen7?org=hanzo&include_private=true"
    );
    assert_eq!(reqs[24].method, "POST");
    assert_eq!(
        reqs[24].target,
        "/v1/zoo/families/zen/generations/zen7/confirm"
    );
    let confirm_body: Value = serde_json::from_str(&reqs[24].body).unwrap();
    assert_eq!(confirm_body["artifact_key"], TEST_ARTIFACT);
    assert_eq!(confirm_body["weight_sha256"], TEST_SHA);
    assert_eq!(confirm_body["evidence_digest"], TEST_EVIDENCE);
    assert_eq!(confirm_body["confirmed"], true);
    assert_eq!(confirm_body["note"], json!("Sign-off complete"));

    // Verify SSE stream request headers & query.
    assert_eq!(reqs[25].method, "GET");
    assert_eq!(
        reqs[25].target,
        "/v1/zoo/stream?org=hanzo&include_private=true"
    );
    assert_eq!(
        reqs[25].headers.get("accept").map(String::as_str),
        Some("text/event-stream")
    );
}
