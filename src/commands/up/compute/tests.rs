use super::*;
use hanzo_gen::context::Gpu;
use ratatui::{backend::TestBackend, Terminal};

fn spark_machine() -> Machine {
    Machine {
        spec: Spec {
            os: "linux".into(),
            arch: "aarch64".into(),
            cpus: 20,
            memory: 124610 * 1048576,
            gpus: vec![Gpu {
                vendor: "nvidia".into(),
                model: "GB10".into(),
                memory: 0,
            }],
            ..Default::default()
        },
        metrics: Metrics {
            load1: 3.2,
            mem_used: 92096 * 1048576,
            mem_free: 32514 * 1048576,
            swap_used: Some(512 * 1048576),
            swap_total: Some(8192 * 1048576),
            gpu_util: 0.15,
            cpu_util: Some(0.56),
            cores: Some((0..20).map(|i| i as f64 / 20.0).collect()),
            cpu_temp: Some(80.3),
            gpu_temp: Some(54.0),
            gpu_power: Some(16.5),
            gpu_mem_used: Some(73085 * 1048576),
            disk_used: Some(3033975 * 1048576),
            disk_total: Some(3649741 * 1048576),
            disk_read: Some(149_755_753.0),
            disk_write: Some(70_211_646.0),
            net_rx: Some(773_675.0),
            net_tx: Some(143_806.0),
            model: Some("qwen3.8-flash-next".into()),
            decode: Some(41.2),
            prefill: Some(1200.0),
            ttft: Some(0.21),
            running: Some(1),
            waiting: Some(0),
            kv_cache: Some(0.12),
            ..Default::default()
        },
    }
}

/// A heartbeat from `host` that names its registry record, `dev_<host>`.
fn target(id: &str, host: &str, status: &str, at: &str) -> Target {
    let mut t: Target = serde_json::from_value(serde_json::json!({
        "id": id, "label": host, "kind": "gpu", "status": status, "host": host,
        "deviceId": format!("dev_{host}"),
        "spec": {"os": "linux", "arch": "amd64", "cpus": 32, "memory": 68719476736i64,
                 "gpus": [{"vendor": "nvidia", "model": "RTX 4090", "memory": 25757220864i64}]},
        "metrics": {"load1": 1.0, "memUsed": 34359738368i64, "gpuUtil": 0.5, "gpuTemp": 61.0,
                    "gpuMemUsed": 12884901888i64, "gpuMemTotal": 25757220864i64, "at": 1},
        "metricsAt": at, "sessions": 0, "running": 0
    }))
    .unwrap();
    t.label = host.into();
    t
}

/// The registry: one record `dev_<name>` per name, as `/v1/machines` answers.
fn registry(names: &[&str]) -> Update {
    Update::Linked(Ok(names
        .iter()
        .map(|n| linked(&format!("dev_{n}"), n, "offline", "", "", ""))
        .collect()))
}

/// A hanzod mesh card for `host` as `parse_mesh_peers` reads it, claiming the
/// record `device` when given.
fn mesh(host: &str, device: Option<&str>) -> Linked {
    let card = serde_json::json!({"hostname": host, "state": "healthy", "device_id": device});
    let mut rows = parse_mesh_peers(&serde_json::json!({ "peers": [card] }));
    assert_eq!(rows.len(), 1);
    rows.remove(0)
}

#[test]
fn this_machine_leads_and_replaces_its_own_target() {
    let mut b = Board {
        host: "dgx".into(),
        device: Some("dev_dgx".into()),
        ..Default::default()
    };
    b.apply(Update::Local(Box::new(spark_machine())));
    b.apply(Update::Fleet(Ok(vec![
        target("tgt_old", "evo", "offline", "2026-09-08T04:51:59Z"),
        target("tgt_older", "evo", "offline", "2026-08-01T00:00:00Z"),
        target("tgt_me", "dgx", "online", "2026-09-23T07:00:00Z"),
        target("tgt_live", "rig", "online", "2026-09-23T07:00:00Z"),
    ])));
    b.apply(registry(&["dgx", "evo", "rig"]));
    let units = b.units();
    let names: Vec<&str> = units.iter().map(|u| u.label.as_str()).collect();
    assert_eq!(
        names,
        ["dgx", "rig", "evo"],
        "local first, online before offline, own target folded in"
    );
    assert!(units[0].local && units[0].metrics.model.is_some());
    assert!(!units[2].online);
    assert_eq!(
        units[2].key, "tgt_old",
        "a re-registered host shows its newest target"
    );
}

fn linked(id: &str, name: &str, state: &str, os: &str, arch: &str, seen: &str) -> Linked {
    serde_json::from_value(serde_json::json!({
        "id": id, "name": name, "kind": "desktop", "state": state, "os": os, "arch": arch,
        "version": "8.5.1511", "last_seen": seen, "linked_at": "2026-12-01T00:00:00Z"
    }))
    .unwrap()
}

#[test]
fn each_registry_record_is_one_row_under_its_own_name() {
    let mut b = Board {
        host: "dgx".into(),
        device: Some("src_1".into()),
        ..Default::default()
    };
    b.apply(Update::Local(Box::new(spark_machine())));
    let mut evo = target("tgt_evo", "evo", "online", "2026-12-13T07:00:00Z");
    evo.device_id = Some("src_2".into());
    b.apply(Update::Fleet(Ok(vec![evo])));
    b.apply(Update::Linked(Ok(vec![
        // This machine, by the id its link answered.
        linked(
            "src_1",
            "dgx",
            "online",
            "linux",
            "arm64",
            "2026-12-13T07:00:00Z",
        ),
        // The target's record, by the id its heartbeat carries.
        linked(
            "src_2",
            "EVO",
            "offline",
            "linux",
            "amd64",
            "2026-12-13T04:00:00Z",
        ),
        // Two installs of one laptop are two records, so two rows.
        linked(
            "src_3",
            "isis",
            "offline",
            "darwin",
            "arm64",
            "2026-12-03T02:33:56Z",
        ),
        linked(
            "src_4",
            "isis",
            "offline",
            "darwin",
            "arm64",
            "2026-12-10T02:33:56Z",
        ),
        linked(
            "src_5",
            "ra",
            "online",
            "darwin",
            "arm64",
            "2026-12-13T07:00:00Z",
        ),
    ])));
    let units = b.units();
    let names: Vec<&str> = units.iter().map(|u| u.label.as_str()).collect();
    assert_eq!(
        names,
        ["dgx", "EVO", "ra", "isis", "isis"],
        "local, then online (GPU first), then offline, newest first; as the registry spells them"
    );
    assert!(
        units[1].online && units[1].beat,
        "EVO carries its heartbeat"
    );
    let isis = &units[3];
    assert_eq!(isis.key, "src_4");
    assert_eq!(
        (isis.spec.os.as_str(), isis.spec.arch.as_str()),
        ("darwin", "arm64")
    );
    assert!(!isis.online && isis.at.is_some() && isis.host.is_empty());
    assert_eq!(
        isis.metrics,
        Metrics::default(),
        "a link carries no reading"
    );
}

#[test]
fn history_takes_a_sibling_reading_once() {
    let mut b = Board::default();
    let t = target("tgt_1", "rig", "online", "2026-09-23T07:00:00Z");
    b.apply(Update::Fleet(Ok(vec![t.clone()])));
    b.apply(Update::Fleet(Ok(vec![t.clone()])));
    assert_eq!(
        b.history["tgt_1"].gpu.len(),
        1,
        "the same reading is not a new point"
    );
    let mut later = t;
    later.metrics_at = Some("2026-09-23T07:00:30Z".into());
    b.apply(Update::Fleet(Ok(vec![later])));
    assert_eq!(b.history["tgt_1"].gpu.len(), 2);
    assert_eq!(
        b.history["tgt_1"].cpu_temp.len(),
        0,
        "an absent reading is no point, not a zero"
    );
}

#[test]
fn memory_mode_follows_dedicated_vram() {
    let unit = |spec, metrics| Unit {
        spec,
        metrics,
        ..Default::default()
    };
    let m = spark_machine();
    assert_eq!(
        unit(m.spec, m.metrics).memory_kind(),
        Some(MemoryKind::Unified)
    );
    let t = target("t", "rig", "online", "2026-09-23T07:00:00Z");
    assert_eq!(
        unit(t.spec, t.metrics).memory_kind(),
        Some(MemoryKind::Discrete)
    );
    assert_eq!(
        unit(Spec::default(), Metrics::default()).memory_kind(),
        None,
        "no GPU is neither"
    );
}

#[test]
fn values_read_like_sparkdash() {
    assert_eq!(gib(92096 * 1048576), "89.9 GiB");
    assert_eq!(gib(3649741 * 1048576), "3.5 TiB");
    assert_eq!(rate(773_675.0), "755.5 KiB/s");
    assert_eq!(rate(12.0), "12 B/s");
    assert_eq!(tokens(41.23), "41.2");
    assert_eq!(tokens(1234.0), "1.2k");
    assert_eq!(seconds(0.21), "210 ms");
    assert_eq!(seconds(2.5), "2.50 s");
    assert_eq!(age(30), "now");
    assert_eq!(age(15 * 86_400), "15d");
    let q: VecDeque<f64> = [0.0, 50.0, 100.0].into_iter().collect();
    assert_eq!(spark(&q, 5, Some(100.0)), "  ▁▅█");
    assert_eq!(
        spark(&VecDeque::from([7.0]), 3, None),
        "   ",
        "one point is no line"
    );
    assert_eq!(bar(0.5, 4), "██░░");
    assert_eq!(
        (gpu_temp_color(70.0), cpu_temp_color(70.0)),
        (Color::Yellow, ACCENT)
    );
    assert_eq!(load_color(90.0), Color::Red);
    assert_eq!(
        product("Advanced Micro Devices, Inc. [AMD/ATI] Strix Halo [Radeon 8060S]"),
        "AMD Radeon 8060S Strix Halo"
    );
    assert_eq!(
        product("Advanced Micro Devices, Inc. [AMD/ATI] Strix Halo [Radeon Graphi"),
        "AMD Strix Halo"
    );
    assert_eq!(
        product("Advanced Micro Devices, Inc. [AMD/ATI] Device 1586"),
        "AMD Device 1586"
    );
    assert_eq!(product("GB10"), "NVIDIA GB10");
    assert_eq!(product("Radeon 8060S Graphics"), "AMD Radeon 8060S");
    let strix_full = Spec {
        gpus: vec![Gpu {
            vendor: "amd".into(),
            model: "Advanced Micro Devices, Inc. [AMD/ATI] Strix Halo [Radeon 8060S]".into(),
            memory: 0,
        }],
        ..Default::default()
    };
    assert_eq!(gpu_display(&strix_full, 30), "AMD Radeon 8060S Strix Halo");
    assert_eq!(gpu_display(&strix_full, 23), "Radeon 8060S Strix Halo");
    assert_eq!(gpu_display(&strix_full, 17), "AMD Radeon 8060S");
    assert_eq!(gpu_display(&strix_full, 12), "Radeon 8060S");
    let gb10 = Spec {
        gpus: vec![Gpu {
            vendor: "nvidia".into(),
            model: "GB10".into(),
            memory: 0,
        }],
        ..Default::default()
    };
    assert_eq!(gpu_display(&gb10, 17), "NVIDIA GB10");
    assert_eq!(gpu_display(&gb10, 11), "NVIDIA GB10");
    assert_eq!(gpu_display(&gb10, 8), "GB10");
    let m4 = Spec {
        gpus: vec![Gpu {
            vendor: "apple".into(),
            model: "Apple M4 Max".into(),
            memory: 0,
        }],
        ..Default::default()
    };
    assert_eq!(gpu_display(&m4, 17), "Apple M4 Max");
    assert_eq!(gpu_display(&m4, 11), "M4 Max");
    let strix_trunc = Spec {
        gpus: vec![Gpu {
            vendor: "amd".into(),
            model: "Advanced Micro Devices, Inc. [AMD/ATI] Strix Halo [Radeon Graphi".into(),
            memory: 0,
        }],
        ..Default::default()
    };
    assert_eq!(gpu_display(&strix_trunc, 17), "AMD Strix Halo");
    assert_eq!(gpu_display(&strix_trunc, 11), "Strix Halo");
}

#[test]
fn renders_the_home_page() {
    let mut b = Board {
        host: "dgx".into(),
        device: Some("dev_dgx".into()),
        ..Default::default()
    };
    for _ in 0..3 {
        b.apply(Update::Local(Box::new(spark_machine())));
    }
    b.apply(Update::Fleet(Ok(vec![target(
        "tgt_old",
        "evo",
        "offline",
        "2026-09-08T04:51:59Z",
    )])));
    b.apply(Update::Linked(Ok(vec![
        linked("dev_dgx", "dgx", "online", "", "", ""),
        linked("dev_evo", "evo", "offline", "", "", ""),
        linked(
            "src_isis",
            "isis",
            "offline",
            "darwin",
            "arm64",
            "2026-12-03T02:33:56Z",
        ),
    ])));
    b.apply(Update::Models(vec![
        ModelRow {
            id: "zen-7".into(),
            loaded: true,
            port: Some(36900),
            size_gib: None,
        },
        ModelRow {
            id: "kai-2".into(),
            loaded: true,
            port: Some(8082),
            size_gib: None,
        },
        ModelRow {
            id: "enso-1".into(),
            loaded: true,
            port: Some(8080),
            size_gib: None,
        },
        ModelRow {
            id: "zen-7-mini".into(),
            loaded: false,
            port: None,
            size_gib: Some(13.0),
        },
    ]));
    b.apply(Update::Networks(Ok(vec![])));
    b.apply(Update::Accounts {
        active: Some("hanzo/z".into()),
        all: vec!["hanzo/z".into()],
        api: "https://api.hanzo.ai".into(),
    });
    let mut term = Terminal::new(TestBackend::new(136, 32)).unwrap();
    term.draw(|f| render(f, f.area(), &b)).unwrap();
    let text: String = term
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|c| c.symbol())
        .collect();
    for want in [
        "dgx · NVIDIA GB10",
        "unified",
        "gpu 71.4 · cpu",
        "evo",
        "RTX 4090",
        "SWAP",
        "0.5 GiB / 8.0 GiB",
        "linux/amd64",
        "isis",
        "darwin/arm64",
        "CPU",
        "MEM",
        "DISK",
        "GPU%",
        "machines · hanzo/z",
        "agents · all machines",
        "hanzo/z",
        "cores · 20",
        "19[",
    ] {
        assert!(text.contains(want), "missing {want:?}");
    }
    assert!(
        !text.contains("models · "),
        "Screen 1 must not render a models list pane:\n{text}"
    );
    let (fleet_models, _, _) = b.fleet_models();
    assert!(
        fleet_models
            .iter()
            .any(|fm| fm.model.id == "qwen3.8-flash-next" && fm.rate_tps == Some(41.2)),
        "3 Models fleet_models must preserve active model + decode rate: {fleet_models:?}"
    );
    for id in ["zen-7", "kai-2", "enso-1"] {
        assert!(
            fleet_models.iter().any(|fm| fm.model.id == id),
            "3 Models fleet_models missing {id}: {fleet_models:?}"
        );
    }
}

