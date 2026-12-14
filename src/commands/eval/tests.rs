use super::endpoint::tests::{ok_json, serve, Seen};
use super::receipt::tests::{digest, fixture};
use super::*;
use std::sync::{Arc, Mutex};

type Log = Arc<Mutex<Vec<Seen>>>;

fn args() -> EvalArgs {
    EvalArgs {
        model: "zen7".into(),
        submit: false,
        public: false,
        share_raw: false,
        engine_url: None,
        max_tokens: None,
        grant_consent: vec![],
        revoke_consent: vec![],
        json: false,
    }
}

fn store() -> (tempfile::TempDir, Store) {
    let d = tempfile::tempdir().unwrap();
    let s = Store::new(d.path().join("consent.json"));
    (d, s)
}

/// Engine whose receipt carries raw outputs only when the request asks for them.
async fn engine(n: usize, nulls: bool) -> (String, Log) {
    let (port, log) = serve(move |seen| {
        let want: Value = serde_json::from_str(&seen.body).unwrap();
        let raw = want["include_outputs"] == json!(true);
        let body = fixture(n, |v| {
            if nulls {
                v["model"]["weights_sha256"] = Value::Null;
                v["items"][0]["ttft_us"] = Value::Null;
            }
            if raw {
                for it in v["items"].as_array_mut().unwrap() {
                    it["output"] = json!("SECRET-SAMPLE");
                    it["output_sha256"] = json!(digest("SECRET-SAMPLE"));
                }
            }
        });
        ok_json(std::str::from_utf8(&body).unwrap())
    })
    .await;
    (format!("http://127.0.0.1:{port}"), log)
}

fn paths(log: &Log) -> Vec<String> {
    log.lock().unwrap().iter().map(|s| s.path.clone()).collect()
}

#[tokio::test]
async fn offline_verification_sends_zero_auth_and_reports_a_qualified_receipt() {
    let (url, log) = engine(24, false).await;
    let (_d, c) = store();
    let r = execute_eval(&args(), &url, None, None, &c).await.unwrap();
    assert!(r.qualified && r.submission.is_none());
    assert_eq!(r.receipt.items.len(), 24);
    assert!(!log.lock().unwrap()[0]
        .head
        .to_lowercase()
        .contains("authorization"));
}

#[tokio::test]
async fn null_metrics_render_as_not_measured() {
    let (url, _) = engine(24, true).await;
    let (_d, c) = store();
    let r = execute_eval(&args(), &url, None, None, &c).await.unwrap();
    assert!(!r.qualified);
    let text = format_report(&r);
    assert!(text.contains("unverifiable"));
    assert!(text.contains("weights=not measured"), "{text}");
    assert!(text.contains("ttft not measured"), "{text}");
    assert!(!text.contains("ttft 0"));
}

#[tokio::test]
async fn submit_without_token_fails_before_any_traffic() {
    let (url, log) = engine(24, false).await;
    let (_d, c) = store();
    let mut a = args();
    a.submit = true;
    assert!(execute_eval(&a, &url, Some("http://127.0.0.1:1"), None, &c)
        .await
        .is_err());
    assert!(log.lock().unwrap().is_empty());
}

#[tokio::test]
async fn private_submit_never_requests_or_sends_raw_outputs_or_grants() {
    let (url, elog) = engine(24, false).await;
    let (api_port, alog) = serve(|_| ok_json("{}")).await;
    let (_d, c) = store();
    // Even with every scope granted, nothing is sent unless its flag is also passed.
    for s in [Scope::Publish, Scope::ShareRaw, Scope::Training] {
        c.set(s, true).unwrap();
    }
    let mut a = args();
    a.submit = true;
    let api = format!("http://127.0.0.1:{api_port}");
    let r = execute_eval(&a, &url, Some(&api), Some("tok"), &c)
        .await
        .unwrap();
    let sub = r.submission.unwrap();
    assert_eq!(
        (sub.visibility.as_str(), sub.shared_raw_samples),
        ("private", false)
    );
    assert_eq!(
        paths(&alog),
        ["/v1/research/runs", "/v1/research/experiments"]
    );
    let eng: Value = serde_json::from_str(&elog.lock().unwrap()[0].body).unwrap();
    assert_eq!(eng["include_outputs"], json!(false));
    let sent = alog.lock().unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&sent[1].body).unwrap()["attempts"],
        json!([])
    );
    assert!(sent.iter().all(|s| !s.body.contains("SECRET-SAMPLE")));
}

