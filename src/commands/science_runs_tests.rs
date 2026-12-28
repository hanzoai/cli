use super::*;
use crate::commands::science::{RunCreateArgs, ScienceCommand};
use clap::Parser;
use serde_json::json;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

type Seen = Arc<Mutex<Vec<(String, String, Value)>>>;

/// A server answering by method and path, recording each request it gets.
async fn serve(
    handler: impl Fn(&str, &str) -> (u16, &'static str, String) + Send + 'static,
) -> (Seam, Seen) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let seen = Seen::default();
    let log = Arc::clone(&seen);
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let mut raw = Vec::new();
            let mut buf = [0u8; 4096];
            loop {
                let n = sock.read(&mut buf).await.unwrap_or(0);
                raw.extend_from_slice(&buf[..n]);
                let text = String::from_utf8_lossy(&raw).to_string();
                let Some((head, body)) = text.split_once("\r\n\r\n") else {
                    if n == 0 {
                        break;
                    }
                    continue;
                };
                let length = head
                    .lines()
                    .filter_map(|l| l.split_once(':'))
                    .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
                    .and_then(|(_, v)| v.trim().parse::<usize>().ok())
                    .unwrap_or(0);
                if body.len() >= length || n == 0 {
                    break;
                }
            }
            let text = String::from_utf8_lossy(&raw).to_string();
            let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
            let mut first = head.lines().next().unwrap_or("").split_whitespace();
            let method = first.next().unwrap_or("").to_string();
            let path = first.next().unwrap_or("").to_string();
            log.lock().unwrap().push((
                method.clone(),
                path.clone(),
                serde_json::from_str(body).unwrap_or(Value::Null),
            ));
            let (status, kind, reply) = handler(&method, &path);
            let out = format!(
                "HTTP/1.1 {status} X\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                reply.len()
            );
            let _ = sock.write_all(out.as_bytes()).await;
        }
    });
    (Seam::for_http_test(&url, "tok", None), seen)
}

fn ok(body: Value) -> (u16, &'static str, String) {
    (200, "application/json", body.to_string())
}

fn parse(argv: &[&str]) -> Result<RunCreateArgs, clap::Error> {
    let full: Vec<&str> = ["hanzo", "science", "run"]
        .into_iter()
        .chain(argv.iter().copied())
        .collect();
    let cli = crate::Cli::try_parse_from(full)?;
    match cli.command {
        Some(crate::Commands::Science(args)) => match args.command {
            Some(ScienceCommand::Run(run)) => Ok(*run),
            other => panic!("not a run: {other:?}"),
        },
        _ => panic!("not science"),
    }
}

#[test]
fn run_arguments_become_the_body_as_typed() {
    let args = parse(&[
        "--kind",
        "build",
        "--target",
        "isis",
        "--memory-gb",
        "24",
        "--artifact",
        "target/release/hanzo",
        "--agent-model",
        "m",
        "--agent-harness",
        "h",
        "--",
        "cargo",
        "build",
        "--release",
    ])
    .unwrap();
    let spec = args.spec().unwrap();
    assert_eq!(spec.command, "cargo build --release");
    let body = serde_json::to_value(&spec).unwrap();
    for (key, want) in [
        ("dispatch", json!(true)),
        ("kind", json!("build")),
        ("target", json!("isis")),
        ("memory_gb", json!(24)),
        ("artifact_paths", json!(["target/release/hanzo"])),
    ] {
        assert_eq!(body[key], want, "{key}");
    }
    for absent in ["study_id", "benchmark_id", "mode", "required_backend"] {
        assert!(body.get(absent).is_none(), "{absent}");
    }
}

#[test]
fn a_run_without_a_target_names_none() {
    let spec = parse(&["--kind", "test", "--", "cargo test && true"])
        .unwrap()
        .spec()
        .unwrap();
    assert_eq!(spec.command, "cargo test && true");
    assert!(serde_json::to_value(&spec).unwrap().get("target").is_none());
}

