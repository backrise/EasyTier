//! SSH authentication policy.
//!
//! Both password and public-key authentication are supported; a deployment
//! enables the ones it configured. The SSH server inherits the EasyTier
//! process permissions, so no privilege change happens here.

use std::path::Path;

use anyhow::Context as _;
use russh::keys::PublicKey;
use russh::keys::ssh_key;
use subtle::ConstantTimeEq as _;

/// Which credentials the server accepts.
#[derive(Clone, Default)]
pub struct SshAuthPolicy {
    /// `None` disables password authentication entirely.
    password: Option<String>,
    /// Empty disables public-key authentication entirely.
    authorized_keys: Vec<PublicKey>,
}

impl SshAuthPolicy {
    /// Builds the policy from CLI-provided credentials.
    pub fn new(
        password: Option<String>,
        authorized_keys_file: Option<&Path>,
        authorized_key_lines: &[String],
    ) -> anyhow::Result<Self> {
        let mut authorized_keys = Vec::new();
        if let Some(path) = authorized_keys_file {
            let contents = std::fs::read_to_string(path)
                .with_context(|| format!("read authorized keys {}", path.display()))?;
            for (index, line) in contents.lines().enumerate() {
                if let Some(key) = parse_authorized_key(line) {
                    authorized_keys.push(key);
                } else if !line.trim().is_empty() && !line.trim_start().starts_with('#') {
                    tracing::warn!(
                        path = %path.display(),
                        line = index + 1,
                        "skipping unparsable authorized_keys entry"
                    );
                }
            }
        }
        for line in authorized_key_lines {
            authorized_keys.push(
                parse_authorized_key(line)
                    .with_context(|| format!("parse authorized key {line:?}"))?,
            );
        }

        if password.is_none() && authorized_keys.is_empty() {
            anyhow::bail!(
                "no SSH credentials configured: pass --ssh-password, --ssh-authorized-keys, \
                 or --ssh-authorized-key"
            );
        }

        Ok(Self {
            password,
            authorized_keys,
        })
    }

    pub fn password_enabled(&self) -> bool {
        self.password.is_some()
    }

    pub fn public_key_enabled(&self) -> bool {
        !self.authorized_keys.is_empty()
    }

    /// Constant-time password check.
    pub fn check_password(&self, candidate: &str) -> bool {
        let Some(expected) = self.password.as_deref() else {
            return false;
        };
        // Length is compared first because `ct_eq` requires equal-length
        // slices; a length mismatch is already a rejection.
        expected.len() == candidate.len()
            && bool::from(expected.as_bytes().ct_eq(candidate.as_bytes()))
    }

    /// Whether the offered key is one of the configured authorized keys.
    ///
    /// russh verifies the signature afterwards, so comparing the key material
    /// here is sufficient.
    pub fn check_public_key(&self, offered: &ssh_key::PublicKey) -> bool {
        self.authorized_keys.iter().any(|key| {
            key.algorithm() == offered.algorithm() && key.key_data() == offered.key_data()
        })
    }
}

/// Parses one `authorized_keys` line: `[options] <algorithm> <base64> [comment]`.
fn parse_authorized_key(line: &str) -> Option<PublicKey> {
    let line = line.trim();
    if line.is_empty() || line.starts_with('#') {
        return None;
    }
    // Options, when present, are a comma-separated list inside quotes or bare
    // tokens before the algorithm; the key itself always starts with a known
    // algorithm name followed by base64.
    let tokens = line.split_whitespace().collect::<Vec<_>>();
    for (index, token) in tokens.iter().enumerate() {
        if index + 1 >= tokens.len() {
            break;
        }
        let candidate = format!("{} {}", token, tokens[index + 1]);
        if let Ok(key) = PublicKey::from_openssh(&candidate) {
            return Some(key);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_KEY: &str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAILagOJFgwaMNhBWQINinKOXmqS4Gh5NgxgriXwdOoINJ test@example";

    #[test]
    fn password_check_is_exact() {
        let policy = SshAuthPolicy::new(Some("s3cret".to_owned()), None, &[]).unwrap();
        assert!(policy.check_password("s3cret"));
        assert!(!policy.check_password("s3cres"));
        assert!(!policy.check_password("s3cre"));
        assert!(!policy.check_password(""));
        assert!(policy.password_enabled());
        assert!(!policy.public_key_enabled());
    }

    #[test]
    fn authorized_key_line_parses_with_and_without_options() {
        let plain = parse_authorized_key(SAMPLE_KEY).expect("plain line");
        let with_options =
            parse_authorized_key(&format!("no-pty,command=\"/bin/sh\" {SAMPLE_KEY}"))
                .expect("line with options");
        let commented = parse_authorized_key(&format!("# {SAMPLE_KEY}"));
        assert_eq!(plain, with_options);
        assert!(commented.is_none());
    }

    #[test]
    fn public_key_must_match_a_configured_key() {
        let policy = SshAuthPolicy::new(None, None, &[SAMPLE_KEY.to_owned()]).unwrap();
        let accepted = PublicKey::from_openssh(SAMPLE_KEY).unwrap();
        assert!(policy.check_public_key(&accepted));
        assert!(!policy.check_public_key(
            &PublicKey::from_openssh(
                "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIN+Wjn4+4Fcvl2JlKpggT+wCRxpSvtqqpVrQrKN1/A22 other"
            )
            .unwrap()
        ));
        assert!(policy.public_key_enabled());
        assert!(!policy.password_enabled());
    }

    #[test]
    fn missing_credentials_is_rejected() {
        assert!(SshAuthPolicy::new(None, None, &[]).is_err());
    }
}
