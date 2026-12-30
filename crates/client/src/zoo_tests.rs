use super::*;
use serde_json::json;
use std::sync::Mutex;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

async fn spawn_mock_http(
    responses: Vec<(&'static str, String)>,
) -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let seen_bg = Arc::clone(&seen);
    tokio::spawn(async move {
        for (content_type, body) in responses {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let mut buf = [0u8; 16384];
            let n = stream.read(&mut buf).await.unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
            seen_bg.lock().unwrap().push(req);
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes()).await;
            let _ = stream.shutdown().await;
        }
    });
    (format!("http://127.0.0.1:{}", addr.port()), seen)
}

#[test]
fn url_helpers_and_zoo_subjects() {
    let client = ZooClient::new().base("https://api.hanzo.ai/").org("hanzo");
    assert_eq!(
        client.dashboard_url(),
        "https://api.hanzo.ai/v1/zoo/dashboard"
    );
    assert_eq!(client.zap_url(), "https://api.hanzo.ai/v1/zap");
    assert_eq!(client.ws_url(), "wss://api.hanzo.ai/v1/ws");
    assert_eq!(
        ZooClient::<Http>::zoo_subject(Some("hanzo"), false),
        "t-hanzo-zoo.public"
    );
    assert_eq!(
        ZooClient::<Http>::zoo_subject(Some("hanzo"), true),
        "t-hanzo-zoo.private"
    );
    assert_eq!(ZooClient::<Http>::zoo_subject(None, false), "zoo.public");
}

