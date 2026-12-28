use super::*;
use clap::{CommandFactory, Parser};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

async fn spawn_mock_server(
    expected_method: &'static str,
    expected_target: &'static str,
    status_line: &'static str,
    response_body: &'static str,
) -> (String, tokio::task::JoinHandle<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.unwrap();
        let mut buf = vec![0u8; 8192];
        let n = sock.read(&mut buf).await.unwrap();
        let req = String::from_utf8_lossy(&buf[..n]).to_string();
        let first = req.lines().next().unwrap_or("");
        assert!(
            first.starts_with(&format!("{expected_method} {expected_target} ")),
            "unexpected request line: {first} (expected {expected_method} {expected_target})"
        );
        let lower = req.to_ascii_lowercase();
        assert!(
            lower.contains("authorization: bearer test-gpu-jwt"),
            "missing bearer auth: {req}"
        );
        assert!(
            lower.contains("x-org-id: hanzo"),
            "missing x-org-id header: {req}"
        );
        let reply = format!(
            "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response_body}",
            response_body.len()
        );
        sock.write_all(reply.as_bytes()).await.unwrap();
        req
    });
    (format!("http://{addr}"), handle)
}

#[test]
fn parses_all_gpu_subcommands_and_global_org_context() {
    // Bare `hanzo --as acme gpu ...` via the real `hoist` pipeline used by `main::run`
    let hoisted = crate::hoist(
        &crate::Cli::command(),
        [
            "hanzo",
            "--as",
            "acme",
            "gpu",
            "--device",
            "dev_dgx01",
            "--backend",
            "CUDA",
            "--idle",
            "--min-memory-gb",
            "80",
            "--json",
        ]
        .into_iter()
        .map(String::from)
        .collect(),
    );
    let cli = crate::Cli::try_parse_from(hoisted).expect("bare hanzo gpu parses");
    assert_eq!(cli.org.as_deref(), Some("acme"));
    let Some(crate::Commands::Gpu(args)) = cli.command else {
        panic!("expected Commands::Gpu");
    };
    assert!(args.command.is_none());
    assert_eq!(args.device.as_deref(), Some("dev_dgx01"));
    assert_eq!(args.backend, Some(GpuBackend::Cuda));
    assert!(args.idle);
    assert_eq!(args.min_memory_gb, Some(80.0));
    assert!(args.json);

    // `hanzo gpus list` with trailing global `--as`
    let cli = crate::Cli::try_parse_from([
        "hanzo",
        "gpus",
        "list",
        "--as",
        "hanzo",
        "--device",
        "dev_halo",
        "--backend",
        "rocm",
        "--min-memory-gb",
        "64.5",
    ])
    .expect("hanzo gpus list parses");
    assert_eq!(cli.org.as_deref(), Some("hanzo"));
    let Some(crate::Commands::Gpu(GpuArgs {
        command:
            Some(GpuCommand::List {
                device,
                backend,
                idle,
                min_memory_gb,
                cached,
                json,
            }),
        ..
    })) = cli.command
    else {
        panic!("expected GpuCommand::List");
    };
    assert_eq!(device.as_deref(), Some("dev_halo"));
    assert_eq!(backend, Some(GpuBackend::Rocm));
    assert!(!idle);
    assert_eq!(min_memory_gb, Some(64.5));
    assert!(!cached);
    assert!(!json);

    // `hanzo gpu show`
    let cli = crate::Cli::try_parse_from(["hanzo", "gpu", "show", "dgx:0", "--json"])
        .expect("hanzo gpu show parses");
    let Some(crate::Commands::Gpu(GpuArgs {
        command: Some(GpuCommand::Show { gpu_id, json }),
        ..
    })) = cli.command
    else {
        panic!("expected GpuCommand::Show");
    };
    assert_eq!(gpu_id, "dgx:0");
    assert!(json);
}

#[test]
fn work_is_not_run_from_hanzo_gpu() {
    for argv in [
        &["hanzo", "gpu", "run", "--", "nvidia-smi"][..],
        &["hanzo", "gpu", "queue"][..],
        &["hanzo", "gpu", "cancel", "job_1"][..],
    ] {
        assert!(crate::Cli::try_parse_from(argv).is_err(), "{argv:?}");
    }
}

#[test]
fn rejects_invalid_gpu_arguments() {
    for bad in [
        &["hanzo", "gpu", "list", "--backend", "vulkan"][..],
        &["hanzo", "gpu", "list", "--min-memory-gb", "0"][..],
        &["hanzo", "gpu", "list", "--min-memory-gb", "-16"][..],
    ] {
        assert!(
            crate::Cli::try_parse_from(bad).is_err(),
            "{bad:?} must be rejected"
        );
    }
}

#[test]
fn list_query_and_gpu_paths_build_cleanly() {
    assert_eq!(gpu_path("dgx:0").unwrap(), "/v1/gpus/dgx%3A0");
    assert_eq!(gpu_path(" gpu_1 ").unwrap(), "/v1/gpus/gpu_1");
    assert!(gpu_path("   ").is_err());
}

