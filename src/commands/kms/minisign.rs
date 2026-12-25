//! Pure-Rust minisign / Tauri updater codec, streaming file digests, and
//! offline cryptographic signature verification.
//!
//! Wire format matches `jedisct1/minisign`, `tauri-apps/minisign-verify`, and
//! `hanzo.ai/kms/signer/minisign.go` byte-for-byte.

use anyhow::{bail, Context, Result};
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use blake2::{Blake2b512, Digest as Blake2Digest};
use ring::rand::SystemRandom;
use ring::signature::{self, Ed25519KeyPair, KeyPair};
use sha2::{Sha256, Sha384};
use std::fs::File;
use std::io::{BufReader, Read, Write};
use std::path::Path;

pub const MINISIGN_PUBKEY_BYTES: usize = 2 + 8 + 32; // "Ed" + keyID[8] + pub[32] = 42
pub const MINISIGN_SIG_BYTES: usize = 2 + 8 + 64; // ("Ed"|"ED") + keyID[8] + sig[64] = 74
pub const MINISIGN_UNTRUSTED_PREFIX: &str = "untrusted comment: ";
pub const MINISIGN_TRUSTED_PREFIX: &str = "trusted comment: ";

const MINISIGN_ALG_LEGACY: [u8; 2] = *b"Ed";
const MINISIGN_ALG_PREHASHED: [u8; 2] = *b"ED";

/// Streaming artifact digests computed in a single pass over disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtifactDigests {
    pub size_bytes: u64,
    pub sha256: [u8; 32],
    pub sha384: [u8; 48],
    pub blake2b512: [u8; 64],
}

impl ArtifactDigests {
    pub fn sha256_hex(&self) -> String {
        hex_encode(&self.sha256)
    }

    pub fn sha384_hex(&self) -> String {
        hex_encode(&self.sha384)
    }

    pub fn blake2b512_hex(&self) -> String {
        hex_encode(&self.blake2b512)
    }
}

/// Compute SHA-256, SHA-384, and BLAKE2b-512 of a file in a single streaming pass.
pub fn digest_file(path: &Path) -> Result<ArtifactDigests> {
    let file =
        File::open(path).with_context(|| format!("failed to open artifact {}", path.display()))?;
    let mut reader = BufReader::with_capacity(64 * 1024, file);
    let mut sha256 = Sha256::new();
    let mut sha384 = Sha384::new();
    let mut blake2 = Blake2b512::new();
    let mut buf = [0u8; 64 * 1024];
    let mut size_bytes = 0u64;

    loop {
        let n = reader
            .read(&mut buf)
            .with_context(|| format!("failed reading artifact {}", path.display()))?;
        if n == 0 {
            break;
        }
        let chunk = &buf[..n];
        sha256.update(chunk);
        sha384.update(chunk);
        blake2.update(chunk);
        size_bytes += n as u64;
    }

    let mut sha256_out = [0u8; 32];
    sha256_out.copy_from_slice(&sha256.finalize());
    let mut sha384_out = [0u8; 48];
    sha384_out.copy_from_slice(&sha384.finalize());
    let mut blake2_out = [0u8; 64];
    blake2_out.copy_from_slice(&blake2.finalize());

    Ok(ArtifactDigests {
        size_bytes,
        sha256: sha256_out,
        sha384: sha384_out,
        blake2b512: blake2_out,
    })
}

