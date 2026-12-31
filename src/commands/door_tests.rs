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
    let c = claim(&tree, &argv("hanzo --as admin billing get x")).unwrap();
    assert_eq!((c.svc.as_str(), c.org.as_deref()), ("billing", Some("admin")));
    assert_eq!(c.words, argv("get x"));
}

#[test]
fn words_past_the_verb_belong_to_the_operation() {
    let tree = clap::Command::new("hanzo");
    let c = claim(&tree, &argv("hanzo -c f flows set --config {} --as x -v")).unwrap();
    assert_eq!(c.config, Some(PathBuf::from("f")));
    assert_eq!((c.org, c.verbose), (None, 0));
    assert_eq!(c.words, argv("set --config {} --as x -v"));
    let set = op(
        "POST",
        "/v1/flows",
        json!({"type": "object", "properties": {"config": {"type": "object"}}}),
    );
    let got = planned(&set, r#"--config {"a":1}"#).unwrap().body.unwrap();
    assert_eq!(got, json!({"config": {"a": 1}}));
    assert!(planned(&set, "--as x").is_err());
    assert!(planned(&set, "-v").is_err());
}

#[test]
fn a_secret_never_comes_from_argv() {
    let op = op(
        "POST",
        "/v1/kms/secrets",
        json!({"type": "object", "required": ["value"], "properties": {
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
fn an_optional_secret_is_not_asked_for_and_a_cursor_is_not_one() {
    let set = op(
        "PATCH",
        "/v1/iam/users",
        json!({"type": "object", "properties": {
            "password": {"type": "string"}, "pageToken": {"type": "string"}}}),
    );
    let got = planned(&set, "--pageToken abc").unwrap().body.unwrap();
    assert_eq!(got, json!({"pageToken": "abc"}));
    let got = planned(&set, "--password -").unwrap().body.unwrap();
    assert_eq!(got, json!({"password": "piped"}));
}

#[test]
fn a_query_secret_never_comes_from_argv() {
    for method in ["GET", "DELETE"] {
        let read = op(
            method,
            "/v1/iam/invites",
            json!({"type": "object", "properties": {"token": {"type": "string"}}}),
        );
        for line in ["--token abc", r#"--args {"token":"abc"}"#] {
            let err = planned(&read, line).unwrap_err().to_string();
            assert!(!err.contains("abc"), "{err}");
        }
        assert_eq!(planned(&read, "--token -").unwrap().query, vec!["token=piped"]);
    }
}

#[test]
fn an_org_segment_never_takes_a_positional() {
    let list = op("GET", "/v1/orgs/{org}/things", Value::Null);
    assert_eq!(planned(&list, "").unwrap().path, "/v1/orgs/acme/things");
    assert!(planned(&list, "7").is_err());
    assert_eq!(planned(&list, "--org lux").unwrap().path, "/v1/orgs/lux/things");
}

#[test]
fn an_org_segment_follows_as() {
    let mut cfg = Config::default();
    cfg.org = Some("lux".into());
    assert_eq!(org(&mut cfg).unwrap().as_deref(), Some("lux"));
}

#[test]
fn a_composed_body_keeps_its_fields_and_headers_are_dropped() {
    let doc = json!({"paths": {"/v1/iam/users/{id}": {"put": {
        "operationId": "iam.set",
        "parameters": [
            {"name": "id", "in": "path", "schema": {"type": "string"}},
            {"name": "X-Trace", "in": "header", "schema": {"type": "string"}}],
        "requestBody": {"content": {"application/json": {"schema": {"allOf": [
            {"required": ["pin"], "properties": {"pin": {"type": "string", "format": "password"}}},
            {"oneOf": [{"properties": {"name": {"type": "string"}}}]}]}}}},
        "responses": {"200": {}}}}}});
    let ops = of_document("iam", &doc);
    let got = planned(&ops[0], "7 --name a").unwrap();
    assert_eq!(got.body.unwrap(), json!({"name": "a", "pin": "piped"}));
    assert!(planned(&ops[0], "7 --pin 1234").is_err());
    assert!(planned(&ops[0], "7 --X-Trace a").is_err());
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