#[test]
fn json_formatting_and_decoding_preserve_contract() {
    let payload = json!({
        "gpus": [
            {
                "id": "dgx:0",
                "name": "NVIDIA GB10",
                "device_id": "dev_dgx01",
                "device_name": "dgx-spark",
                "backend": "cuda",
                "status": "idle",
                "idle": true,
                "memory_gb": 128,
                "utilization_pct": 2.0,
                "last_seen": "2026-12-21T20:00:00Z"
            }
        ]
    });
    let formatted = format_json(&payload).unwrap();
    let reparsed: Value = serde_json::from_str(&formatted).unwrap();
    assert_eq!(reparsed, payload);

    let gpus = decode_gpus(&payload).unwrap();
    assert_eq!(gpus.len(), 1);
    assert_eq!(gpus[0].id, "dgx:0");
    assert_eq!(gpus[0].effective_memory_gb(), Some(128.0));
    assert_eq!(gpus[0].effective_status(), "idle");

    let table = render_gpus_table(&gpus);
    assert!(table.contains("dgx:0"));
    assert!(table.contains("dgx-spark"));
    assert!(table.contains("cuda"));
    assert!(table.contains("128GB"));
    assert!(table.contains("NVIDIA GB10"));

    let detail = render_gpu_detail(&gpus[0]);
    assert!(detail.contains("dgx:0"));
    assert!(detail.contains("dgx-spark (dev_dgx01)"));
    assert!(detail.contains("128GB"));
}

#[test]
fn gpu_decode_handles_device_object_or_string_without_device_id() {
    let only_obj = serde_json::json!({"id": "evo:0", "device": {"id": "dev_only"}, "name": "GPU"});
    assert_eq!(decode_gpu(&only_obj).unwrap().device_id, "dev_only");

    let str_dev = serde_json::json!({"id": "evo:0", "device": "dev_str"});
    assert_eq!(decode_gpu(&str_dev).unwrap().device_id, "dev_str");

    let list = serde_json::json!({"gpus": [
        {"id": "a:0", "device": {"id": "dev_a"}},
        {"id": "b:0", "device_id": "dev_b", "device": {"id": "ignored"}}
    ]});
    let gpus = decode_gpus(&list).unwrap();
    assert_eq!(gpus[0].device_id, "dev_a");
    assert_eq!(gpus[1].device_id, "dev_b");

    let env1 = serde_json::json!({"gpu": only_obj});
    assert_eq!(decode_gpu(&env1).unwrap().device_id, "dev_only");
    let env2 = serde_json::json!({"data": {"gpu": str_dev}});
    assert_eq!(decode_gpu(&env2).unwrap().device_id, "dev_str");
}

#[tokio::test]
async fn endpoints_hit_v1_gpus_routes_with_auth_and_org_headers() {
    // 1. GET /v1/gpus
    let gpus_body = r#"{"gpus":[{"id":"dgx:0","name":"NVIDIA GB10","device_id":"dev_dgx01","backend":"cuda","status":"idle","memory_gb":128}]}"#;
    let (base, srv) = spawn_mock_server(
        "GET",
        "/v1/gpus?device=dev_dgx01&backend=cuda&idle=true&min_memory_gb=80",
        "200 OK",
        gpus_body,
    )
    .await;
    let seam = Seam::for_http_test(&base, "test-gpu-jwt", Some("hanzo".into()));
    let (_, gpus) = fetch_gpus(
        &seam,
        Some("dev_dgx01"),
        Some(GpuBackend::Cuda),
        true,
        Some(80.0),
    )
    .await
    .unwrap();
    assert_eq!(gpus.len(), 1);
    assert_eq!(gpus[0].id, "dgx:0");
    srv.await.unwrap();

    // 2. GET /v1/gpus/<id>
    let gpu_body = r#"{"id":"dgx:0","name":"NVIDIA GB10","device_id":"dev_dgx01","backend":"cuda","status":"idle","memory_gb":128}"#;
    let (base, srv) = spawn_mock_server("GET", "/v1/gpus/dgx%3A0", "200 OK", gpu_body).await;
    let seam = Seam::for_http_test(&base, "test-gpu-jwt", Some("hanzo".into()));
    let (_, gpu) = fetch_gpu(&seam, "dgx:0").await.unwrap();
    assert_eq!(gpu.id, "dgx:0");
    srv.await.unwrap();

    // 2b. GET /v1/gpus/<id> with nested `device` summary object beside `device_id` (live API shape)
    let nested_gpu_body = r#"{"id":"dev_1d46:0","device_id":"dev_1d46","index":0,"name":"Radeon 8060S Graphics","backend":"rocm","memory_gb":122,"status":"idle","queued":0,"source":"device","hostname":"evo","device":{"id":"dev_1d46","name":"evo","state":"offline","fleet":true},"queue_depth":0}"#;
    let (base, srv) =
        spawn_mock_server("GET", "/v1/gpus/dev_1d46%3A0", "200 OK", nested_gpu_body).await;
    let seam = Seam::for_http_test(&base, "test-gpu-jwt", Some("hanzo".into()));
    let (_, gpu) = fetch_gpu(&seam, "dev_1d46:0").await.unwrap();
    assert_eq!(gpu.device_id, "dev_1d46");
    assert_eq!(gpu.backend, "rocm");
    srv.await.unwrap();
}