/// Compute SHA-256 hex digest of a file using streaming I/O.
pub fn sha256_file_hex(path: &Path) -> Result<String> {
    let file =
        File::open(path).with_context(|| format!("failed to open file {}", path.display()))?;
    let mut reader = BufReader::with_capacity(64 * 1024, file);
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = reader
            .read(&mut buf)
            .with_context(|| format!("failed reading file {}", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex_encode(&hasher.finalize()))
}

pub fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

pub fn hex_decode(raw: &str) -> Result<Vec<u8>> {
    let s = raw.trim();
    if (s.len() & 1) != 0 {
        bail!("hex string must have even length");
    }
    let mut out = Vec::with_capacity(s.len() / 2);
    let bytes = s.as_bytes();
    for i in (0..bytes.len()).step_by(2) {
        let hi = from_hex_nibble(bytes[i])?;
        let lo = from_hex_nibble(bytes[i + 1])?;
        out.push((hi << 4) | lo);
    }
    Ok(out)
}

fn from_hex_nibble(b: u8) -> Result<u8> {
    match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        b'A'..=b'F' => Ok(b - b'A' + 10),
        _ => bail!("invalid hex character"),
    }
}

/// Deterministic 8-byte minisign key ID matching `hanzo.ai/kms/signer.MinisignKeyID`.
pub fn minisign_key_id(pub_key: &[u8; 32]) -> [u8; 8] {
    let mut h = Sha256::new();
    h.update(b"hanzo:kms:minisign:keyid:v1:");
    h.update(pub_key);
    let sum = h.finalize();
    let mut id = [0u8; 8];
    id.copy_from_slice(&sum[..8]);
    id
}

/// Format 8-byte minisign key ID in canonical uppercase uint64 little-endian hex.
pub fn minisign_key_id_hex(key_id: &[u8; 8]) -> String {
    format!("{:016X}", u64::from_le_bytes(*key_id))
}

/// Format a minisign public key as both raw 2-line text and Tauri base64.
pub fn format_minisign_public_key(key_id: &[u8; 8], pub_key: &[u8; 32]) -> (String, String) {
    let mut buf = [0u8; MINISIGN_PUBKEY_BYTES];
    buf[0..2].copy_from_slice(&MINISIGN_ALG_LEGACY);
    buf[2..10].copy_from_slice(key_id);
    buf[10..42].copy_from_slice(pub_key);

    let raw_text = format!(
        "{MINISIGN_UNTRUSTED_PREFIX}minisign public key: {}\n{}",
        minisign_key_id_hex(key_id),
        B64.encode(buf),
    );
    let tauri_b64 = B64.encode(format!("{raw_text}\n").as_bytes());
    (raw_text, tauri_b64)
}

/// Parse a minisign public key from:
/// - Tauri base64-wrapped 2-line pubkey
/// - Standard 2-line minisign `.pub` text
/// - Bare base64 42-byte minisign pubkey line
pub fn parse_minisign_public_key(input: &str) -> Result<([u8; 8], [u8; 32])> {
    let mut s = input.trim().to_string();
    if s.is_empty() {
        bail!("minisign: empty public key");
    }

    if !s.contains('\n') && !s.starts_with(MINISIGN_UNTRUSTED_PREFIX) {
        let decoded = B64
            .decode(s.as_bytes())
            .context("minisign: failed to base64-decode public key")?;
        if decoded.len() == MINISIGN_PUBKEY_BYTES && decoded[0..2] == MINISIGN_ALG_LEGACY {
            return parse_minisign_pub_bytes(&decoded);
        }
        s = String::from_utf8(decoded)
            .context("minisign: decoded public key is not valid UTF-8")?
            .trim()
            .to_string();
    }

    let lines = split_non_empty_lines(&s);
    if lines.len() != 2 || !lines[0].starts_with(MINISIGN_UNTRUSTED_PREFIX) {
        bail!("minisign: malformed 2-line public key");
    }
    let raw = B64
        .decode(lines[1].trim().as_bytes())
        .context("minisign: failed to decode public key payload")?;
    parse_minisign_pub_bytes(&raw)
}