#[tokio::test]
async fn each_consent_scope_is_checked_independently() {
    let (url, elog) = engine(24, false).await;
    let (api_port, alog) = serve(|_| ok_json("{}")).await;
    let api = format!("http://127.0.0.1:{api_port}");
    let (_d, c) = store();

    let mut raw = args();
    raw.submit = true;
    raw.share_raw = true;
    let mut public = args();
    public.submit = true;
    public.public = true;

    // Publish granted does not allow raw; raw granted does not allow publish.
    c.set(Scope::Publish, true).unwrap();
    assert!(execute_eval(&raw, &url, Some(&api), Some("t"), &c)
        .await
        .is_err());
    c.set(Scope::Publish, false).unwrap();
    c.set(Scope::ShareRaw, true).unwrap();
    assert!(execute_eval(&public, &url, Some(&api), Some("t"), &c)
        .await
        .is_err());
    // Training alone allows neither.
    c.set(Scope::ShareRaw, false).unwrap();
    c.set(Scope::Training, true).unwrap();
    assert!(execute_eval(&raw, &url, Some(&api), Some("t"), &c)
        .await
        .is_err());
    assert!(execute_eval(&public, &url, Some(&api), Some("t"), &c)
        .await
        .is_err());
    assert!(elog.lock().unwrap().is_empty() && alog.lock().unwrap().is_empty());
}

#[tokio::test]
async fn raw_outputs_are_sent_only_under_the_share_raw_scope() {
    let (url, elog) = engine(24, false).await;
    let (api_port, alog) = serve(|_| ok_json("{}")).await;
    let api = format!("http://127.0.0.1:{api_port}");
    let (_d, c) = store();
    c.set(Scope::ShareRaw, true).unwrap();
    let mut a = args();
    a.submit = true;
    a.share_raw = true;
    let r = execute_eval(&a, &url, Some(&api), Some("t"), &c)
        .await
        .unwrap();
    assert!(r.submission.unwrap().shared_raw_samples);
    let eng: Value = serde_json::from_str(&elog.lock().unwrap()[0].body).unwrap();
    assert_eq!(eng["include_outputs"], json!(true));
    let sent = alog.lock().unwrap();
    let exp: Value = serde_json::from_str(&sent[1].body).unwrap();
    assert_eq!(exp["attempts"].as_array().unwrap().len(), 24);
    assert!(
        !sent[0].body.contains("SECRET-SAMPLE"),
        "runs body carries no raw output"
    );
    assert!(!serde_json::to_string(&r.receipt)
        .unwrap()
        .contains("SECRET-SAMPLE"));
}

#[tokio::test]
async fn revoking_raw_consent_after_the_first_check_stops_the_transmission() {
    let (url, _) = engine(24, false).await;
    let (_d, c) = store();
    c.set(Scope::ShareRaw, true).unwrap();
    let revoke = c.clone();
    let (api_port, alog) = serve(move |seen| {
        if seen.path == "/v1/research/runs" {
            revoke.set(Scope::ShareRaw, false).unwrap();
        }
        ok_json("{}")
    })
    .await;
    let mut a = args();
    a.submit = true;
    a.share_raw = true;
    let api = format!("http://127.0.0.1:{api_port}");
    assert!(execute_eval(&a, &url, Some(&api), Some("t"), &c)
        .await
        .is_err());
    assert_eq!(
        paths(&alog),
        ["/v1/research/runs"],
        "no experiments/attempts after revocation"
    );
    assert!(alog
        .lock()
        .unwrap()
        .iter()
        .all(|s| !s.body.contains("SECRET-SAMPLE")));
}

