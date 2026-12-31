use super::*;

fn argv(words: &str) -> Vec<String> {
    words.split_whitespace().map(str::to_string).collect()
}

fn op(method: &str, href: &str, input: Value) -> Op {
    Op {
        verb: "set".into(),
        method: method.into(),
        href: href.into(),
        input,
        ..Op::default()
    }
}

fn planned(op: &Op, line: &str) -> Result<Plan> {
    let mut w = words(&argv(line))?;
    let args = w.args.take().map(|a| serde_json::from_str(&a).unwrap());
    plan(op, w, args, false, Some("acme"), |_| Ok("piped".into()))
}

#[test]
fn a_local_command_keeps_what_it_has() {
    let tree = clap::Command::new("hanzo")
        .subcommand(clap::Command::new("kms").subcommand(clap::Command::new("sign")))
        .subcommand(clap::Command::new("build").arg(clap::Arg::new("dir")));
    assert!(claim(&tree, &argv("hanzo kms sign")).is_none());
    assert!(claim(&tree, &argv("hanzo kms")).is_none());
    assert!(claim(&tree, &argv("hanzo build dist")).is_none());
    assert!(claim(&tree, &argv("hanzo --cloud task")).is_none());
    assert!(claim(&tree, &argv("hanzo kms list")).is_some_and(|c| c.local));
    let c = claim(&tree, &argv("hanzo billing get --as admin x")).unwrap();
    assert_eq!((c.svc.as_str(), c.org.as_deref()), ("billing", Some("admin")));
    assert_eq!(c.words, argv("get x"));
}

#[test]
fn a_secret_never_comes_from_argv() {
    let op = op(
        "POST",
        "/v1/kms/secrets",
        json!({"type": "object", "properties": {
            "name": {"type": "string"}, "value": {"type": "string"}}}),
    );
    for line in [
        "--value hunter2",
        "--value=hunter2",
        r#"--args {"value":"hunter2"}"#,
        r#"--args {"a":[{"clientSecret":"hunter2"}]}"#,
    ] {
        let err = planned(&op, line).unwrap_err().to_string();
        assert!(!err.contains("hunter2"), "{err}");
    }
    let got = planned(&op, "--name k").unwrap().body.unwrap();
    assert_eq!(got, json!({"name": "k", "value": "piped"}));
}

#[test]
fn a_password_format_field_is_refused_inline_whatever_its_name() {
    let op = op(
        "POST",
        "/v1/iam/users",
        json!({"type": "object", "properties": {"pin": {"type": "string", "format": "password"}}}),
    );
    for line in ["--pin 1234", r#"--args {"pin":"1234"}"#] {
        let err = planned(&op, line).unwrap_err().to_string();
        assert!(!err.contains("1234"), "{err}");
    }
}

#[test]
fn a_value_cannot_re_address_a_route() {
    let by_id = op("GET", "/v1/flows/{id}", Value::Null);
    assert_eq!(planned(&by_id, "a/b?c").unwrap().path, "/v1/flows/a%2Fb%3Fc");
    assert!(planned(&by_id, "..").is_err());
    let wild = op("GET", "/v1/kms/secrets/{wildcard1}", Value::Null);
    assert!(planned(&wild, "a/../b").is_err());
    for href in ["@evil.example/v1", "https://evil.example/v1/x", "/v1/a/../b"] {
        assert!(planned(&op("GET", href, Value::Null), "").is_err(), "{href}");
    }
}

#[test]
fn words_land_in_path_query_and_body() {
    let op = op(
        "POST",
        "/v1/orgs/{org}/things/{id}",
        json!({"allOf": [
            {"type": "object", "properties": {"org": {}, "id": {}, "dry": {"type": "boolean"}}},
            {"$ref": "#/$defs/Thing"}],
            "$defs": {"Thing": {"type": "object", "properties": {
                "tags": {"type": "array", "items": {"type": "string"}},
                "max_tokens": {"type": "integer"}}}}}),
    );
    let got = planned(&op, "7 --dry --tags a --tags b --max-tokens 9").unwrap();
    assert_eq!(got.path, "/v1/orgs/acme/things/7");
    assert_eq!(got.query, vec!["dry=true".to_string()]);
    assert_eq!(got.body.unwrap(), json!({"tags": ["a", "b"], "max_tokens": 9}));
    assert!(planned(&op, "7 --nope 1").is_err());
}

#[test]
fn a_capability_that_reads_its_root_is_described_from_the_document() {
    let doc = json!({"paths": {"/v1/agent": {"get": {
        "operationId": "agent.list", "summary": "Agents",
        "responses": {"200": {}}}}}});
    let ops = of_document("agent", &doc);
    assert_eq!((ops[0].verb.as_str(), ops[0].kind.as_str()), ("list", "unary"));
}