fn parse_minisign_pub_bytes(raw: &[u8]) -> Result<([u8; 8], [u8; 32])> {
    if raw.len() != MINISIGN_PUBKEY_BYTES {
        bail!(
            "minisign: public key length={}, want {}",
            raw.len(),
            MINISIGN_PUBKEY_BYTES
        );
    }
    if raw[0..2] != MINISIGN_ALG_LEGACY {
        bail!(
            "minisign: unsupported public key algorithm {:?}",
            String::from_utf8_lossy(&raw[0..2])
        );
    }
    let mut key_id = [0u8; 8];
    key_id.copy_from_slice(&raw[2..10]);
    let mut pub_key = [0u8; 32];
    pub_key.copy_from_slice(&raw[10..42]);
    Ok((key_id, pub_key))
}

/// Canonical desktop config paths checked during directory auto-discovery.
///
/// Checks `hanzo.json` FIRST (`hanzo.json`, `src-tauri/hanzo.json`,
/// `desktop/src-tauri/hanzo.json`) before falling back to `tauri.release.conf.json`
/// and `tauri.conf.json` (required while upstream `tauri-utils 2.11` hardcodes
/// `tauri.conf.json`).
pub const DESKTOP_CONFIG_CANDIDATES: &[&str] = &[
    "hanzo.json",
    "src-tauri/hanzo.json",
    "desktop/src-tauri/hanzo.json",
    "tauri.release.conf.json",
    "tauri.conf.json",
    "src-tauri/tauri.release.conf.json",
    "src-tauri/tauri.conf.json",
    "desktop/src-tauri/tauri.release.conf.json",
    "desktop/src-tauri/tauri.conf.json",
];

/// Resolve a `--pubkey` / `--expected-pubkey` / `extract-pubkey` CLI argument, accepting:
/// - `@<path>` or an existing filesystem path (`.pubkey`, `.pub`, an explicit `.json` config file,
///   or a directory auto-discovering `hanzo.json` first with `tauri.conf.json` fallback)
/// - Raw inline minisign or Tauri base64 public key text
pub fn resolve_pubkey_input(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("public key argument cannot be empty");
    }
    let candidate_path = trimmed.strip_prefix('@').map(Path::new).or_else(|| {
        let p = Path::new(trimmed);
        p.exists().then_some(p)
    });
    if let Some(path) = candidate_path {
        if path.is_dir() {
            for cfg in DESKTOP_CONFIG_CANDIDATES {
                let p = path.join(cfg);
                if p.is_file() {
                    if let Some(pk) = extract_pubkey_from_config(&p)? {
                        return Ok(pk);
                    }
                }
            }
            bail!(
                "no non-empty updater pubkey found in hanzo.json or tauri.conf.json under {}",
                path.display()
            );
        }
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("failed reading public key file {}", path.display()))?;
        if path.extension().and_then(|e| e.to_str()) == Some("json") {
            if let Some(pk) = extract_pubkey_from_config_text(&text)? {
                return Ok(pk);
            }
            bail!(
                "JSON file {} has no non-empty plugins.updater.pubkey, updater.pubkey, or tauri.updater.pubkey",
                path.display()
            );
        }
        return Ok(text.trim().to_string());
    }
    Ok(trimmed.to_string())
}

fn extract_pubkey_from_config(path: &Path) -> Result<Option<String>> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("failed reading {}", path.display()))?;
    extract_pubkey_from_config_text(&text)
}

fn extract_pubkey_from_config_text(text: &str) -> Result<Option<String>> {
    let val: serde_json::Value =
        serde_json::from_str(text).context("failed parsing config JSON")?;
    let pk = val
        .pointer("/plugins/updater/pubkey")
        .or_else(|| val.pointer("/updater/pubkey"))
        .or_else(|| val.pointer("/tauri/updater/pubkey"))
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    Ok(pk)
}

/// Ephemeral in-memory Ed25519 minisign keypair for `--ephemeral-dry-run` and
/// `hanzo release dry-run-sign`. Never persisted and never touches KMS.
pub struct EphemeralMinisignKey {
    keypair: Ed25519KeyPair,
    key_id: [u8; 8],
    pub_raw_text: String,
    pub_tauri_b64: String,
}

