//! Local certificate scanning.
//!
//! Two sources merged into one result:
//!   1. **Console-configured cert paths** (`GET /v1/cert-config`) -- each with `source_id`,
//!      matched certs carry this id back, server uses it to determine "which source this belongs to"
//!      and send expiry notifications;
//!   2. **Node-local globs** (`--cert-globs` / `ZHIWEI_CERT_GLOBS`) -- `source_id` is empty.
//!
//! **No built-in scan.** A node reports only what the console asked for plus the globs the
//! operator configured. The old hard-coded default locations (Let's Encrypt / nginx / system
//! trust store) were removed: on a RHEL-style host the system trust store alone matched
//! hundreds of root CA certificates and buried the certificates that actually matter.
//! Operators who want the old behaviour list those paths explicitly in `ZHIWEI_CERT_GLOBS`.
//!
//! Only does "discovery + parsing", no renewal involved (ACME in P2-4 later phases).

use std::collections::BTreeMap;

use anyhow::Context;
use x509_parser::prelude::{FromDer, X509Certificate};
use zhiwei_proto::telemetry::CertInfo;

/// One cert path from server config (node side only recognizes "id + user-filled path")
#[derive(Debug, Clone)]
pub struct CertSourceSpec {
    pub id: String,
    pub path: String,
}

/// One scan result: cert body + reason if parsing failed (failure reason only for "test" display)
#[derive(Debug, Clone)]
pub struct ScanEntry {
    pub info: CertInfo,
    pub error: String,
}

/// Merge scan: server sources first (same path prioritized by source), node-local globs after.
/// Results deduplicated by cert path (same path matched by multiple globs reported only once).
pub fn scan_with_sources(sources: &[CertSourceSpec], node_globs: &[String]) -> Vec<CertInfo> {
    let mut patterns: Vec<(String, String)> = Vec::new();
    for s in sources {
        for p in zhiwei_common::certpath::expand(&s.path) {
            patterns.push((p, s.id.clone()));
        }
    }
    patterns.extend(node_glob_patterns(node_globs));
    scan_entries(&patterns)
        .into_values()
        .map(|e| e.info)
        .collect()
}

/// "Test" use: expand one path and actually scan it, return parsing failure reason too.
pub fn scan_path(path: &str) -> (Vec<String>, Vec<ScanEntry>) {
    let patterns = zhiwei_common::certpath::expand(path);
    let entries = scan_entries(&node_glob_patterns(&patterns));
    (patterns, entries.into_values().collect())
}

