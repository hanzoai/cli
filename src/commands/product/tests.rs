use super::dispatch::*;
use super::*;
use clap::Command;
use serde_json::{json, Value};

/// The vendors this CLI's OWN help text may not name.
///
/// Not a blanket ban on the word: `hanzo login --provider openai` has to say
/// whose key the customer is pasting, and the module that drives a third-party
/// binary has to name the binary. What is banned is naming somebody else's product
/// in the copy a customer reads — as the STANDARD ("an OpenAI-compatible
/// endpoint" makes their API the real one and ours the imitation), as an ANALOGY
/// ("ngrok on our own fabric", "like `gh auth switch`" — an analogy where a
/// property belongs), or as a VALUE in a flag whose vocabulary is ours to choose
/// (`--backend-mode caddy`; the customer is picking "serve a directory", and
/// share.rs translates at the one place the value leaves for the helper).
const FOREIGN: &[&str] = &[
    "OpenAI-compatible",
    "Anthropic-compatible",
    "ChatGPT",
    "ngrok",
    "zrok",
    "caddy",
    "Caddy",
    "nginx",
    "PostHog",
    "Stripe",
    "Casbin",
    "Casdoor",
    "gh auth",
    "Prometheus",
    "Grafana",
    "Datadog",
    "Auth0",
    "Okta",
    "Vercel",
    "Heroku",
    "Cloudflare Workers",
    "LangChain",
    "Ollama",
    "HuggingFace",
];

/// A catch-all value written with a leading slash is refused with the spelling
/// that works; an empty, `.` or `..` segment anywhere is still refused.
#[test]
fn a_leading_slash_on_a_catch_all_names_the_path_to_use() {
    let err = enc_path("/backup/AGE_IDENTITY").unwrap_err().to_string();
    assert!(
        err.contains("paths here are written without it: \"backup/AGE_IDENTITY\""),
        "{err}"
    );
    assert_eq!(enc_path("backup/AGE_IDENTITY").unwrap(), "backup/AGE_IDENTITY");
    for bad in ["//backup/x", "backup//x", "backup/x/", "/", "", "/../x", "a/./b", "a/../b"] {
        assert!(enc_path(bad).is_err(), "{bad:?} must be refused");
    }
}

#[test]
fn method_maps_from_the_op_string() {
    assert_eq!(parse_method("GET").unwrap(), reqwest::Method::GET);
    assert_eq!(parse_method("DELETE").unwrap(), reqwest::Method::DELETE);
    assert!(parse_method("CONNECT").is_err());
}

#[test]
fn query_pairs_are_appended_and_encoded() {
    let t = target("/v1/agents", &["env=prod".into()]).unwrap();
    assert_eq!(t, "/v1/agents?env=prod");
    // A value that looks like extra params is encoded, not injected.
    let t = target("/v1/x", &["q=a b&c=d".into()]).unwrap();
    assert!(t.contains("q=a+b%26c%3Dd"), "{t}");
    assert!(target("/v1/x", &["noeq".into()]).is_err());
    // No query means no trailing `?` — the target is the bare path, which is what
    // both wires expect.
    assert_eq!(target("/v1/agents", &[]).unwrap(), "/v1/agents");
}

