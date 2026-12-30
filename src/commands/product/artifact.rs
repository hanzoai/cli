//! Byte input for the existing typed Research artifact operation. No local
//! path, stdin marker, or extra request field goes to Cloud.
use super::{auth_hint, envelope_error, HttpStatusError, LeafBody, Op, Ty};
use anyhow::{anyhow, ensure, Result};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use clap::{Arg, ArgMatches};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::fs::{self, OpenOptions};
use std::io::{self, IsTerminal, Read};
use std::path::{Path, PathBuf};

// apps/research/research.go: maxArtifactBytes applies to the decoded content.
const MAX: u64 = 16 << 20;
const SOURCE: &str = "artifact.content-file";

pub(super) fn supports(op: &Op) -> bool {
    op.product == "research"
        && op.nodes == ["artifacts"]
        && op.verb == "create"
        && op.method == "POST"
        && op.path == "/v1/research/artifacts"
        && !op
            .fields
            .iter()
            .any(|f| f.secret || matches!(f.flag, "content-file" | "data"))
        && op.fields.iter().any(|f| {
            f.key == "content"
                && f.id == "field.content"
                && f.flag == "content"
                && matches!(f.ty, Ty::Str)
                && !f.query
                && !f.repeat
                && f.choices.is_empty()
        })
}

pub(super) fn file_arg(op: &Op, skip: &std::collections::HashSet<String>) -> Option<Arg> {
    if ["content", "content-file", "data"]
        .iter()
        .any(|flag| skip.contains(*flag))
    {
        return None;
    }
    supports(op).then(|| {
        Arg::new(SOURCE)
            .long("content-file")
            .value_name("FILE")
            .value_parser(clap::value_parser!(PathBuf))
            .conflicts_with_all(["field.content", "data"])
            .help("Read 1 byte to 16 MiB from a private regular file (owner-only on Unix) or - for piped stdin. The CLI encodes the raw bytes as base64.")
    })
}

pub(super) fn body(op: &Op, matches: &ArgMatches, fields: Value) -> LeafBody {
    if supports(op) {
        if let Ok(Some(path)) = matches.try_get_one::<PathBuf>(SOURCE) {
            return LeafBody::ArtifactFile(fields, path.clone());
        }
    }
    LeafBody::Typed(fields)
}

pub(super) fn check_project(fields: &Value) -> Result<()> {
    // Cloud derives the write project from the request, never the body.
    // This generated command sends no X-Project-Id override.
    ensure!(
        matches!(fields["project"].as_str(), None | Some("" | "default")),
        "Research artifact creation cannot select a different project with --project"
    );
    Ok(())
}

fn read_bytes(input: impl Read) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    input
        .take(MAX + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| anyhow!("cannot read artifact content"))?;
    ensure!(
        (1..=MAX).contains(&(bytes.len() as u64)),
        "artifact must be between one byte and 16 MiB"
    );
    Ok(bytes)
}

fn read_file(path: &Path) -> Result<Vec<u8>> {
    if path == Path::new("-") {
        let stdin = io::stdin();
        ensure!(
            !stdin.is_terminal(),
            "pipe artifact bytes to --content-file -"
        );
        return read_bytes(stdin.lock());
    }
    let inaccessible = |_| anyhow!("cannot open private artifact file");
    let before = fs::symlink_metadata(path).map_err(inaccessible)?;
    ensure!(before.is_file(), "artifact must be a regular file");
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(0x0020_0000); // FILE_FLAG_OPEN_REPARSE_POINT
    }
    let file = options.open(path).map_err(inaccessible)?;
    let opened = file.metadata().map_err(inaccessible)?;
    ensure!(opened.is_file(), "artifact must be a regular file");
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        ensure!(
            opened.dev() == before.dev()
                && opened.ino() == before.ino()
                && opened.mode() & 0o077 == 0,
            "use an owner-only artifact file or pipe the bytes on stdin"
        );
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        ensure!(
            opened.file_attributes() & 0x400 == 0,
            "artifact must not be a reparse point"
        );
    }
    ensure!(opened.len() <= MAX, "artifact exceeds 16 MiB");
    let bytes = read_bytes(file)?;
    ensure!(
        bytes.len() as u64 == opened.len(),
        "artifact length changed while reading"
    );
    Ok(bytes)
}

pub(super) struct Expected(Value);

