use super::*;
use crate::zoo_zap;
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
fn generation_updates_cannot_assert_release_evidence() {
    let mut update = UpdateGenerationRequest {
        visibility: Some("private".into()),
        stage: Some("training".into()),
        holder: Some("holder".into()),
        fencing_token: Some(7),
        ..Default::default()
    };
    assert!(private_generation(&update).is_ok());
    update.bf16_gates_passed = Some(12);
    assert!(private_generation(&update).is_err());
    update.bf16_gates_passed = None;
    update.stage = Some("certified".into());
    assert!(private_generation(&update).is_err());
    update.stage = None;
    update.visibility = Some("public".into());
    assert!(private_generation(&update).is_err());
    assert!(serde_json::from_str::<UpdateGenerationRequest>(r#"{"certified":true}"#).is_err());
}

fn snapshot(visibility: &str) -> String {
    let data = serde_json::json!({
        "visibility": visibility, "timestamp": "2026-12-27T22:00:00Z",
        "families": [{"name": "漢字"}], "updates": [], "summary": {}
    });
    format!("event: snapshot\r\ndata: {data}\r\n\r\n")
}

#[test]
fn complete_snapshot_required_on_every_connection() {
    for (scope, private) in [("public", false), ("private_included", true)] {
        let packet = snapshot(scope);
        let mut emitted = Vec::new();
        let mut frames = StreamFrames::new(private);
        // Split inside both UTF-8 codepoints and CRLF delimiters.
        for byte in packet.as_bytes().chunks(1) {
            assert!(frames
                .feed(byte, &mut |event| {
                    emitted.push(event);
                    true
                })
                .unwrap());
        }
        assert_eq!(emitted.len(), 1);
        assert_eq!(emitted[0].data["families"][0]["name"], "漢字");
        assert!(matches!(frames.end(), Error::Wire { .. }));
        let mut next = StreamFrames::new(private);
        assert!(next
            .feed(
                b"id: 1\nevent: publication_changed\ndata: {}\n\n",
                &mut |_| panic!("change escaped before reauthorization")
            )
            .is_err());
        let mut wrong = StreamFrames::new(!private);
        assert!(matches!(
            wrong.feed(packet.as_bytes(), &mut |_| panic!(
                "mismatched visibility escaped"
            )),
            Err(Error::Decode { .. })
        ));
    }
}

#[test]
fn catalog_snapshots_cannot_report_unverified_fleet_state() {
    let packet = snapshot("private_included").replacen("data: {", "data: {\"fleet\":{},", 1);
    let mut frames = StreamFrames::new(true);
    assert!(matches!(
        frames.feed(packet.as_bytes(), &mut |_| panic!(
            "unexpected state reached watch"
        )),
        Err(Error::Decode { .. })
    ));
}

#[test]
fn public_changes_are_empty_scoped_and_connection_local() {
    for _ in 0..2 {
        let mut frames = StreamFrames::new(false);
        frames
            .feed(snapshot("public").as_bytes(), &mut |_| true)
            .unwrap();
        let one = b"id: 1\nevent: publication_changed\ndata: {}\n\n";
        frames.feed(one, &mut |_| true).unwrap();
        assert!(matches!(
            frames.feed(one, &mut |_| panic!("replayed sequence")),
            Err(Error::Wire { .. })
        ));
    }
    for invalid in [
        "id: 1\nevent: gate_updated\ndata: {}\n\n",
        "id: 1\nevent: publication_changed\ndata: {\"job_id\":\"private\"}\n\n",
        "id: 1\nevent: unknown\ndata: {}\n\n",
    ] {
        let mut frames = StreamFrames::new(false);
        frames
            .feed(snapshot("public").as_bytes(), &mut |_| true)
            .unwrap();
        assert!(matches!(
            frames.feed(invalid.as_bytes(), &mut |_| panic!(
                "invalid change reached callback"
            )),
            Err(Error::Decode { .. })
        ));
    }
}

#[test]
fn missing_snapshot_and_torn_frames_are_never_emitted() {
    let mut frames = StreamFrames::new(true);
    frames.feed(b": keepalive\n\n", &mut |_| panic!()).unwrap();
    assert!(matches!(frames.end(), Error::Wire { .. }));
    let bad = b"event: snapshot\ndata: {\"visibility\":\"private_included\"}\n\n";
    assert!(matches!(
        frames.feed(bad, &mut |_| panic!()),
        Err(Error::Decode { .. })
    ));
    let mut frames = StreamFrames::new(true);
    frames
        .feed(snapshot("private_included").as_bytes(), &mut |_| true)
        .unwrap();
    frames
        .feed(b"id: 1\nevent: gate_updated\ndata: {}\n", &mut |_| panic!())
        .unwrap();
    assert!(matches!(frames.end(), Error::Wire { .. }));
    assert!(!frames.feed(b"\n", &mut |_| false).unwrap());
    assert!(matches!(
        frames.feed(b"\xff\n", &mut |_| panic!()),
        Err(Error::Decode { .. })
    ));
}

#[test]
fn url_helpers_and_sse_parser() {
    let client = ZooClient::new().base("https://api.hanzo.ai/").org("hanzo");
    assert_eq!(
        client.dashboard_url(),
        "https://api.hanzo.ai/v1/zoo/dashboard"
    );
    let stream_url = client.stream_url(&ZooStreamQuery {
        species: Some("zen".to_string()),
        include_private: true,
        ..Default::default()
    });
    assert_eq!(
        stream_url,
        "https://api.hanzo.ai/v1/zoo/stream?species=zen&org=hanzo&include_private=true"
    );

    let mut parser = ZooSseParser::default();
    assert!(parser.feed_line(": heartbeat").is_none());
    assert!(parser.feed_line("id: 7").is_none());
    assert!(parser.feed_line("event: generation_updated").is_none());
    assert!(parser
        .feed_line(r#"data: {"id":"zen7","stage":"public"}"#)
        .is_none());
    let ev = parser.feed_line("").expect("emits frame on blank line");
    assert_eq!(ev.event, "generation_updated");
    assert_eq!(ev.id.as_deref(), Some("7"));
    assert_eq!(ev.data["id"], json!("zen7"));
}

#[tokio::test]
async fn sdk_covers_read_write_and_sse_over_loopback() {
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
        "chain": {"status": "live", "zoo_chain_id": 200200, "zoo_height": 1234, "zoo_has_quorum": true, "hanzo_chain_id": 36963, "hanzo_height": 5678, "hanzo_has_quorum": true}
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

    let updated = client
        .update_generation(
            "zen",
            "zen7",
            &UpdateGenerationRequest {
                stage: Some("gating".to_string()),
                visibility: Some("private".into()),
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
async fn sdk_streams_sse_frames_without_polling() {
    let sse = snapshot("private_included") + "id: 1\nevent: status_update\ndata: {}\n\n";
    let (base, seen) = spawn_mock_http(vec![("text/event-stream", sse)]).await;
    let client = ZooClient::with_token("tok-sse").base(base).org("hanzo");

    let mut received = Vec::new();
    client
        .watch_events(
            &ZooStreamQuery {
                include_private: true,
                ..Default::default()
            },
            Duration::from_secs(5),
            |ev| {
                received.push(ev);
                received.len() < 2
            },
        )
        .await
        .unwrap();

    assert_eq!(received.len(), 2);
    assert_eq!(received[0].event, "snapshot");
    assert_eq!(received[1].event, "status_update");
    assert_eq!(received[1].id.as_deref(), Some("1"));
    let reqs = seen.lock().unwrap();
    assert!(reqs[0].starts_with("GET /v1/zoo/stream?org=hanzo&include_private=true "));
    assert!(reqs[0]
        .to_ascii_lowercase()
        .contains("accept: text/event-stream"));
    assert!(reqs[0]
        .to_ascii_lowercase()
        .contains("authorization: bearer tok-sse"));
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
                br#"{"event":"publication_changed","org":"hanzo","visibility":"public","timestamp":"2026-12-28T01:00:00Z","data":{}}"#,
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
                br#"{"event":"publication_changed","org":"hanzo","visibility":"public","timestamp":"2026-12-28T01:00:01Z","data":{}}"#,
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
    assert_eq!(received[0].event, "publication_changed");
    assert_eq!(received[0].seq, 41);
    assert_eq!(received[1].event, "publication_changed");
    assert_eq!(received[1].seq, 42);
}
