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
