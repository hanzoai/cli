//! Self-contained local dev PKI for `hanzo up` — zero OS keychain manipulation.
//!
//! Generates and persists a 10-year ECDSA P-256 self-signed Root CA at
//! `~/.hanzo/up/pki/ca.crt` + `~/.hanzo/up/pki/ca.key` (`0600`).
//!
//! - The local `cloud` pod mounts this CA via `Secret/cloud-local-ca` so its
//!   ingress edge (`:8443` -> host `:36943`) mints leaf certificates on the fly
//!   for `*.hanzo.zt`, `*.local.zt`, `*.hanzo.local`, and `localhost`.
//! - Hanzo CLI's own TLS client (`hanzo_client::tls_builder`) automatically
//!   loads `~/.hanzo/up/pki/ca.crt` when present.
//! - External tools (curl, node, python, browsers) opt in via `hanzo up ca`
//!   environment variables (`SSL_CERT_FILE`, `NODE_EXTRA_CA_CERTS`,
//!   `CURL_CA_BUNDLE`, `REQUESTS_CA_BUNDLE`, `HANZO_CA_BUNDLE`) — never by
//!   mutating macOS Keychain, Linux system trust stores, or Windows certutil.

use anyhow::{anyhow, Context, Result};
use base64::Engine as _;
use chrono::{DateTime, Datelike, Duration, Utc};
use rand::RngCore;
use ring::rand::SystemRandom;
use ring::signature::{EcdsaKeyPair, KeyPair, ECDSA_P256_SHA256_ASN1_SIGNING};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

use super::{up_dir, LOCAL_DNS_PORT, LOCAL_HTTPS_PORT};
use crate::commands::lifecycle::platform::Shell;

pub(crate) const CA_ORG: &str = "Hanzo AI";
pub(crate) const CA_COMMON_NAME: &str = "Hanzo Local Dev CA (PQ-Hybrid)";
const CA_VALIDITY_DAYS: i64 = 3650; // 10 years
const CA_CLOCK_SKEW_MINUTES: i64 = 5;

/// Paths and PEM material for the persisted local dev Root CA.
///
/// `key_pem` is kept in memory only to plant `Secret/cloud-local-ca` into the
/// local cluster; it must never be printed or logged.
pub(crate) struct CaMaterial {
    pub(crate) cert_path: PathBuf,
    #[allow(dead_code)]
    pub(crate) key_path: PathBuf,
    pub(crate) cert_pem: String,
    pub(crate) key_pem: String,
}

pub(crate) fn pki_dir() -> Result<PathBuf> {
    let dir = up_dir()?.join("pki");
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    Ok(dir)
}

#[allow(dead_code)]
pub(crate) fn ca_cert_path() -> Result<PathBuf> {
    Ok(pki_dir()?.join("ca.crt"))
}

#[allow(dead_code)]
pub(crate) fn ca_key_path() -> Result<PathBuf> {
    Ok(pki_dir()?.join("ca.key"))
}

/// Ensure the persistent local dev Root CA exists under `~/.hanzo/up/pki/`.
pub(crate) fn ensure_ca() -> Result<CaMaterial> {
    ensure_ca_in(&pki_dir()?)
}

/// Ensure a persistent local dev Root CA exists under `dir` (`ca.crt` + `ca.key`).
/// Idempotent: reloads existing valid PEM files without rotating them.
pub(crate) fn ensure_ca_in(dir: &Path) -> Result<CaMaterial> {
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let cert_path = dir.join("ca.crt");
    let key_path = dir.join("ca.key");

    if cert_path.is_file() && key_path.is_file() {
        let cert_pem = std::fs::read_to_string(&cert_path)
            .with_context(|| format!("reading {}", cert_path.display()))?;
        let key_pem = std::fs::read_to_string(&key_path)
            .with_context(|| format!("reading {}", key_path.display()))?;
        if looks_like_pem_cert(&cert_pem) && looks_like_pem_key(&key_pem) {
            enforce_key_permissions(&key_path)?;
            return Ok(CaMaterial {
                cert_path,
                key_path,
                cert_pem,
                key_pem,
            });
        }
    }

    let (cert_pem, key_pem) = generate_ca_pem()?;
    write_private_file(&key_path, key_pem.as_bytes())?;
    std::fs::write(&cert_path, cert_pem.as_bytes())
        .with_context(|| format!("writing {}", cert_path.display()))?;

    Ok(CaMaterial {
        cert_path,
        key_path,
        cert_pem,
        key_pem,
    })
}