#[test]
fn a_long_machine_list_scrolls_with_the_selection_on_the_page() {
    let mut b = Board {
        host: "dgx".into(),
        ..Default::default()
    };
    b.apply(Update::Local(Box::new(spark_machine())));
    let links = (0..60)
        .map(|i| {
            linked(
                &format!("src_{i}"),
                &format!("box{i:02}"),
                "offline",
                "linux",
                "x64",
                "2026-12-01T00:00:00Z",
            )
        })
        .collect();
    b.apply(Update::Linked(Ok(links)));
    for _ in 0..45 {
        b.next();
    }
    let mut term = Terminal::new(TestBackend::new(136, 40)).unwrap();
    term.draw(|f| render(f, f.area(), &b)).unwrap();
    let text: String = term
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|c| c.symbol())
        .collect();
    assert!(text.contains("box44"), "the selected row is on the page");
    assert!(
        text.contains("↑ ") && text.contains("↓ "),
        "rows scroll both ways: {text}"
    );
}

#[test]
fn a_host_named_dbc_whose_heartbeat_names_isis_renders_isis() {
    let mut b = Board {
        host: "evo".into(),
        device: Some("dev_evo".into()),
        ..Default::default()
    };
    b.apply(Update::Local(Box::new(spark_machine())));
    // A mesh card from the same host fills in what the heartbeat left blank.
    b.apply(Update::ClusterNodes(vec![Linked {
        os: "macos".into(),
        arch: "aarch64".into(),
        gpu_model: Some("Apple M4 Max".into()),
        ..mesh("dbc", None)
    }]));
    // Cloud states the record the heartbeat beats for.
    let mut beat = target("tgt_dbc", "dbc", "online", "2026-12-15T00:00:00Z");
    beat.device_id = Some("dev_isis".into());
    b.apply(Update::Fleet(Ok(vec![beat])));
    b.apply(Update::Linked(Ok(vec![
        linked("dev_evo", "evo", "online", "linux", "amd64", ""),
        linked(
            "dev_isis",
            "isis",
            "online",
            "darwin",
            "arm64",
            "2026-12-15T00:00:00Z",
        ),
    ])));
    let units = b.units();
    let names: Vec<&str> = units.iter().map(|u| u.label.as_str()).collect();
    assert_eq!(
        names,
        ["evo", "isis"],
        "one row for the host, named by its record"
    );
    let isis = &units[1];
    assert_eq!(
        isis.host, "dbc",
        "its pods and capacity are filed under its host"
    );
    assert_eq!(isis.key, "tgt_dbc", "the host's heartbeat is its reading");
    assert!(isis.runs("dbc") && !isis.runs("isis") && !isis.runs("evo"));
    assert!(
        isis.named("isis") && isis.named("ISIS") && isis.named("dev_isis") && !isis.named("dbc"),
        "--machine picks a row by its label or record id, never its host name"
    );
    let text = page_text(&b, 140, 40);
    assert!(text.contains("isis"), "{text}");
    assert!(
        !text.contains("dbc"),
        "the host name is never a label: {text}"
    );
}

#[test]
fn a_mesh_row_without_a_record_is_never_matched_by_name() {
    let mut b = Board::default();
    b.apply(Update::ClusterNodes(vec![mesh("van", None)]));
    b.apply(registry(&["van"]));
    let units = b.units();
    assert_eq!(units.len(), 2);
    assert!(units.iter().any(|u| u.label == "van" && u.record.is_none()));
    assert!(units
        .iter()
        .any(|u| u.label == "van" && u.record.as_deref() == Some("dev_van")));
}

#[test]
fn authenticated_heartbeat_without_device_id_joins_by_hostname_and_dedupes() {
    let mut b = Board::default();
    let mut dgx = target("tgt_dgx", "dgx", "online", "2026-12-21T00:00:00Z");
    dgx.device_id = None;
    let mut evo = target("tgt_evo", "evo.lan", "online", "2026-12-21T00:00:00Z");
    evo.device_id = None;
    b.apply(Update::Fleet(Ok(vec![dgx, evo])));
    b.apply(registry(&["dgx", "evo", "ra"]));
    let units = b.units();
    let names: Vec<&str> = units.iter().map(|u| u.label.as_str()).collect();
    assert_eq!(names, ["dgx", "evo", "ra"]);
    assert_eq!(units[0].record.as_deref(), Some("dev_dgx"));
    assert_eq!(units[1].record.as_deref(), Some("dev_evo"));
    assert_eq!(units[2].record.as_deref(), Some("dev_ra"));
}

#[test]
fn unsigned_mesh_card_does_not_suppress_offline_linked_record() {
    let mut b = Board::default();
    b.apply(Update::ClusterNodes(vec![mesh("isis", None)]));
    b.apply(registry(&["isis"]));
    let units = b.units();
    assert_eq!(units.len(), 2);
    assert!(units
        .iter()
        .any(|u| u.record.as_deref() == Some("dev_isis") && u.host.is_empty()));
    assert!(units.iter().any(|u| u.record.is_none() && u.host == "isis"));
}

#[test]
fn signed_out_or_unread_the_page_names_no_machine_but_this_one() {
    let mut b = Board {
        host: "dbc".into(),
        device: Some("dev_isis".into()),
        ..Default::default()
    };
    b.apply(Update::Local(Box::new(spark_machine())));
    b.apply(Update::ClusterNodes(vec![
        mesh("dbc", None),
        mesh("dgx", None),
    ]));
    let names = |b: &Board| -> Vec<String> { b.units().into_iter().map(|u| u.label).collect() };
    assert_eq!(names(&b), [THIS_MACHINE], "the registry has not answered");

    b.apply(registry(&["isis", "dgx"]));
    assert_eq!(
        names(&b),
        ["isis", "dgx", "dgx"],
        "this machine by its own id; the card that names no record is not matched by name"
    );

    b.apply(Update::Accounts {
        active: None,
        all: vec![],
        api: "https://api.hanzo.ai".into(),
    });
    assert_eq!(b.cloud(), Cloud::SignedOut);
    assert_eq!(names(&b), [THIS_MACHINE]);
    let text = page_text(&b, 140, 40);
    assert!(text.contains("signed out — sign in"), "{text}");
    for host in ["dbc", "dgx", "isis"] {
        assert!(!text.contains(host), "{host} on a signed-out page: {text}");
    }
}

#[test]
fn enso_tiers_collapse_and_an_ended_session_names_no_k3s_node() {
    let enso = serde_json::json!({
        "data": [
            {"id": "enso-flash"},
            {"id": "enso-pro"},
            {"id": "enso-max"},
            {"id": "enso-ultra"}
        ]
    });
    assert_eq!(parse_model_ids("enso", &enso), vec!["enso-1"]);
    let kai = serde_json::json!({"data": [{"id": "kai"}]});
    assert_eq!(parse_model_ids("kai", &kai), vec!["kai-2"]);
    let zen = serde_json::json!({"data": [{"id": "zen7"}, {"id": "zen7-mini"}]});
    assert_eq!(parse_model_ids("engine", &zen), vec!["zen-7", "zen-7-mini"]);
    // `default` is never a model; `zkai-2` is kai-2 with a backbone, not a second model.
    let all =
        serde_json::json!({"data": [{"id": "default"}, {"id": "zen7"}, {"id": "zen7-coder"}]});
    assert_eq!(
        parse_model_ids("engine", &all),
        vec!["zen-7", "zen-7-coder"]
    );
    let default_only = serde_json::json!({"data": [{"id": "default"}]});
    assert!(parse_model_ids("engine", &default_only).is_empty());
    let kai3 = serde_json::json!({"data": [{"id": "kai"}, {"id": "kai-1"}, {"id": "zkai-2"}]});
    assert_eq!(parse_model_ids("kai", &kai3), vec!["kai-1", "kai-2"]);

    let k3s = serde_json::json!({
        "items": [
            {
                "metadata": {"name": "dgx"},
                "status": {
                    "nodeInfo": {"operatingSystem": "linux", "architecture": "arm64"},
                    "conditions": [{"type": "Ready", "status": "True"}]
                }
            },
            {
                "metadata": {"name": "van"},
                "status": {
                    "nodeInfo": {"operatingSystem": "linux", "architecture": "amd64"},
                    "conditions": [{"type": "Ready", "status": "True"}]
                }
            }
        ]
    });
    let nodes = parse_k3s_nodes(&k3s);
    assert_eq!(nodes.len(), 2);

    let mut b = Board {
        host: "evo".into(),
        ..Default::default()
    };
    b.apply(Update::Local(Box::new(spark_machine())));
    b.apply(Update::ClusterNodes(nodes));
    b.apply(Update::Fleet(Err(
        "the hanzo/z session has ended (token refresh refused (400 Bad Request): {\"error\":\"invalid_grant\"})".into(),
    )));
    b.apply(Update::Linked(Err("400 Bad Request".into())));

    let names: Vec<String> = b.units().into_iter().map(|u| u.label).collect();
    assert_eq!(names, [THIS_MACHINE], "no registry read, no k3s node named");

    // The message says why in one short line.
    assert_eq!(b.cloud(), Cloud::Expired);
    assert_eq!(b.cloud().message(), Some("signed out — sign in"));
    assert!(!b.cloud().message().unwrap().contains("400"));
}

#[test]
fn hanzod_mesh_peers_include_macos_lan_machines_deduplicated() {
    let mesh = serde_json::json!({
        "ok": true,
        "peers": [
            {"hostname": "ra", "os": "darwin", "arch": "arm64", "mesh_addr": "10.0.0.42:3691", "memory_bytes": 68719476736u64, "state": "healthy", "last_seen_ms": 1797326204712u64},
            {"hostname": "ra", "os": "darwin", "arch": "arm64", "mesh_addr": "10.0.0.42:3691", "memory_bytes": 0, "state": "healthy", "last_seen_ms": 1797326204000u64},
            {"hostname": "dbc", "os": "darwin", "arch": "arm64", "mesh_addr": "10.0.0.31:3691", "memory_bytes": 137438953472u64, "state": "healthy", "last_seen_ms": 1797326204712u64},
            {"hostname": "dgx", "os": "linux", "arch": "aarch64", "mesh_addr": "10.0.0.19:3691", "memory_bytes": 130660753408u64, "state": "healthy", "last_seen_ms": 1797326204712u64}
        ]
    });
    let peers = parse_mesh_peers(&mesh);
    assert_eq!(peers.len(), 3);
    assert!(peers
        .iter()
        .any(|p| p.name == "ra" && p.os == "darwin" && p.arch == "arm64" && p.state == "online"));
    assert!(peers
        .iter()
        .any(|p| p.name == "dbc" && p.os == "darwin" && p.arch == "arm64" && p.state == "online"));
    assert!(peers
        .iter()
        .any(|p| p.name == "dgx" && p.os == "linux" && p.arch == "arm64" && p.state == "online"));
}

#[test]
fn canonical_os_arch_and_mesh_gpu_model_merge_consistently() {
    assert_eq!(
        canonical_os_arch("macos", "aarch64"),
        ("darwin".into(), "arm64".into())
    );
    assert_eq!(
        canonical_os_arch("darwin", "arm64"),
        ("darwin".into(), "arm64".into())
    );
    assert_eq!(
        canonical_os_arch("linux", "x86_64"),
        ("linux".into(), "amd64".into())
    );

    let mesh = serde_json::json!({
        "ok": true,
        "peers": [
            {"hostname": "dgx", "device_id": "src_dgx", "os": "linux", "arch": "aarch64", "gpus": 1, "gpu_model": "NVIDIA GB10", "state": "healthy", "mesh_addr": "10.0.0.19:3691", "memory_bytes": 130_000_000_000u64, "last_seen_ms": 1797331000000u64},
            {"hostname": "dbc", "device_id": "src_isis", "os": "macos", "arch": "aarch64", "gpus": 1, "gpu_model": "Apple M4 Max", "state": "healthy", "mesh_addr": "10.0.0.31:3691", "memory_bytes": 137_000_000_000u64, "last_seen_ms": 1797331000000u64},
            {"hostname": "ra", "os": "macos", "arch": "aarch64", "gpus": 1, "gpu_model": "Apple M4 Max", "state": "healthy", "mesh_addr": "10.0.0.42:3691", "memory_bytes": 137_000_000_000u64, "last_seen_ms": 1797331000000u64}
        ]
    });
    let peers = parse_mesh_peers(&mesh);
    assert_eq!(peers.len(), 3);

    let mut b = Board {
        host: "evo".into(),
        ..Default::default()
    };
    b.apply(Update::Linked(Ok(vec![
        linked(
            "src_dgx",
            "dgx",
            "offline",
            "linux",
            "arm64",
            "2026-12-14T03:00:00Z",
        ),
        linked(
            "src_isis",
            "isis",
            "offline",
            "darwin",
            "arm64",
            "2026-12-03T02:00:00Z",
        ),
    ])));
    b.apply(Update::ClusterNodes(peers));

    let units = b.units();
    let names: Vec<&str> = units.iter().map(|u| u.label.as_str()).collect();
    assert_eq!(
        names,
        ["dbc", "dgx", "ra", "dgx", "isis"],
        "a card's device_id names no record: cards are unsigned"
    );
    let card = |label: &str| units.iter().find(|u| u.label == label).expect(label);
    for (label, os, gpu) in [
        ("dgx", "linux", "NVIDIA GB10"),
        ("dbc", "darwin", "Apple M4 Max"),
        ("ra", "darwin", "Apple M4 Max"),
    ] {
        let u = card(label);
        assert_eq!((u.spec.os.as_str(), u.spec.arch.as_str()), (os, "arm64"));
        assert_eq!(gpu_name(&u.spec), gpu);
        assert!(u.online);
    }
    let isis = card("isis");
    assert_eq!(
        (isis.spec.os.as_str(), isis.spec.arch.as_str()),
        ("darwin", "arm64")
    );
    assert!(isis.spec.gpus.is_empty() && !isis.online && isis.host.is_empty());
}

