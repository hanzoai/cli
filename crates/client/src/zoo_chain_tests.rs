use super::*;
use serde_json::json;

#[test]
fn credit_values_preserve_uint256_boundaries() {
    assert!(wei("0") && wei(MAX_WEI));
    for bad in [
        "",
        "00",
        "01",
        "-1",
        "+1",
        "1.0",
        "1e10",
        "4\n",
        "１",
        "115792089237316195423570985008687907853269984665640564039457584007913129639936",
    ] {
        assert!(!wei(bad));
    }
    assert!(timestamp("2000-02-29T00:00:00Z"));
    assert!(timestamp("9999-12-31T23:59:59Z"));
    for bad in [
        "1969-12-31T23:59:59Z",
        "2100-02-29T01:02:03Z",
        "2026-04-31T01:02:03Z",
        "2026-01-01T24:00:00Z",
        "2026-01-01T00:00:00+00:00",
    ] {
        assert!(!timestamp(bad));
    }
}

fn empty() -> Value {
    json!({
        "status":"live", "cached":false, "fetched_at":"1970-01-01T00:00:00Z",
        "zoo_mainnet":{"key":"zoo/mainnet","chain_id":ZOO,"network_id":1,"height":0,"has_quorum":false},
        "hanzo_mainnet":{"key":"hanzo/mainnet","chain_id":HANZO,"network_id":HANZO,"height":u64::MAX,"has_quorum":false},
        "poai_anchors":[]
    })
}

#[test]
fn empty_requires_complete_observations_on_both_chains() {
    use CreditWindowStatus::*;
    for (status, cached, expected) in [
        ("live", false, Live),
        ("live", true, Cached),
        ("degraded", true, Stale),
        ("degraded", false, Unavailable),
        ("unavailable", false, Unavailable),
    ] {
        let mut doc = empty();
        doc["status"] = json!(status);
        doc["cached"] = json!(cached);
        let parsed = ChainOut::try_from(doc).unwrap();
        assert_eq!(parsed.poai_anchors_status, expected);
        assert_eq!(parsed.zoo_mainnet.as_ref().unwrap().height, 0);
        assert_eq!(parsed.hanzo_mainnet.as_ref().unwrap().height, u64::MAX);
        let out = serde_json::to_value(parsed).unwrap();
        assert_eq!(out.get("poai_anchors").is_some(), expected != Unavailable);
        assert_eq!(
            ChainOut::try_from(out).unwrap().poai_anchors_status,
            expected
        );
    }
    for (section, key) in [
        ("", "poai_anchors"),
        ("", "cached"),
        ("", "fetched_at"),
        ("", "zoo_mainnet"),
        ("hanzo_mainnet", "height"),
        ("zoo_mainnet", "has_quorum"),
        ("hanzo_mainnet", "key"),
        ("zoo_mainnet", "chain_id"),
        ("hanzo_mainnet", "network_id"),
    ] {
        let mut doc = empty();
        doc["poai_anchors_status"] = json!("live");
        let at = if section.is_empty() {
            &mut doc
        } else {
            &mut doc[section]
        };
        at.as_object_mut().unwrap().remove(key);
        let parsed = ChainOut::try_from(doc).unwrap();
        assert_eq!(parsed.poai_anchors_status, Unavailable);
        assert_eq!(
            ChainOut::try_from(serde_json::to_value(parsed).unwrap())
                .unwrap()
                .poai_anchors_status,
            Unavailable
        );
    }
}

#[test]
fn absent_logs_and_private_notes_never_become_credits() {
    let mut doc = empty();
    doc["poai_anchors"] = Value::Null;
    doc["quasar"] = json!({
        "kv":{"service":"kv","owner_id":"withheld"},
        "sql":{"service":"kv","owner_id":"withheld"}
    });
    doc["detail"] = json!("withheld");
    let chain: ChainOut = serde_json::from_value(doc.clone()).unwrap();
    assert_eq!(chain.poai_anchors_status, CreditWindowStatus::Unavailable);
    assert!(chain.quasar.as_ref().unwrap().sql.is_none());
    assert!(!serde_json::to_string(&chain).unwrap().contains("withheld"));

    doc["poai_anchors"] = json!([{"id":"withheld","study":"withheld","chain_id":HANZO}]);
    let err = serde_json::from_value::<ChainOut>(doc).unwrap_err();
    assert!(!err.to_string().contains("withheld"));
}