fn looks_like_pem_cert(pem: &str) -> bool {
    pem.contains("-----BEGIN CERTIFICATE-----") && pem.contains("-----END CERTIFICATE-----")
}

fn looks_like_pem_key(pem: &str) -> bool {
    pem.contains("PRIVATE KEY-----") && pem.contains("-----END ")
}

fn write_private_file(path: &Path, data: &[u8]) -> Result<()> {
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .mode(0o600)
            .open(path)
            .with_context(|| format!("creating {}", path.display()))?;
        f.write_all(data)
            .with_context(|| format!("writing {}", path.display()))?;
        enforce_key_permissions(path)?;
    }
    #[cfg(not(unix))]
    {
        std::fs::write(path, data).with_context(|| format!("writing {}", path.display()))?;
    }
    Ok(())
}

fn enforce_key_permissions(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .with_context(|| format!("chmod 600 {}", path.display()))?;
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
}

/// Generate a fresh self-signed X.509 v3 Root CA (ECDSA P-256 + SHA-256),
/// returning `(cert_pem, pkcs8_key_pem)`.
pub(crate) fn generate_ca_pem() -> Result<(String, String)> {
    let rng = SystemRandom::new();
    let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &rng)
        .map_err(|_| anyhow!("failed to generate P-256 CA key"))?;
    let key_pair = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, pkcs8.as_ref(), &rng)
        .map_err(|_| anyhow!("failed to load generated P-256 CA key"))?;

    let now = Utc::now();
    let not_before = now - Duration::minutes(CA_CLOCK_SKEW_MINUTES);
    let not_after = now + Duration::days(CA_VALIDITY_DAYS);

    let mut serial = [0u8; 16];
    rand::rngs::OsRng.fill_bytes(&mut serial);
    // Positive non-zero RFC 5280 serial number (MSB cleared).
    serial[0] &= 0x7F;
    if serial.iter().all(|&b| b == 0) {
        serial[15] = 1;
    }

    let pubkey = key_pair.public_key().as_ref();
    let tbs = build_ca_tbs(&serial, not_before, not_after, pubkey);
    let sig = key_pair
        .sign(&rng, &tbs)
        .map_err(|_| anyhow!("failed to sign local dev CA certificate"))?;

    let sig_alg = ecdsa_sha256_alg_id();
    let cert_der = der_seq(&[&tbs, &sig_alg, &der_bit_string(0, sig.as_ref())]);

    let cert_pem = pem_encode("CERTIFICATE", &cert_der);
    let key_pem = pem_encode("PRIVATE KEY", pkcs8.as_ref());
    Ok((cert_pem, key_pem))
}

fn build_ca_tbs(
    serial: &[u8],
    not_before: DateTime<Utc>,
    not_after: DateTime<Utc>,
    uncompressed_pubkey: &[u8],
) -> Vec<u8> {
    // version [0] EXPLICIT INTEGER v3 (2)
    let version = der_explicit(0, &der_tlv(0x02, &[2]));
    let serial_der = der_positive_int(serial);
    let sig_alg = ecdsa_sha256_alg_id();
    let name = der_seq(&[
        &der_rdn(&[2, 5, 4, 10], CA_ORG),
        &der_rdn(&[2, 5, 4, 3], CA_COMMON_NAME),
    ]);
    let validity = der_seq(&[&der_time(not_before), &der_time(not_after)]);

    // SubjectPublicKeyInfo: id-ecPublicKey (1.2.840.10045.2.1) + prime256v1 (1.2.840.10045.3.1.7)
    let spki_alg = der_seq(&[
        &der_oid(&[1, 2, 840, 10045, 2, 1]),
        &der_oid(&[1, 2, 840, 10045, 3, 1, 7]),
    ]);
    let spki = der_seq(&[&spki_alg, &der_bit_string(0, uncompressed_pubkey)]);

    // RFC 7093 method 1: leftmost 160 bits of SHA-256 of subjectPublicKey.
    let ski_digest = Sha256::digest(uncompressed_pubkey);
    let ski = &ski_digest[..20];

    // BasicConstraints (2.5.29.19), critical = TRUE, cA = TRUE
    let ext_bc = der_seq(&[
        &der_oid(&[2, 5, 29, 19]),
        &der_bool(true),
        &der_octet_string(&der_seq(&[&der_bool(true)])),
    ]);
    // KeyUsage (2.5.29.15), critical = TRUE: keyCertSign (bit 5) | cRLSign (bit 6) = 0x06, 1 unused bit
    let ext_ku = der_seq(&[
        &der_oid(&[2, 5, 29, 15]),
        &der_bool(true),
        &der_octet_string(&der_bit_string(1, &[0x06])),
    ]);
    // SubjectKeyIdentifier (2.5.29.14)
    let ext_ski = der_seq(&[
        &der_oid(&[2, 5, 29, 14]),
        &der_octet_string(&der_octet_string(ski)),
    ]);
    // AuthorityKeyIdentifier (2.5.29.35): keyIdentifier [0] IMPLICIT OCTET STRING
    let ext_aki = der_seq(&[
        &der_oid(&[2, 5, 29, 35]),
        &der_octet_string(&der_seq(&[&der_tlv(0x80, ski)])),
    ]);

    let extensions = der_explicit(3, &der_seq(&[&ext_bc, &ext_ku, &ext_ski, &ext_aki]));

    der_seq(&[
        &version,
        &serial_der,
        &sig_alg,
        &name,
        &validity,
        &name,
        &spki,
        &extensions,
    ])
}