impl EphemeralMinisignKey {
    pub fn generate() -> Result<Self> {
        let rng = SystemRandom::new();
        let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng)
            .map_err(|_| anyhow::anyhow!("failed generating ephemeral Ed25519 keypair"))?;
        let keypair = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref())
            .map_err(|_| anyhow::anyhow!("failed parsing generated Ed25519 keypair"))?;
        let mut pub_bytes = [0u8; 32];
        pub_bytes.copy_from_slice(keypair.public_key().as_ref());
        let key_id = minisign_key_id(&pub_bytes);
        let (pub_raw_text, pub_tauri_b64) = format_minisign_public_key(&key_id, &pub_bytes);
        Ok(Self {
            keypair,
            key_id,
            pub_raw_text,
            pub_tauri_b64,
        })
    }

    pub fn key_id_hex(&self) -> String {
        minisign_key_id_hex(&self.key_id)
    }

    pub fn raw_public_key(&self) -> &str {
        &self.pub_raw_text
    }

    pub fn tauri_public_key(&self) -> &str {
        &self.pub_tauri_b64
    }

    /// Sign a prehashed BLAKE2b-512 artifact digest in minisign ("ED") format.
    /// Returns `(raw_4_line_sig, tauri_base64_sig)`.
    pub fn sign_prehashed(
        &self,
        blake2b512: &[u8; 64],
        trusted_comment: &str,
    ) -> Result<(String, String)> {
        if trusted_comment.contains('\n') || trusted_comment.contains('\r') {
            bail!("minisign: trusted comment must not contain newlines");
        }
        let primary = self.keypair.sign(blake2b512);
        let primary_bytes = primary.as_ref();

        let mut global_input = Vec::with_capacity(primary_bytes.len() + trusted_comment.len());
        global_input.extend_from_slice(primary_bytes);
        global_input.extend_from_slice(trusted_comment.as_bytes());
        let global = self.keypair.sign(&global_input);
        let global_bytes = global.as_ref();

        let mut sig_buf = [0u8; MINISIGN_SIG_BYTES];
        sig_buf[0..2].copy_from_slice(&MINISIGN_ALG_PREHASHED);
        sig_buf[2..10].copy_from_slice(&self.key_id);
        sig_buf[10..74].copy_from_slice(primary_bytes);

        let raw_text = format!(
            "{MINISIGN_UNTRUSTED_PREFIX}signature from hanzo ephemeral dry-run key {}\n{}\n{MINISIGN_TRUSTED_PREFIX}{trusted_comment}\n{}",
            self.key_id_hex(),
            B64.encode(sig_buf),
            B64.encode(global_bytes),
        );
        let tauri_b64 = B64.encode(format!("{raw_text}\n").as_bytes());
        Ok((raw_text, tauri_b64))
    }
}

/// Result of verifying a minisign signature offline.
#[derive(Debug, Clone)]
pub struct MinisignVerification {
    pub key_id_hex: String,
    pub trusted_comment: String,
}

