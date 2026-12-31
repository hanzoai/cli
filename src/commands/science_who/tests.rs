use super::*;
use serde_json::json;

#[test]
fn computes_attribution_health_from_correlate_envelope() {
    let val = json!({
        "source": "/v1/research/correlate",
        "upstream": {
            "groups": [
                { "agent_harness": "unattributed", "agent_model": "unattributed", "run_count": 20, "complete_count": 20 },
                { "agent_harness": "claude-code", "agent_model": "claude-opus-4-6", "run_count": 15, "complete_count": 15 },
                { "agent_harness": "codex", "agent_model": "gpt-6.2-astra", "run_count": 5, "complete_count": 5 }
            ]
        }
    });
    let health = compute_attribution_health(&val);
    assert_eq!(health.total_runs, 40);
    assert_eq!(health.attributed_runs, 20);
    assert_eq!(health.unattributed_runs, 20);
    assert!((health.health_pct - 50.0).abs() < 0.01);
    assert_eq!(health.groups.len(), 3);
}

#[test]
fn parses_fleet_workers_collapses_legacy_and_only_uses_reported_models() {
    let now = DateTime::parse_from_rfc3339("2026-12-27T23:30:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let raw = json!({
        "workers": [
            {
                "id": "dgx",
                "hostname": "dgx",
                "status": "online",
                "busy": false,
                "gpu_util": 12.0,
                "gpus": [{ "name": "NVIDIA GB10", "memoryTotal": "124607 MiB" }],
                "engine": { "models": ["registered-only"] },
                "residency": { "models": ["zen7-35b-a3b-nvfp4"], "observed_at": "2026-12-27T23:29:44Z" },
                "lastHeartbeat": "2026-12-27T23:29:45Z"
            },
            {
                "id": "dgx-hanzod",
                "hostname": "dgx-hanzod",
                "status": "offline",
                "gpus": [],
                "lastHeartbeat": "2026-11-25T09:18:25Z"
            },
            {
                "id": "ra",
                "hostname": "ra",
                "status": "offline",
                "gpus": [{ "name": "Apple M1 Max", "memoryTotal": "65536 MiB" }],
                "lastHeartbeat": "2026-12-27T20:00:00Z"
            }
        ]
    });
    let workers = parse_fleet_workers(&raw, false, now);
    assert_eq!(workers.len(), 2, "legacy dgx-hanzod collapsed: {workers:?}");
    assert_eq!(workers[0].host, "dgx");
    assert_eq!(workers[0].vram_gib, Some(122));
    assert_eq!(workers[0].util_pct, Some(12.0));
    assert_eq!(workers[0].loaded_models, vec!["zen7-35b-a3b-nvfp4"]);
    assert_eq!(workers[0].heartbeat_age.as_deref(), Some("15s ago"));
    assert_eq!(workers[1].host, "ra");
    assert!(workers[1].loaded_models.is_empty());
}