/// RFC 5758 §3.2: ecdsa-with-SHA256 (1.2.840.10045.4.3.2) has omitted parameters (no NULL).
fn ecdsa_sha256_alg_id() -> Vec<u8> {
    der_seq(&[&der_oid(&[1, 2, 840, 10045, 4, 3, 2])])
}

fn der_rdn(oid: &[u32], value: &str) -> Vec<u8> {
    let atv = der_seq(&[&der_oid(oid), &der_tlv(0x0C, value.as_bytes())]);
    der_tlv(0x31, &atv)
}

fn der_time(dt: DateTime<Utc>) -> Vec<u8> {
    if dt.year() <= 2049 {
        let s = dt.format("%y%m%d%H%M%SZ").to_string();
        der_tlv(0x17, s.as_bytes())
    } else {
        let s = dt.format("%Y%m%d%H%M%SZ").to_string();
        der_tlv(0x18, s.as_bytes())
    }
}

fn der_bool(v: bool) -> Vec<u8> {
    der_tlv(0x01, &[if v { 0xFF } else { 0x00 }])
}

fn der_positive_int(raw: &[u8]) -> Vec<u8> {
    let stripped = raw
        .iter()
        .position(|&b| b != 0)
        .map(|i| &raw[i..])
        .unwrap_or(&[1]);
    let mut content = Vec::with_capacity(stripped.len() + 1);
    if stripped[0] & 0x80 != 0 {
        content.push(0x00);
    }
    content.extend_from_slice(stripped);
    der_tlv(0x02, &content)
}

fn der_bit_string(unused_bits: u8, data: &[u8]) -> Vec<u8> {
    let mut content = Vec::with_capacity(data.len() + 1);
    content.push(unused_bits);
    content.extend_from_slice(data);
    der_tlv(0x03, &content)
}

fn der_octet_string(data: &[u8]) -> Vec<u8> {
    der_tlv(0x04, data)
}

fn der_oid(arcs: &[u32]) -> Vec<u8> {
    debug_assert!(arcs.len() >= 2);
    let mut out = Vec::with_capacity(arcs.len() * 2);
    out.push((arcs[0] * 40 + arcs[1]) as u8);
    for &arc in &arcs[2..] {
        if arc == 0 {
            out.push(0);
            continue;
        }
        let mut buf = [0u8; 5];
        let mut n = 0;
        let mut v = arc;
        while v > 0 {
            buf[n] = (v & 0x7F) as u8;
            v >>= 7;
            n += 1;
        }
        for i in (0..n).rev() {
            let b = if i == 0 { buf[i] } else { buf[i] | 0x80 };
            out.push(b);
        }
    }
    der_tlv(0x06, &out)
}

fn der_seq(items: &[&[u8]]) -> Vec<u8> {
    let total: usize = items.iter().map(|i| i.len()).sum();
    let mut content = Vec::with_capacity(total);
    for item in items {
        content.extend_from_slice(item);
    }
    der_tlv(0x30, &content)
}