/// Verify a minisign / Tauri updater `.sig` string (either raw 4-line text or
/// Tauri base64-wrapped) against `pubkey_str` and `artifact_path`.
///
/// Enforces key ID equality, primary Ed25519 signature over BLAKE2b-512 (for
/// `"ED"`) or raw artifact bytes (for `"Ed"`), AND global Ed25519 signature over
/// `primary_sig || trusted_comment`.
pub fn verify_minisign_file(
    pubkey_str: &str,
    sig_str: &str,
    artifact_path: &Path,
) -> Result<MinisignVerification> {
    let (pub_key_id, pub_bytes) = parse_minisign_public_key(pubkey_str)?;
    let raw_sig_text = unwrap_minisign_text(sig_str)?;
    let lines = split_non_empty_lines(&raw_sig_text);
    if lines.len() != 4 {
        bail!("minisign: expected 4 lines, got {}", lines.len());
    }
    if !lines[0].starts_with(MINISIGN_UNTRUSTED_PREFIX) {
        bail!("minisign: missing untrusted comment header");
    }
    if !lines[2].starts_with(MINISIGN_TRUSTED_PREFIX) {
        bail!("minisign: missing trusted comment header");
    }

    let sig_bin = B64
        .decode(lines[1].trim().as_bytes())
        .context("minisign: malformed signature block")?;
    if sig_bin.len() != MINISIGN_SIG_BYTES {
        bail!(
            "minisign: signature block length={}, want {}",
            sig_bin.len(),
            MINISIGN_SIG_BYTES
        );
    }
    let global_sig = B64
        .decode(lines[3].trim().as_bytes())
        .context("minisign: malformed global signature block")?;
    if global_sig.len() != 64 {
        bail!(
            "minisign: global signature length={}, want 64",
            global_sig.len()
        );
    }

    let sig_alg: [u8; 2] = [sig_bin[0], sig_bin[1]];
    let mut sig_key_id = [0u8; 8];
    sig_key_id.copy_from_slice(&sig_bin[2..10]);
    let primary_sig = &sig_bin[10..74];

    if sig_key_id != pub_key_id {
        bail!(
            "minisign: key ID mismatch (signature {}, expected {})",
            minisign_key_id_hex(&sig_key_id),
            minisign_key_id_hex(&pub_key_id),
        );
    }

    let verifier = signature::UnparsedPublicKey::new(&signature::ED25519, &pub_bytes);
    match sig_alg {
        MINISIGN_ALG_PREHASHED => {
            let digests = digest_file(artifact_path)?;
            verifier
                .verify(&digests.blake2b512, primary_sig)
                .map_err(|_| anyhow::anyhow!("minisign: primary Ed25519 signature invalid"))?;
        }
        MINISIGN_ALG_LEGACY => {
            let data = std::fs::read(artifact_path).with_context(|| {
                format!(
                    "failed reading artifact {} for legacy Ed verification",
                    artifact_path.display()
                )
            })?;
            if verifier.verify(&data, primary_sig).is_err() {
                // Also support KMS digest-mode Ed signatures over SHA-256(artifact).
                let sha = Sha256::digest(&data);
                verifier
                    .verify(&sha, primary_sig)
                    .map_err(|_| anyhow::anyhow!("minisign: primary Ed25519 signature invalid"))?;
            }
        }
        other => {
            bail!(
                "minisign: unknown signature algorithm {:?}",
                String::from_utf8_lossy(&other)
            );
        }
    };

    let trusted_comment = lines[2]
        .strip_prefix(MINISIGN_TRUSTED_PREFIX)
        .unwrap_or_default()
        .to_string();
    let mut global_input = Vec::with_capacity(primary_sig.len() + trusted_comment.len());
    global_input.extend_from_slice(primary_sig);
    global_input.extend_from_slice(trusted_comment.as_bytes());
    verifier.verify(&global_input, &global_sig).map_err(|_| {
        anyhow::anyhow!("minisign: global Ed25519 signature over trusted comment invalid")
    })?;

    Ok(MinisignVerification {
        key_id_hex: minisign_key_id_hex(&pub_key_id),
        trusted_comment,
    })
}

/// Compare two minisign public keys semantically (tolerating raw 2-line vs Tauri base64).
pub fn minisign_pubkeys_equal(a: &str, b: &str) -> Result<bool> {
    let (id_a, pub_a) = parse_minisign_public_key(a)?;
    let (id_b, pub_b) = parse_minisign_public_key(b)?;
    Ok(id_a == id_b && pub_a == pub_b)
}

fn unwrap_minisign_text(sig_str: &str) -> Result<String> {
    let s = sig_str.trim();
    if s.is_empty() {
        bail!("minisign: empty signature");
    }
    if s.starts_with(MINISIGN_UNTRUSTED_PREFIX) {
        return Ok(s.to_string());
    }
    let decoded = B64
        .decode(s.as_bytes())
        .context("minisign: failed to base64-decode signature")?;
    let text = String::from_utf8(decoded)
        .context("minisign: decoded signature is not valid UTF-8")?
        .trim()
        .to_string();
    if !text.starts_with(MINISIGN_UNTRUSTED_PREFIX) {
        bail!("minisign: decoded signature missing untrusted comment header");
    }
    Ok(text)
}

