use super::*;

#[test]
fn notifications_never_imply_scores_or_workers() {
    let event = ZooSseEvent {
        event: "generation_updated".into(),
        id: Some("1".into()),
        data: serde_json::json!({}),
        raw_data: "{}".into(),
    };
    assert_eq!(
        render_sse_event(&event, false),
        "[generation_updated #1] Catalog changed"
    );
    let ndjson = render_sse_event(&event, true);
    let value: serde_json::Value = serde_json::from_str(&ndjson).unwrap();
    assert_eq!(value["data"], serde_json::json!({}));
    assert_eq!(value["id"], "1");
    assert!(!ndjson.contains('\n'));
}

#[test]
fn native_notification_has_no_unfiltered_fallback() {
    let mut event = ZooZapEvent {
        event: "publication_changed".into(),
        visibility: "public".into(),
        data: serde_json::json!({}),
        seq: 5,
        sub_id: 1,
        topic: "zoo.public".into(),
        org: "catalog".into(),
        family: String::new(),
        species: String::new(),
        generation: String::new(),
        timestamp: "2026-12-28T01:00:00Z".into(),
        raw_payload: String::new(),
    };
    assert_eq!(
        render_zap_event(&event, false),
        "[publication_changed #5] Catalog changed"
    );
    event.data = serde_json::json!({"score": "unreviewed"});
    event.raw_payload = "unreviewed".into();
    for as_json in [true, false] {
        assert!(!render_zap_event(&event, as_json).contains("unreviewed"));
    }
}

#[test]
fn unavailable_summary_hides_defaults_and_partial_observations() {
    let mut overview = OverviewOut::default();
    for status in ["", "degraded", "ready", "initializing"] {
        overview.chain.status = status.into();
        let text = render_overview(&overview);
        assert!(text.contains("Chain: unavailable"));
        assert!(!text.contains("quorum=") && !text.contains("Zoo #"));
        overview.chain.zoo_height = 7;
        overview.chain.hanzo_has_quorum = true;
    }
}

#[test]
fn live_summary_preserves_zero_height_and_false_quorum() {
    let overview: OverviewOut = serde_json::from_value(serde_json::json!({
        "chain": {
            "status": "live", "zoo_chain_id": 200200, "zoo_height": 0, "zoo_has_quorum": false,
            "hanzo_chain_id": 36963, "hanzo_height": 12, "hanzo_has_quorum": true,
            "qchain_height": 0, "quasar_has_quorum": false
        }
    }))
    .unwrap();
    let text = render_overview(&overview);
    assert!(text.contains("Zoo #0 (quorum=false) | Hanzo #12 (quorum=true)"));
    assert!(text.contains("Q-Chain #0 | Quasar quorum=false"));
}

#[test]
fn chain_state_distinguishes_absent_services_from_real_zeroes() {
    let mut chain: ChainOut = serde_json::from_value(serde_json::json!({
        "status": "live", "cached": true,
        "zoo_mainnet": {"chain_id": 200200, "height": 0, "has_quorum": false},
        "hanzo_mainnet": {"chain_id": 36963, "height": 9, "has_quorum": true},
        "qchain": {"height": 0, "epoch": 0}
    }))
    .unwrap();
    let text = render_chain(&chain);
    assert!(text.contains("Zoo Mainnet (chain_id=200200): height=0 quorum=false"));
    assert!(text.contains("Hanzo Mainnet (chain_id=36963): height=9 quorum=true"));
    assert!(text.contains("Q-Chain: height=0 epoch=0"));
    assert!(text.contains("Quasar: unavailable"));

    chain.quasar = serde_json::from_str(r#"{"height":0,"has_quorum":false}"#).unwrap();
    chain.qchain = None;
    chain.hanzo_mainnet = None;
    let text = render_chain(&chain);
    assert!(text.contains("Quasar: height=0 quorum=false"));
    assert!(text.contains("Q-Chain: unavailable"));
    assert!(text.contains("Hanzo Mainnet: unavailable"));

    for status in ["", "ready", "degraded", "stale"] {
        chain.status = status.into();
        let text = render_chain(&chain);
        assert!(!text.contains("height=") && !text.contains("quorum="));
        for label in ["Zoo Mainnet", "Hanzo Mainnet", "Q-Chain", "Quasar"] {
            assert!(text.contains(&format!("{label}: unavailable")));
        }
    }
}