#[test]
fn run_refuses_bad_arguments() {
    for argv in [
        &["--", "true"][..],
        &["--kind", "dance", "--", "true"],
        &["--kind", "build", "--memory-gb", "0", "--", "true"],
        &["satori"],
    ] {
        assert!(parse(argv).is_err(), "{argv:?}");
    }
    // Neither a command to run nor a study to record.
    assert!(parse(&["--kind", "build"]).unwrap().spec().is_err());
}

#[test]
fn replaced_commands_are_gone() {
    for argv in [
        &["hanzo", "science", "dispatch", "--command", "true"][..],
        &["hanzo", "science", "jobs"],
    ] {
        let parsed = crate::Cli::try_parse_from(argv);
        let refused = match parsed.map(|c| c.command) {
            Err(_) => true,
            Ok(Some(crate::Commands::Science(args))) => {
                matches!(args.command, Some(ScienceCommand::Other(_)))
            }
            Ok(_) => false,
        };
        assert!(refused, "{argv:?}");
    }
}

#[tokio::test]
async fn every_verb_uses_the_science_routes() {
    let (seam, seen) = serve(|method, path| match (method, path) {
        ("POST", RUNS_PATH) => ok(json!({"run_id": "r1", "state": "queued"})),
        ("GET", p) if p.starts_with("/v1/science/runs?") => {
            ok(json!({"runs": [{"run_id": "r1", "state": "queued", "waiting": "isis is offline"}]}))
        }
        ("GET", "/v1/science/runs/r1") => ok(json!({"run_id": "r1", "state": "running"})),
        ("POST", "/v1/science/runs/r1/cancel") => ok(json!({"run_id": "r1"})),
        ("GET", MACHINES_PATH) => ok(json!({"machines": [{"device_id": "dev_1", "name": "isis"}]})),
        _ => (404, "application/json", "{}".into()),
    })
    .await;
    let spec = RunSpec {
        kind: "build".into(),
        command: "true".into(),
        target: Some("isis".into()),
        ..Default::default()
    };
    submit(&seam, &spec).await.unwrap();
    let runs = list(&seam, &["study=s".into()]).await.unwrap();
    assert!(render_runs(&runs).contains("isis is offline"));
    get(&seam, "r1").await.unwrap();
    cancel(&seam, "r1", None).await.unwrap();
    assert!(render_machines(&machines(&seam).await.unwrap()).contains("isis"));

    let seen = seen.lock().unwrap();
    let asked: Vec<(&str, &str)> = seen
        .iter()
        .map(|(m, p, _)| (m.as_str(), p.as_str()))
        .collect();
    assert_eq!(
        asked,
        [
            ("POST", "/v1/science/runs"),
            ("GET", "/v1/science/runs?study=s"),
            ("GET", "/v1/science/runs/r1"),
            ("POST", "/v1/science/runs/r1/cancel"),
            ("GET", "/v1/science/machines"),
        ]
    );
    assert_eq!(
        seen[0].2,
        json!({"dispatch": true, "kind": "build", "command": "true", "target": "isis"})
    );
}

