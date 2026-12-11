//! Strict `~/.ssh/known_hosts` verification and trust persistence.
//! Supports plain hostnames, `[host]:port`, wildcards (`*`, `?`, `!`), `@revoked`/`@cert-authority`
//! markers, and OpenSSH `|1|...` HMAC-SHA1 hashed entries.

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use hmac::{Hmac, Mac};
use russh::keys::known_hosts::learn_known_hosts_path;
use russh::keys::{Algorithm, HashAlg, PublicKey};
use sha1::Sha1;

static KNOWN_HOSTS_WRITE_LOCK: Mutex<()> = Mutex::new(());

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostKeyStatus {
    Trusted,
    Unknown {
        fingerprint: String,
    },
    Mismatch {
        line: usize,
        actual_fingerprint: String,
    },
}

#[derive(Debug, Clone)]
pub struct KnownHosts {
    path: PathBuf,
}

impl KnownHosts {
    pub fn default_path() -> PathBuf {
        dirs::home_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join(".ssh")
            .join("known_hosts")
    }

    pub fn open_default() -> Self {
        Self {
            path: Self::default_path(),
        }
    }

    pub fn open(path: PathBuf) -> Self {
        Self { path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Return the key algorithms already saved in `known_hosts` for `(host, port)` so the SSH
    /// client can prefer them during key negotiation (matching OpenSSH behavior for older ECDSA/RSA entries).
    pub fn saved_key_algorithms(&self, host: &str, port: u16) -> Vec<Algorithm> {
        let Ok(content) = fs::read_to_string(&self.path) else {
            return Vec::new();
        };
        let mut algs = Vec::new();
        for raw_line in content.lines() {
            let trimmed = raw_line.trim();
            if trimmed.is_empty()
                || trimmed.starts_with('#')
                || trimmed.starts_with("@revoked")
                || trimmed.starts_with("@cert-authority")
            {
                continue;
            }
            let Some((patterns_str, key_str)) = split_first_ws(trimmed) else {
                continue;
            };
            if !host_patterns_match(patterns_str, host, port) {
                continue;
            }
            if let Ok(k) = PublicKey::from_openssh(key_str) {
                let alg = k.algorithm();
                if !algs.contains(&alg) {
                    algs.push(alg);
                }
            }
        }
        algs
    }

    pub fn verify(&self, host: &str, port: u16, key: &PublicKey) -> HostKeyStatus {
        let actual_fp = key.fingerprint(HashAlg::Sha256).to_string();
        let content = match fs::read_to_string(&self.path) {
            Ok(c) => c,
            Err(e) if e.kind() == ErrorKind::NotFound => {
                return HostKeyStatus::Unknown {
                    fingerprint: actual_fp,
                };
            }
            // Fail closed if known_hosts exists but cannot be read
            Err(_) => {
                return HostKeyStatus::Mismatch {
                    line: 0,
                    actual_fingerprint: actual_fp,
                };
            }
        };

        let mut matched_trusted = false;
        let mut first_mismatch_line: Option<usize> = None;

        for (idx, raw_line) in content.lines().enumerate() {
            let line_no = idx + 1;
            let trimmed = raw_line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }

            let (marker, rest) = if let Some(after) = trimmed.strip_prefix("@revoked")
                && after.starts_with(char::is_whitespace)
            {
                (Some("revoked"), after.trim_start())
            } else if let Some(after) = trimmed.strip_prefix("@cert-authority")
                && after.starts_with(char::is_whitespace)
            {
                (Some("cert-authority"), after.trim_start())
            } else {
                (None, trimmed)
            };

            if marker == Some("cert-authority") {
                continue;
            }

            let Some((patterns_str, key_str)) = split_first_ws(rest) else {
                continue;
            };

            if !host_patterns_match(patterns_str, host, port) {
                continue;
            }

            let parsed_key = match PublicKey::from_openssh(key_str) {
                Ok(k) => k,
                Err(_) => {
                    // Fail closed immediately for unparseable @revoked entries; for normal
                    // lines (e.g. legacy ssh-dss or sk-* keys russh doesn't parse), record a
                    // mismatch so a valid key on a later line can still match while still
                    // failing closed if no line matches.
                    if marker == Some("revoked") {
                        return HostKeyStatus::Mismatch {
                            line: line_no,
                            actual_fingerprint: actual_fp,
                        };
                    }
                    first_mismatch_line.get_or_insert(line_no);
                    continue;
                }
            };

            if marker == Some("revoked") {
                if parsed_key.key_data() == key.key_data() {
                    return HostKeyStatus::Mismatch {
                        line: line_no,
                        actual_fingerprint: actual_fp,
                    };
                }
                continue;
            }

            if parsed_key.key_data() == key.key_data() {
                matched_trusted = true;
            } else {
                first_mismatch_line.get_or_insert(line_no);
            }
        }

        if matched_trusted {
            HostKeyStatus::Trusted
        } else if let Some(line) = first_mismatch_line {
            HostKeyStatus::Mismatch {
                line,
                actual_fingerprint: actual_fp,
            }
        } else {
            HostKeyStatus::Unknown {
                fingerprint: actual_fp,
            }
        }
    }

    pub fn trust_and_save(&self, host: &str, port: u16, key: &PublicKey) -> std::io::Result<()> {
        if self.path == Path::new("/dev/null") || self.path == Path::new("NUL") {
            return Ok(());
        }
        let _guard = KNOWN_HOSTS_WRITE_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if matches!(self.verify(host, port, key), HostKeyStatus::Trusted) {
            return Ok(());
        }
        if let Some(parent) = self.path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }
        learn_known_hosts_path(host, port, key, &self.path)
            .map_err(|e| std::io::Error::other(e.to_string()))
    }
}

