//! Minimal stdlib-only RFC 1035 UDP DNS responder for local `.zt` / `.hanzo.local`
//! domains, bound to `127.0.0.1:36953` alongside the `hanzo up` supervisor.
//!
//! - Answers `A -> 127.0.0.1` and `AAAA -> ::1` (TTL 60s) for:
//!   `*.hanzo.zt`, `hanzo.zt`, `*.local.zt`, `local.zt`, `*.hanzo.local`, `hanzo.local`.
//! - Answers `NOERROR` (empty answer set / NODATA) for other record types on
//!   those names (e.g. `HTTPS`/`SVCB` probes from modern clients).
//! - Answers `REFUSED` (`RCODE=5`) for any non-matching domain.
//! - Zero external crates, zero `/etc/hosts` or OS resolver mutation.

use anyhow::{Context, Result};
use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use super::LOCAL_DNS_PORT;

const TYPE_A: u16 = 1;
const TYPE_AAAA: u16 = 28;
const TYPE_ANY: u16 = 255;

const CLASS_IN: u16 = 1;
const CLASS_ANY: u16 = 255;

const RCODE_NOERROR: u16 = 0;
const RCODE_FORMERR: u16 = 1;
const RCODE_REFUSED: u16 = 5;

const ANSWER_TTL_SECS: u32 = 60;
const LOOPBACK_V4: [u8; 4] = [127, 0, 0, 1];
const LOOPBACK_V6: [u8; 16] = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1];

pub(crate) fn local_dns_addr() -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], LOCAL_DNS_PORT))
}

/// Returns `true` when `name` is one of Hanzo's local `.zt` / `.hanzo.local` zones.
pub(crate) fn is_local_zt_domain(name: &str) -> bool {
    let norm = name.trim_end_matches('.').to_ascii_lowercase();
    if norm.is_empty() || norm.split('.').any(|label| label.is_empty()) {
        return false;
    }
    matches!(norm.as_str(), "hanzo.zt" | "local.zt" | "hanzo.local")
        || norm.ends_with(".hanzo.zt")
        || norm.ends_with(".local.zt")
        || norm.ends_with(".hanzo.local")
}

/// Handle a single raw RFC 1035 DNS UDP query packet. Returns `None` if the
/// packet is too short to carry a DNS header or is already a response.
pub(crate) fn handle_query(packet: &[u8]) -> Option<Vec<u8>> {
    if packet.len() < 12 {
        return None;
    }
    let id = u16::from_be_bytes([packet[0], packet[1]]);
    let flags = u16::from_be_bytes([packet[2], packet[3]]);
    let qdcount = u16::from_be_bytes([packet[4], packet[5]]);

    // Ignore response packets (QR=1).
    if flags & 0x8000 != 0 {
        return None;
    }

    let base_flags = 0x8000 | (flags & 0x7800) | (flags & 0x0100); // QR=1, preserve OPCODE & RD
    if qdcount == 0 {
        return Some(build_error_response(id, base_flags, RCODE_FORMERR, &[]));
    }

    let (qname, qname_end) = match parse_qname(packet, 12) {
        Some(v) => v,
        None => return Some(build_error_response(id, base_flags, RCODE_FORMERR, &[])),
    };
    if qname_end + 4 > packet.len() {
        return Some(build_error_response(id, base_flags, RCODE_FORMERR, &[]));
    }

    let qtype = u16::from_be_bytes([packet[qname_end], packet[qname_end + 1]]);
    let qclass = u16::from_be_bytes([packet[qname_end + 2], packet[qname_end + 3]]);
    let question = &packet[12..qname_end + 4];

    if !is_local_zt_domain(&qname) || (qclass != CLASS_IN && qclass != CLASS_ANY) {
        return Some(build_error_response(
            id,
            base_flags,
            RCODE_REFUSED,
            question,
        ));
    }

    let mut answers = Vec::new();
    let mut ancount: u16 = 0;

    if qtype == TYPE_A || qtype == TYPE_ANY {
        append_rr(&mut answers, TYPE_A, &LOOPBACK_V4);
        ancount += 1;
    }
    if qtype == TYPE_AAAA || qtype == TYPE_ANY {
        append_rr(&mut answers, TYPE_AAAA, &LOOPBACK_V6);
        ancount += 1;
    }

    // Authoritative NOERROR (AA=1); other QTYPEs return NODATA (ancount=0).
    let resp_flags = base_flags | 0x0400 | RCODE_NOERROR;
    let mut out = Vec::with_capacity(12 + question.len() + answers.len());
    out.extend_from_slice(&id.to_be_bytes());
    out.extend_from_slice(&resp_flags.to_be_bytes());
    out.extend_from_slice(&1u16.to_be_bytes()); // QDCOUNT
    out.extend_from_slice(&ancount.to_be_bytes()); // ANCOUNT
    out.extend_from_slice(&0u16.to_be_bytes()); // NSCOUNT
    out.extend_from_slice(&0u16.to_be_bytes()); // ARCOUNT
    out.extend_from_slice(question);
    out.extend_from_slice(&answers);
    Some(out)
}