fn der_explicit(tag_num: u8, inner: &[u8]) -> Vec<u8> {
    der_tlv(0xA0 | tag_num, inner)
}

fn der_tlv(tag: u8, content: &[u8]) -> Vec<u8> {
    let len = content.len();
    let mut out = Vec::with_capacity(1 + 4 + len);
    out.push(tag);
    if len < 0x80 {
        out.push(len as u8);
    } else if len <= 0xFF {
        out.push(0x81);
        out.push(len as u8);
    } else if len <= 0xFFFF {
        out.push(0x82);
        out.push((len >> 8) as u8);
        out.push((len & 0xFF) as u8);
    } else {
        out.push(0x83);
        out.push((len >> 16) as u8);
        out.push(((len >> 8) & 0xFF) as u8);
        out.push((len & 0xFF) as u8);
    }
    out.extend_from_slice(content);
    out
}

fn pem_encode(label: &str, der: &[u8]) -> String {
    let b64 = base64::engine::general_purpose::STANDARD.encode(der);
    let mut out = format!("-----BEGIN {label}-----\n");
    for chunk in b64.as_bytes().chunks(64) {
        out.push_str(std::str::from_utf8(chunk).expect("base64 is ASCII"));
        out.push('\n');
    }
    out.push_str(&format!("-----END {label}-----\n"));
    out
}

/// Environment variables that point standard TLS runtimes at Hanzo's own local
/// Root CA (and `.zt` DNS responder) with zero OS keychain changes.
pub(crate) fn ca_env_pairs(cert_path: &Path) -> Vec<(&'static str, String)> {
    let ca = cert_path.display().to_string();
    let dns = format!("127.0.0.1:{LOCAL_DNS_PORT}");
    vec![
        ("HANZO_CA_BUNDLE", ca.clone()),
        ("SSL_CERT_FILE", ca.clone()),
        ("NODE_EXTRA_CA_CERTS", ca.clone()),
        ("CURL_CA_BUNDLE", ca.clone()),
        ("REQUESTS_CA_BUNDLE", ca),
        ("HANZO_ZT_DNS", dns),
    ]
}

/// Render pure shell export lines for `eval "$(hanzo up ca --env)"`.
pub(crate) fn format_ca_exports(cert_path: &Path, shell: &Shell) -> String {
    let mut out = String::new();
    for (k, v) in ca_env_pairs(cert_path) {
        out.push_str(&shell.export_line(k, &v));
        out.push('\n');
    }
    out
}

/// Render the human-readable `hanzo up ca` summary.
pub(crate) fn format_ca_summary(cert_path: &Path, shell: &Shell) -> String {
    let mut out = format!(
        "Hanzo Local Dev CA (self-contained — no OS keychain changes)\n\
         \x20 ca cert      {}\n\
         \x20 local HTTPS  https://127.0.0.1:{LOCAL_HTTPS_PORT}\n\
         \x20 .zt DNS      127.0.0.1:{LOCAL_DNS_PORT}  (*.hanzo.zt, *.local.zt, *.hanzo.local)\n\
         \n\
         `hanzo` trusts this CA automatically. For curl, Node, Python, or Go tools:\n",
        cert_path.display(),
    );
    for (k, v) in ca_env_pairs(cert_path) {
        out.push_str("  ");
        out.push_str(&shell.export_line(k, &v));
        out.push('\n');
    }
    if matches!(shell, Shell::Posix(_)) {
        out.push_str("\nTip: eval \"$(hanzo up ca --env)\"\n");
    }
    out
}