#[test]
fn engine_inventory_and_stale_worker_state_never_label_models_loaded() {
    let now = DateTime::parse_from_rfc3339("2026-12-27T23:30:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let worker = json!({
        "hostname": "worker", "status":"online", "gpuBusy":false,
        "engine":{"models":["registered"]}, "models":[{"id":"studio-lane"}],
        "loaded_models":["untimed"], "gpuUtil":0.0,
        "lastHeartbeat":"2026-12-27T23:29:55Z"
    });
    let parse = |w| parse_fleet_workers(&json!({"workers":[w]}), false, now).remove(0);
    for report in [
        json!(null),
        json!({"models":["served"], "observed_at":"2026-12-27T23:28:29Z"}),
        json!({"models":["served"], "observed_at":"2026-12-27T23:29:57Z"}),
        json!({"models":["/private/path"], "observed_at":"2026-12-27T23:29:55Z"}),
        json!({"models":["duplicate","duplicate"], "observed_at":"2026-12-27T23:29:55Z"}),
    ] {
        let mut w = worker.clone();
        w["residency"] = report;
        let row = parse(w);
        assert!(row.loaded_models.is_empty());
        assert!(row.residency_observed_at.is_none());
    }
    let mut w = worker;
    w["residency"] = json!({"models":["team/model"],"observed_at":"2026-12-27T23:29:54Z"});
    w["memoryFree"] = json!(24_u64 << 30);
    let idle = parse(w.clone());
    assert_eq!(idle.host_headroom_bytes, Some(24_u64 << 30));
    assert_eq!(idle.util_pct, Some(0.0));
    assert!(!idle.busy);
    assert_eq!(idle.loaded_models, ["team/model"]);
    w["memoryFree"] = json!(0);
    assert_eq!(parse(w.clone()).host_headroom_bytes, Some(0));
    w["activeResearchRuns"] = json!(1);
    assert!(parse(w.clone()).busy);
    w["activeResearchRuns"] = json!(0);
    w["gpuBusy"] = json!(true);
    assert!(parse(w.clone()).busy);
    w["status"] = json!("offline");
    let old = parse(w.clone());
    assert!(old.host_headroom_bytes.is_none());
    assert!(old.loaded_models.is_empty() && old.util_pct.is_none() && !old.busy);
    w["status"] = json!("online");
    for bad in ["2026-12-27T23:28:29Z", "2026-12-27T23:30:01Z", ""] {
        w["lastHeartbeat"] = json!(bad);
        let old = parse(w.clone());
        assert!(old.host_headroom_bytes.is_none());
        assert_eq!(old.status, "unknown");
        assert!(old.loaded_models.is_empty() && old.util_pct.is_none() && !old.busy);
    }
}

#[test]
fn keeps_local_diagnostics_separate_and_omits_private_workload_text() {
    let ps = "\
89622 44:06 codex codex --dangerously-bypass-hook-trust DO_NOT_LEAK_PROMPT
89925 43:52 agy agy --model gemini-2.5-pro
";
    let local = local::parse_local_ps_agents(ps, "ra", 1);
    assert_eq!(local.len(), 2);
    assert!(!serde_json::to_string(&local)
        .unwrap()
        .contains("DO_NOT_LEAK_PROMPT"));

    let now = DateTime::parse_from_rfc3339("2026-12-27T23:30:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let cloud_raw = json!({
        "scientists": [{
            "host": "ra",
            "agent_id": "codex:89622",
            "harness": "codex",
            "model": "gpt-6.2-astra",
            "cwd": "cli",
            "task_summary": "pid:89622 age:44m",
            "status": "active",
            "last_seen": "2026-12-27T23:29:50Z"
        }]
    });
    let cloud = parse_cloud_scientists(&cloud_raw, now);
    assert_eq!(cloud[0].pid, Some(89622));
    assert_eq!(cloud[0].source, "cloud");
    assert!(local.iter().all(|a| a.source == "local"));
    assert!(local[0].model.is_none());
    assert_eq!(local[1].model.as_deref(), Some("gemini-2.5-pro"));
    let rendered = serde_json::to_string(&cloud).unwrap();
    assert!(!rendered.contains("task_summary"));
    assert!(!rendered.contains("pid:89622 age:44m"));
    assert!(!rendered.contains("cwd"));
}

#[test]
fn local_process_and_engine_checks_require_explicit_opt_in() {
    use clap::FromArgMatches;
    let parse = |argv: &[&str]| {
        let matches = WhoArgs::augment_args(clap::Command::new("who"))
            .try_get_matches_from(argv)
            .unwrap();
        WhoArgs::from_arg_matches(&matches).unwrap()
    };
    assert!(!WhoArgs::default().include_local);
    assert!(!parse(&["who", "--json", "--all"]).include_local);
    assert!(parse(&["who", "--include-local"]).include_local);
}

#[test]
fn failed_queue_lookup_uses_only_the_safe_diagnostic() {
    let mut degraded = Vec::new();
    let result = gpu::decode_queue(Value::Null);
    assert!(observed("GPU queue", result, &mut degraded).is_none());
    assert_eq!(degraded, ["GPU queue unavailable"]);
}

#[test]
fn a_missing_run_identity_is_not_an_observation() {
    assert!(parse_newest_runs(&Value::Null, 1).is_empty());
    assert!(!is_model_label(""));
    assert!(!is_model_label("/"));
    assert!(!is_model_label(".."));
}