#[tokio::test]
async fn an_unanswered_route_is_said_and_nothing_else_is_tried() {
    let (seam, seen) = serve(|_, _| (404, "application/json", "{}".into())).await;
    let err = format!("{:#}", machines(&seam).await.unwrap_err());
    assert!(
        err.contains("cloud does not answer GET /v1/science/machines"),
        "{err}"
    );
    assert_eq!(seen.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn an_old_run_list_is_not_read_as_empty() {
    let (seam, _) = serve(|_, _| ok(json!({"source": "/v1/research/runs", "upstream": {}}))).await;
    let err = list(&seam, &[]).await.unwrap_err().to_string();
    assert!(err.contains("has no `runs`"), "{err}");
}

#[tokio::test]
async fn wait_re_reads_the_run_when_the_stream_says_something_ended() {
    let reads = Arc::new(Mutex::new(0));
    let count = Arc::clone(&reads);
    let (seam, _) = serve(move |_, path| {
        // A loopback daemon without `/v1/ws` is read over its event stream.
        if path.starts_with("/v1/ws") {
            return (404, "application/json", "{}".into());
        }
        if path.starts_with("/v1/flow/events") {
            return (
                200,
                "text/event-stream",
                "event: activity.completed\ndata: {\"workflow_id\":\"r1\"}\n\n".into(),
            );
        }
        let mut n = count.lock().unwrap();
        *n += 1;
        let state = if *n == 1 { "running" } else { "completed" };
        ok(json!({"run_id": "r1", "state": state}))
    })
    .await;
    let run = wait(&seam, "r1", Duration::from_secs(5)).await.unwrap();
    assert!(succeeded(&run));
    assert_eq!(*reads.lock().unwrap(), 2);
}

#[test]
fn a_run_without_a_command_is_a_record_of_a_measured_one() {
    let spec = parse(&[
        "--study",
        "s",
        "--benchmark",
        "b",
        "--questions",
        "10",
        "--answered",
        "9",
    ])
    .unwrap()
    .spec()
    .unwrap();
    let body = serde_json::to_value(&spec).unwrap();
    for (key, want) in [
        ("dispatch", json!(false)),
        ("mode", json!("confirmatory")),
        ("split", json!("all")),
        ("expected_questions", json!(10)),
        ("answered", json!(9)),
    ] {
        assert_eq!(body[key], want, "{key}");
    }
    assert!(body.get("kind").is_none());
    assert!(parse(&["--study", "s"]).unwrap().spec().is_err());
}

#[tokio::test]
async fn a_run_is_sent_again_from_what_cloud_reports_of_it() {
    let (seam, seen) = serve(|method, _| match method {
        "GET" => ok(json!({
            "run_id": "r1", "kind": "eval", "command": "hanzo science eval m",
            "machine": "dev_1", "machine_name": "isis", "required_backend": "CUDA",
            "study_id": "s", "benchmark_id": "b", "state": "failed",
            "memory_gb": 24, "timeout_seconds": 600, "artifact_paths": ["out.json"],
            "candidate_id": "c", "mode": "confirmatory"
        })),
        _ => ok(json!({"run_id": "r2"})),
    })
    .await;
    assert_eq!(id_of(&again(&seam, "r1").await.unwrap()), "r2");
    assert_eq!(
        seen.lock().unwrap()[1].2,
        json!({
            "dispatch": true, "kind": "eval", "command": "hanzo science eval m",
            "target": "dev_1", "required_backend": "CUDA",
            "memory_gb": 24, "timeout_seconds": 600, "artifact_paths": ["out.json"],
            "study_id": "s", "benchmark_id": "b",
            "candidate_id": "c", "mode": "confirmatory"
        })
    );
}

#[tokio::test]
async fn flow_verbs_stay_in_their_own_namespace() {
    use crate::runtime::flows;
    let (seam, seen) = serve(|method, path| match method {
        "GET" if path.ends_with("?pageSize=100") => ok(json!({"activities": []})),
        "GET" => ok(json!({"type": "ingest", "input": {"n": 1}})),
        _ => ok(json!({})),
    })
    .await;
    flows::cancel(&seam, "fleet", "j", "why").await.unwrap();
    flows::retry(&seam, "fleet", "j").await.unwrap();
    assert!(flows::resume(&seam, "gpu-jobs", "j").await.is_err());

    let seen = seen.lock().unwrap();
    assert!(seen
        .iter()
        .all(|(_, p, _)| p.starts_with("/v1/workflow/namespaces/fleet/activities")));
    let cancelled = seen
        .iter()
        .find(|(_, p, _)| p.ends_with("/j/j/cancel"))
        .unwrap();
    assert_eq!(cancelled.2, json!({"reason": "why"}));
    let retried = &seen.last().unwrap().2;
    assert_eq!(retried["type"], "ingest");
    assert_eq!(retried["input"]["previous_input"], json!({"n": 1}));
}