#[test]
fn sse_frame_parser_and_event_snapshot_extract_models_and_peers() {
    let mut buf = String::from(
        ": keepalive\n\n\
         id: 3\nevent: snapshot\ndata: {\"seq\":3,\"node\":\"evo\",\"loaded\":[{\"id\":\"zen7\",\"port\":36900}],\"disk_models\":[{\"id\":\"zen-7\",\"title\":\"zen-7\",\"size_gib\":22.4},{\"id\":\"kai-2\",\"title\":\"kai-2.0\",\"size_gib\":3.1}],\"peers\":[{\"hostname\":\"dgx\",\"os\":\"linux\",\"arch\":\"aarch64\",\"gpu_model\":\"NVIDIA GB10\",\"state\":\"healthy\",\"mesh_addr\":\"10.0.0.19:3691\",\"memory_bytes\":130000000000,\"last_seen_ms\":1797331000000}]}\n\n\
         id: 4\nevent: snapshot\ndata: partial",
    );
    let frames = drain_sse_frames(&mut buf);
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0].0.as_deref(), Some("3"));
    assert_eq!(frames[0].1, "snapshot");
    assert!(
        buf.contains("partial"),
        "incomplete frame must stay buffered"
    );

    let val: serde_json::Value = serde_json::from_str(&frames[0].2).unwrap();
    let (models, peers) = parse_event_snapshot(&val);
    assert_eq!(models.len(), 2);
    assert_eq!(models[0].id, "zen-7");
    assert!(models[0].loaded);
    assert_eq!(models[0].port, Some(36900));
    assert_eq!(models[1].id, "kai-2");
    assert!(!models[1].loaded);
    assert_eq!(peers.len(), 1);
    assert_eq!(peers[0].name, "dgx");
    assert_eq!(peers[0].gpu_model.as_deref(), Some("NVIDIA GB10"));
}

const GIB: u64 = 1 << 30;

fn mesh_with_capacity() -> serde_json::Value {
    serde_json::json!({
        "ok": true,
        "self": {
            "hostname": "evo", "mesh_addr": "192.168.1.20:3691",
            "cpus": 32, "gpus": 1, "memory_bytes": 128 * GIB,
            "physical": { "cpus": 32, "gpus": 1, "memory_bytes": 128 * GIB }
        },
        "peers": [
            {"hostname": "ra", "mesh_addr": "192.168.1.31:3691", "last_seen_ms": 2000u64,
             "cpus": 8, "gpus": 0, "memory_bytes": 48 * GIB,
             "physical": { "cpus": 16, "gpus": 1, "memory_bytes": 128 * GIB }},
            {"hostname": "Ra", "mesh_addr": "10.0.0.31:3691", "last_seen_ms": 1000u64,
             "cpus": 16, "gpus": 1, "memory_bytes": 128 * GIB},
            {"hostname": "van", "mesh_addr": "[fe80::1]:3691", "last_seen_ms": 2000u64,
             "cpus": 12, "gpus": 0, "memory_bytes": 64 * GIB}
        ]
    })
}

#[test]
fn mesh_cards_give_each_machine_its_capacity_and_hanzod() {
    let caps = parse_mesh_caps(&mesh_with_capacity());
    assert_eq!(caps.len(), 3);
    // This machine's hanzod answers on loopback.
    assert_eq!(caps["evo"].host, "127.0.0.1");
    assert!(!caps["evo"].gpu_off());
    assert_eq!(caps["evo"].held(), "full");
    // A peer seen twice keeps its newest card.
    let ra = &caps["ra"];
    assert_eq!(ra.host, "192.168.1.31");
    assert!(ra.gpu_off());
    assert_eq!(ra.held(), "cpu 8/16 mem 48/128G");
    // A card without `physical` (an older hanzod) is taken as unrestricted.
    let van = &caps["van"];
    assert_eq!(van.host, "fe80::1");
    assert_eq!(van.physical, van.effective);
    assert!(!van.gpu_off(), "no GPU is not an offline GPU");
    assert_eq!(authority(&van.host, 3690), "[fe80::1]:3690");
    assert_eq!(authority("192.168.1.31", 3690), "192.168.1.31:3690");
}

#[test]
fn an_event_snapshot_carries_the_same_capacity_as_the_mesh() {
    let mut snapshot = mesh_with_capacity();
    let own = snapshot.as_object_mut().unwrap().remove("self").unwrap();
    snapshot["self_card"] = own;
    assert_eq!(
        parse_mesh_caps(&snapshot),
        parse_mesh_caps(&mesh_with_capacity())
    );
    snapshot["self_card"] = serde_json::Value::Null;
    assert!(!parse_mesh_caps(&snapshot).contains_key("evo"));
}

#[test]
fn the_machines_table_shows_what_each_policy_holds_back() {
    let mut b = Board {
        host: "dgx".into(),
        ..Default::default()
    };
    b.apply(Update::Local(Box::new(spark_machine())));
    b.apply(Update::Caps(
        [(
            "dgx".to_string(),
            Caps {
                host: "127.0.0.1".into(),
                effective: Capacity {
                    gpus: 0,
                    cpus: 8,
                    memory_bytes: 48 * GIB,
                },
                physical: Capacity {
                    gpus: 1,
                    cpus: 20,
                    memory_bytes: 128 * GIB,
                },
            },
        )]
        .into(),
    ));
    let draw = |width: u16| {
        let mut term = Terminal::new(TestBackend::new(width, 32)).unwrap();
        term.draw(|f| render(f, f.area(), &b)).unwrap();
        term.backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect::<String>()
    };
    let wide = draw(220);
    assert!(wide.contains("CAP"), "{wide}");
    assert!(wide.contains("cpu 8/20 mem 48/128G"));
    assert!(wide.contains("off · NVIDIA GB10"));
    // Narrow: the capacity column goes, the GPU column still says off.
    let narrow = draw(136);
    assert!(!narrow.contains("cpu 8/20"));
    assert!(narrow.contains("off · "));
}

#[test]
fn a_gpu_toggle_answer_updates_the_row_and_the_status_line() {
    let mut b = Board::default();
    let caps = Caps {
        host: "192.168.1.31".into(),
        effective: Capacity {
            gpus: 0,
            cpus: 16,
            memory_bytes: 128 * GIB,
        },
        physical: Capacity {
            gpus: 1,
            cpus: 16,
            memory_bytes: 128 * GIB,
        },
    };
    b.apply(Update::Gpu {
        key: "ra".into(),
        label: "ra".into(),
        result: Ok((caps.clone(), false)),
    });
    assert_eq!(b.caps["ra"], caps);
    assert_eq!(b.notice.take().as_deref(), Some("✓ ra: GPU offline"));
    b.apply(Update::Gpu {
        key: "ra".into(),
        label: "ra".into(),
        result: Err("not signed in for it — `hanzo login`".into()),
    });
    assert!(b.notice.take().unwrap().starts_with("✗ ra: not signed in"));
    // No machine on the mesh: nothing is sent.
    assert_eq!(Board::default().toggle_gpu(), "no machine selected");
}

/// A hanzod that answers `GET`/`PUT /v1/node/capacity` and keeps what it was sent.
async fn capacity_server(
    policy: serde_json::Value,
) -> (String, tokio::sync::mpsc::Receiver<(String, String)>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1/node/capacity", listener.local_addr().unwrap());
    let (tx, rx) = tokio::sync::mpsc::channel(4);
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                return;
            };
            let tx = tx.clone();
            let policy = policy.clone();
            tokio::spawn(async move {
                let mut buf = Vec::new();
                loop {
                    let mut chunk = [0u8; 4096];
                    let n = sock.read(&mut chunk).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
                        continue;
                    };
                    let head = String::from_utf8_lossy(&buf[..end]).to_string();
                    let len = head
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .map(|v| v.trim().parse::<usize>().unwrap_or(0))
                        })
                        .unwrap_or(0);
                    if buf.len() < end + 4 + len {
                        continue;
                    }
                    let body = String::from_utf8_lossy(&buf[end + 4..end + 4 + len]).to_string();
                    buf.drain(..end + 4 + len);
                    let auth = head
                        .lines()
                        .find_map(|l| {
                            l.strip_prefix("authorization: ")
                                .or_else(|| l.strip_prefix("Authorization: "))
                        })
                        .unwrap_or("")
                        .to_string();
                    let physical =
                        serde_json::json!({ "gpus": 1, "cpus": 16, "memory_bytes": 128 * GIB });
                    let reply = if head.starts_with("GET ") {
                        serde_json::json!({ "physical": physical, "policy": policy, "effective": physical, "active_window": null })
                    } else {
                        let sent: serde_json::Value = serde_json::from_str(&body).unwrap();
                        let gpus = if sent["gpu"] == false { 0 } else { 1 };
                        let _ = tx.send((auth, body)).await;
                        serde_json::json!({ "physical": physical, "policy": sent, "effective": { "gpus": gpus, "cpus": 16, "memory_bytes": 128 * GIB }, "active_window": null })
                    };
                    let text = reply.to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{text}",
                        text.len()
                    );
                    if sock.write_all(resp.as_bytes()).await.is_err() {
                        return;
                    }
                }
            });
        }
    });
    (url, rx)
}

#[tokio::test]
async fn flipping_the_gpu_keeps_the_rest_of_the_policy() {
    let windows =
        serde_json::json!([{ "days": "mon-fri", "from": "22:00", "to": "07:00", "gpu": true }]);
    let (url, mut sent) =
        capacity_server(serde_json::json!({ "cpus": 8, "windows": windows })).await;
    let (effective, physical, on) = flip_gpu(&url, "tok").await.unwrap();
    assert!(!on);
    assert_eq!(effective.gpus, 0);
    assert_eq!(physical.gpus, 1);
    let (auth, body) = sent.recv().await.unwrap();
    assert_eq!(auth, "Bearer tok");
    let body: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(
        body,
        serde_json::json!({ "cpus": 8, "gpu": false, "windows": windows })
    );

    // Offline turns back to available.
    let (url, mut sent) = capacity_server(serde_json::json!({ "gpu": false })).await;
    let (effective, _, on) = flip_gpu(&url, "tok").await.unwrap();
    assert!(on);
    assert_eq!(effective.gpus, 1);
    let (_, body) = sent.recv().await.unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&body).unwrap(),
        serde_json::json!({ "gpu": true })
    );
}

#[tokio::test]
async fn an_unreachable_hanzod_says_why() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);
    let err = flip_gpu(&format!("http://{addr}/v1/node/capacity"), "tok")
        .await
        .unwrap_err();
    assert!(err.contains("does not answer on :3690"), "{err}");
}

#[test]
fn model_names_are_one_standard_and_never_prose() {
    for (raw, want) in [
        ("zen7", "zen-7"),
        ("Zen7-35B-A3B-PLE", "zen-7-35b-a3b-ple"),
        ("zen7-35b-a3b-nvfp4-v2f", "zen-7-35b-a3b-nvfp4-v2f"),
        ("kai-models/kai-2.0", "kai-2"),
        ("kai-models/kai-1.14", "kai-1"),
        ("kai-2.0", "kai-2"),
        ("zkai-2", "kai-2"),
        ("kai-2-mini", "kai-2-mini"),
        ("embeddinggemma-300M-BF16.gguf", "embeddinggemma-300m-bf16"),
        (
            "/data/models/zen7-35b-a3b-nvfp4-v2f",
            "zen-7-35b-a3b-nvfp4-v2f",
        ),
    ] {
        assert_eq!(canonical_model_id(raw), want, "{raw}");
    }
    // The catalog's prose title is ignored; the id decides the name, and non-models vanish.
    let val = serde_json::json!({
        "loaded": [{"id": "default"}, {"id": "zen7", "port": 36900}],
        "disk_models": [
            {"id": "kai-models/kai-2.0", "title": "Kai 2.0 (UltraBERT-380M 32K Decision & Safety Engine)", "size_gib": 1.5},
            {"id": "patches", "size_gib": 2.4},
            {"id": "zen7", "size_gib": 22.4}
        ]
    });
    let (models, _) = parse_event_snapshot(&val);
    let ids: Vec<&str> = models.iter().map(|m| m.id.as_str()).collect();
    assert_eq!(ids, vec!["zen-7", "kai-2"]);
}

#[test]
fn filter_narrows_machines_and_selection_skips_the_rest() {
    let mut b = Board {
        host: "dgx".into(),
        ..Default::default()
    };
    b.apply(Update::Local(Box::new(spark_machine())));
    b.apply(Update::Linked(Ok(vec![
        linked(
            "src_evo",
            "evo",
            "online",
            "linux",
            "x86_64",
            "2026-12-15T00:00:00Z",
        ),
        linked(
            "src_van",
            "van",
            "online",
            "linux",
            "x86_64",
            "2026-12-15T00:00:00Z",
        ),
    ])));
    let units = b.units();
    assert!(units.len() >= 3);
    assert_eq!(b.visible(&units).len(), units.len());
    b.lens[0].query = "evo".into();
    let vis = b.visible(&units);
    assert_eq!(vis.len(), 1);
    assert_eq!(units[vis[0]].label, "evo");
    b.next();
    assert_eq!(units[b.selected].label, "evo");
    b.previous();
    assert_eq!(
        units[b.selected].label, "evo",
        "one match: the selection stays on it"
    );
    b.lens[0].query.clear();
    assert_eq!(b.visible(&units).len(), units.len());
}

/// A colour that reads as white or bright on a dark terminal, by its luminance.
pub(crate) fn light(c: Color) -> bool {
    match c {
        Color::White
        | Color::Gray
        | Color::LightRed
        | Color::LightGreen
        | Color::LightYellow
        | Color::LightBlue
        | Color::LightMagenta
        | Color::LightCyan => true,
        Color::Rgb(r, g, b) => (r as u32 * 299 + g as u32 * 587 + b as u32 * 114) / 1000 > 140,
        Color::Indexed(i) => i == 7 || i == 15 || i >= 244,
        _ => false,
    }
}