/// The silent-swallow bug: some planes (IAM) answer a refusal with HTTP
/// 200 and `{"status":"error","msg":…}`. `envelope_error` reads that as a failure
/// carrying the server's message (so `call` exits non-zero to stderr), while a
/// genuine success — a success envelope, a delete's null `data`, or a raw body —
/// stays `None` and renders exactly as before.
#[test]
fn a_2xx_error_envelope_is_surfaced_not_swallowed() {
    use serde_json::json;

    // The IAM shape: HTTP 200 body, but the envelope says error.
    assert_eq!(
        envelope_error(&json!({"status": "error", "msg": "Unauthorized operation"})).as_deref(),
        Some("Unauthorized operation")
    );
    // Case-insensitive status; a `data:null` alongside the error is still an error.
    assert_eq!(
        envelope_error(&json!({"status": "Error", "msg": "nope", "data": null})).as_deref(),
        Some("nope")
    );
    // A `failed` status with `error` (no `msg`) uses `error` as the message.
    assert_eq!(
        envelope_error(&json!({"status": "failed", "error": "boom"})).as_deref(),
        Some("boom")
    );
    // An error status with no message still fails (generic) — never silent.
    assert!(envelope_error(&json!({"status": "error"})).is_some());
    // A bare `{"error":…}` with no data is an error.
    assert_eq!(
        envelope_error(&json!({"error": "bad request"})).as_deref(),
        Some("bad request")
    );

    // GENUINE SUCCESS is untouched (None → renders normally):
    assert!(envelope_error(&json!({"status": "ok", "data": {"id": 1}})).is_none());
    // A success carrying a `msg` and a null `data` (e.g. a delete) is NOT an error
    // — the explicit non-error status wins.
    assert!(envelope_error(&json!({"status": "ok", "msg": "deleted", "data": null})).is_none());
    // A raw non-enveloped body (an array, or an object that IS the data) succeeds.
    assert!(envelope_error(&json!([1, 2, 3])).is_none());
    assert!(envelope_error(&json!({"id": 1, "name": "x"})).is_none());
    // An `error` string but real data present is not treated as a failure.
    assert!(envelope_error(&json!({"error": "warn", "data": {"ok": true}})).is_none());
    // Null / non-object bodies never error here.
    assert!(envelope_error(&serde_json::Value::Null).is_none());
    assert!(envelope_error(&json!("plain string")).is_none());
}

/// A resource whose own state is `error` or `failed` is a success to render.
/// `agent sessions get` on a run that died at clone answered with the run's error
/// as the CLI's, so a failed run could not be read at all.
#[test]
fn a_failed_resource_is_rendered_not_refused() {
    use serde_json::json;

    let run = json!({
        "id": "sess_39509ae3f553c09110030c113eda4382",
        "kind": "coding",
        "status": "error",
        "error": "coding: clone: exit 128: fatal: unable to access 'https://factory.hanzo.ai/hanzo-inc/cloud.git/'",
        "events": [{"kind": "message", "content": "the prompt"}],
    });
    assert!(envelope_error(&run).is_none());
    assert!(envelope_error(&json!({"id": "b1", "status": "failed", "error": "exit 1"})).is_none());
    assert!(envelope_error(&json!({"id": "d1", "error": "rollout stalled"})).is_none());

    // IAM's whole envelope is still an envelope.
    assert_eq!(
        envelope_error(&json!({
            "status": "error", "msg": "Unauthorized operation",
            "sub": "", "name": "", "data": null, "data2": null,
        }))
        .as_deref(),
        Some("Unauthorized operation")
    );
}

/// Walk every `about` and `long_about` in the HAND-WRITTEN tree and refuse a
/// foreign name.
///
/// Scoped to the hand-written tree.
#[test]
fn hand_written_help_names_no_outside_vendor() {
    use clap::CommandFactory;
    fn walk(cmd: &Command, path: &str, out: &mut Vec<(String, String)>) {
        for text in [cmd.get_about(), cmd.get_long_about()]
            .into_iter()
            .flatten()
        {
            out.push((path.to_string(), text.to_string()));
        }
        for arg in cmd.get_arguments() {
            for text in [arg.get_help(), arg.get_long_help()].into_iter().flatten() {
                out.push((format!("{path} --{}", arg.get_id()), text.to_string()));
            }
        }
        for sub in cmd.get_subcommands() {
            walk(sub, &format!("{path} {}", sub.get_name()), out);
        }
    }
    let mut copy = Vec::new();
    walk(&crate::Cli::command(), "hanzo", &mut copy);
    assert!(
        copy.len() > 100,
        "walked {} strings — the walk is broken",
        copy.len()
    );

    let mut found = Vec::new();
    for (where_, text) in &copy {
        for v in FOREIGN {
            if text.contains(v) {
                found.push(format!("{where_}: {v:?} in {text:?}"));
            }
        }
    }
    assert!(
        found.is_empty(),
        "outside vendor named in customer-facing help:\n  {}",
        found.join("\n  ")
    );
}