pub(super) fn prepare(source: &Path, fields: &mut Value) -> Result<Expected> {
    ensure!(
        fields.is_object() && fields.get("content").is_none(),
        "supply only one artifact input"
    );
    ensure!(
        matches!(fields["visibility"].as_str(), None | Some("" | "private")),
        "artifact creation is private"
    );
    ensure!(
        fields["uncompressed_size"].as_i64().is_none_or(|n| n >= 0),
        "artifact size cannot be negative"
    );
    let bytes = read_file(source)?;
    let digest = format!("{:x}", Sha256::digest(&bytes));
    for key in ["sha256", "content_sha256"] {
        if let Some(value) = fields[key].as_str() {
            ensure!(
                value.eq_ignore_ascii_case(&digest),
                "artifact digest does not match the supplied bytes"
            );
        }
        fields[key] = json!(digest);
    }
    // Verify only the metadata acknowledged by Cloud. In particular the reply
    // attests neither a project nor a grant. Duplicate bytes keep old metadata.
    let text = |key: &str| fields[key].as_str().unwrap_or_default().trim();
    let kind = text("kind").to_ascii_lowercase();
    let size = fields["uncompressed_size"]
        .as_u64()
        .filter(|n| *n > 0)
        .unwrap_or(bytes.len() as u64);
    let mut expected = json!({
        "sha256": digest, "content_sha256": digest, "ref": format!("sha256:{digest}"),
        "kind": if kind.is_empty() { "report" } else { &kind },
        "uncompressed_size": size,
    });
    if !text("media_type").is_empty() {
        expected["media_type"] = json!(text("media_type")
            .split(';')
            .next()
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase());
    }
    if fields["artifact_id"]
        .as_str()
        .is_some_and(|v| !v.is_empty())
    {
        expected["artifact_id"] = fields["artifact_id"].clone();
    }
    fields["content"] = Value::String(STANDARD.encode(&bytes));
    Ok(Expected(expected))
}

