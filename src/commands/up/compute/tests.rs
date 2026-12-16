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

fn target(id: &str, host: &str, status: &str, at: &str) -> Target {
    let mut t: Target = serde_json::from_value(serde_json::json!({
        "id": id, "label": host, "kind": "gpu", "status": status, "host": host,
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

#[test]
fn this_machine_leads_and_replaces_its_own_target() {
    let mut b = Board {
        host: "dgx".into(),
        ..Default::default()
    };
    b.apply(Update::Local(Box::new(spark_machine())));
    b.apply(Update::Fleet(Ok(vec![
        target("tgt_old", "evo", "offline", "2026-09-08T04:51:59Z"),
        target("tgt_older", "evo", "offline", "2026-08-01T00:00:00Z"),
        target("tgt_me", "dgx", "online", "2026-09-23T07:00:00Z"),
        target("tgt_live", "rig", "online", "2026-09-23T07:00:00Z"),
    ])));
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
fn linked_machines_join_the_page_once_each() {
    let mut b = Board {
        host: "dgx".into(),
        ..Default::default()
    };
    b.apply(Update::Local(Box::new(spark_machine())));
    b.apply(Update::Fleet(Ok(vec![target(
        "tgt_evo",
        "evo",
        "online",
        "2026-12-13T07:00:00Z",
    )])));
    b.apply(Update::Linked(Ok(vec![
        // This machine and a target: already on the page, not repeated.
        linked(
            "src_1",
            "dgx",
            "online",
            "linux",
            "arm64",
            "2026-12-13T07:00:00Z",
        ),
        linked(
            "src_2",
            "EVO",
            "offline",
            "linux",
            "amd64",
            "2026-12-13T04:00:00Z",
        ),
        // Two installs of one laptop: the newest link is its row.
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
        ["dgx", "evo", "ra", "isis"],
        "local, then online (GPU first), then offline; linked names fold onto targets"
    );
    let isis = units.iter().find(|u| u.label == "isis").unwrap();
    assert_eq!(isis.key, "src_4", "the newest link stands for the machine");
    assert_eq!(
        (isis.spec.os.as_str(), isis.spec.arch.as_str()),
        ("darwin", "arm64")
    );
    assert!(!isis.online && isis.at.is_some());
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
    let m = spark_machine();
    assert!(unified(&m.spec, &m.metrics));
    let t = target("t", "rig", "online", "2026-09-23T07:00:00Z");
    assert!(!unified(&t.spec, &t.metrics));
    assert!(
        !unified(&Spec::default(), &Metrics::default()),
        "no GPU is not unified memory"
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
        product("Advanced Micro Devices, Inc. [AMD/ATI] Strix [Radeon 8060S]"),
        "Radeon 8060S"
    );
    assert_eq!(
        product("Advanced Micro Devices, Inc. [AMD/ATI] Device 1586"),
        "AMD/ATI Device 1586"
    );
    assert_eq!(product("GB10"), "GB10");
}

#[test]
fn renders_the_home_page() {
    let mut b = Board {
        host: "dgx".into(),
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
    b.apply(Update::Linked(Ok(vec![linked(
        "src_isis",
        "isis",
        "offline",
        "darwin",
        "arm64",
        "2026-12-03T02:33:56Z",
    )])));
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
        "dgx · GB10",
        "this machine",
        "unified",
        "gpu 71.4 · cpu",
        "qwen3.8-flash-next",
        "41.2 tok/s",
        "210 ms",
        "kv 12.0%",
        "evo",
        "RTX 4090",
        "SWAP",
        "0.5 GiB / 8.0 GiB",
        "linux/amd64",
        "isis",
        "darwin/arm64",
        "LOAD",
        "machines · hanzo/z",
        "models · dgx · 3 loaded",
        "zen-7",
        "kai-2",
        "enso-1",
        "hanzo/z",
        "GPU util",
        "CPU util  56%",
        "memory  74%",
        "swap  6%",
        "cores · 20",
        "19[",
        "decode  41.2 tok/s",
    ] {
        assert!(text.contains(want), "missing {want:?}");
    }
}

#[test]
fn a_long_machine_list_scrolls_under_the_charts() {
    let mut b = Board {
        host: "dgx".into(),
        ..Default::default()
    };
    b.apply(Update::Local(Box::new(spark_machine())));
    let links = (0..30)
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
    for _ in 0..20 {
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
    assert!(
        text.contains("CPU util"),
        "the charts stay on a 40-row terminal"
    );
    assert!(text.contains("box19"), "the selected row is on the page");
    assert!(
        text.contains("↑ ") && text.contains("↓ "),
        "rows scroll both ways: {text}"
    );
}

#[test]
fn a_seat_folds_into_its_host() {
    let mut b = Board {
        host: "dgx".into(),
        ..Default::default()
    };
    b.apply(Update::Local(Box::new(spark_machine())));
    b.apply(Update::Fleet(Ok(vec![target(
        "tgt_evo",
        "evo",
        "offline",
        "2026-12-13T07:00:00Z",
    )])));
    b.apply(Update::Linked(Ok(vec![
        // hanzod seats: services on a host, folded into the host's row.
        linked(
            "dgx-hanzod",
            "dgx-hanzod",
            "online",
            "linux",
            "",
            "2026-12-14T07:00:00Z",
        ),
        linked(
            "evo-hanzod",
            "evo-hanzod",
            "online",
            "linux",
            "",
            "2026-12-14T07:00:00Z",
        ),
        linked(
            "src_isis",
            "isis",
            "offline",
            "darwin",
            "arm64",
            "2026-12-10T02:33:56Z",
        ),
        linked(
            "isis-hanzod",
            "isis-hanzod",
            "online",
            "darwin",
            "",
            "2026-12-14T07:00:00Z",
        ),
        linked(
            "src_ra",
            "ra",
            "online",
            "darwin",
            "arm64",
            "2026-12-14T07:00:00Z",
        ),
        linked(
            "ra-queue",
            "ra-queue",
            "offline",
            "darwin",
            "",
            "2026-12-01T00:00:00Z",
        ),
        // No `van` or `evo-win` row of their own: the seat stands in for the host.
        linked(
            "van-hanzod",
            "van-hanzod",
            "online",
            "linux",
            "",
            "2026-12-14T07:00:00Z",
        ),
        linked(
            "evo-win-hanzod",
            "evo-win-hanzod",
            "offline",
            "windows",
            "",
            "2026-12-01T00:00:00Z",
        ),
        // A dash in a name is not a seat.
        linked(
            "src_ku",
            "denis-ku128",
            "offline",
            "linux",
            "",
            "2026-12-01T00:00:00Z",
        ),
    ])));
    let units = b.units();
    let names: Vec<&str> = units.iter().map(|u| u.label.as_str()).collect();
    assert_eq!(
        names,
        ["dgx", "evo", "isis", "ra", "van", "denis-ku128", "evo-win"]
    );
    let van = units.iter().find(|u| u.label == "van").unwrap();
    assert!(van.online);
    assert_eq!(van.key, "van-hanzod");
    let evo = units.iter().find(|u| u.label == "evo").unwrap();
    assert!(evo.online, "a live seat keeps its host online");
    let isis = units.iter().find(|u| u.label == "isis").unwrap();
    assert!(isis.online);
    assert_eq!(isis.key, "src_isis", "the machine row stands, not the seat");
    assert_eq!(isis.spec.arch, "arm64");
}

#[test]
fn charts_hold_four_rows_and_resize_by_drag() {
    let mut b = Board {
        host: "dgx".into(),
        ..Default::default()
    };
    b.apply(Update::Local(Box::new(spark_machine())));
    let area = Rect::new(0, 3, 200, 60);
    let g = page(area, &b, &b.units());
    assert_eq!(g.charts.height, 6, "four sparkline rows inside the border");
    assert_eq!(g.models.width * 100 / area.width, 32);
    let m = |kind, column, row| MouseEvent {
        kind,
        column,
        row,
        modifiers: crossterm::event::KeyModifiers::empty(),
    };
    // Grab the border under the charts and pull it down three rows.
    b.mouse(
        m(MouseEventKind::Down(MouseButton::Left), 10, g.workloads.y),
        area,
    );
    b.mouse(
        m(
            MouseEventKind::Drag(MouseButton::Left),
            10,
            g.workloads.y + 3,
        ),
        area,
    );
    b.mouse(
        m(MouseEventKind::Up(MouseButton::Left), 10, g.workloads.y + 3),
        area,
    );
    let g = page(area, &b, &b.units());
    assert_eq!(g.charts.height, 10);
    // Grab the border between the machines and the models and drag it to the middle.
    b.mouse(
        m(
            MouseEventKind::Down(MouseButton::Left),
            g.models.x,
            g.machines.y + 2,
        ),
        area,
    );
    b.mouse(
        m(
            MouseEventKind::Drag(MouseButton::Left),
            100,
            g.machines.y + 2,
        ),
        area,
    );
    assert_eq!(b.panes.side, 50);
    // Keys do the same, within bounds.
    b.grow(-10);
    assert_eq!(b.panes.charts, 2);
    b.widen(40);
    assert_eq!(b.panes.side, 60);
    // Too short a terminal: charts give way before the lists do.
    let short = page(Rect::new(0, 3, 200, 18), &b, &b.units());
    assert_eq!(short.charts.height, 0);
    assert!(short.machines.height >= 5 && short.workloads.height >= 5);
}

#[test]
fn enso_tiers_collapse_and_k3s_nodes_fill_machines_when_cloud_auth_expires() {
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
    assert!(names.contains(&"evo".to_string()));
    assert!(names.contains(&"dgx".to_string()));
    assert!(names.contains(&"van".to_string()));

    // The failed read left the rows it had; the message says why in one short line.
    assert_eq!(b.cloud(), Cloud::Expired);
    assert_eq!(
        b.cloud().message(),
        Some("session expired - click to sign in")
    );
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
            {"hostname": "dgx", "os": "linux", "arch": "aarch64", "gpus": 1, "gpu_model": "NVIDIA GB10", "state": "healthy", "mesh_addr": "10.0.0.19:3691", "memory_bytes": 130_000_000_000u64, "last_seen_ms": 1797331000000u64},
            {"hostname": "isis", "os": "macos", "arch": "aarch64", "gpus": 1, "gpu_model": "Apple M4 Max", "state": "healthy", "mesh_addr": "10.0.0.31:3691", "memory_bytes": 137_000_000_000u64, "last_seen_ms": 1797331000000u64},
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
    let dgx = units.iter().find(|u| u.label == "dgx").expect("dgx");
    let isis = units.iter().find(|u| u.label == "isis").expect("isis");
    let ra = units.iter().find(|u| u.label == "ra").expect("ra");

    assert_eq!(
        (dgx.spec.os.as_str(), dgx.spec.arch.as_str()),
        ("linux", "arm64")
    );
    assert_eq!(gpu_name(&dgx.spec), "NVIDIA GB10");
    assert!(dgx.online);

    assert_eq!(
        (isis.spec.os.as_str(), isis.spec.arch.as_str()),
        ("darwin", "arm64")
    );
    assert_eq!(gpu_name(&isis.spec), "Apple M4 Max");
    assert!(isis.online);

    assert_eq!(
        (ra.spec.os.as_str(), ra.spec.arch.as_str()),
        ("darwin", "arm64")
    );
    assert_eq!(gpu_name(&ra.spec), "Apple M4 Max");
    assert!(ra.online);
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
    assert!(wide.contains("off · GB10"));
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
        result: Err("not signed in for it — `hanzo auth login`".into()),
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
    b.filters[0] = "evo".into();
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
    b.filters[0].clear();
    assert_eq!(b.visible(&units).len(), units.len());
}

#[test]
fn a_renamed_machine_shows_the_name_it_is_registered_under() {
    let mut b = Board {
        host: "dbc".into(),
        ..Default::default()
    };
    b.apply(Update::Local(Box::new(spark_machine())));
    let mut t = target("tgt_isis", "dbc", "online", "2026-12-15T00:00:00Z");
    t.label = "isis".into();
    b.apply(Update::Fleet(Ok(vec![t])));
    // The old host name arrives again from the cloud list, the LAN mesh, k3s and a daemon seat.
    let stale = |id: &str, name: &str| {
        linked(
            id,
            name,
            "online",
            "darwin",
            "arm64",
            "2026-12-15T00:00:00Z",
        )
    };
    b.apply(Update::Linked(Ok(vec![
        stale("src_dbc", "dbc"),
        stale("src_seat", "dbc-hanzod"),
    ])));
    b.apply(Update::ClusterNodes(vec![stale("k3s:dbc", "dbc")]));
    let units = b.units();
    let names: Vec<&str> = units.iter().map(|u| u.label.as_str()).collect();
    assert_eq!(names, ["isis"], "one machine, under its registered name");
    assert_eq!(
        units[0].host, "dbc",
        "its OS name still finds its pods and capacity"
    );
    assert!(units[0].runs("dbc") && units[0].runs("ISIS") && !units[0].runs("evo"));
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
        assert!(
            matches!(c.bg, Color::Reset | Color::Black),
            "{:?} filled {:?}",
            c.symbol(),
            c.bg
        );
    }
}
