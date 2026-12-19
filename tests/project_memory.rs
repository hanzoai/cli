//! Paired offline CLI smoke test. No model or production credentials required.
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::process::Command;
use std::time::Duration;

#[test]
fn cli_project_memory_defaults_on_after_init() {
    let home = tempfile::tempdir().unwrap();
    let repo = tempfile::tempdir().unwrap();
    let cmd = || {
        let mut cli = Command::new(env!("CARGO_BIN_EXE_hanzo"));
        cli.current_dir(repo.path())
            .env_clear()
            .env("HOME", home.path())
            .env("USERPROFILE", home.path())
            .env("LOCALAPPDATA", home.path())
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HANZO_NO_TELEMETRY", "1");
        cli
    };
    std::fs::write(
        repo.path().join("lib.rs"),
        "pub fn ledger_counter_738(n: u32) -> u32 { n }",
    )
    .unwrap();
    let result = cmd().args(["init", "--learn", "."]).output().unwrap();
    assert!(result.status.success(), "{result:?}");
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let api = format!("http://{}", listener.local_addr().unwrap());
    let server = std::thread::spawn(move || {
        let mut observations = vec![];
        for conn in listener.incoming().take(3) {
            let mut reader = BufReader::new(conn.unwrap());
            reader
                .get_ref()
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            let mut len = None;
            for line in reader.by_ref().lines() {
                let line = line.unwrap();
                if line.is_empty() {
                    break;
                }
                if let Some(n) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    len = Some(n.trim().parse::<usize>().unwrap());
                }
            }
            let mut body = vec![0; len.unwrap()];
            reader.read_exact(&mut body).unwrap();
            observations.push(
                String::from_utf8(body)
                    .unwrap()
                    .contains("ledger_counter_738"),
            );
            let response =
                r#"{"model":"zen7","choices":[{"message":{"role":"assistant","content":"done"}}]}"#;
            write!(reader.get_mut(),"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}", response.len(),response).unwrap();
        }
        observations
    });
    for skip in [false, true, false] {
        let mut cli = cmd();
        cli.args(["gen", "exec", "--no-tools", "--api", &api, "-m", "zen7"]);
        if skip {
            cli.arg("--skip-project-memory");
        }
        let out = cli.arg("Locate the ledger counter").output().unwrap();
        assert!(out.status.success(), "{out:?}");
    }
    assert_eq!(server.join().unwrap(), [true, false, true]);
}