/// A command name says the thing; the METHOD-shaped word is the command's own
/// position, not part of the noun. `hanzo iam run-casbin-command` says the verb
/// twice and names an outside vendor once.
///
#[test]
fn hand_written_command_names_are_not_verb_nouns() {
    use clap::CommandFactory;
    const VERBS: &[&str] = &[
        "add", "get", "set", "put", "delete", "update", "create", "remove", "list", "run", "check",
        "send", "mint", "issue", "revoke", "reset", "refresh", "sync", "is", "place", "pay",
        "commit", "query", "upload", "resolve",
    ];
    fn walk(cmd: &Command, path: &str, out: &mut Vec<String>) {
        for sub in cmd.get_subcommands() {
            let name = sub.get_name();
            if let Some((head, _)) = name.split_once('-') {
                if VERBS.contains(&head) {
                    out.push(format!("{path} {name}"));
                }
            }
            walk(sub, &format!("{path} {name}"), out);
        }
    }
    let mut bad = Vec::new();
    walk(&crate::Cli::command(), "hanzo", &mut bad);
    assert!(
        bad.is_empty(),
        "verb-noun command names — name the thing, let the position say the verb:\n  {}",
        bad.join("\n  ")
    );
}

/// HANZO_API_KEY is the bearer of a caller that holds only a key — a bot in a
/// sandbox, a CI step. Blank or unset is no key at all, so the stored login (or the
/// `not signed in` refusal) still decides; a pasted key's whitespace is dropped.
#[test]
fn a_machine_key_is_the_variable_trimmed_and_nothing_when_blank() {
    use std::ffi::OsString;
    assert_eq!(machine_key(None), None);
    assert_eq!(machine_key(Some(OsString::from(""))), None);
    assert_eq!(machine_key(Some(OsString::from("  \n"))), None);
    assert_eq!(
        machine_key(Some(OsString::from("sk-live-x"))),
        Some("sk-live-x".into())
    );
    assert_eq!(
        machine_key(Some(OsString::from(" sk-live-x\n"))),
        Some("sk-live-x".into())
    );
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        assert_eq!(
            machine_key(Some(OsString::from_vec(vec![0xff, 0xfe]))),
            None,
            "not text is no key"
        );
    }
}

#[test]
fn a_list_is_a_table_with_the_scalar_keys_as_columns() {
    let list = json!([
        {"id": "zen6", "owned_by": "hanzo", "context": 262144, "tags": ["a"]},
        {"id": "zen5", "owned_by": "hanzo", "context": null},
    ]);
    let text = table(&list, usize::MAX);
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines[0], "ID    CONTEXT  OWNED_BY");
    assert_eq!(lines[1], "zen6  262144   hanzo");
    assert_eq!(lines[2], "zen5  -        hanzo");
    assert_eq!(lines.len(), 3, "a nested value is not a column");
}

#[test]
fn a_column_too_wide_is_left_out_and_the_narrow_ones_after_it_are_kept() {
    let list = json!([{"id": "a", "long": "x".repeat(50), "n": 1}]);
    assert_eq!(table(&list, 20).lines().next().unwrap(), "ID  N");
}

#[test]
fn the_columns_that_fit_are_shown_and_the_first_always() {
    let list = json!([{"id": "zen6", "owned_by": "hanzo", "context": 1}]);
    assert_eq!(table(&list, 13).lines().next().unwrap(), "ID    CONTEXT");
    assert_eq!(table(&list, 1).lines().next().unwrap(), "ID");
}

#[test]
fn the_one_array_an_object_carries_is_its_list_and_an_object_is_field_rows() {
    let envelope = json!({"object": "list", "data": [{"id": "a"}, {"id": "b"}]});
    assert_eq!(table(&envelope, usize::MAX), "ID\na\nb");
    let one = json!({"id": "a", "n": 2, "nested": {"x": 1}});
    assert_eq!(table(&one, usize::MAX), "FIELD  VALUE\nid     a\nn      2");
}

#[test]
fn a_value_renders_as_json_and_a_string_as_written() {
    let v = json!({"id": "a", "n": [1, 2]});
    assert_eq!(
        render(&v, Output::Json, 80).unwrap(),
        serde_json::to_string_pretty(&v).unwrap()
    );
    assert_eq!(render(&Value::Null, Output::Table, 80), None);
    assert_eq!(render(&json!("plain"), Output::Json, 80).unwrap(), "plain");
}