#[tokio::test]
async fn sdk_covers_read_write_and_realtime_discovery_over_loopback() {
    let overview_body = json!({
        "visibility": "public",
        "models": {"total": 18, "by_family": {"Zen 7": 4}},
        "studies_total": 6,
        "runs_total": 42,
        "datasets_total": 10,
        "confirmed_improvements": 5,
        "falsifications": 2,
        "scientific_credit": 7,
        "satori_milestones": [],
        "federated": {"mode": "spec_and_reference", "recorded_rounds": 0, "specs": ["ZIP-0410"], "governance_url": "https://zips.zoo.ngo"},
        "memory_banks": {"total": 3, "public_count": 2, "endpoint": "/v1/zoo/memory-banks", "commons_total": 9, "commons_public": 7, "commons_endpoint": "/v1/zoo/commons", "marketplace_url": "https://zoo.network"},
        "chain": {"status": "live", "zoo_chain_id": 200200, "zoo_height": 1234, "zoo_has_quorum": true, "hanzo_chain_id": 36963, "hanzo_height": 5678, "hanzo_has_quorum": true},
        "realtime": {"protocol": "zap", "endpoint": "/v1/zap", "ws_endpoint": "/v1/ws", "subjects": {"public": "t-hanzo-zoo.public", "private": "t-hanzo-zoo.private"}}
    })
    .to_string();

    let update_gen_body = json!({
        "visibility": "private_included",
        "family": "zen",
        "species": "zen",
        "generation": {
            "id": "zen7",
            "family": "zen",
            "species": "zen",
            "name": "Zen 7",
            "stage": "gating",
            "visibility": "public",
            "owner": "zen-release",
            "sha256_verified": true,
            "gate": {"program": "hanzo-gate-dual-12", "gate_total": 12, "bf16_gates_passed": 12, "quant_gates_passed": 12, "certified": true, "receipt_refs": []},
            "blockers": []
        },
        "benchmarks": {},
        "recent_runs": [],
        "recent_updates": []
    })
    .to_string();

    let post_update_body = json!({
        "visibility": "private_included",
        "update": {
            "id": "upd_1",
            "family": "zen",
            "species": "zen",
            "generation": "zen7",
            "kind": "gate",
            "title": "Dual 12/12 PASS",
            "body": "BF16 + PTQ1_0 verified",
            "commit_sha": "abc1234",
            "visibility": "public",
            "actor": "z",
            "created_at": "2026-12-27T21:00:00Z"
        }
    })
    .to_string();

    let (base, seen) = spawn_mock_http(vec![
        ("application/json", overview_body),
        ("application/json", update_gen_body),
        ("application/json", post_update_body),
    ])
    .await;

    let client = ZooClient::with_token("secret-tok").base(base).org("hanzo");

    let ov = client
        .overview(&ScopeQuery::public().include_private(true))
        .await
        .unwrap();
    assert_eq!(ov.models.total, 18);
    assert_eq!(ov.chain.zoo_height, 1234);
    assert_eq!(ov.realtime.protocol, "zap");
    assert_eq!(ov.realtime.endpoint, "/v1/zap");
    assert_eq!(ov.realtime.ws_endpoint, "/v1/ws");
    assert_eq!(ov.realtime.subjects.public, "t-hanzo-zoo.public");
    assert_eq!(ov.realtime.subjects.private, "t-hanzo-zoo.private");

    let updated = client
        .update_generation(
            "zen",
            "zen7",
            &UpdateGenerationRequest {
                stage: Some("gating".to_string()),
                bf16_gates_passed: Some(12),
                quant_gates_passed: Some(12),
                gate_total: Some(12),
                sha256_verified: Some(true),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(updated.generation.gate.certified);

    let posted = client
        .post_update(
            "zen",
            "zen7",
            &PostUpdateRequest {
                kind: "gate".to_string(),
                title: "Dual 12/12 PASS".to_string(),
                body: Some("BF16 + PTQ1_0 verified".to_string()),
                commit_sha: Some("abc1234".to_string()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(posted.update.id, "upd_1");

    let reqs = seen.lock().unwrap();
    assert_eq!(reqs.len(), 3);
    assert!(reqs[0].starts_with("GET /v1/zoo/overview?org=hanzo&include_private=true "));
    assert!(reqs[0]
        .to_ascii_lowercase()
        .contains("authorization: bearer secret-tok"));
    assert!(reqs[0].to_ascii_lowercase().contains("x-org-id: hanzo"));
    assert!(reqs[1].starts_with("PUT /v1/zoo/families/zen/generations/zen7 "));
    assert!(reqs[2].starts_with("POST /v1/zoo/families/zen/generations/zen7/updates "));
}

#[tokio::test]
async fn sdk_streams_binary_zap_ws_frames_without_polling() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let server = tokio::spawn(async move {
        let (sock, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(sock).await.unwrap();
        let Message::Binary(sub_raw) = ws.next().await.unwrap().unwrap() else {
            panic!("expected binary Subscribe");
        };
        let (method, promise, cap, payload) = crate::zap::router_request_parts(&sub_raw).unwrap();
        assert_eq!(method, zoo_zap::METHOD_SUBSCRIBE);
        assert_eq!(cap, b"tok-zap");
        let sub_id = u32::from_le_bytes(payload[1..5].try_into().unwrap());
        let mut ack = [0u8; 13];
        ack[0] = 1;
        ack[1..5].copy_from_slice(&sub_id.to_le_bytes());
        ack[5..13].copy_from_slice(&40u64.to_le_bytes());
        ws.send(Message::Binary(
            zoo_zap::encode_zap_response(200, promise, &ack).into(),
        ))
        .await
        .unwrap();

        let p1 = zoo_zap::encode_event_push(
            41,
            sub_id,
            "t-hanzo-zoo.private",
            br#"{"event":"generation_updated","org":"hanzo","family":"zen","species":"zen","generation":"zen7","visibility":"private","timestamp":"2026-12-28T01:00:00Z","data":{"id":"zen7","stage":"gating"}}"#,
        );
        ws.send(Message::Binary(
            zoo_zap::encode_zap_response(200, promise, &p1).into(),
        ))
        .await
        .unwrap();

        let p2 = zoo_zap::encode_event_push(
            42,
            sub_id,
            "t-hanzo-zoo.private",
            br#"{"event":"status_update","org":"hanzo","family":"zen","species":"zen","generation":"zen7","visibility":"private","timestamp":"2026-12-28T01:00:01Z","data":{"id":"u1","kind":"gate","title":"12/12 PASS"}}"#,
        );
        ws.send(Message::Binary(
            zoo_zap::encode_zap_response(200, promise, &p2).into(),
        ))
        .await
        .unwrap();

        // Drain 2 Ack frames then close cleanly.
        for expected_seq in [41u64, 42u64] {
            let Message::Binary(ack_raw) = ws.next().await.unwrap().unwrap() else {
                panic!("expected binary Ack");
            };
            let (m, p, _, pay) = crate::zap::router_request_parts(&ack_raw).unwrap();
            assert_eq!(m, zoo_zap::METHOD_ACK);
            assert_eq!(
                u64::from_le_bytes(pay[1..9].try_into().unwrap()),
                expected_seq
            );
            ws.send(Message::Binary(
                zoo_zap::encode_zap_response(200, p, &[1, 1]).into(),
            ))
            .await
            .unwrap();
        }
        let _ = ws.close(None).await;
    });

    let client = ZooClient::with_token("tok-zap")
        .base(format!("http://{addr}"))
        .org("hanzo");

    let mut received = Vec::new();
    let last_seq = client
        .stream_events(
            &ZooStreamQuery {
                include_private: true,
                cursor: 40,
                ..Default::default()
            },
            Duration::from_secs(5),
            |ev| {
                received.push(ev);
                true
            },
        )
        .await
        .unwrap();
    server.await.unwrap();

    assert_eq!(last_seq, 42);
    assert_eq!(received.len(), 2);
    assert_eq!(received[0].event, "generation_updated");
    assert_eq!(received[0].seq, 41);
    assert_eq!(received[1].event, "status_update");
    assert_eq!(received[1].seq, 42);
}

#[tokio::test]
async fn zoo_client_rejects_path_traversal_and_non_zoo_paths_before_http() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Clone, Default)]
    struct CountingTransport(Arc<AtomicUsize>);

    impl Transport for CountingTransport {
        async fn send(&self, _req: Request) -> Result<crate::Reply, Error> {
            self.0.fetch_add(1, Ordering::SeqCst);
            panic!("transport must not be called for invalid zoo path/segment");
        }
    }

    let counter = Arc::new(AtomicUsize::new(0));
    let client = ZooClient::over(
        CountingTransport(Arc::clone(&counter)),
        "https://api.hanzo.ai",
    );
    let scope = ScopeQuery::public();

    for bad_seg in [
        "",
        "   ",
        ".",
        "..",
        "../../admin",
        "foo/bar",
        "foo\\bar",
        "foo%2fbar",
        "foo?x=1",
        "foo#frag",
        "bad\nid",
        "bad\0id",
    ] {
        assert!(
            validate_zoo_segment(bad_seg).is_err(),
            "segment {bad_seg:?} must be rejected"
        );
        assert!(
            client.model(bad_seg, &scope).await.is_err(),
            "model({bad_seg:?}) must fail closed"
        );
        assert!(
            client.specimen(bad_seg, &scope).await.is_err(),
            "specimen({bad_seg:?}) must fail closed"
        );
        assert!(
            client.family(bad_seg, &scope).await.is_err(),
            "family({bad_seg:?}) must fail closed"
        );
    }

    // Legitimate versioned/dotted IDs remain accepted.
    assert_eq!(validate_zoo_segment("zen-7.0").unwrap(), "zen-7.0");
    assert_eq!(validate_zoo_segment("v1.2.3_rc1").unwrap(), "v1.2.3_rc1");

    // `resource_get` must enforce `/v1/zoo` prefix and block traversal/smuggling.
    for bad_path in [
        "",
        "/",
        "/v1/admin/users",
        "/v1/zoo-evil",
        "/v1/zoo/..",
        "/v1/zoo/../admin",
        "/v1/zoo/models/../../admin",
        "/v1/zoo/models/./zen7",
        "/v1/zoo/models//zen7",
        "/v1/zoo/models/",
        "/v1/zoo/models/%2e%2e/admin",
        "/v1/zoo/models/%2E%2E/admin",
        "/v1/zoo/models/a%2fb",
        "/v1/zoo/models/a%5cb",
        "/v1/zoo/models/zen7%3fadmin=1",
        "/v1/zoo/models/zen7%23frag",
        "/v1/zoo/models/zen7%00",
        "/v1/zoo/models/zen7%0d%0aX-Injected:1",
        "/v1/zoo/models/%252e%252e/admin",
        "/v1/zoo/models/a\\b",
        "/v1/zoo/models/zen7?admin=1",
        "/v1/zoo/models/zen7#frag",
        "/v1/zoo/models/zen7\r\nX-Injected: 1",
    ] {
        assert!(
            validate_zoo_resource_path(bad_path).is_err(),
            "resource path {bad_path:?} must be rejected"
        );
        assert!(
            client
                .resource_get(bad_path, &ResourceQuery::default())
                .await
                .is_err(),
            "resource_get({bad_path:?}) must fail closed"
        );
    }

    assert_eq!(validate_zoo_resource_path("/v1/zoo").unwrap(), "/v1/zoo");
    assert_eq!(
        validate_zoo_resource_path("/v1/zoo/models/zen-7.0/artifacts").unwrap(),
        "/v1/zoo/models/zen-7.0/artifacts"
    );
    assert_eq!(
        counter.load(Ordering::SeqCst),
        0,
        "zero HTTP requests may be issued for rejected paths or segments"
    );
}