fn build_error_response(id: u16, base_flags: u16, rcode: u16, question: &[u8]) -> Vec<u8> {
    let qdcount: u16 = if question.is_empty() { 0 } else { 1 };
    let mut out = Vec::with_capacity(12 + question.len());
    out.extend_from_slice(&id.to_be_bytes());
    out.extend_from_slice(&(base_flags | rcode).to_be_bytes());
    out.extend_from_slice(&qdcount.to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes());
    out.extend_from_slice(question);
    out
}

fn append_rr(out: &mut Vec<u8>, rtype: u16, rdata: &[u8]) {
    // Compression pointer back to QNAME at header offset 12 (0x000C).
    out.extend_from_slice(&[0xC0, 0x0C]);
    out.extend_from_slice(&rtype.to_be_bytes());
    out.extend_from_slice(&CLASS_IN.to_be_bytes());
    out.extend_from_slice(&ANSWER_TTL_SECS.to_be_bytes());
    out.extend_from_slice(&(rdata.len() as u16).to_be_bytes());
    out.extend_from_slice(rdata);
}

fn parse_qname(packet: &[u8], start: usize) -> Option<(String, usize)> {
    let mut labels = Vec::new();
    let mut pos = start;
    let mut total_len = 0usize;
    loop {
        let len = *packet.get(pos)? as usize;
        if len == 0 {
            return Some((labels.join("."), pos + 1));
        }
        // Reject compression pointers / reserved label types in QNAME.
        if len & 0xC0 != 0 || len > 63 {
            return None;
        }
        pos += 1;
        let end = pos.checked_add(len)?;
        let label = std::str::from_utf8(packet.get(pos..end)?).ok()?;
        total_len += len + 1;
        if total_len > 255 {
            return None;
        }
        labels.push(label);
        pos = end;
    }
}

/// Running local `.zt` UDP DNS responder. Dropping the handle stops the
/// background listener thread cleanly.
pub(crate) struct DnsServer {
    #[allow(dead_code)]
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl DnsServer {
    pub(crate) fn spawn(bind: SocketAddr) -> Result<Self> {
        let socket =
            UdpSocket::bind(bind).with_context(|| format!("binding local .zt DNS on {bind}"))?;
        let addr = socket
            .local_addr()
            .context("reading local .zt DNS bind address")?;
        socket
            .set_read_timeout(Some(Duration::from_millis(150)))
            .context("configuring local .zt DNS socket timeout")?;

        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let thread = thread::Builder::new()
            .name("hanzo-zt-dns".into())
            .spawn(move || {
                let mut buf = [0u8; 512];
                while !stop_flag.load(Ordering::Relaxed) {
                    match socket.recv_from(&mut buf) {
                        Ok((n, peer)) => {
                            if let Some(resp) = handle_query(&buf[..n]) {
                                let _ = socket.send_to(&resp, peer);
                            }
                        }
                        Err(e)
                            if matches!(
                                e.kind(),
                                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                            ) => {}
                        Err(_) => break,
                    }
                }
            })
            .context("spawning local .zt DNS thread")?;

        Ok(Self {
            addr,
            stop,
            thread: Some(thread),
        })
    }

    #[cfg(test)]
    pub(crate) fn addr(&self) -> SocketAddr {
        self.addr
    }
}

impl Drop for DnsServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_query(id: u16, name: &str, qtype: u16) -> Vec<u8> {
        let mut pkt = Vec::new();
        pkt.extend_from_slice(&id.to_be_bytes());
        pkt.extend_from_slice(&0x0100u16.to_be_bytes()); // standard query, RD=1
        pkt.extend_from_slice(&1u16.to_be_bytes()); // QDCOUNT=1
        pkt.extend_from_slice(&0u16.to_be_bytes());
        pkt.extend_from_slice(&0u16.to_be_bytes());
        pkt.extend_from_slice(&0u16.to_be_bytes());
        for label in name.trim_end_matches('.').split('.') {
            pkt.push(label.len() as u8);
            pkt.extend_from_slice(label.as_bytes());
        }
        pkt.push(0);
        pkt.extend_from_slice(&qtype.to_be_bytes());
        pkt.extend_from_slice(&CLASS_IN.to_be_bytes());
        pkt
    }