fn split_non_empty_lines(s: &str) -> Vec<&str> {
    s.lines().filter(|l| !l.is_empty()).collect()
}

/// Verify a raw Ed25519 or ECDSA (P-256 / P-384) digest signature offline.
pub fn verify_digest_signature(
    algorithm: &str,
    public_key: &str,
    signature_b64: &str,
    artifact_path: &Path,
) -> Result<()> {
    let sig_bytes = B64
        .decode(signature_b64.trim().as_bytes())
        .context("failed to base64-decode signature")?;
    let digests = digest_file(artifact_path)?;

    match algorithm.to_ascii_lowercase().as_str() {
        "ed25519" => {
            let pub_bytes = B64
                .decode(public_key.trim().as_bytes())
                .context("failed to base64-decode Ed25519 public key")?;
            let verifier = signature::UnparsedPublicKey::new(&signature::ED25519, &pub_bytes);
            verifier
                .verify(&digests.sha256, &sig_bytes)
                .map_err(|_| anyhow::anyhow!("Ed25519 digest signature verification failed"))
        }
        "ecdsa-p256" | "p256" | "es256" => {
            let pub_bytes = decode_spki_ec_point(public_key, 65)?;
            let data = std::fs::read(artifact_path)?;
            let verifier =
                signature::UnparsedPublicKey::new(&signature::ECDSA_P256_SHA256_ASN1, &pub_bytes);
            verifier
                .verify(&data, &sig_bytes)
                .map_err(|_| anyhow::anyhow!("ECDSA P-256 signature verification failed"))
        }
        "ecdsa-p384" | "p384" | "es384" => {
            let pub_bytes = decode_spki_ec_point(public_key, 97)?;
            let data = std::fs::read(artifact_path)?;
            let verifier =
                signature::UnparsedPublicKey::new(&signature::ECDSA_P384_SHA384_ASN1, &pub_bytes);
            verifier
                .verify(&data, &sig_bytes)
                .map_err(|_| anyhow::anyhow!("ECDSA P-384 signature verification failed"))
        }
        other => bail!(
            "offline digest verification is not supported for algorithm `{other}`; pass `--online` to verify via KMS"
        ),
    }
}

/// Extract uncompressed SEC1 EC point from PEM SPKI (or raw base64).
fn decode_spki_ec_point(pem_or_b64: &str, point_len: usize) -> Result<Vec<u8>> {
    let body: String = pem_or_b64
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with("-----"))
        .collect();
    let der = B64
        .decode(body.as_bytes())
        .context("failed to base64-decode EC public key")?;
    if der.len() == point_len && der[0] == 0x04 {
        return Ok(der);
    }
    if der.len() > point_len {
        let tail = &der[der.len() - point_len..];
        if tail[0] == 0x04 {
            return Ok(tail.to_vec());
        }
    }
    bail!("could not locate {point_len}-byte uncompressed EC public point in key")
}

/// Atomically write bytes to `path` via a sibling temporary file + rename.
pub fn write_file_atomic(path: &Path, contents: &[u8]) -> Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)
        .with_context(|| format!("failed creating directory {}", parent.display()))?;
    let mut tmp = tempfile::NamedTempFile::new_in(parent)
        .with_context(|| format!("failed creating temp file in {}", parent.display()))?;
    tmp.write_all(contents)
        .with_context(|| format!("failed writing temp file for {}", path.display()))?;
    tmp.flush()?;
    tmp.persist(path)
        .map_err(|e| anyhow::anyhow!("failed atomically moving {}: {}", path.display(), e.error))?;
    Ok(())
}
