use super::*;

#[tokio::test]
async fn watch_recovers_from_gateway_errors_without_resubmitting() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let seam = Seam::for_http_test(
        format!("http://{}", socket.local_addr().unwrap()),
        "test",
        None,
    );
    let server = tokio::spawn(async move {
        for status in ["502 Bad Gateway", "503 Service Unavailable", "200 OK"] {
            let (stream, _) = socket.accept().await.unwrap();
            let mut s = BufReader::new(stream);
            let mut line = String::new();
            s.read_line(&mut line).await.unwrap();
            assert!(line.starts_with("GET /v1/build/bld_test "));
            loop {
                line.clear();
                assert_ne!(s.read_line(&mut line).await.unwrap(), 0);
                if line == "\r\n" {
                    break;
                }
            }
            let body = if status == "200 OK" {
                json!({"status":"succeeded","image":"oci.hanzo.ai/hanzoai/test:sha-1","digest":format!("sha256:{}", "a".repeat(64))}).to_string()
            } else {
                "{}".to_owned()
            };
            s.get_mut().write_all(format!("HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).as_bytes()).await.unwrap();
        }
    });
    tokio::time::timeout(
        Duration::from_secs(10),
        watch(&seam, "bld_test", None, true),
    )
    .await
    .unwrap()
    .unwrap();
    server.await.unwrap();
}

fn run(org: &str, repo: &str, id: i64, started: &str, status: &str, conclusion: &str) -> Value {
    json!({"org": org, "repo": repo, "id": id, "startedAt": started, "status": status,
           "conclusion": conclusion, "branch": "main", "sha": "90389d7aaaa", "title": "t"})
}

fn pool(name: &str, runners: i64, online: i64, busy: i64, queued: i64) -> Value {
    json!({"pool": name, "runners": runners, "online": online, "busy": busy, "queued": queued})
}

#[test]
fn zero_online_is_an_observation_for_on_demand_pools() {
    let body = json!({"data": [], "pools": [pool("linux-amd64", 2, 0, 0, 3), pool("linux-arm64", 1, 1, 0, 0)]});
    let p = pools(&body).unwrap();
    assert_eq!(p["pools"][0]["online"], 0);
    assert_eq!(p["pools"][1]["online"], 1);
    assert!(p["pools"]
        .as_array()
        .unwrap()
        .iter()
        .all(|p| p.get("dead").is_none()));
    assert!(p["fault"].is_null());
    let text = render(&compose(Ok(p), Err("unavailable".into()))).join("\n");
    assert!(text.contains("On-demand runners"));
    assert!(!text.contains("✗"));
}

/// The forge that could not be read is not a fleet of none: the fault is carried.
#[test]
fn a_forge_that_could_not_be_read_carries_its_fault_and_never_reads_as_zero_runners() {
    let body = json!({"data": [], "pools": [], "fault": "the forge's runners could not be read"});
    let doc = compose(pools(&body), Err("unavailable".into()));
    assert_eq!(doc["runners"]["fault"], json!("Factory source unavailable"));
    assert!(doc["runners"]["queued"].is_null());
    assert!(!doc
        .to_string()
        .contains("the forge's runners could not be read"));
    let text = render(&doc).join("\n");
    assert!(text.contains("forge runners unreadable"), "{text}");
    assert!(!text.contains("none registered"), "{text}");
    assert!(!text.contains("queue: 0"), "{text}");
}

/// An answer with no pools list is unreadable, not empty.
#[test]
fn an_answer_with_no_pools_is_unreadable_not_empty() {
    assert!(pools(&json!({"data": []}))
        .unwrap_err()
        .contains("no `pools` list"));
    assert!(history::report(&json!({"orgs": []}), None, 20)
        .unwrap_err()
        .contains("no `runs` list"));
}

#[test]
fn the_envelope_data_object_is_read_through() {
    let body = json!({"status": "ok", "data": {"pools": [pool("p", 1, 1, 1, 0)], "fault": ""}});
    assert_eq!(pools(&body).unwrap()["pools"][0]["busy"], json!(1));
}

#[test]
fn each_repository_shows_its_newest_run_and_broken_ones_lead() {
    let runs = vec![
        run(
            "hanzoai",
            "cli",
            3,
            "2026-12-20T06:08:00Z",
            "completed",
            "success",
        ),
        run(
            "hanzoai",
            "cli",
            2,
            "2026-12-20T05:00:00Z",
            "completed",
            "failure",
        ),
        run(
            "hanzoai",
            "dns",
            9,
            "2026-12-20T06:03:00Z",
            "completed",
            "failure",
        ),
        run(
            "hanzoai",
            "static",
            7,
            "2026-12-20T06:06:00Z",
            "in_progress",
            "",
        ),
    ];
    let l = latest(&runs);
    let names: Vec<String> = l.iter().map(repo_of).collect();
    assert_eq!(names, ["hanzoai/dns", "hanzoai/static", "hanzoai/cli"]);
    assert_eq!(
        l[2]["id"],
        json!(3),
        "an older failure does not outrank the newest run"
    );
}

#[test]
fn a_run_reads_as_its_conclusion_once_finished_and_its_status_before() {
    assert_eq!(
        verdict_of(&run("o", "r", 1, "", "completed", "failure")),
        "failure"
    );
    assert_eq!(verdict_of(&run("o", "r", 1, "", "queued", "")), "queued");
    assert_eq!(verdict_of(&json!({})), "unknown");
}

#[test]
fn a_surface_that_did_not_answer_is_unavailable_with_its_reason() {
    let doc = compose(
        Err("403 the forge refused this read for you".into()),
        Err("401 x".into()),
    );
    let text = render(&doc).join("\n");
    assert!(
        text.contains("the forge refused this read for you"),
        "{text}"
    );
    assert!(
        !text.contains("no runs in this snapshot") && !text.contains("queue: 0"),
        "{text}"
    );
    assert!(doc["repos"]["unavailable"].is_string());
}

#[test]
fn the_visible_queue_counts_each_labelled_job_once() {
    let body = json!({"pools": [pool("a", 1, 1, 0, 2), pool("b", 0, 0, 0, 1)]});
    let doc = compose(pools(&body), Err("unavailable".into()));
    assert_eq!(doc["runners"]["queued"], json!(3));
    assert!(render(&doc)
        .join("\n")
        .contains("queue: 3 visible job rows · 3 labelled · 0 unlabelled"));
}

#[test]
fn a_repository_is_owner_slash_name() {
    assert_eq!(
        owner_name("hanzoai/cli").unwrap(),
        ("hanzoai".into(), "cli".into())
    );
    assert_eq!(owner_name("hanzoai/cli.git").unwrap().1, "cli");
    for bad in [
        "cli",
        "/cli",
        "hanzoai/",
        "a/b/c",
        "a b/c",
        "../cli",
        "hanzoai/..",
        "hanzoai/.git",
        "hanzoai/cli.git.git",
        "hanzoai/a..b",
        "hanzoai/cli&repo=other",
        "hanzoai/cli%2Fother",
    ] {
        assert!(owner_name(bad).is_err(), "{bad}");
    }
}

#[test]
fn queued_submission_is_newer_than_late_start() {
    let prior = run(
        "org",
        "repo",
        41,
        "2026-12-28T22:00:00Z",
        "completed",
        "failure",
    );
    let mut pending = run("org", "repo", 42, "0001-01-01T00:00:00Z", "queued", "");
    pending["endedAt"] = json!("0001-01-01T00:00:00Z");
    assert_eq!(latest(&[prior, pending.clone()]), vec![pending.clone()]);
    assert!(run_line(&pending, true).contains("awaiting runner"));
    assert!(!run_line(&pending, true).contains("0001-"));
}

#[test]
fn only_transient_read_responses_retry() {
    for code in [408, 502, 503, 504] {
        assert!(transient(code));
    }
    for code in [200, 400, 401, 403, 404, 409, 422, 429] {
        assert!(!transient(code));
    }
}

#[test]
fn watch_requires_one_build_id() {
    validate_build_id("bld_AB-42").unwrap();
    for id in ["", "../logs", "x?y", "id#", "foo/bar"] {
        assert!(validate_build_id(id).is_err());
    }
}

#[test]
fn a_build_is_done_only_with_a_digest() {
    for bad in [
        "sha256:",
        "sha256:ab",
        &format!("sha256:{}", "z".repeat(64)),
    ] {
        assert!(standing(&json!({"status":"succeeded","digest":bad})).is_err());
    }
    let digest = format!("sha256:{}", "ab".repeat(32));
    assert_eq!(
        standing(&json!({"status": "succeeded", "digest": digest})).unwrap(),
        Standing::Done(digest.clone())
    );
    assert!(standing(&json!({"status": "succeeded"}))
        .unwrap_err()
        .to_string()
        .contains("no digest"));
    assert!(standing(&json!({"status": "succeeded", "digest": "latest"})).is_err());
    assert_eq!(
        standing(&json!({"status": "failed", "reason": "error: failed to solve"})).unwrap(),
        Standing::Failed("error: failed to solve".into())
    );
    assert_eq!(
        standing(&json!({"status": "queued"})).unwrap(),
        Standing::Going("queued".into())
    );
    assert_eq!(
        standing(&json!({"status": "building"})).unwrap(),
        Standing::Going("building".into())
    );
    assert!(
        standing(&json!({"status": "done"})).is_err(),
        "an unknown status is not a pass"
    );
}

#[test]
fn a_remote_becomes_its_https_clone_url_without_credentials() {
    for (remote, want) in [
        (
            "git@github.com:hanzoai/cli.git",
            "https://github.com/hanzoai/cli",
        ),
        (
            "ssh://git@git.hanzo.ai/hanzoai/cloud.git",
            "https://git.hanzo.ai/hanzoai/cloud",
        ),
        (
            "ssh://git@git.hanzo.ai:2222/hanzoai/cloud.git",
            "https://git.hanzo.ai/hanzoai/cloud",
        ),
        (
            "https://git.hanzo.ai/hanzoai/cloud.git",
            "https://git.hanzo.ai/hanzoai/cloud",
        ),
        (
            "https://u:tok@git.hanzo.ai/hanzoai/cloud",
            "https://git.hanzo.ai/hanzoai/cloud",
        ),
    ] {
        assert_eq!(clone_url(remote).unwrap(), want, "{remote}");
    }
    for bad in [
        "/tmp/repo",
        "file:///x/y",
        "https://host",
        "https://host/a/../b",
    ] {
        assert!(clone_url(bad).is_err(), "{bad}");
    }
    let err = clone_url("https://u:tok@host").unwrap_err().to_string();
    assert!(!err.contains("tok"), "{err}");
}