fn split_first_ws(s: &str) -> Option<(&str, &str)> {
    let idx = s.find(char::is_whitespace)?;
    let left = &s[..idx];
    let right = s[idx..].trim_start();
    (!left.is_empty() && !right.is_empty()).then_some((left, right))
}

fn host_patterns_match(patterns_csv: &str, host: &str, port: u16) -> bool {
    let host_lower = host.to_ascii_lowercase();
    let bracketed = format!("[{host_lower}]:{port}");
    if let Some(rest) = patterns_csv.strip_prefix("|1|") {
        return hashed_host_matches(rest, &host_lower, &bracketed, port);
    }

    let mut matched = false;
    for raw_pat in patterns_csv.split(',') {
        let pat = raw_pat.trim().to_ascii_lowercase();
        if pat.is_empty() {
            continue;
        }
        let (negated, pat) = match pat.strip_prefix('!') {
            Some(p) => (true, p),
            None => (false, pat.as_str()),
        };
        let is_match = if port == 22 {
            crate::ssh_config::wildcard_match(pat, &host_lower)
                || crate::ssh_config::wildcard_match(pat, &bracketed)
        } else {
            crate::ssh_config::wildcard_match(pat, &bracketed)
        };
        if is_match {
            if negated {
                return false;
            }
            matched = true;
        }
    }
    matched
}

fn hashed_host_matches(rest: &str, host_lower: &str, bracketed: &str, port: u16) -> bool {
    let Some((salt_b64, expected_b64)) = rest.split_once('|') else {
        return false;
    };
    let (Some(salt), Some(expected)) = (b64_decode(salt_b64), b64_decode(expected_b64)) else {
        return false;
    };
    if expected.len() != 20 {
        return false;
    }
    let check =
        |target: &str| hmac_sha1(&salt, target.as_bytes()).as_slice() == expected.as_slice();
    if port == 22 {
        check(host_lower) || check(bracketed)
    } else {
        check(bracketed)
    }
}

fn b64_decode(input: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let mut buf: u32 = 0;
    let mut bits: u8 = 0;
    for b in input.bytes() {
        let val = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' => break,
            b'\r' | b'\n' | b' ' | b'\t' => continue,
            _ => return None,
        };
        buf = (buf << 6) | val as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buf >> bits) as u8);
        }
    }
    Some(out)
}