/// Parse the operator-provided glob list (`--cert-globs` / `ZHIWEI_CERT_GLOBS`).
///
/// Comma-separated, whitespace trimmed, empty segments dropped. **No built-in locations are
/// added**: an empty list means "scan nothing beyond what the console configured", which is
/// the whole point of dropping the old defaults -- a node that scans nothing reports nothing.
pub fn parse_globs(user_csv: &str) -> Vec<String> {
    user_csv
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

/// Scan by (pattern, `source_id`), deduplicate by path; same path first match wins (source prioritized).
fn scan_entries(patterns: &[(String, String)]) -> BTreeMap<String, ScanEntry> {
    let mut by_path: BTreeMap<String, ScanEntry> = BTreeMap::new();

    for (pattern, source_id) in patterns {
        let entries = match glob::glob(pattern) {
            Ok(e) => e,
            Err(e) => {
                tracing::debug!(pattern, error = %e, "Invalid cert glob pattern");
                continue;
            }
        };
        for entry in entries.flatten() {
            let path = entry.to_string_lossy().to_string();
            if by_path.contains_key(&path) {
                continue;
            }
            record_cert(&mut by_path, &path, source_id);
        }
    }

    by_path
}

/// Parse one path and record it (success or parse failure) under `source_id`.
fn record_cert(by_path: &mut BTreeMap<String, ScanEntry>, path: &str, source_id: &str) {
    match read_cert(path) {
        Ok(Some(mut info)) => {
            source_id.clone_into(&mut info.source_id);
            by_path.insert(
                path.to_string(),
                ScanEntry {
                    info,
                    error: String::new(),
                },
            );
        }
        // Private key / unrelated .pem files: not certs, skip directly.
        // Otherwise nginx's `key.pem + cert.pem` side-by-side directories would be full of "parse failed",
        // and "matched count" would be inflated.
        Ok(None) => {
            tracing::debug!(path, "Not a cert file, skipping");
        }
        Err(e) => {
            let reason = format!("{e}");
            tracing::debug!(path, error = %reason, "Cert parsing failed");
            by_path.insert(
                path.to_string(),
                ScanEntry {
                    info: CertInfo {
                        path: path.to_string(),
                        parse_error: true,
                        source_id: source_id.to_string(),
                        ..Default::default()
                    },
                    error: reason,
                },
            );
        }
    }
}

/// Node-local globs (no source attribution: `--cert-globs` / `ZHIWEI_CERT_GLOBS`)
fn node_glob_patterns(globs: &[String]) -> Vec<(String, String)> {
    globs.iter().map(|g| (g.clone(), String::new())).collect()
}

/// Read certs from one file: `Ok(None)` = no CERTIFICATE block in file (e.g. private key).
fn read_cert(path: &str) -> anyhow::Result<Option<CertInfo>> {
    let pem = std::fs::read_to_string(path).with_context(|| format!("failed to read {path}"))?;

    // One PEM file may contain a cert chain, take the first (leaf cert)
    let Some(der) = first_cert_der(&pem) else {
        return Ok(None);
    };
    let (_, cert) =
        X509Certificate::from_der(&der).map_err(|e| anyhow::anyhow!("X.509 parse failed: {e}"))?;

    let domains = cert
        .subject_alternative_name()
        .ok()
        .flatten()
        .map(|san| {
            san.value
                .general_names
                .iter()
                .filter_map(|n| match n {
                    x509_parser::extensions::GeneralName::DNSName(d) => Some((*d).to_string()),
                    _ => None,
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    Ok(Some(CertInfo {
        path: path.to_string(),
        subject: cert.subject().to_string(),
        issuer: cert.issuer().to_string(),
        // Use saturating: some certs (self-signed test certs, very long validity) have expiry
        // as far as year 4096, seconds -> nanoseconds would overflow i64; clamp to max instead of panic/wrap
        not_after_unix_nano: cert
            .validity()
            .not_after
            .timestamp()
            .saturating_mul(1_000_000_000),
        not_before_unix_nano: cert
            .validity()
            .not_before
            .timestamp()
            .saturating_mul(1_000_000_000),
        domains,
        serial: cert.raw_serial_as_string(),
        parse_error: false,
        source_id: String::new(),
    }))
}

/// Extract first DER certificate from PEM text.
fn first_cert_der(pem: &str) -> Option<Vec<u8>> {
    let mut block = Vec::new();
    let mut inside = false;
    for line in pem.lines() {
        let line = line.trim();
        if line.contains("BEGIN CERTIFICATE") {
            inside = true;
            block.clear();
            continue;
        }
        if line.contains("END CERTIFICATE") {
            if inside {
                return pem_base64_decode(&block.join(""));
            }
            inside = false;
            continue;
        }
        if inside {
            block.push(line.to_string());
        }
    }
    None
}

fn pem_base64_decode(s: &str) -> Option<Vec<u8>> {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.decode(s).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmpdir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("zhiwei-certs-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// When directory has private keys mixed with real certs: only report certs, private keys silently skipped
    #[test]
    fn skips_non_certificate_pem() {
        let dir = tmpdir("skip");
        let pair = rcgen::generate_simple_self_signed(vec!["zhiwei.test".to_string()]).unwrap();
        std::fs::write(dir.join("leaf.pem"), pair.cert.pem()).unwrap();
        std::fs::write(dir.join("leaf.key.pem"), pair.key_pair.serialize_pem()).unwrap();
        std::fs::write(dir.join("broken.pem"), "not a pem at all").unwrap();
        std::fs::write(dir.join("notes.txt"), "ignored by glob").unwrap();

        let (patterns, entries) = scan_path(dir.to_str().unwrap());
        assert_eq!(
            patterns.len(),
            4,
            "directory should expand to 4 suffix globs"
        );
        assert_eq!(
            entries.len(),
            1,
            "only leaf.pem is a cert (broken.pem isn't even PEM)"
        );
        assert_eq!(entries[0].info.path, dir.join("leaf.pem").to_string_lossy());
        assert!(!entries[0].info.parse_error);
        assert_eq!(entries[0].info.domains, vec!["zhiwei.test".to_string()]);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Server source takes priority: when same path matched by source and node-local glob,
    /// `source_id` is from source
    #[test]
    fn source_id_wins_over_node_glob() {
        let dir = tmpdir("src");
        let pair = rcgen::generate_simple_self_signed(vec!["src.test".to_string()]).unwrap();
        let file = dir.join("a.crt");
        std::fs::write(&file, pair.cert.pem()).unwrap();

        let sources = vec![CertSourceSpec {
            id: "src-1".to_string(),
            path: dir.to_string_lossy().to_string(),
        }];
        let node_globs = vec![format!("{}/*.crt", dir.to_string_lossy())];
        let certs = scan_with_sources(&sources, &node_globs);
        assert_eq!(certs.len(), 1);
        assert_eq!(certs[0].source_id, "src-1");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `--cert-globs` / `ZHIWEI_CERT_GLOBS` is the **only** glob source: no built-in
    /// locations are prepended anymore. An empty value means "scan nothing beyond the
    /// console-configured sources" -- the old behaviour (defaults always merged in) turned
    /// every RHEL-style host into a wall of system root CA certificates.
    #[test]
    fn parse_globs_uses_only_user_input() {
        let parsed = parse_globs("/opt/custom/*.pem");
        assert_eq!(parsed, vec!["/opt/custom/*.pem".to_string()]);

        // Multiple user globs comma-separated, empty segments dropped
        let parsed = parse_globs("/opt/a/*.pem, ,/opt/b/*.crt");
        assert_eq!(
            parsed,
            vec!["/opt/a/*.pem".to_string(), "/opt/b/*.crt".to_string()]
        );

        // Empty = no glob scanning at all (not "the default locations")
        assert!(parse_globs("").is_empty());
        assert!(parse_globs("  ,  ").is_empty());
    }
}