impl Expected {
    // Never print an echoed request, error detail or unrecognized metadata.
    pub(super) fn check(mut self, path: String, status: u16, reply: &Value) -> Result<Value> {
        if !(200..300).contains(&status) {
            return Err(HttpStatusError {
                path,
                status,
                detail: "Research artifact delivery unconfirmed".into(),
                hint: auth_hint(status, reply["msg"].as_str().unwrap_or_default()),
            }
            .into());
        }
        let ack = reply.get("data").unwrap_or(reply);
        ensure!(
            envelope_error(reply).is_none()
                && reply["error"].is_null()
                && ack["error"].is_null()
                && ack.get("content").is_none()
                && ack["created"].is_boolean()
                && ack["received_at"].as_u64().is_some_and(|n| n > 0)
                && ack.get("resolved_ids").is_none()
                && self
                    .0
                    .as_object()
                    .is_some_and(|e| e.iter().all(|(key, value)| &ack[key] == value)),
            "Research did not acknowledge the exact artifact. Check by digest before retrying"
        );
        self.0["created"] = ack["created"].clone();
        self.0["received_at"] = ack["received_at"].clone();
        Ok(self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::product::{augment_for_product, resolve, Resolved, OPS};
    use clap::Command;
    use std::io::Write;

    fn parsed(args: &[&str]) -> Result<LeafBody, clap::Error> {
        let hand = Command::new("hanzo").subcommand(Command::new("cloud"));
        let argv = ["hanzo", "cloud", "research", "artifacts", "create"];
        let m = augment_for_product(hand.clone(), "research")
            .try_get_matches_from(argv.into_iter().chain(args.iter().copied()))?;
        let Resolved::Leaf { body, op, .. } = resolve(&hand, &m).expect("artifact create");
        assert!(supports(op));
        Ok(body)
    }

    #[test]
    fn inherited_flags_do_not_create_missing_conflicts_or_duplicate_options() {
        let op = OPS.iter().find(|op| supports(op)).unwrap();
        for flag in ["content", "content-file", "data"] {
            let globals = std::collections::HashSet::from([flag.to_owned()]);
            let cmd = super::super::leaf_named_skipping("create", op, &globals);
            cmd.clone().debug_assert();
            assert!(cmd.get_arguments().all(|arg| arg.get_id() != SOURCE));
            let matches = cmd.try_get_matches_from(["create"]).unwrap();
            assert!(matches!(body(op, &matches, json!({})), LeafBody::Typed(_)));
        }
    }

    #[test]
    fn file_source_is_exclusive_and_only_on_the_typed_artifact_create() {
        assert_eq!(OPS.iter().filter(|op| supports(op)).count(), 1);
        let LeafBody::Typed(v) = parsed(&["--content", "YQ=="]).unwrap() else {
            panic!()
        };
        assert_eq!(v, json!({"content":"YQ=="}));
        let LeafBody::ArtifactFile(v, path) = parsed(&["--content-file", "-"]).unwrap() else {
            panic!()
        };
        assert_eq!(path, Path::new("-"));
        assert_eq!(v, json!({}));
        let conflict = parsed(&["--content-file", "-", "--content", "YQ=="])
            .err()
            .unwrap();
        assert!(!conflict.to_string().contains("YQ=="));
        assert!(parsed(&["--content-file", "-", "--data", "-"]).is_err());
        assert!(parsed(&["--content-file", "-", "--content-file", "-"]).is_err());
        assert!(matches!(
            parsed(&["--data", "-"]).unwrap(),
            LeafBody::Misused
        ));
    }

    #[test]
    fn source_bytes_survive_typed_resolution_and_encoding() -> Result<()> {
        let bytes = include_bytes!("artifact.rs");
        let mut file = tempfile::Builder::new().prefix("source file ").tempfile()?;
        file.write_all(bytes)?;
        let LeafBody::ArtifactFile(mut fields, source) = parsed(&[
            "--content-file",
            file.path().to_str().unwrap(),
            "--kind",
            "report",
            "--project",
            "default",
            "--visibility",
            "private",
            "--uncompressed-size",
            &bytes.len().to_string(),
            "--json",
        ])?
        else {
            panic!()
        };
        check_project(&fields)?;
        assert!(fields.get("content").is_none());
        let expected = prepare(&source, &mut fields)?;
        assert_eq!(
            STANDARD.decode(fields["content"].as_str().unwrap())?,
            bytes.as_slice()
        );
        assert_eq!(fields["sha256"], format!("{:x}", Sha256::digest(bytes)));
        assert_eq!(fields["content_sha256"], fields["sha256"]);
        assert_eq!(fields["uncompressed_size"], bytes.len());
        assert_eq!(fields["visibility"], "private");
        assert!(fields.get("run_id").is_none());
        assert!(!fields.to_string().contains(file.path().to_str().unwrap()));
        // An echoed request is never an acknowledgment, even with both hashes.
        let err = expected.check(String::new(), 200, &fields).unwrap_err();
        assert!(!err
            .to_string()
            .contains(fields["content"].as_str().unwrap()));
        let mut mismatched = json!({"sha256":format!("{:x}", Sha256::digest([]))});
        assert!(prepare(&source, &mut mismatched).is_err());
        let mut mismatched = json!({"content_sha256":format!("{:x}", Sha256::digest([]))});
        assert!(prepare(&source, &mut mismatched).is_err());
        Ok(())
    }

    #[test]
    fn no_scope_override_or_upstream_body_in_failures() -> Result<()> {
        let LeafBody::Typed(fields) = parsed(&["--project", "other"])? else {
            panic!()
        };
        assert!(check_project(&fields).is_err());
        let body = include_str!("artifact.rs");
        let err = Expected(json!({}))
            .check(String::new(), 500, &json!(body))
            .unwrap_err();
        assert_eq!(err.downcast_ref::<HttpStatusError>().unwrap().status, 500);
        assert!(!err.to_string().contains(body));
        Ok(())
    }

    #[test]
    fn content_is_bounded_and_requires_a_regular_file() -> Result<()> {
        assert!(read_bytes(io::empty()).is_err());
        assert!(read_bytes(io::repeat(0)).is_err());
        let dir = tempfile::tempdir()?;
        assert!(read_file(dir.path()).is_err());
        let err = read_file(&dir.path().join("missing")).unwrap_err();
        assert!(!err.to_string().contains("missing"));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn links_and_group_readable_paths_are_rejected() -> Result<()> {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let mut file = tempfile::NamedTempFile::new()?;
        file.write_all(include_bytes!("artifact.rs"))?;
        let dir = tempfile::tempdir()?;
        let link = dir.path().join("alias");
        symlink(file.path(), &link)?;
        assert!(read_file(&link).is_err());
        fs::set_permissions(file.path(), fs::Permissions::from_mode(0o640))?;
        assert!(read_file(file.path()).is_err());
        Ok(())
    }
}