fn hmac_sha1(key: &[u8], data: &[u8]) -> [u8; 20] {
    let mut mac = Hmac::<Sha1>::new_from_slice(key).expect("HMAC accepts any key length");
    mac.update(data);
    mac.finalize().into_bytes().into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use russh::keys::{Algorithm, PrivateKey};

    fn gen_pub(alg: Algorithm) -> PublicKey {
        PrivateKey::random(&mut russh::keys::ssh_key::rand_core::OsRng, alg)
            .unwrap()
            .public_key()
            .clone()
    }

    fn b64_encode(bytes: &[u8]) -> String {
        const TABLE: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::new();
        for chunk in bytes.chunks(3) {
            let b0 = chunk[0] as u32;
            let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
            let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
            let n = (b0 << 16) | (b1 << 8) | b2;
            out.push(TABLE[((n >> 18) & 63) as usize] as char);
            out.push(TABLE[((n >> 12) & 63) as usize] as char);
            out.push(if chunk.len() > 1 {
                TABLE[((n >> 6) & 63) as usize] as char
            } else {
                '='
            });
            out.push(if chunk.len() > 2 {
                TABLE[(n & 63) as usize] as char
            } else {
                '='
            });
        }
        out
    }

    #[test]
    fn known_hosts_fails_closed_supports_wildcards_revoked_hashed_and_alg_mismatch() {
        let path = std::env::temp_dir().join(format!(
            "a440mux_test_known_hosts_{}.txt",
            std::process::id()
        ));
        let ed1 = gen_pub(Algorithm::Ed25519);
        let ed2 = gen_pub(Algorithm::Ed25519);
        let ecdsa = gen_pub(Algorithm::Ecdsa {
            curve: russh::keys::EcdsaCurve::NistP256,
        });

        let salt = b"0123456789abcdef0123";
        let hashed_host = format!(
            "|1|{}|{}",
            b64_encode(salt),
            b64_encode(&hmac_sha1(salt, b"hashed.other.org"))
        );
        let revoked_hashed = format!(
            "|1|{}|{}",
            b64_encode(salt),
            b64_encode(&hmac_sha1(salt, b"revoked-hashed.other.org"))
        );

        let content = format!(
            "# comment line 1\n\
             *.example.com,!bad.example.com {}\n\
             @revoked revoked.example.com {}\n\
             alg-host.other.org {}\n\
             corrupt.other.org ssh-ed25519 NOT_VALID_BASE64\n\
             {hashed_host} {}\n\
             @revoked {revoked_hashed} {}\n",
            ed1.to_openssh().unwrap(),
            ed1.to_openssh().unwrap(),
            ecdsa.to_openssh().unwrap(),
            ed1.to_openssh().unwrap(),
            ed1.to_openssh().unwrap(),
        );
        fs::write(&path, content).unwrap();
        let kh = KnownHosts::open(path.clone());

        assert_eq!(
            kh.verify("web.example.com", 22, &ed1),
            HostKeyStatus::Trusted
        );
        assert!(matches!(
            kh.verify("bad.example.com", 22, &ed1),
            HostKeyStatus::Unknown { .. }
        ));
        assert!(matches!(
            kh.verify("revoked.example.com", 22, &ed1),
            HostKeyStatus::Mismatch { line: 3, .. }
        ));
        assert!(matches!(
            kh.verify("alg-host.other.org", 22, &ed2),
            HostKeyStatus::Mismatch { line: 4, .. }
        ));
        assert!(matches!(
            kh.verify("corrupt.other.org", 22, &ed1),
            HostKeyStatus::Mismatch { line: 5, .. }
        ));
        assert_eq!(
            kh.verify("hashed.other.org", 22, &ed1),
            HostKeyStatus::Trusted
        );
        assert!(matches!(
            kh.verify("revoked-hashed.other.org", 22, &ed1),
            HostKeyStatus::Mismatch { line: 7, .. }
        ));
        assert_eq!(
            kh.saved_key_algorithms("alg-host.other.org", 22),
            vec![ecdsa.algorithm()]
        );

        let _ = fs::remove_file(&path);
    }

    #[test]
    fn known_hosts_ports_cert_authority_dedup_and_saved_algorithms() {
        let path = std::env::temp_dir().join(format!(
            "a440mux_test_known_hosts_ports_{}.txt",
            std::process::id()
        ));
        let _ = fs::remove_file(&path);

        let ed1 = gen_pub(Algorithm::Ed25519);
        let ed2 = gen_pub(Algorithm::Ed25519);
        let ecdsa = gen_pub(Algorithm::Ecdsa {
            curve: russh::keys::EcdsaCurve::NistP256,
        });

        let salt = b"fedcba98765432109876";
        let hashed_2222 = format!(
            "|1|{}|{}",
            b64_encode(salt),
            b64_encode(&hmac_sha1(salt, b"[hashport.test]:2222"))
        );

        let content = format!(
            "@cert-authority *.ca.test {}\n\
             [port.test]:2222 {}\n\
             {hashed_2222} {}\n\
             multi.test {}\n\
             multi.test {}\n\
             @revoked multi.test {}\n",
            ed1.to_openssh().unwrap(),
            ed1.to_openssh().unwrap(),
            ed1.to_openssh().unwrap(),
            ecdsa.to_openssh().unwrap(),
            ed1.to_openssh().unwrap(),
            ed2.to_openssh().unwrap(),
        );
        fs::write(&path, content).unwrap();
        let kh = KnownHosts::open(path.clone());

        // @cert-authority is never treated as a regular host key
        assert!(matches!(
            kh.verify("srv.ca.test", 22, &ed1),
            HostKeyStatus::Unknown { .. }
        ));

        // Non-default port matches only [host]:2222, not port 22 or port 2200
        assert_eq!(kh.verify("port.test", 2222, &ed1), HostKeyStatus::Trusted);
        assert!(matches!(
            kh.verify("port.test", 22, &ed1),
            HostKeyStatus::Unknown { .. }
        ));
        assert!(matches!(
            kh.verify("port.test", 2200, &ed1),
            HostKeyStatus::Unknown { .. }
        ));

        // Hashed non-default port entry works only on port 2222
        assert_eq!(
            kh.verify("hashport.test", 2222, &ed1),
            HostKeyStatus::Trusted
        );
        assert!(matches!(
            kh.verify("hashport.test", 22, &ed1),
            HostKeyStatus::Unknown { .. }
        ));

        // saved_key_algorithms preserves order and skips @revoked / @cert-authority
        assert_eq!(
            kh.saved_key_algorithms("multi.test", 22),
            vec![ecdsa.algorithm(), ed1.algorithm()]
        );
        assert!(kh.saved_key_algorithms("srv.ca.test", 22).is_empty());

        // trust_and_save deduplicates repeated saves for the same host/key
        kh.trust_and_save("new.test", 22, &ed1).unwrap();
        let count_after_first = fs::read_to_string(&path).unwrap().lines().count();
        kh.trust_and_save("new.test", 22, &ed1).unwrap();
        let count_after_second = fs::read_to_string(&path).unwrap().lines().count();
        assert_eq!(count_after_first, count_after_second);
        assert_eq!(kh.verify("new.test", 22, &ed1), HostKeyStatus::Trusted);

        let _ = fs::remove_file(&path);
    }

    #[test]
    fn unsupported_key_line_does_not_mask_later_valid_key() {
        let dir = std::env::temp_dir();
        let path = dir.join(format!("a440mux_kh_unparseable_{}.txt", std::process::id()));
        let ed1 = gen_pub(Algorithm::Ed25519);
        let ed2 = gen_pub(Algorithm::Ed25519);
        let ed1_s = ed1.to_openssh().unwrap();

        let contents = format!(
            "legacy.test ssh-dss AAAAB3NzaC1kc3MAAACBNOTAVALIDKEY\n\
             legacy.test {ed1_s}\n\
             broken-only.test ssh-dss AAAAB3NzaC1kc3MAAACBNOTAVALIDKEY\n"
        );
        fs::write(&path, contents).unwrap();
        let kh = KnownHosts::open(path.clone());

        // Valid key on a later line still matches despite an unparseable earlier line
        assert_eq!(kh.verify("legacy.test", 22, &ed1), HostKeyStatus::Trusted);
        // Non-matching key still fails closed as Mismatch
        assert!(matches!(
            kh.verify("legacy.test", 22, &ed2),
            HostKeyStatus::Mismatch { line: 1, .. }
        ));
        assert!(matches!(
            kh.verify("broken-only.test", 22, &ed1),
            HostKeyStatus::Mismatch { line: 3, .. }
        ));

        let _ = fs::remove_file(&path);
    }
}