#[tokio::test]
async fn revoking_publish_consent_after_the_first_check_stops_the_grant() {
    let (url, _) = engine(24, false).await;
    let (_d, c) = store();
    c.set(Scope::Publish, true).unwrap();
    let revoke = c.clone();
    let (api_port, alog) = serve(move |seen| {
        if seen.path == "/v1/research/experiments" {
            revoke.set(Scope::Publish, false).unwrap();
        }
        ok_json("{}")
    })
    .await;
    let mut a = args();
    a.submit = true;
    a.public = true;
    let api = format!("http://127.0.0.1:{api_port}");
    assert!(execute_eval(&a, &url, Some(&api), Some("t"), &c)
        .await
        .is_err());
    assert!(!paths(&alog).contains(&"/v1/research/grants".to_string()));
}

#[tokio::test]
async fn training_scope_is_sent_only_when_granted() {
    for granted in [false, true] {
        let (url, _) = engine(24, false).await;
        let (api_port, alog) = serve(|_| ok_json("{}")).await;
        let (_d, c) = store();
        c.set(Scope::Publish, true).unwrap();
        c.set(Scope::Training, granted).unwrap();
        let mut a = args();
        a.submit = true;
        a.public = true;
        let api = format!("http://127.0.0.1:{api_port}");
        execute_eval(&a, &url, Some(&api), Some("t"), &c)
            .await
            .unwrap();
        let grant: Value = serde_json::from_str(&alog.lock().unwrap()[2].body).unwrap();
        assert_eq!(
            grant["trainable"],
            if granted { json!(true) } else { Value::Null }
        );
    }
}

#[tokio::test]
async fn unqualified_run_is_private_only_and_never_published() {
    let (url, _) = engine(24, true).await;
    let (api_port, alog) = serve(|_| ok_json("{}")).await;
    let api = format!("http://127.0.0.1:{api_port}");
    let (_d, c) = store();
    c.set(Scope::Publish, true).unwrap();
    let mut a = args();
    a.submit = true;
    let r = execute_eval(&a, &url, Some(&api), Some("t"), &c)
        .await
        .unwrap();
    let sub = r.submission.unwrap();
    assert!((sub.visibility.as_str(), sub.qualified) == ("private", false));
    let runs: Value = serde_json::from_str(&alog.lock().unwrap()[0].body).unwrap();
    assert_eq!(runs["runs"][0]["qualified"], json!(false));
    assert_eq!(runs["runs"][0]["store_digest"], Value::Null);

    a.public = true;
    let err = execute_eval(&a, &url, Some(&api), Some("t"), &c)
        .await
        .unwrap_err();
    assert!(format!("{err:#}").contains("unqualified"));
    assert!(!paths(&alog).contains(&"/v1/research/grants".to_string()));
}

#[tokio::test]
async fn a_tampered_or_partial_engine_receipt_is_rejected_before_submission() {
    let (port, _) = serve(|_| {
        let mut v: Value = serde_json::from_slice(&fixture(24, |_| {})).unwrap();
        v["items"].as_array_mut().unwrap().pop();
        ok_json(&v.to_string())
    })
    .await;
    let (api_port, alog) = serve(|_| ok_json("{}")).await;
    let (_d, c) = store();
    let mut a = args();
    a.submit = true;
    let api = format!("http://127.0.0.1:{api_port}");
    let url = format!("http://127.0.0.1:{port}");
    assert!(execute_eval(&a, &url, Some(&api), Some("t"), &c)
        .await
        .is_err());
    assert!(alog.lock().unwrap().is_empty());
}