/// Render structured JSON for `hanzo up ca --json` (never includes private key).
pub(crate) fn ca_json(cert_path: &Path) -> serde_json::Value {
    let env: serde_json::Map<String, serde_json::Value> = ca_env_pairs(cert_path)
        .into_iter()
        .map(|(k, v)| (k.to_string(), serde_json::Value::String(v)))
        .collect();
    serde_json::json!({
        "certPath": cert_path.display().to_string(),
        "httpsAddr": format!("https://127.0.0.1:{LOCAL_HTTPS_PORT}"),
        "dnsAddr": format!("127.0.0.1:{LOCAL_DNS_PORT}"),
        "domains": ["*.hanzo.zt", "*.local.zt", "*.hanzo.local"],
        "env": env,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ensure_ca_generates_valid_pem_with_0600_key_and_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let first = ensure_ca_in(dir.path()).unwrap();
        assert!(first.cert_path.is_file());
        assert!(first.key_path.is_file());
        assert!(first.cert_pem.starts_with("-----BEGIN CERTIFICATE-----\n"));
        assert!(first.key_pem.starts_with("-----BEGIN PRIVATE KEY-----\n"));

        // Must parse cleanly through reqwest / rustls-pki-types.
        reqwest::Certificate::from_pem(first.cert_pem.as_bytes())
            .expect("generated CA cert must parse as valid X.509 PEM");

        // Private key must reload cleanly as ECDSA P-256 PKCS#8.
        let key_der = pem_decode_body(&first.key_pem);
        let rng = SystemRandom::new();
        EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &key_der, &rng)
            .expect("generated CA key must parse as valid PKCS#8 P-256");

        // Certificate DER contains CN and BasicConstraints OID 2.5.29.19.
        let cert_der = pem_decode_body(&first.cert_pem);
        assert!(
            cert_der
                .windows(CA_COMMON_NAME.len())
                .any(|w| w == CA_COMMON_NAME.as_bytes()),
            "CA certificate must contain CN {CA_COMMON_NAME}"
        );
        let bc_oid = der_oid(&[2, 5, 29, 19]);
        assert!(
            cert_der.windows(bc_oid.len()).any(|w| w == bc_oid),
            "CA certificate must include BasicConstraints extension"
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&first.key_path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "ca.key must be 0600");
        }

        // Idempotent reload preserves exact cert & key bytes.
        let second = ensure_ca_in(dir.path()).unwrap();
        assert_eq!(first.cert_pem, second.cert_pem);
        assert_eq!(first.key_pem, second.key_pem);
    }

    #[test]
    fn format_ca_exports_and_summary_respect_shell_and_never_touch_keychains() {
        let cert = Path::new("/home/dev/.hanzo/up/pki/ca.crt");
        let bash = Shell::Posix("bash".into());
        let exports = format_ca_exports(cert, &bash);
        for var in [
            "HANZO_CA_BUNDLE",
            "SSL_CERT_FILE",
            "NODE_EXTRA_CA_CERTS",
            "CURL_CA_BUNDLE",
            "REQUESTS_CA_BUNDLE",
            "HANZO_ZT_DNS",
        ] {
            assert!(exports.contains(&format!("export {var}=")), "{exports}");
        }
        assert!(exports.contains("/home/dev/.hanzo/up/pki/ca.crt"));
        assert!(exports.contains("127.0.0.1:36953"));

        let fish = format_ca_exports(cert, &Shell::Fish);
        assert!(fish.contains("set -gx SSL_CERT_FILE /home/dev/.hanzo/up/pki/ca.crt"));
        assert!(!fish.contains("export "));

        let pwsh = format_ca_exports(cert, &Shell::Pwsh);
        assert!(pwsh.contains("$env:SSL_CERT_FILE = '/home/dev/.hanzo/up/pki/ca.crt'"));

        let summary = format_ca_summary(cert, &bash);
        assert!(summary.contains("https://127.0.0.1:36943"));
        assert!(summary.contains("127.0.0.1:36953"));
        for forbidden in [
            "security add-trusted-cert",
            "certutil",
            "update-ca-certificates",
            "sudo",
        ] {
            assert!(
                !summary.contains(forbidden),
                "must never emit OS keychain/sudo command `{forbidden}`:\n{summary}"
            );
        }

        let json = ca_json(cert);
        assert_eq!(json["certPath"], "/home/dev/.hanzo/up/pki/ca.crt");
        assert_eq!(json["dnsAddr"], "127.0.0.1:36953");
        assert_eq!(json["httpsAddr"], "https://127.0.0.1:36943");
        assert!(json.get("keyPath").is_none());
        assert!(json.get("keyPem").is_none());
    }

    fn pem_decode_body(pem: &str) -> Vec<u8> {
        let body: String = pem.lines().filter(|l| !l.starts_with("-----")).collect();
        base64::engine::general_purpose::STANDARD
            .decode(body)
            .expect("valid PEM base64")
    }
}