    #[test]
    fn zt_domain_matcher_accepts_only_local_hanzo_zones() {
        for ok in [
            "api.hanzo.zt",
            "API.HANZO.ZT.",
            "hanzo.zt",
            "app.local.zt",
            "local.zt",
            "console.hanzo.local",
            "hanzo.local",
        ] {
            assert!(is_local_zt_domain(ok), "expected match for {ok}");
        }
        for no in [
            "example.com",
            "hanzo.ai",
            "evilhanzo.zt",
            "notlocal.zt",
            "evilhanzo.local",
            "",
            ".",
            "..hanzo.zt",
        ] {
            assert!(!is_local_zt_domain(no), "expected rejection for {no}");
        }
    }

    #[test]
    fn udp_dns_responder_answers_a_aaaa_nodata_and_refused() {
        let srv = DnsServer::spawn(SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
        let client = UdpSocket::bind("127.0.0.1:0").unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();

        let send_recv = |q: &[u8]| -> Vec<u8> {
            client.send_to(q, srv.addr()).unwrap();
            let mut buf = [0u8; 512];
            let (n, _) = client.recv_from(&mut buf).unwrap();
            buf[..n].to_vec()
        };

        // 1. A query for api.hanzo.zt -> 127.0.0.1 (NOERROR, AA=1, ANCOUNT=1)
        let q_a = build_query(0x1234, "api.hanzo.zt", TYPE_A);
        let r_a = send_recv(&q_a);
        assert_eq!(&r_a[0..2], &[0x12, 0x34]);
        let flags_a = u16::from_be_bytes([r_a[2], r_a[3]]);
        assert_eq!(flags_a & 0x800F, 0x8000, "QR=1, RCODE=NOERROR");
        assert_ne!(flags_a & 0x0400, 0, "AA=1");
        assert_eq!(u16::from_be_bytes([r_a[6], r_a[7]]), 1, "ANCOUNT=1");
        assert_eq!(&r_a[r_a.len() - 4..], &[127, 0, 0, 1]);

        // 2. AAAA query for api.hanzo.zt -> ::1 (NOERROR, ANCOUNT=1)
        let q_aaaa = build_query(0x5678, "api.hanzo.zt", TYPE_AAAA);
        let r_aaaa = send_recv(&q_aaaa);
        assert_eq!(&r_aaaa[0..2], &[0x56, 0x78]);
        assert_eq!(
            u16::from_be_bytes([r_aaaa[2], r_aaaa[3]]) & 0x000F,
            RCODE_NOERROR
        );
        assert_eq!(u16::from_be_bytes([r_aaaa[6], r_aaaa[7]]), 1);
        assert_eq!(&r_aaaa[r_aaaa.len() - 16..], &LOOPBACK_V6);

        // 3. HTTPS (65) query for app.hanzo.local -> NOERROR with 0 answers (NODATA)
        let q_https = build_query(0x9ABC, "app.hanzo.local", 65);
        let r_https = send_recv(&q_https);
        assert_eq!(
            u16::from_be_bytes([r_https[2], r_https[3]]) & 0x000F,
            RCODE_NOERROR
        );
        assert_eq!(u16::from_be_bytes([r_https[6], r_https[7]]), 0);

        // 4. Non-.zt query example.com -> REFUSED (RCODE=5, ANCOUNT=0)
        let q_ext = build_query(0xBEEF, "example.com", TYPE_A);
        let r_ext = send_recv(&q_ext);
        assert_eq!(&r_ext[0..2], &[0xBE, 0xEF]);
        assert_eq!(
            u16::from_be_bytes([r_ext[2], r_ext[3]]) & 0x000F,
            RCODE_REFUSED
        );
        assert_eq!(u16::from_be_bytes([r_ext[6], r_ext[7]]), 0);
    }
}