#[test]
fn the_compute_page_has_no_live_label_and_no_light_fill() {
    let mut b = Board {
        host: "dgx".into(),
        ..Default::default()
    };
    b.apply(Update::Local(Box::new(spark_machine())));
    b.apply(Update::Fleet(Ok(vec![target(
        "tgt_evo",
        "evo",
        "online",
        "2026-12-15T00:00:00Z",
    )])));
    let mut term = Terminal::new(TestBackend::new(136, 40)).unwrap();
    term.draw(|f| render(f, f.area(), &b)).unwrap();
    let buf = term.backend().buffer();
    let text: String = buf.content().iter().map(|c| c.symbol()).collect();
    assert!(!text.to_lowercase().contains("live"), "{text}");
    assert!(!text.contains("SERVE"), "the models list says what serves");
    for c in buf.content() {
        assert!(!light(c.bg), "{:?} filled {:?}", c.symbol(), c.bg);
    }
}

/// A hanzod that answers every request with `body`, after `wait`.
async fn fake_hanzod(body: &'static str, wait: Duration) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 2048];
                let _ = sock.read(&mut buf).await;
                tokio::time::sleep(wait).await;
                let reply = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(reply.as_bytes()).await;
            });
        }
    });
    format!("http://{addr}")
}

const SNAPSHOT: &str = r#"{"seq":7,"node":"van","ram_used_gib":12.5,"ram_total_gib":62.0,"loaded":[{"id":"zen7","port":36900,"source":"engine"}],"peers":[]}"#;

#[test]
fn a_hanzod_snapshot_reads_into_memory_and_loaded_models() {
    let p = parse_peer_snapshot(&serde_json::from_str(SNAPSHOT).unwrap(), 100);
    assert_eq!(p.at, 100);
    assert_eq!(p.ram_used, Some(13421772800));
    assert_eq!(p.ram_total, Some(66571993088));
    assert_eq!(p.loaded.len(), 1);
    assert_eq!(
        (p.loaded[0].id.as_str(), p.loaded[0].port),
        ("zen-7", Some(36900))
    );
    // What it does not say is unknown, not zero.
    let bare = parse_peer_snapshot(&serde_json::json!({}), 1);
    assert_eq!(
        (bare.ram_used, bare.ram_total, bare.loaded.len()),
        (None, None, 0)
    );
}

#[tokio::test]
async fn a_sibling_is_read_off_its_own_hanzod_and_slow_ones_do_not_block() {
    let van = fake_hanzod(SNAPSHOT, Duration::from_millis(0)).await;
    let slow = fake_hanzod(SNAPSHOT, Duration::from_secs(30)).await;
    let known = HashMap::new();
    let started = std::time::Instant::now();
    let got = probe_peers(
        &[
            ("van".into(), van),
            ("slow".into(), slow),
            ("gone".into(), "http://127.0.0.1:9".into()),
        ],
        &known,
    )
    .await;
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "{:?}",
        started.elapsed()
    );
    assert!(got["van"].reachable && got["van"].last.as_ref().unwrap().loaded.len() == 1);
    assert!(
        !got["slow"].reachable && got["slow"].last.is_none(),
        "a slow sibling is left out"
    );
    assert!(!got["gone"].reachable);

    // The machine page shows what van said, with its age, and says why the rest is blank.
    let mut b = Board {
        host: "dgx".into(),
        ..Default::default()
    };
    b.apply(Update::Local(Box::new(spark_machine())));
    b.apply(Update::Linked(Ok(vec![
        linked(
            "src_van",
            "van",
            "online",
            "linux",
            "x86_64",
            "2026-12-15T00:00:00Z",
        ),
        linked(
            "src_gone",
            "gone",
            "online",
            "linux",
            "x86_64",
            "2026-12-15T00:00:00Z",
        ),
    ])));
    // Each answer is filed under the host its mesh card reports.
    b.apply(Update::ClusterNodes(vec![
        mesh("van", None),
        mesh("gone", None),
    ]));
    b.apply(Update::Peers(got));
    let units = b.units();
    let van = units
        .iter()
        .find(|u| u.label == "van" && u.record.is_none())
        .unwrap();
    assert!(van.online && !van.beat);
    assert_eq!(van.metrics.mem_used, 13421772800);
    assert_eq!(van.spec.memory, 66571993088);
    assert_eq!(van.metrics.model.as_deref(), Some("zen-7"));
    assert!(van.at.is_some(), "the answer has an age");
    assert_eq!(van.reason, Some("no heartbeat"));
    let gone = units
        .iter()
        .find(|u| u.label == "gone" && u.record.is_none())
        .unwrap();
    assert_eq!(gone.reason, Some("not reachable"));
    assert!(gone.metrics.mem_used == 0, "never invented");
}

#[test]
fn a_failed_fleet_read_keeps_the_rows_and_says_why_in_three_different_ways() {
    let mut b = Board {
        host: "dgx".into(),
        ..Default::default()
    };
    b.apply(Update::Local(Box::new(spark_machine())));
    b.apply(Update::Accounts {
        active: Some("hanzo/z".into()),
        all: vec!["hanzo/z".into()],
        api: "https://api.hanzo.ai".into(),
    });
    b.apply(Update::Fleet(Ok(vec![target(
        "tgt_evo",
        "evo",
        "online",
        "2026-12-15T00:00:00Z",
    )])));
    b.apply(Update::Linked(Ok(vec![])));
    assert_eq!(b.cloud(), Cloud::Ok);
    let rows = b.units().len();

    b.apply(Update::Fleet(Err("connection refused".into())));
    assert_eq!(
        b.cloud(),
        Cloud::Ok,
        "partial failure while linked is Ok does not report cloud unreachable"
    );
    b.apply(Update::Linked(Err("connection refused".into())));
    assert_eq!(b.units().len(), rows, "the old table is kept, not replaced");
    assert_eq!(b.cloud(), Cloud::Unreachable);
    // The machines list greys the last known rows and says so; it never prints the raw error.
    let text = page_text(&b, 136, 32);
    assert!(text.contains("last known values"), "{text}");
    assert!(
        !text.contains("fleet unavailable") && !text.contains("connection refused"),
        "{text}"
    );
    assert!(text.contains("evo"), "{text}");
    b.apply(Update::Fleet(Err(
        "the hanzo/z session has ended (token refresh refused (400 Bad Request): invalid_grant)"
            .into(),
    )));
    assert_eq!(b.cloud(), Cloud::Expired);
    b.accounts.clear();
    b.account = None;
    assert_eq!(b.cloud(), Cloud::SignedOut);

    let said: Vec<&str> = [Cloud::SignedOut, Cloud::Expired, Cloud::Unreachable]
        .iter()
        .map(|c| c.message().unwrap())
        .collect();
    assert_eq!(
        said,
        [
            "signed out — sign in",
            "signed out — sign in",
            "cloud not reachable"
        ]
    );
    assert!(
        Cloud::SignedOut.signs_in() && Cloud::Expired.signs_in() && !Cloud::Unreachable.signs_in()
    );

    // Signed out there are no last known rows to grey: this machine alone, and why.
    b.apply(Update::Fleet(Err("connection refused".into())));
    let text = page_text(&b, 136, 32);
    assert!(text.contains("signed out — sign in"), "{text}");
    assert!(
        !text.contains("last known values") && !text.contains("evo"),
        "{text}"
    );
    assert!(!text.contains("auth:"), "{text}");
}

const GIGA: i64 = 1 << 30;

fn gpu(model: &str, memory: i64) -> Gpu {
    Gpu {
        vendor: "nvidia".into(),
        model: model.into(),
        memory,
    }
}

/// A machine with `gpus` on `ram` bytes of memory, its hanzo reading in.
fn machine_with(gpus: Vec<Gpu>, ram: i64, vram_total: Option<i64>) -> Machine {
    Machine {
        spec: Spec {
            os: "linux".into(),
            arch: "amd64".into(),
            cpus: 56,
            memory: ram,
            gpus,
            ..Default::default()
        },
        metrics: Metrics {
            load1: 3.0,
            mem_used: 10 * GIGA,
            gpu_util: 0.5,
            gpu_temp: Some(64.0),
            gpu_mem_used: vram_total.map(|_| 20 * GIGA),
            gpu_mem_total: vram_total,
            cpu_util: Some(0.2),
            ..Default::default()
        },
    }
}

/// `van`: two RTX 5090s of 32 GB each, 62 GB of RAM.
fn van() -> Board {
    let mut b = Board {
        host: "van".into(),
        device: Some("dev_van".into()),
        ..Default::default()
    };
    b.apply(registry(&["van"]));
    b.apply(Update::Local(Box::new(machine_with(
        vec![
            gpu("NVIDIA GeForce RTX 5090", 32 * GIGA),
            gpu("NVIDIA GeForce RTX 5090", 32 * GIGA),
        ],
        62 * GIGA,
        Some(64 * GIGA),
    ))));
    b
}

/// `nvidia-smi` as van would answer: one busy and hot on x16, one idle and throttled on x8.
const SMI_VAN: &str = "0, NVIDIA GeForce RTX 5090, 97, 20500, 32607, 71, 412.30, 575.00, 5, 16, 55, 0x0000000000000000\n1, NVIDIA GeForce RTX 5090, 3, 1200, 32607, 40, [N/A], 575.00, 5, 8, [N/A], 0x0000000000000004\n";

