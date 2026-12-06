//! Strict `~/.ssh/known_hosts` verification and trust persistence.
//! Supports plain hostnames, `[host]:port`, wildcards (`*`, `?`, `!`), `@revoked`/`@cert-authority`
//! markers, and OpenSSH `|1|...` hashed entries.

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use russh::keys::known_hosts::{known_host_keys_path, learn_known_hosts_path};
use russh::keys::{HashAlg, PublicKey};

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
        let mut has_hashed_entries = false;
        let mut revoked_lines = std::collections::BTreeSet::new();

        for (idx, raw_line) in content.lines().enumerate() {
            let line_no = idx + 1;
            let trimmed = raw_line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }

            let (marker, rest) = if let Some(after) = trimmed.strip_prefix("@revoked")
                && after.starts_with(char::is_whitespace)
            {
                revoked_lines.insert(line_no);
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

            if patterns_str.starts_with("|1|") {
                has_hashed_entries = true;
                continue;
            }

            if !host_patterns_match(patterns_str, host, port) {
                continue;
            }

            let parsed_key = match PublicKey::from_openssh(key_str) {
                Ok(k) => k,
                // Fail closed on unparseable line matching this host
                Err(_) => {
                    return HostKeyStatus::Mismatch {
                        line: line_no,
                        actual_fingerprint: actual_fp,
                    };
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

        // Also check OpenSSH `|1|...` hashed entries via russh's HMAC-SHA1 matcher.
        if has_hashed_entries {
            match known_host_keys_path(host, port, &self.path) {
                Ok(entries) => {
                    for (line_no, entry_key) in entries {
                        if revoked_lines.contains(&line_no) {
                            if entry_key.key_data() == key.key_data() {
                                return HostKeyStatus::Mismatch {
                                    line: line_no,
                                    actual_fingerprint: actual_fp,
                                };
                            }
                            continue;
                        }
                        if entry_key.key_data() == key.key_data() {
                            matched_trusted = true;
                        } else {
                            first_mismatch_line.get_or_insert(line_no);
                        }
                    }
                }
                Err(_) => {
                    return HostKeyStatus::Mismatch {
                        line: 0,
                        actual_fingerprint: actual_fp,
                    };
                }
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
        let _guard = KNOWN_HOSTS_WRITE_LOCK.lock().unwrap();
        if matches!(self.verify(host, port, key), HostKeyStatus::Trusted) {
            return Ok(());
        }
        if let Some(parent) = self.path.parent() {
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
            wildcard_match(pat, &host_lower) || wildcard_match(pat, &bracketed)
        } else {
            wildcard_match(pat, &bracketed)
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

fn wildcard_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0, 0);
    let (mut star_p, mut star_t) = (None, 0);

    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_p = Some(pi);
            star_t = ti;
            pi += 1;
        } else if let Some(sp) = star_p {
            pi = sp + 1;
            star_t += 1;
            ti = star_t;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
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

    #[test]
    fn known_hosts_fails_closed_supports_wildcards_revoked_and_alg_mismatch() {
        let path = std::env::temp_dir().join(format!(
            "a440mux_test_known_hosts_{}.txt",
            std::process::id()
        ));
        let ed1 = gen_pub(Algorithm::Ed25519);
        let ed2 = gen_pub(Algorithm::Ed25519);
        let ecdsa = gen_pub(Algorithm::Ecdsa {
            curve: russh::keys::EcdsaCurve::NistP256,
        });

        let content = format!(
            "*.example.com,!bad.example.com {}\n\
             @revoked revoked.example.com {}\n\
             alg-host.other.org {}\n\
             corrupt.other.org ssh-ed25519 NOT_VALID_BASE64\n",
            ed1.to_openssh().unwrap(),
            ed1.to_openssh().unwrap(),
            ecdsa.to_openssh().unwrap(),
        );
        fs::write(&path, content).unwrap();
        let kh = KnownHosts::open(path.clone());

        // Wildcard matches web.example.com, negated excludes bad.example.com
        assert_eq!(
            kh.verify("web.example.com", 22, &ed1),
            HostKeyStatus::Trusted
        );
        assert!(matches!(
            kh.verify("bad.example.com", 22, &ed1),
            HostKeyStatus::Unknown { .. }
        ));

        // @revoked is refused as Mismatch (even though line 1's wildcard matched ed1!)
        assert!(matches!(
            kh.verify("revoked.example.com", 22, &ed1),
            HostKeyStatus::Mismatch { line: 2, .. }
        ));

        // Different key algorithm for known host is Mismatch (prevents --tofu MITM)
        assert!(matches!(
            kh.verify("alg-host.other.org", 22, &ed2),
            HostKeyStatus::Mismatch { line: 3, .. }
        ));

        // Corrupt matching line fails closed as Mismatch
        assert!(matches!(
            kh.verify("corrupt.other.org", 22, &ed1),
            HostKeyStatus::Mismatch { line: 4, .. }
        ));

        let _ = fs::remove_file(&path);
    }
}