#[test]
fn gpu_help_has_zero_legacy_queue_strings_and_owns_top_level_name() {
    let root = crate::Cli::command();
    for sub in root.get_subcommands() {
        if sub.get_name() != "gpu" {
            assert!(
                !sub.get_all_aliases().any(|a| a == "gpu"),
                "`hanzo {}` must not claim the `gpu` alias",
                sub.get_name()
            );
        }
    }

    let mut gpu_cmd = root
        .find_subcommand("gpu")
        .expect("`hanzo gpu` top-level command exists")
        .clone();
    let top_help = gpu_cmd.render_long_help().to_string();
    assert!(
        !top_help.contains("-jobs"),
        "top-level gpu help must not mention legacy `-jobs` names:\n{top_help}"
    );
    for sub_name in ["list", "show"] {
        let mut sub = gpu_cmd
            .find_subcommand(sub_name)
            .unwrap_or_else(|| panic!("`hanzo gpu {sub_name}` must exist"))
            .clone();
        let sub_help = sub.render_long_help().to_string();
        assert!(
            !sub_help.contains("-jobs"),
            "`hanzo gpu {sub_name}` help must not mention legacy `-jobs` names:\n{sub_help}"
        );
    }
}

#[tokio::test]
async fn gpu_list_caches_live_results_serves_cached_fast_and_falls_back_on_502() {
    let tmp = tempfile::tempdir().unwrap();
    let cache = crate::dx_cache::DxCache::at(tmp.path().join("dx"));
    let cache_key = crate::dx_cache::DxCache::scope_key("gpu_list", "mainnet:hanzo", "");

    // 1. Live fetch populates the disk cache.
    let gpus_body = r#"{"gpus":[{"id":"dgx:0","name":"NVIDIA GB10","device_id":"dev_dgx01","backend":"cuda","status":"idle","memory_gb":128}]}"#;
    let (base, srv) = spawn_mock_server("GET", "/v1/gpus", "200 OK", gpus_body).await;
    let seam = Seam::for_http_test(&base, "test-gpu-jwt", Some("hanzo".into()));
    let live = fetch_gpus_cached(&seam, &cache, &cache_key, None, None, false, None, false)
        .await
        .unwrap();
    assert_eq!(live.gpus.len(), 1);
    assert!(live.cached_age_secs.is_none());
    assert!(live.fallback_reason.is_none());
    srv.await.unwrap();

    // 2. `--cached` returns immediately without touching any network socket.
    let closed_seam =
        Seam::for_http_test("http://127.0.0.1:9", "test-gpu-jwt", Some("hanzo".into()));
    let t0 = std::time::Instant::now();
    let hit = fetch_gpus_cached(
        &closed_seam,
        &cache,
        &cache_key,
        None,
        None,
        false,
        None,
        true,
    )
    .await
    .unwrap();
    assert!(t0.elapsed() < std::time::Duration::from_millis(200));
    assert_eq!(hit.gpus.len(), 1);
    assert_eq!(hit.gpus[0].id, "dgx:0");
    assert!(hit.cached_age_secs.is_some());
    assert!(hit.fallback_reason.is_none());

    // 3. Transient 502 on live fetch falls back gracefully to cached GPUs with reason + age.
    // Loop-accepting mock because `hanzo_client` retries 502 internally before returning status 502.
    let bad_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let bad_base = format!("http://{}", bad_listener.local_addr().unwrap());
    let bad_srv = tokio::spawn(async move {
        let body = r#"{"error":"upstream restarting"}"#;
        let reply = format!(
            "HTTP/1.1 502 Bad Gateway\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        loop {
            let Ok((mut sock, _)) = bad_listener.accept().await else {
                break;
            };
            let mut buf = vec![0u8; 4096];
            let _ = sock.read(&mut buf).await;
            let _ = sock.write_all(reply.as_bytes()).await;
        }
    });
    let bad_seam = Seam::for_http_test(&bad_base, "test-gpu-jwt", Some("hanzo".into()));
    let fallback = fetch_gpus_cached(
        &bad_seam, &cache, &cache_key, None, None, false, None, false,
    )
    .await
    .unwrap();
    assert_eq!(fallback.gpus.len(), 1);
    assert_eq!(fallback.fallback_reason.as_deref(), Some("502"));
    assert!(fallback.cached_age_secs.is_some());
    bad_srv.abort();

    // 4. Auth 401 is NEVER masked by stale cache.
    let (auth_base, auth_srv) = spawn_mock_server(
        "GET",
        "/v1/gpus",
        "401 Unauthorized",
        r#"{"error":"invalid_token"}"#,
    )
    .await;
    let auth_seam = Seam::for_http_test(&auth_base, "test-gpu-jwt", Some("hanzo".into()));
    assert!(
        fetch_gpus_cached(&auth_seam, &cache, &cache_key, None, None, false, None, false,)
            .await
            .is_err()
    );
    auth_srv.await.unwrap();
}