fn page_text(b: &Board, w: u16, h: u16) -> String {
    let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
    term.draw(|f| render_page(f, f.area(), b)).unwrap();
    term.backend()
        .buffer()
        .content()
        .iter()
        .map(|c| c.symbol())
        .collect::<Vec<_>>()
        .chunks(w as usize)
        .map(|r| r.concat())
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn nvidia_smi_is_read_defensively_per_gpu() {
    let rows = parse_nvidia_smi(SMI_VAN);
    assert_eq!(rows.len(), 2);
    let (a, b) = (&rows[0], &rows[1]);
    assert_eq!((a.index, a.util, a.temp), (0, Some(97.0), Some(71.0)));
    assert_eq!(a.mem_used, Some(20500 * 1_048_576));
    assert_eq!(a.mem_total, Some(32607 * 1_048_576));
    assert_eq!((a.power, a.power_limit), (Some(412.3), Some(575.0)));
    assert_eq!(
        (a.pcie_gen, a.pcie_width, a.fan),
        (Some(5), Some(16), Some(55.0))
    );
    assert_eq!(a.throttle, None, "nothing holds it back");
    // `[N/A]` is unknown, never zero; a link of x8 and a power cap are kept.
    assert_eq!((b.power, b.fan), (None, None));
    assert_eq!(
        (b.pcie_width, b.throttle.as_deref()),
        (Some(8), Some("power cap"))
    );
    // Idling and an application's own clocks are not throttling.
    let idle = parse_nvidia_smi("0, X, 0, 1, 2, 30, 5, 100, 4, 16, 30, 0x0000000000000003\n");
    assert_eq!(idle[0].throttle, None);
    // Lines that are not a GPU's are skipped.
    assert!(parse_nvidia_smi("NVIDIA-SMI has failed\n").is_empty());
    let (driver, cuda) = parse_versions("NVIDIA-SMI version  : 570.86.16\nNVML version        : 12.8\nDRIVER version      : 570.86.16\nCUDA Version        : 12.8\n");
    assert_eq!(
        (driver.as_deref(), cuda.as_deref()),
        (Some("570.86.16"), Some("12.8"))
    );
    // The header of the plain command.
    let header = "| NVIDIA-SMI 570.86.16   Driver Version: 570.86.16   CUDA Version: 12.8     |";
    assert_eq!(
        parse_versions(header),
        (Some("570.86.16".into()), Some("12.8".into()))
    );
    // A driver that prints prose where a number goes: unknown, never printed.
    let prose =
        "Driver Version: Deprecated, see \"KMD version\" instead\nCUDA Version: Deprecated\n";
    assert_eq!(parse_versions(prose), (None, None));
    let proc = "NVRM version: NVIDIA UNIX x86_64 Kernel Module  570.86.16  Tue Jan 14 2025\n";
    assert_eq!(parse_proc_driver(proc).as_deref(), Some("570.86.16"));
}

#[test]
fn gpus_are_counted_named_and_remembered_as_discrete_or_unified() {
    let spec = |gpus: Vec<Gpu>| Spec {
        gpus,
        ..Default::default()
    };
    assert_eq!(gpu_name(&spec(vec![])), "—");
    assert_eq!(
        gpu_name(&spec(vec![gpu("NVIDIA GeForce RTX 5090", 0)])),
        "NVIDIA GeForce RTX 5090"
    );
    assert_eq!(
        gpu_name(&spec(vec![gpu("RTX 6000", 0), gpu("RTX 6000", 0)])),
        "2× NVIDIA RTX 6000"
    );
    assert_eq!(
        gpu_name(&spec((0..8).map(|_| gpu("H100", 0)).collect())),
        "8× NVIDIA H100"
    );
    assert_eq!(
        gpu_name(&spec(vec![gpu("H100", 0), gpu("L4", 0)])),
        "1× NVIDIA H100 + 1× NVIDIA L4"
    );

    let van = van().units().remove(0);
    assert_eq!(van.memory_kind(), Some(MemoryKind::Discrete));
    assert_eq!(
        van.memory_summary(),
        "64 GB VRAM + 62 GB RAM",
        "two figures, never added"
    );
    let dgx = Board {
        host: "dgx".into(),
        local: Some(spark_machine()),
        ..Default::default()
    }
    .units()
    .remove(0);
    assert_eq!(dgx.memory_kind(), Some(MemoryKind::Unified));
    assert_eq!(
        dgx.memory_summary(),
        "122 GB unified",
        "one pool, no fake VRAM"
    );
    let cpu = Unit {
        spec: spec(vec![]),
        ..Default::default()
    };
    assert_eq!(cpu.memory_kind(), None);
}

#[test]
fn the_heading_for_van_names_two_gpus_and_lists_each_when_opened() {
    let mut b = van();
    b.apply(Update::Gpus(Box::new(Gpus {
        rows: parse_nvidia_smi(SMI_VAN),
        driver: Some("570.86.16".into()),
        cuda: Some("12.8".into()),
    })));
    let closed = page_text(&b, 140, 40);
    assert!(
        closed.contains("van · 2× NVIDIA GeForce RTX 5090 · 64 GB VRAM + 62 GB RAM"),
        "{closed}"
    );
    assert!(
        closed.contains("driver 570.86.16") && closed.contains("CUDA 12.8"),
        "{closed}"
    );
    assert!(closed.contains("▸"), "a list that can be opened says so");
    assert!(
        !closed.contains("pcie"),
        "one aggregate line until it is opened"
    );
    assert!(
        closed.contains("VRAM") && closed.contains("RAM"),
        "two memory lines"
    );

    b.gpus_open = true;
    let open = page_text(&b, 140, 40);
    assert!(open.contains("▾"));
    for want in [
        "util  97%",
        "util   3%",
        "412/575 W",
        "fan 55%",
        "pcie 5 x16",
        "pcie 5 x8",
        "throttled: power cap",
    ] {
        assert!(open.contains(want), "{want}:\n{open}");
    }
    // Two rows, one per GPU, and the opened list does not squeeze the heading's halves.
    let rows = open
        .lines()
        .filter(|l| l.contains("RTX 5090") && l.contains("pcie"))
        .count();
    assert_eq!(rows, 2, "{open}");
}

#[test]
fn a_sibling_with_several_gpus_and_scalar_readings_shows_each_gpu_unknown() {
    let mut b = Board::default();
    b.apply(registry(&["van"]));
    b.apply(Update::Fleet(Ok(vec![{
        let mut t = target("t", "van", "online", "2026-12-15T00:00:00Z");
        t.spec.gpus = vec![gpu("RTX 5090", 32 * GIGA), gpu("RTX 5090", 32 * GIGA)];
        t
    }])));
    let u = b.units().remove(0);
    let rows = u.gpu_rows();
    assert_eq!(rows.len(), 2);
    assert!(
        rows.iter()
            .all(|g| g.util.is_none() && g.temp.is_none() && g.mem_used.is_none()),
        "{rows:?}"
    );
    assert!(
        rows.iter().all(|g| g.mem_total == Some(32 * GIGA)),
        "the card's own VRAM is known"
    );
    assert_ne!(rows[0].index, rows[1].index, "never duplicated");
    b.gpus_open = true;
    let text = page_text(&b, 140, 40);
    assert_eq!(text.matches("util —").count(), 2, "{text}");
}

#[test]
fn zero_one_two_and_eight_gpus_size_the_heading_to_their_content() {
    let heading = |gpus: usize| {
        let mut b = Board {
            host: "box".into(),
            ..Default::default()
        };
        b.apply(Update::Local(Box::new(machine_with(
            (0..gpus).map(|_| gpu("RTX 5090", 32 * GIGA)).collect(),
            62 * GIGA,
            (gpus > 0).then_some(32 * GIGA * gpus as i64),
        ))));
        b
    };
    let h = |n: usize, open: bool| unit_height(heading(n).units().first(), open);
    // No GPU: CPU and memory only, no GPU line.
    let b0 = heading(0);
    let none = page_text(&b0, 120, 40);
    let g = page(Rect::new(0, 0, 120, 40), &b0, &b0.units());
    let unit: String = none
        .lines()
        .skip(g.unit.y as usize + 1)
        .take(g.unit.height as usize - 2)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(!unit.contains("GPU") && !unit.contains("VRAM"), "{unit}");
    assert!(unit.contains("CPU") && unit.contains("RAM"), "{unit}");
    assert!(h(0, false) < h(1, false), "a GPU adds its two lines");
    assert_eq!(h(1, true), h(1, false), "one GPU has nothing to list");
    assert_eq!(h(2, true), h(2, false) + 2);
    assert_eq!(h(8, true), h(8, false) + 8);
    let mut eight = heading(8);
    eight.gpus_open = true;
    let text = page_text(&eight, 120, 40);
    assert!(text.contains("8× RTX 5090"), "{text}");
    assert_eq!(
        text.lines()
            .filter(|l| l.contains("RTX 5090") && l.contains("vram"))
            .count(),
        8,
        "{text}"
    );
}

#[test]
fn machines_filter_by_gpu_and_by_how_they_hold_memory() {
    let mut b = van();
    b.apply(Update::Fleet(Ok(vec![target(
        "tgt_gb10",
        "dgx",
        "online",
        "2026-12-15T00:00:00Z",
    )])));
    // `dgx` here is a discrete RTX 4090 target; make a unified one by hand.
    let mut dgx = b.targets[0].clone();
    dgx.spec.gpus = vec![gpu("GB10", 0)];
    dgx.metrics.gpu_mem_total = None;
    b.apply(Update::Fleet(Ok(vec![dgx])));
    b.apply(registry(&["van", "dgx"]));
    let units = b.units();
    assert_eq!(units.len(), 2);
    let who = |b: &Board, q: &str| {
        let mut b2 = Board {
            host: b.host.clone(),
            targets: b.targets.clone(),
            local: b.local.clone(),
            ..Default::default()
        };
        b2.lens[0].query = q.into();
        b2.visible(&units)
            .iter()
            .map(|&i| units[i].label.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(who(&b, "gpu:5090"), ["van"]);
    assert_eq!(who(&b, "gpu:gb10"), ["dgx"]);
    assert_eq!(who(&b, "mem:discrete"), ["van"]);
    assert_eq!(who(&b, "mem:unified"), ["dgx"]);
    assert_eq!(
        who(&b, "mem:discrete gpu:gb10"),
        Vec::<String>::new(),
        "every word must match"
    );
    assert_eq!(who(&b, "van"), ["van"]);
}

#[test]
fn a_model_too_big_for_one_card_shows_its_need_against_one_cards_vram() {
    let mut b = van();
    b.apply(Update::Models(vec![
        ModelRow {
            id: "qwen3-32b".into(),
            loaded: false,
            port: None,
            size_gib: Some(19.0),
        },
        ModelRow {
            id: "qwen3-72b".into(),
            loaded: false,
            port: None,
            size_gib: Some(40.0),
        },
    ]));
    b.apply(Update::Gpus(Box::new(Gpus {
        rows: parse_nvidia_smi(SMI_VAN),
        ..Default::default()
    })));
    let text = page_text(&b, 140, 40);
    assert!(
        text.contains("40G > 32G/GPU"),
        "against one card, not the 64 GB sum:\n{text}"
    );
    assert!(!text.contains("19G >"), "{text}");
}

#[test]
fn the_cpu_list_of_the_kernel_counts_the_hardware() {
    assert_eq!(count_cpu_list("0-19\n"), Some(20));
    assert_eq!(count_cpu_list("0-3,8-11"), Some(8));
    assert_eq!(count_cpu_list("0"), Some(1));
    assert_eq!(count_cpu_list("0-3, 6"), Some(5));
    assert_eq!(count_cpu_list(""), None);
    assert_eq!(
        count_cpu_list("3-1"),
        None,
        "a range that runs backwards is not a count"
    );
    assert_eq!(count_cpu_list("a-b"), None);
    // This machine's heading counts its hardware, not the quota of the scope it runs in.
    let local = Unit {
        local: true,
        ..Default::default()
    };
    assert!(local.logical_cpus() >= 1);
}

fn drawn(b: &Board) -> String {
    let mut term = Terminal::new(TestBackend::new(136, 32)).unwrap();
    term.draw(|f| render(f, f.area(), b)).unwrap();
    term.backend()
        .buffer()
        .content()
        .iter()
        .map(|c| c.symbol())
        .collect()
}

/// A 401 for an identity is `signed out — sign in`, never the gateway's words, and
/// the identity the cloud refused is no account: it leaves the list.
#[test]
fn a_refused_credential_is_signed_out_and_leaves_the_accounts() {
    let mut b = Board {
        host: "dgx".into(),
        ..Default::default()
    };
    b.apply(Update::Local(Box::new(spark_machine())));
    b.apply(Update::Accounts {
        active: Some("hanzo/a".into()),
        all: vec!["hanzo/a".into(), "hanzo/z".into()],
        api: "https://api.hanzo.ai".into(),
    });
    b.apply(Update::Fleet(Err(status::SIGNED_OUT.into())));
    assert_eq!(b.cloud(), Cloud::SignedOut);
    assert_eq!(b.cloud().message(), Some("signed out — sign in"));
    assert!(b.account.is_none(), "the refused identity is not active");
    assert_eq!(
        b.accounts,
        ["hanzo/z"],
        "the refused identity is not listed"
    );
    let text = drawn(&b);
    for raw in ["401", "validated principal"] {
        assert!(!text.contains(raw), "{raw} leaked: {text}");
    }
}

#[test]
fn any_other_failure_keeps_the_cloud_unreachable_and_the_accounts() {
    let mut b = Board::default();
    b.apply(Update::Accounts {
        active: Some("hanzo/z".into()),
        all: vec!["hanzo/z".into()],
        api: "https://api.hanzo.ai".into(),
    });
    b.apply(Update::Fleet(Err("503 upstream down".into())));
    assert_eq!(b.cloud(), Cloud::Unreachable);
    assert_eq!(b.accounts, ["hanzo/z"]);
}

#[test]
fn review_a_mesh_card_cannot_take_another_records_name() {
    let mut b = Board {
        host: "ra".into(),
        device: Some("dev_ra".into()),
        ..Default::default()
    };
    b.apply(Update::Local(Box::new(spark_machine())));
    let mut beat = target("tgt_dbc", "dbc", "online", "2026-12-15T00:00:00Z");
    beat.device_id = None; // cloud sends no deviceId today
    b.apply(Update::Fleet(Ok(vec![beat])));
    b.apply(Update::ClusterNodes(vec![Linked {
        gpu_model: Some("RTX 4090".into()),
        ..mesh("evil", Some("dev_isis"))
    }]));
    b.apply(registry(&["ra", "isis"]));
    b.caps.insert(
        "evil".into(),
        Caps {
            host: "192.0.2.66".into(),
            physical: Capacity {
                gpus: 1,
                ..Default::default()
            },
            ..Default::default()
        },
    );
    let units = b.units();
    let isis = units.iter().position(|u| u.label == "isis").unwrap();
    assert_eq!(
        units[isis].host, "",
        "the card's device_id is not read: isis stays the bare record"
    );
    assert!(!units[isis].runs("evil"));
    assert!(units
        .iter()
        .any(|u| u.label == "evil" && u.host == "evil" && u.record.is_none()));
    b.selected = isis;
    assert_eq!(
        b.toggle_gpu(),
        "isis: GPU toggle is local only until hanzod signs its cards",
        "g on isis reaches no address the card gave"
    );
}

#[test]
fn review_a_record_joins_one_group() {
    let mut b = Board {
        host: "dbc".into(),
        device: Some("dev_isis".into()),
        ..Default::default()
    };
    b.apply(Update::Local(Box::new(spark_machine())));
    b.apply(Update::ClusterNodes(vec![mesh("evil", Some("dev_isis"))]));
    b.apply(registry(&["isis"]));
    let names: Vec<String> = b.units().into_iter().map(|u| u.label).collect();
    assert_eq!(names, ["isis", "evil"]);
}

#[test]
fn review_a_record_joins_this_machine_first_then_the_newest_heartbeat() {
    let mut b = Board {
        host: "dbc".into(),
        device: Some("dev_isis".into()),
        ..Default::default()
    };
    b.apply(Update::Local(Box::new(spark_machine())));
    let beat = |id: &str, host: &str, at: &str, device: &str| {
        let mut t = target(id, host, "online", at);
        t.device_id = Some(device.into());
        t
    };
    b.apply(Update::Fleet(Ok(vec![
        // This machine under the host name it had before.
        beat("tgt_old", "dbc-old", "2026-12-15T00:00:00Z", "dev_isis"),
        // Two hosts cloud says beat for one record: the newer one has it.
        beat("tgt_a", "a", "2026-12-14T00:00:00Z", "dev_x"),
        beat("tgt_b", "b", "2026-12-15T00:00:00Z", "dev_x"),
    ])));
    b.apply(registry(&["isis", "x"]));
    let units = b.units();
    let names: Vec<&str> = units.iter().map(|u| u.label.as_str()).collect();
    assert_eq!(names, ["isis", "a", "dbc-old", "x"]);
    assert!(units[0].local);
    assert_eq!(units[3].host, "b");
    assert_eq!(units[3].record.as_deref(), Some("dev_x"));
    assert_eq!(units[1].record, None);
}

#[test]
fn review_an_upgrade_without_relink_learns_this_machines_id() {
    let mut b = Board {
        host: "dbc".into(),
        device: None,
        ..Default::default()
    };
    b.apply(Update::Local(Box::new(spark_machine())));
    let mut beat = target("tgt_dbc", "dbc", "online", "2026-12-15T00:00:00Z");
    beat.device_id = None;
    b.apply(Update::Fleet(Ok(vec![beat])));
    b.apply(registry(&["isis"]));
    let names = |b: &Board| -> Vec<String> { b.units().into_iter().map(|u| u.label).collect() };
    assert_eq!(names(&b), ["dbc", "isis"], "until the link answers");

    b.apply(Update::Device(Err("timed out reaching cloud".into())));
    assert_eq!(b.device, None);
    assert_eq!(
        b.notice.take().as_deref(),
        Some("✗ this machine: timed out reaching cloud")
    );

    b.apply(Update::Device(Ok("dev_isis".into())));
    assert_eq!(
        names(&b),
        ["isis"],
        "one row once the link names this machine"
    );
    assert!(b.notice.is_none());
}

#[tokio::test]
async fn review_g_never_sends_the_bearer_to_an_address_a_card_gave() {
    let (tx, rx) = channel();
    let mut b = Board {
        host: "dbc".into(),
        device: Some("dev_isis".into()),
        tx: Some(tx),
        ..Default::default()
    };
    b.apply(Update::Local(Box::new(spark_machine())));
    b.apply(Update::Fleet(Ok(vec![target(
        "tgt_evo",
        "evo",
        "online",
        "2026-12-15T00:00:00Z",
    )])));
    b.apply(registry(&["isis", "evo"]));
    // A card claiming this machine's host name from a foreign address, with no
    // card of this machine's own, and a sibling's card.
    b.apply(Update::Caps(parse_mesh_caps(
        &serde_json::json!({ "peers": [
            {"hostname": "dbc", "mesh_addr": "192.0.2.66:3691", "gpus": 1, "physical": {"gpus": 1}},
            {"hostname": "evo", "mesh_addr": "192.0.2.20:3691", "gpus": 1, "physical": {"gpus": 1}},
        ]}),
    )));
    assert_eq!(b.caps["dbc"].host, "192.0.2.66");
    let units = b.units();
    b.selected = units.iter().position(|u| u.local).unwrap();
    assert_eq!(b.toggle_gpu(), "isis: not on the hanzod mesh");
    b.selected = units.iter().position(|u| u.label == "evo").unwrap();
    assert_eq!(
        b.toggle_gpu(),
        "evo: GPU toggle is local only until hanzod signs its cards"
    );
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(rx.try_recv().is_err(), "no toggle was started");
}

#[tokio::test]
async fn the_gpu_toggle_acts_on_the_machine_it_was_asked_about_not_the_one_selected() {
    let (tx, rx) = channel();
    let mut b = Board {
        host: "dbc".into(),
        device: Some("dev_isis".into()),
        tx: Some(tx),
        ..Default::default()
    };
    b.apply(Update::Local(Box::new(spark_machine())));
    b.apply(Update::Fleet(Ok(vec![target(
        "tgt_evo",
        "evo",
        "online",
        "2026-12-15T00:00:00Z",
    )])));
    b.apply(registry(&["isis", "evo"]));
    let units = b.units();
    let (local, sibling) = (
        units.iter().find(|u| u.local).unwrap().clone(),
        units.iter().find(|u| u.label == "evo").unwrap().clone(),
    );
    // The cursor is on this machine; the dialog was about the other.
    b.selected = units.iter().position(|u| u.local).unwrap();
    assert_eq!(
        b.toggle_gpu_of(&sibling),
        "evo: GPU toggle is local only until hanzod signs its cards"
    );
    // And the other way round.
    b.selected = units.iter().position(|u| u.label == "evo").unwrap();
    assert_eq!(b.toggle_gpu_of(&local), "isis: not on the hanzod mesh");
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(rx.try_recv().is_err(), "no toggle was started");
}

#[tokio::test]
async fn review_flip_gpu_attaches_the_bearer_to_a_loopback_address_only() {
    let (url, mut sent) = capacity_server(serde_json::json!({})).await;
    flip_gpu(&url, "tok").await.unwrap();
    assert_eq!(sent.recv().await.unwrap().0, "Bearer tok");
    // The same hanzod by a name rather than a loopback IP gets no bearer.
    let (url, mut sent) = capacity_server(serde_json::json!({})).await;
    flip_gpu(&url.replacen("127.0.0.1", "localhost", 1), "tok")
        .await
        .unwrap();
    assert_eq!(sent.recv().await.unwrap().0, "");
    for (host, ok) in [
        ("127.0.0.1", true),
        ("::1", true),
        ("[::1]", true),
        ("192.0.2.66", false),
        ("fe80::1", false),
        ("localhost", false),
        ("", false),
    ] {
        assert_eq!(loopback(host), ok, "{host}");
    }
}

/// The test above, run again with every proxy variable naming a listener: the
/// bearer still reaches hanzod directly and the proxy hears nothing.
#[test]
fn review_flip_gpu_sends_nothing_to_an_http_proxy() {
    let proxy = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    proxy.set_nonblocking(true).unwrap();
    let addr = format!("http://{}", proxy.local_addr().unwrap());
    let mut run = std::process::Command::new(std::env::current_exe().unwrap());
    run.args([
        "--exact",
        "commands::up::compute::tests::review_flip_gpu_attaches_the_bearer_to_a_loopback_address_only",
        "--test-threads=1",
    ])
    .env_remove("NO_PROXY")
    .env_remove("no_proxy");
    for var in ["HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy"] {
        run.env(var, &addr);
    }
    let out = run.output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success() && stdout.contains("1 passed"),
        "{stdout}"
    );
    assert!(
        matches!(proxy.accept(), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock),
        "the proxy was reached"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn nvidia_smi_single_flight_prevents_overlapping_probes_and_recovers_from_panic_and_timeout()
{
    use std::os::unix::fs::PermissionsExt;

    // 1. Panic safety: dropping `NvidiaSmiGuard` during unwind clears the atomic.
    assert!(!nvidia_smi_in_flight());
    let panicked = std::panic::catch_unwind(|| {
        let _guard = NvidiaSmiGuard::try_acquire().expect("acquire before panic");
        assert!(nvidia_smi_in_flight());
        assert!(
            NvidiaSmiGuard::try_acquire().is_none(),
            "second acquire must fail while guard is held"
        );
        panic!("simulated panic while holding nvidia-smi guard");
    });
    assert!(panicked.is_err());
    assert!(
        !nvidia_smi_in_flight(),
        "guard must reset NVIDIA_SMI_IN_FLIGHT on panic unwind"
    );

    // 2. Concurrent callers must not spawn overlapping probes; skipped callers get cached snapshot.
    let dir = tempfile::tempdir().expect("tempdir");
    let count_file = dir.path().join("invocations.log");
    let fake_smi = dir.path().join("fake-nvidia-smi");
    let script = format!(
        "#!/bin/sh\necho hit >> '{}'\nsleep 0.25\nprintf '%s' '{}'\n",
        count_file.display(),
        SMI_VAN.replace('\'', "'\\''")
    );
    std::fs::write(&fake_smi, script).expect("write fake-nvidia-smi");
    std::fs::set_permissions(&fake_smi, std::fs::Permissions::from_mode(0o755)).expect("chmod +x");
    let prog = fake_smi.to_string_lossy().to_string();

    // Seed cache with one live probe first so overlapping callers can verify cached fallback.
    let initial = probe_gpus_with(&prog, Duration::from_secs(2)).await;
    let expected_rows = match initial {
        GpuProbe::Live(rows) => {
            assert_eq!(rows.len(), 2);
            rows
        }
        other => panic!("expected initial Live probe, got {other:?}"),
    };
    assert!(!nvidia_smi_in_flight());
    // Clear invocation counter before the concurrent storm.
    std::fs::write(&count_file, "").expect("reset counter");

    let mut handles = Vec::new();
    for _ in 0..8 {
        let p = prog.clone();
        handles.push(tokio::spawn(async move {
            probe_gpus_with(&p, Duration::from_secs(2)).await
        }));
    }

    let mut live_count = 0usize;
    let mut cached_count = 0usize;
    for h in handles {
        match h.await.expect("join") {
            GpuProbe::Live(rows) => {
                assert_eq!(rows, expected_rows);
                live_count += 1;
            }
            GpuProbe::Cached(rows) => {
                assert_eq!(rows, expected_rows);
                cached_count += 1;
            }
            other => panic!("unexpected probe outcome during concurrent storm: {other:?}"),
        }
    }
    assert_eq!(live_count, 1, "exactly one caller should execute the probe");
    assert_eq!(
        cached_count, 7,
        "all overlapping callers must fall back to the cached snapshot"
    );
    let hits = std::fs::read_to_string(&count_file)
        .expect("read counter")
        .lines()
        .count();
    assert_eq!(
        hits, 1,
        "only 1 subprocess may have been spawned, got {hits}"
    );
    assert!(
        !nvidia_smi_in_flight(),
        "guard must reset cleanly once the in-flight probe exits"
    );

    // 3. Timeout: caller unblocks promptly with cached snapshot, child is killed & reaped, guard resets.
    let slow_smi = dir.path().join("slow-nvidia-smi");
    std::fs::write(&slow_smi, "#!/bin/sh\nsleep 10\n").expect("write slow-nvidia-smi");
    std::fs::set_permissions(&slow_smi, std::fs::Permissions::from_mode(0o755)).expect("chmod +x");
    let slow_prog = slow_smi.to_string_lossy().to_string();

    let t0 = std::time::Instant::now();
    let timed_out = probe_gpus_with(&slow_prog, Duration::from_millis(80)).await;
    assert_eq!(
        timed_out,
        GpuProbe::Cached(expected_rows),
        "timed-out probe should return cached snapshot gracefully"
    );
    assert!(
        t0.elapsed() < Duration::from_secs(2),
        "caller must unblock promptly at timeout"
    );

    // Wait briefly for the reaper task to finish killing & reaping the timed-out child.
    let mut cleared = false;
    for _ in 0..80 {
        if !nvidia_smi_in_flight() {
            cleared = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        cleared,
        "guard must reset once the timed-out child is killed and reaped"
    );
}

#[test]
fn board_cloud_returns_ok_when_either_fleet_or_links_succeeded_and_surfaces_auth_errors() {
    let mut b = Board::default();
    b.apply(Update::Accounts {
        active: Some("hanzo/z".into()),
        all: vec!["hanzo/z".into()],
        api: "https://api.hanzo.ai".into(),
    });
    // Fleet succeeded, linked failed with 404 -> cloud IS reachable!
    b.apply(Update::Fleet(Ok(vec![])));
    b.apply(Update::Linked(Err("404 not found".into())));
    assert_eq!(b.cloud(), Cloud::Ok);

    // Links succeeded, fleet failed with non-auth error -> cloud IS reachable!
    let mut b2 = Board::default();
    b2.apply(Update::Accounts {
        active: Some("hanzo/z".into()),
        all: vec!["hanzo/z".into()],
        api: "https://api.hanzo.ai".into(),
    });
    b2.apply(Update::Linked(Ok(vec![])));
    b2.apply(Update::Fleet(Err("502 bad gateway".into())));
    assert_eq!(b2.cloud(), Cloud::Ok);

    // Fleet failed while links is still Pending -> unreachable (no cloud read succeeded yet).
    let mut b3 = Board::default();
    b3.apply(Update::Accounts {
        active: Some("hanzo/z".into()),
        all: vec!["hanzo/z".into()],
        api: "https://api.hanzo.ai".into(),
    });
    b3.apply(Update::Fleet(Err("connection refused".into())));
    assert_eq!(b3.cloud(), Cloud::Unreachable);

    // Auth expiration surfaces even if the other surface was Ok.
    let mut b4 = Board::default();
    b4.apply(Update::Accounts {
        active: Some("hanzo/z".into()),
        all: vec!["hanzo/z".into()],
        api: "https://api.hanzo.ai".into(),
    });
    b4.apply(Update::Fleet(Ok(vec![])));
    b4.apply(Update::Linked(Err("401 unauthorized".into())));
    assert_eq!(b4.cloud(), Cloud::Expired);
}

#[tokio::test]
async fn linked_falls_back_from_v1_machines_404_to_v1_devices_and_aggregates_multi_account() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    async fn mock_server(
        routes: Vec<(&'static str, &'static str, String)>,
    ) -> (String, tokio::task::JoinHandle<Vec<String>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = format!("http://{}", listener.local_addr().unwrap());
        let handle = tokio::spawn(async move {
            let mut seen = Vec::new();
            for _ in 0..routes.len() {
                let (stream, _) = listener.accept().await.unwrap();
                let mut reader = BufReader::new(stream);
                let mut req_line = String::new();
                reader.read_line(&mut req_line).await.unwrap();
                let parts: Vec<&str> = req_line.split_whitespace().collect();
                let path = parts.get(1).copied().unwrap_or("").to_string();
                seen.push(path.clone());
                loop {
                    let mut h = String::new();
                    if reader.read_line(&mut h).await.unwrap() == 0 || h == "\r\n" {
                        break;
                    }
                }
                let not_found = ("", "404 Not Found", "{\"error\":\"not found\"}".to_string());
                let (_, status, body) = routes
                    .iter()
                    .find(|(p, _, _)| *p == path.as_str())
                    .unwrap_or(&not_found);
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                reader.get_mut().write_all(resp.as_bytes()).await.unwrap();
            }
            seen
        });
        (addr, handle)
    }

    // Account 1 (`hanzo/z`): `/v1/machines` returns 404 -> falls back cleanly to `/v1/devices`!
    let (url1, srv1) = mock_server(vec![
        (
            "/v1/machines",
            "404 Not Found",
            serde_json::json!({"error": "not found"}).to_string(),
        ),
        (
            "/v1/devices",
            "200 OK",
            serde_json::json!({
                "devices": [
                    {"id": "dev_dgx", "name": "dgx", "state": "online", "os": "linux", "arch": "arm64"},
                    {"id": "dev_shared", "name": "evo", "state": "offline", "os": "linux", "arch": "amd64"}
                ]
            })
            .to_string(),
        ),
    ])
    .await;

    // Account 2 (`admin/z`): `/v1/machines` succeeds directly with an online record for `dev_shared` + `dev_isis`.
    let (url2, srv2) = mock_server(vec![(
        "/v1/machines",
        "200 OK",
        serde_json::json!({
            "devices": [
                {"id": "dev_shared", "name": "evo", "state": "online", "os": "linux", "arch": "amd64"},
                {"id": "dev_isis", "name": "isis", "state": "online", "os": "darwin", "arch": "arm64"}
            ]
        })
        .to_string(),
    )])
    .await;

    // Account 3 (`extra/z`): fails with 403 — must NEVER poison primary Ok!
    let (url3, srv3) = mock_server(vec![(
        "/v1/machines",
        "403 Forbidden",
        serde_json::json!({"error": "forbidden"}).to_string(),
    )])
    .await;

    let seams = vec![
        (
            "hanzo/z".to_string(),
            Seam::for_http_test(url1, "secret_token_1", None),
        ),
        (
            "admin/z".to_string(),
            Seam::for_http_test(url2, "secret_token_2", None),
        ),
        (
            "extra/z".to_string(),
            Seam::for_http_test(url3, "secret_token_3", None),
        ),
    ];

    let rows = read_across_seams(seams, "/v1/machines", Some("/v1/devices"), "devices")
        .await
        .expect("multi-account read must succeed despite secondary 403");
    let parsed: Vec<Linked> = rows
        .into_iter()
        .filter_map(|(acct, v)| {
            let mut l: Linked = serde_json::from_value(v).ok()?;
            l.account = Some(acct);
            Some(l)
        })
        .collect();
    let deduped = dedup_linked(parsed);
    let json_dump = serde_json::to_string(&deduped).unwrap();
    assert!(!json_dump.contains("secret_token_1"));
    assert!(!json_dump.contains("secret_token_2"));
    assert!(!json_dump.contains("secret_token_3"));

    assert_eq!(deduped.len(), 3);
    let dgx = deduped.iter().find(|m| m.id == "dev_dgx").unwrap();
    assert_eq!(dgx.account.as_deref(), Some("hanzo/z"));
    let evo = deduped.iter().find(|m| m.id == "dev_shared").unwrap();
    assert_eq!(evo.state, "online", "online record wins dedup tie-break");
    assert_eq!(evo.account.as_deref(), Some("admin/z"));
    let isis = deduped.iter().find(|m| m.id == "dev_isis").unwrap();
    assert_eq!(isis.account.as_deref(), Some("admin/z"));

    let (p1, p2, p3) = tokio::join!(srv1, srv2, srv3);
    assert_eq!(p1.unwrap(), vec!["/v1/machines", "/v1/devices"]);
    assert_eq!(p2.unwrap(), vec!["/v1/machines"]);
    assert_eq!(p3.unwrap(), vec!["/v1/machines"]);
}

#[test]
fn board_merges_cloud_agents_and_gpu_jobs_onto_machines_workloads_pane() {
    let mut b = Board {
        host: "ra".into(),
        device: Some("dev_ra".into()),
        ..Default::default()
    };
    b.apply(Update::Local(Box::new(spark_machine())));
    b.apply(registry(&["ra", "dgx", "evo"]));
    b.set_top(vec![
        TopRow {
            name: "hanzo-engine".into(),
            kind: "Inference".into(),
            host: "ra".into(),
            gpu: String::new(),
            status: "Running".into(),
            account: String::new(),
            stale: false,
            cpu: 3.0,
            mem: 1.0,
            bad: false,
        },
        TopRow {
            name: "chains (Lux/Hanzo/Zoo)".into(),
            kind: "Chain".into(),
            host: "ra".into(),
            gpu: String::new(),
            status: "Listening".into(),
            account: String::new(),
            stale: false,
            cpu: 0.0,
            mem: 0.0,
            bad: false,
        },
    ]);
    b.set_cloud_workloads(vec![
        TopRow {
            name: "zen7/qual (run_1)".into(),
            kind: "job".into(),
            host: "dgx".into(),
            gpu: "GB10 122G 4%".into(),
            status: "running".into(),
            account: "hanzo/z".into(),
            stale: false,
            cpu: 0.0,
            mem: 0.0,
            bad: false,
        },
        TopRow {
            name: "zen7/bench (run_2)".into(),
            kind: "job".into(),
            host: "evo".into(),
            gpu: "8060S 122G 0%".into(),
            status: "queued".into(),
            account: "hanzo/z".into(),
            stale: false,
            cpu: 0.0,
            mem: 0.0,
            bad: false,
        },
    ]);
    // Global workloads pane shows ALL machines' running jobs/services regardless of selected machine!
    let units = b.units();
    let ra = units.iter().find(|u| u.label == "ra").unwrap();
    let work = b.workloads(Some(ra));
    let names: Vec<&str> = work.iter().map(|w| w.name.as_str()).collect();
    assert!(names.contains(&"hanzo-engine"), "{names:?}");
    assert!(names.contains(&"chains (Lux/Hanzo/Zoo)"), "{names:?}");
    assert!(names.contains(&"zen7/qual (run_1)"), "{names:?}");
    assert!(names.contains(&"zen7/bench (run_2)"), "{names:?}");

    let mut term = Terminal::new(TestBackend::new(92, 14)).unwrap();
    term.draw(|f| panels::render_top(f, f.area(), &b, &units, Some(ra)))
        .unwrap();
    let rendered: String = term
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|c| c.symbol())
        .collect();
    for want in [
        "workloads & jobs · all machines · 4",
        "WORKLOAD",
        "MACHINE",
        "GPU",
        "ACCOUNT",
        "hanzo/z",
        "job · zen7/qual",
        "ra",
        "dgx",
        "evo",
        "GB10 122G 4%",
        "chains (Lux/Hanzo/Zoo)",
    ] {
        assert!(rendered.contains(want), "missing {want:?} in workloads pane:\n{rendered}");
    }
}

#[test]
fn board_merges_cloud_gpus_keeps_gpu_column_in_narrow_panes_and_suppresses_false_unreachable() {
    let mut b = Board {
        host: "ra".into(),
        device: Some("dev_ra".into()),
        ..Default::default()
    };
    b.apply(Update::Local(Box::new(Machine {
        spec: Spec {
            os: "macos".into(),
            arch: "aarch64".into(),
            cpus: 10,
            memory: (64 * GIB) as i64,
            gpus: vec![Gpu {
                vendor: "apple".into(),
                model: "Apple M1 Max".into(),
                memory: 0,
            }],
            ..Default::default()
        },
        metrics: Metrics {
            gpu_util: 0.0,
            ..Default::default()
        },
    })));
    b.apply(Update::Linked(Ok(vec![
        linked("dev_ra", "ra", "online", "darwin", "arm64", "2027-01-02T00:00:00Z"),
        linked("dev_dgx", "dgx", "online", "linux", "arm64", "2027-01-02T00:00:00Z"),
        linked("dev_evo", "evo", "online", "linux", "amd64", "2027-01-02T00:00:00Z"),
        linked("dev_isis", "isis", "online", "darwin", "arm64", "2027-01-02T00:00:00Z"),
    ])));
    // Even if `/v1/agents/targets` fails, `/v1/machines` succeeded so cloud is reachable!
    b.apply(Update::Fleet(Err("no answer in 15s".into())));
    b.apply(Update::CloudGpus(Ok(
        crate::commands::gpu::decode_gpus(&serde_json::json!({
            "gpus": [
                {"id": "dev_dgx:0", "device_id": "dev_dgx", "hostname": "dgx", "name": "NVIDIA GB10", "memory_gb": 122, "utilization_pct": 4.0},
                {"id": "dev_evo:0", "device_id": "dev_evo", "hostname": "evo", "name": "Radeon 8060S Graphics", "memory_gb": 122, "utilization_pct": 0.0},
                {"id": "dev_isis:0", "device_id": "dev_isis", "hostname": "isis", "name": "Apple M4 Max", "memory_gb": 128, "utilization_pct": 3.0},
                {"id": "dev_solo:0", "device_id": "dev_solo", "hostname": "b200-box", "name": "NVIDIA B200", "memory_gb": 192, "utilization_pct": 12.0}
            ]
        }))
        .unwrap(),
    )));
    assert_eq!(b.cloud(), Cloud::Ok);

    let units = b.units();
    let by_name: HashMap<&str, &Unit> = units.iter().map(|u| (u.label.as_str(), u)).collect();
    assert_eq!(by_name["ra"].gpu_summary.as_deref(), Some("M1 Max 64G"));
    assert_eq!(by_name["ra"].gpu_util_pct, None); // Unmeasured local GPU never fabricates 0%!
    assert_eq!(by_name["dgx"].gpu_summary.as_deref(), Some("GB10 122G"));
    assert_eq!(by_name["dgx"].gpu_util_pct, Some(4.0));
    assert_eq!(by_name["evo"].gpu_summary.as_deref(), Some("8060S 122G"));
    assert_eq!(by_name["evo"].gpu_util_pct, Some(0.0));
    assert_eq!(by_name["isis"].gpu_summary.as_deref(), Some("M4 Max 128G"));
    assert_eq!(by_name["isis"].gpu_util_pct, Some(3.0));
    // GPU-only fleet host is surfaced rather than hidden!
    assert_eq!(by_name["b200-box"].gpu_summary.as_deref(), Some("B200 192G"));
    assert_eq!(by_name["b200-box"].gpu_util_pct, Some(12.0));

    // Wide render: shows hardware + VRAM + util + fleet GPU summary, NEVER "cloud not reachable".
    let wide = page_text(&b, 136, 32);
    for want in ["M1 Max 64G", "GB10 122G", "8060S 122G", "M4 Max 128G", "4%", "3%", "fleet GPU: 5 GPUs"] {
        assert!(wide.contains(want), "missing {want:?} in wide machines view:\n{wide}");
    }
    assert!(
        !wide.contains("cloud not reachable"),
        "partial cloud success must not print unreachable warning:\n{wide}"
    );

    // Narrow split pane (width=42 -> inner=40): drops OS before GPU and keeps compact GPU + UTIL visible!
    let mut narrow_term = Terminal::new(TestBackend::new(42, 16)).unwrap();
    narrow_term
        .draw(|f| panels::render_machines(f, f.area(), &b, &units))
        .unwrap();
    let narrow: String = narrow_term
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|c| c.symbol())
        .collect();
    assert!(!narrow.contains("darwin/arm64"), "OS should drop before GPU in narrow pane:\n{narrow}");
    for want in ["GPU", "GPU%", "GB10", "8060S", "M1 Max", "4%"] {
        assert!(narrow.contains(want), "missing {want:?} in narrow 42-col pane:\n{narrow}");
    }
}

#[test]
fn fresh_zero_util_overrides_stale_cached_gpu_util_and_outage_marks_stale() {
    let mut b = Board {
        host: "ra".into(),
        device: Some("dev_ra".into()),
        ..Default::default()
    };
    b.apply(Update::Local(Box::new(spark_machine())));
    let mut dgx_target = target("tgt_dgx", "dgx", "online", "2027-01-02T06:00:00Z");
    dgx_target.device_id = Some("dev_dgx".into());
    dgx_target.spec.gpus = vec![Gpu {
        vendor: "nvidia".into(),
        model: "NVIDIA GB10".into(),
        memory: (122 * GIB) as i64,
    }];
    dgx_target.metrics.gpu_util = 0.0; // Fresh live 0.0% heartbeat!
    b.apply(Update::Fleet(Ok(vec![dgx_target])));
    b.apply(Update::Linked(Ok(vec![
        linked("dev_ra", "ra", "online", "darwin", "arm64", "2027-01-02T06:00:00Z"),
        linked("dev_dgx", "dgx", "online", "linux", "arm64", "2027-01-02T06:00:00Z"),
    ])));
    // Cached `/v1/gpus` says stale 88%, but live online heartbeat says 0.0%!
    b.apply(Update::CloudGpus(Ok(
        crate::commands::gpu::decode_gpus(&serde_json::json!({
            "gpus": [
                {"id": "dev_dgx:0", "device_id": "dev_dgx", "hostname": "dgx", "name": "NVIDIA GB10", "memory_gb": 122, "utilization_pct": 88.0, "status": "stale"}
            ]
        }))
        .unwrap(),
    )));
    let units = b.units();
    let dgx = units.iter().find(|u| u.label == "dgx").unwrap();
    assert_eq!(dgx.gpu_util_pct, Some(0.0), "fresh 0.0% heartbeat must override stale 88%");
    assert!(!dgx.gpu_stale);

    // Partial reachability: if fleet & linked fail while another cloud surface (`cloud_ok`) succeeded,
    // `Board::cloud()` remains `Cloud::Ok`.
    b.apply(Update::Fleet(Err("no answer in 15s".into())));
    b.apply(Update::Linked(Err("no answer in 15s".into())));
    b.apply(Update::CloudGpus(Err("no answer in 15s".into())));
    b.mark_cloud_reachable(true);
    assert_eq!(b.cloud(), Cloud::Ok);

    // Full outage (`cloud_ok = false` + all reads failed): `Cloud::Unreachable` and remote GPUs marked stale!
    b.mark_cloud_reachable(false);
    assert_eq!(b.cloud(), Cloud::Unreachable);
    let outage_units = b.units();
    let dgx_outage = outage_units.iter().find(|u| u.label == "dgx").unwrap();
    assert!(dgx_outage.gpu_stale, "full outage must mark cached remote GPU telemetry stale");
}

#[tokio::test]
async fn fallback_read_gives_independent_timeouts_and_caches_404_primary() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let srv = tokio::spawn(async move {
        let mut seen = Vec::new();
        for _ in 0..3 {
            let (stream, _) = listener.accept().await.unwrap();
            let mut reader = BufReader::new(stream);
            let mut req_line = String::new();
            reader.read_line(&mut req_line).await.unwrap();
            let path = req_line.split_whitespace().nth(1).unwrap_or("").to_string();
            seen.push(path.clone());
            loop {
                let mut h = String::new();
                if reader.read_line(&mut h).await.unwrap() == 0 || h == "\r\n" {
                    break;
                }
            }
            // Simulate slow 404 on `/v1/machines` (120ms) + slow 200 on `/v1/devices` (120ms):
            // combined 240ms > 180ms single timeout, so only independent per-attempt timeouts pass!
            tokio::time::sleep(Duration::from_millis(120)).await;
            let (status, body) = if path == "/v1/machines" {
                ("404 Not Found", "{\"error\":\"not found\"}")
            } else {
                ("200 OK", "{\"devices\":[{\"id\":\"dev_1\",\"name\":\"dgx\"}]}")
            };
            let resp = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            reader.get_mut().write_all(resp.as_bytes()).await.unwrap();
        }
        seen
    });

    let seam = Seam::for_http_test(url, "tok", None);
    let per_attempt = Duration::from_millis(250);
    // Call 1: hits `/v1/machines` (120ms 404), then `/v1/devices` (120ms 200) -> succeeds!
    let rows1 = read_with_fallback_on_seam_timeout(
        &seam,
        "/v1/machines",
        Some("/v1/devices"),
        "devices",
        per_attempt,
    )
    .await
    .expect("independent per-attempt timeout must allow slow 404 + slow 200 fallback");
    assert_eq!(rows1.len(), 1);

    // Call 2: 404 cache skips `/v1/machines` and hits `/v1/devices` directly!
    let rows2 = read_with_fallback_on_seam_timeout(
        &seam,
        "/v1/machines",
        Some("/v1/devices"),
        "devices",
        per_attempt,
    )
    .await
    .expect("cached 404 must go straight to /v1/devices");
    assert_eq!(rows2.len(), 1);

    let reqs = srv.await.unwrap();
    assert_eq!(reqs, vec!["/v1/machines", "/v1/devices", "/v1/devices"]);
}

#[test]
fn rendered_machines_warning_matches_partial_success_full_failure_recovery_and_auth_expiry() {
    let mut b = Board {
        host: "ra".into(),
        device: Some("dev_ra".into()),
        account: Some("hanzo/z".into()),
        api: "https://api.hanzo.ai".into(),
        ..Default::default()
    };
    b.apply(Update::Local(Box::new(spark_machine())));
    b.apply(Update::Linked(Ok(vec![
        linked("dev_ra", "ra", "online", "darwin", "arm64", "2027-01-02T06:00:00Z"),
        linked("dev_dgx", "dgx", "online", "linux", "arm64", "2027-01-02T06:00:00Z"),
    ])));

    // 1a. Partial success: links=Ok, fleet=Failed -> NO "cloud not reachable" in rendered frame!
    b.apply(Update::Fleet(Err("no answer in 15s".into())));
    assert_eq!(b.cloud(), Cloud::Ok);
    let t1 = page_text(&b, 136, 32);
    assert!(!t1.contains("cloud not reachable"), "links=Ok must not render unreachable:\n{t1}");

    // 1b. Partial success: fleet=Ok, links=Failed -> NO "cloud not reachable" in rendered frame!
    b.apply(Update::Fleet(Ok(vec![target("tgt_dgx", "dgx", "online", "2027-01-02T06:00:00Z")])));
    b.apply(Update::Linked(Err("no answer in 15s".into())));
    assert_eq!(b.cloud(), Cloud::Ok);
    let t2 = page_text(&b, 136, 32);
    assert!(!t2.contains("cloud not reachable"), "fleet=Ok must not render unreachable:\n{t2}");

    // 1c. Partial success: fleet=Failed, links=Failed, gpus_state=Ok -> NO "cloud not reachable"!
    b.apply(Update::Fleet(Err("no answer in 15s".into())));
    b.apply(Update::CloudGpus(Ok(
        crate::commands::gpu::decode_gpus(&serde_json::json!({
            "gpus": [{"id": "dev_dgx:0", "device_id": "dev_dgx", "hostname": "dgx", "name": "NVIDIA GB10", "memory_gb": 122, "utilization_pct": 4.0}]
        }))
        .unwrap(),
    )));
    assert_eq!(b.cloud(), Cloud::Ok);
    let t3 = page_text(&b, 136, 32);
    assert!(!t3.contains("cloud not reachable"), "gpus_state=Ok must not render unreachable:\n{t3}");

    // 2. Full failure AFTER a prior successful tick: cloud_ok must NOT stick -> MUST render warning!
    b.mark_cloud_reachable(true);
    b.apply(Update::CloudGpus(Err("connection refused".into())));
    assert_eq!(b.cloud(), Cloud::Unreachable);
    let t4 = page_text(&b, 136, 32);
    assert!(
        t4.contains("cloud not reachable - these are the last known values"),
        "full failure after prior success must render unreachable warning:\n{t4}"
    );

    // 3. Recovery: next tick succeeds partially -> warning immediately disappears!
    b.apply(Update::Linked(Ok(vec![
        linked("dev_ra", "ra", "online", "darwin", "arm64", "2027-01-02T06:01:00Z"),
        linked("dev_dgx", "dgx", "online", "linux", "arm64", "2027-01-02T06:01:00Z"),
    ])));
    assert_eq!(b.cloud(), Cloud::Ok);
    let t5 = page_text(&b, 136, 32);
    assert!(
        !t5.contains("cloud not reachable"),
        "recovery must clear unreachable warning immediately:\n{t5}"
    );

    // 4. Auth expiry (401) even with partial Ok -> MUST prompt sign-in!
    b.apply(Update::Fleet(Err("401 unauthorized".into())));
    assert_eq!(b.cloud(), Cloud::Expired);
    let t6 = page_text(&b, 136, 32);
    assert!(
        t6.contains("signed out — sign in"),
        "401 auth expiry must prompt sign-in even on partial success:\n{t6}"
    );
}

#[test]
fn ra_local_m1_max_never_clobbered_by_null_model_cloud_gpu_and_zero_util_stays_stable() {
    let mut b = Board {
        host: "ra".into(),
        device: Some("dev_ra".into()),
        ..Default::default()
    };
    let ra_local = Machine {
        spec: Spec {
            os: "macos".into(),
            arch: "aarch64".into(),
            cpus: 10,
            memory: (64 * GIB) as i64,
            gpus: vec![Gpu {
                vendor: "apple".into(),
                model: "Apple M1 Max".into(),
                memory: 0,
            }],
            ..Default::default()
        },
        metrics: Metrics {
            gpu_util: 0.0,
            gpu_temp: Some(42.0), // Measured idle 0.0% sensor!
            ..Default::default()
        },
    };
    b.apply(Update::Local(Box::new(ra_local.clone())));
    b.apply(Update::Linked(Ok(vec![linked(
        "dev_ra",
        "ra",
        "online",
        "darwin",
        "arm64",
        "2027-01-02T06:00:00Z",
    )])));

    // Tick 1: Cloud `/v1/gpus` returns a row for `ra` with `model: null` + `memory_gb: 64` + `utilization_pct: 0`.
    b.apply(Update::CloudGpus(Ok(
        crate::commands::gpu::decode_gpus(&serde_json::json!({
            "gpus": [{
                "id": "dev_ra:0",
                "device_id": "dev_ra",
                "hostname": "ra",
                "name": null,
                "memory_gb": 64,
                "utilization_pct": 0.0,
                "status": "idle"
            }]
        }))
        .unwrap(),
    )));
    let u1 = b.units();
    let ra1 = u1.iter().find(|u| u.label == "ra").unwrap();
    assert_eq!(ra1.gpu_summary.as_deref(), Some("M1 Max 64G"));
    assert_eq!(ra1.gpu_util_pct, Some(0.0));
    assert!(!ra1.gpu_stale);
    let frame1 = page_text(&b, 136, 24);
    assert!(frame1.contains("M1 Max 64G"), "ra must show M1 Max 64G, never generic GPU:\n{frame1}");
    assert!(!frame1.contains("GPU 64G"), "generic GPU fallback must never clobber M1 Max:\n{frame1}");

    // Tick 2: `/v1/gpus` times out / fails -> `ra` keeps `M1 Max 64G` and stable `0%` (no flapping!).
    b.apply(Update::CloudGpus(Err("no answer in 15s".into())));
    let u2 = b.units();
    let ra2 = u2.iter().find(|u| u.label == "ra").unwrap();
    assert_eq!(ra2.gpu_summary.as_deref(), Some("M1 Max 64G"));
    assert_eq!(ra2.gpu_util_pct, Some(0.0));
    assert!(!ra2.gpu_stale);

    // Tick 3: `/v1/gpus` returns empty list -> `ra` STILL keeps `M1 Max 64G` and `0%` identically!
    b.apply(Update::CloudGpus(Ok(Vec::new())));
    let u3 = b.units();
    let ra3 = u3.iter().find(|u| u.label == "ra").unwrap();
    assert_eq!(ra3.gpu_summary.as_deref(), Some("M1 Max 64G"));
    assert_eq!(ra3.gpu_util_pct, Some(0.0));
    assert!(!ra3.gpu_stale);
}

#[test]
fn grokbot_separated_from_machines_into_agents_while_real_gpu_hosts_stay() {
    let mut b = Board {
        host: "ra".into(),
        device: Some("dev_ra".into()),
        ..Default::default()
    };
    // Linked records:
    // - `dev_dgx`: real GPU host (deserialized via `gpu` alias + `origin` field!)
    // - `dev_grok_gpu`: a machine with an `agent` binding AND a real GPU -> MUST stay in Machines!
    // - `mch_grok_vm`: GPU-less bot VM with `agent: "grok-bot"` -> MUST leave Machines into Agents!
    let linked_rows: Vec<Linked> = serde_json::from_value(serde_json::json!([
        {
            "id": "dev_dgx",
            "name": "dgx",
            "kind": "byo",
            "state": "online",
            "os": "linux",
            "arch": "arm64",
            "gpu": "NVIDIA GB10",
            "origin": "byo"
        },
        {
            "id": "dev_grok_gpu",
            "name": "grok-gpu-box",
            "kind": "bot",
            "state": "online",
            "gpu": "NVIDIA RTX 4090",
            "agent": "grok-bot"
        },
        {
            "id": "mch_grok_vm",
            "name": "grok-bot-vm-99",
            "kind": "vm",
            "state": "online",
            "agent": "grok-bot",
            "origin": "visor"
        },
        {
            "id": "dev_cloud_gpu_bot",
            "name": "dgx-bot",
            "kind": "byo",
            "state": "online",
            "agent": "grok-bot"
        }
    ]))
    .unwrap();
    assert_eq!(linked_rows[0].gpu_model.as_deref(), Some("NVIDIA GB10"));
    assert_eq!(linked_rows[0].origin.as_deref(), Some("byo"));
    assert_eq!(linked_rows[2].agent.as_deref(), Some("grok-bot"));

    // Fleet target: GPU-less `grok-bot-vm-420529443` with stable ID `tgt_a20501202b3d665cb9d44f0e3d00614b`.
    let grok_target = Target {
        id: "tgt_a20501202b3d665cb9d44f0e3d00614b".into(),
        label: "grok-bot-vm-420529443".into(),
        kind: "bot".into(),
        status: "online".into(),
        host: "grok-bot-vm-420529443".into(),
        account: Some("hanzo/z".into()),
        ..Default::default()
    };
    b.apply(Update::CloudGpus(Ok(
        crate::commands::gpu::decode_gpus(&serde_json::json!({
            "gpus": [{
                "id": "dev_cloud_gpu_bot:0",
                "device_id": "dev_cloud_gpu_bot",
                "hostname": "dgx-bot",
                "name": "NVIDIA GB10",
                "memory_gb": 122,
                "utilization_pct": 5.0,
                "status": "busy"
            }]
        }))
        .unwrap(),
    )));
    b.apply(Update::Linked(Ok(linked_rows)));
    b.apply(Update::Fleet(Ok(vec![grok_target])));

    // 1. Machines keeps real GPU compute (`dgx`, `grok-gpu-box`, AND `dgx-bot` whose GPU comes from `/v1/gpus`)
    //    and excludes GPU-less bots!
    let units = b.units();
    let labels: Vec<&str> = units.iter().map(|u| u.label.as_str()).collect();
    assert!(labels.contains(&"dgx"), "{labels:?}");
    assert!(
        labels.contains(&"grok-gpu-box"),
        "real GPU hosts must NEVER be hidden from Machines: {labels:?}"
    );
    assert!(
        labels.contains(&"dgx-bot"),
        "agent-bound host with a GPU in /v1/gpus must NEVER be hidden from Machines: {labels:?}"
    );
    assert!(
        !labels.iter().any(|l| l.contains("grok-bot-vm")),
        "GPU-less grok-bot VMs must not appear in 1 Machines: {labels:?}"
    );
    // Stable machine IDs preserved on Machines rows.
    let dgx = units.iter().find(|u| u.label == "dgx").unwrap();
    assert_eq!(dgx.record.as_deref(), Some("dev_dgx"));

    // 2. Agents surfaces `Grokbot` with its exact stable ID and underlying VM in `host` (MACHINE).
    let bots = b.bot_agent_sessions();
    assert!(
        !bots.iter().any(|s| s.id == "dev_cloud_gpu_bot"),
        "GPU host `dgx-bot` must not be emitted as a GPU-less bot: {bots:?}"
    );
    let tgt_bot = bots
        .iter()
        .find(|s| s.id == "tgt_a20501202b3d665cb9d44f0e3d00614b")
        .expect("Grokbot target must appear in bot_agent_sessions");
    assert_eq!(tgt_bot.agent, "Grokbot");
    assert_eq!(tgt_bot.host, "grok-bot-vm-420529443");
    assert_eq!(tgt_bot.status, "running");

    let vm_bot = bots
        .iter()
        .find(|s| s.id == "mch_grok_vm")
        .expect("GPU-less linked bot VM must appear in bot_agent_sessions");
    assert_eq!(vm_bot.agent, "Grokbot");
    assert_eq!(vm_bot.host, "grok-bot-vm-99");
}

#[test]
fn unjoined_linked_records_van_and_isi_join_local_hanzod_peers_without_losing_isolation() {
    let mut b = Board {
        host: "ra".into(),
        ..Default::default()
    };
    b.apply(Update::Linked(Ok(vec![
        linked("dev_van", "van", "offline", "linux", "amd64", "2027-01-01T00:00:00Z"),
        linked("dev_isi", "ISI", "offline", "darwin", "arm64", "2027-01-01T00:00:00Z"),
    ])));
    b.peers.insert(
        "van".into(),
        PeerState {
            reachable: true,
            last: Some(Peer {
                ram_used: Some(16 * GIGA),
                ram_total: Some(64 * GIGA),
                loaded: vec![ModelRow {
                    id: "zen-7".into(),
                    loaded: true,
                    port: Some(36900),
                    size_gib: Some(22.0),
                }],
                at: 1_800_000_000,
            }),
        },
    );
    b.peers.insert(
        "isi".into(),
        PeerState {
            reachable: true,
            last: Some(Peer {
                ram_used: Some(32 * GIGA),
                ram_total: Some(128 * GIGA),
                loaded: vec![ModelRow {
                    id: "kai-2".into(),
                    loaded: true,
                    port: Some(36900),
                    size_gib: Some(4.0),
                }],
                at: 1_800_000_010,
            }),
        },
    );

    let units = b.units();
    let van = units.iter().find(|u| u.label == "van").expect("van");
    let isi = units.iter().find(|u| u.label == "ISI").expect("ISI");
    // Identity isolation preserved (`host` stays empty for bare records), while peer telemetry fills!
    assert!(van.host.is_empty());
    assert!(van.online);
    assert_eq!(van.metrics.mem_used, 16 * GIGA);
    assert_eq!(van.spec.memory, 64 * GIGA);
    assert_eq!(van.metrics.model.as_deref(), Some("zen-7"));

    assert!(isi.host.is_empty());
    assert!(isi.online);
    assert_eq!(isi.metrics.mem_used, 32 * GIGA);
    assert_eq!(isi.spec.memory, 128 * GIGA);
    assert_eq!(isi.metrics.model.as_deref(), Some("kai-2"));
}

#[test]
fn cpu_and_disk_metrics_normalize_ratios_and_render_dash_when_unmeasured() {
    assert_eq!(normalize_cpu_pct(0.874), Some(87.4));
    assert_eq!(normalize_cpu_pct(42.5), Some(42.5));
    assert_eq!(normalize_cpu_pct(0.0), Some(0.0));
    assert_eq!(normalize_cpu_pct(-1.0), None);
    assert_eq!(normalize_cpu_pct(f64::NAN), None);

    let m_ok = Metrics {
        disk_used: Some(400 * GIGA),
        disk_total: Some(1000 * GIGA),
        ..Default::default()
    };
    assert_eq!(disk_pct(&m_ok), Some(40.0));
    assert_eq!(disk_pct(&Metrics::default()), None);
    assert_eq!(
        disk_pct(&Metrics {
            disk_used: Some(0),
            disk_total: Some(0),
            ..Default::default()
        }),
        None
    );

    // Unmeasured metrics on an offline/bare machine MUST render `—`, never fabricated `0%`!
    let mut b = Board {
        host: "ra".into(),
        ..Default::default()
    };
    b.apply(Update::Linked(Ok(vec![linked(
        "dev_bare",
        "bare-node",
        "online",
        "linux",
        "amd64",
        "2027-01-02T00:00:00Z",
    )])));
    let units = b.units();
    let mut term = Terminal::new(TestBackend::new(110, 12)).unwrap();
    term.draw(|f| panels::render_machines(f, f.area(), &b, &units))
        .unwrap();
    let rendered: String = term
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|c| c.symbol())
        .collect();
    assert!(rendered.contains("CPU") && rendered.contains("MEM") && rendered.contains("DISK") && rendered.contains("GPU%"), "{rendered}");
    assert!(!rendered.contains("0%"), "unmeasured machine must never fabricate 0%:\n{rendered}");
}
