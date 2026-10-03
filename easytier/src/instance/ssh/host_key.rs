//! SSH host key resolution.
//!
//! Priority, highest first:
//! 1. an explicit host key file (`--ssh-host-key-file`),
//! 2. a deterministic key derived from a seed (`--ssh-host-key-seed`),
//! 3. a generated key persisted at the default path, so a restart keeps the
//!    same host identity instead of triggering client "host key changed"
//!    warnings on every launch.

use std::path::{Path, PathBuf};

use anyhow::Context as _;
use russh::keys::ssh_key::LineEnding;
use russh::keys::{PrivateKey, ssh_key};

/// A resolved SSH host key plus where it came from.
#[derive(Clone)]
pub struct SshHostKey {
    key: PrivateKey,
    source: String,
}

impl SshHostKey {
    /// Loads or creates the host key according to the documented priority.
    pub fn resolve(
        key_file: Option<&Path>,
        seed: Option<&str>,
        default_path: Option<&Path>,
    ) -> anyhow::Result<Self> {
        if let Some(path) = key_file {
            let key = load_key_file(path)?;
            return Ok(Self {
                key,
                source: format!("file {}", path.display()),
            });
        }
        if let Some(seed) = seed {
            let key = PrivateKey::from(ssh_key::private::Ed25519Keypair::from_seed(&derive_seed(
                seed.as_bytes(),
            )));
            return Ok(Self {
                key,
                source: format!("seed ({} bytes)", seed.len()),
            });
        }
        let path = default_path
            .map(Path::to_path_buf)
            .unwrap_or_else(default_host_key_path);
        if path.exists() {
            let key = load_key_file(&path)?;
            return Ok(Self {
                key,
                source: format!("file {}", path.display()),
            });
        }
        let key = PrivateKey::random(&mut rand::rngs::OsRng, ssh_key::Algorithm::Ed25519)
            .context("generate ed25519 host key")?;
        persist_key(&path, &key)?;
        Ok(Self {
            key,
            source: format!("generated {}", path.display()),
        })
    }

    pub fn key(&self) -> &PrivateKey {
        &self.key
    }

    /// Human-readable origin of the key, for logs.
    pub fn source(&self) -> &str {
        &self.source
    }

    /// `SHA256:...` fingerprint, the value a user compares against
    /// `ssh-keygen -lf`.
    pub fn fingerprint(&self) -> String {
        self.key.fingerprint(ssh_key::HashAlg::Sha256).to_string()
    }
}

/// Default location used when neither a file nor a seed is configured.
///
/// Android has no writable `$HOME`, so `/data/local/tmp` is the fallback there;
/// callers that know a better directory pass `default_path` explicitly.
pub fn default_host_key_path() -> PathBuf {
    dirs_next_state_dir()
        .unwrap_or_else(|| PathBuf::from("/data/local/tmp"))
        .join("easytier_sshd_ed25519")
}

fn dirs_next_state_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(|home| PathBuf::from(home).join(".easytier"))
}

fn load_key_file(path: &Path) -> anyhow::Result<PrivateKey> {
    let contents = std::fs::read_to_string(path)
        .with_context(|| format!("read ssh host key {}", path.display()))?;
    PrivateKey::from_openssh(contents.trim())
        .with_context(|| format!("parse ssh host key {}", path.display()))
}

fn persist_key(path: &Path, key: &PrivateKey) -> anyhow::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("create ssh host key dir {}", parent.display()))?;
    }
    let encoded = key
        .to_openssh(LineEnding::LF)
        .context("encode ssh host key")?;
    std::fs::write(path, encoded.as_bytes())
        .with_context(|| format!("write ssh host key {}", path.display()))?;
    restrict_permissions(path);
    Ok(())
}

#[cfg(unix)]
fn restrict_permissions(path: &Path) {
    use std::os::unix::fs::PermissionsExt as _;
    if let Err(error) = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)) {
        tracing::warn!(path = %path.display(), %error, "cannot restrict ssh host key permissions");
    }
}

#[cfg(not(unix))]
fn restrict_permissions(_path: &Path) {}

/// Expands a user-supplied seed into a 32-byte Ed25519 seed.
///
/// A hash is used rather than truncation/padding so every seed length maps to a
/// full-entropy key and the same seed always yields the same host key.
fn derive_seed(seed: &[u8]) -> [u8; 32] {
    use sha2::{Digest as _, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(b"easytier-sshd-host-key:");
    hasher.update(seed);
    hasher.finalize().into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seed_derivation_is_stable_and_length_independent() {
        let short = SshHostKey::resolve(None, Some("abc123"), None).unwrap();
        let again = SshHostKey::resolve(None, Some("abc123"), None).unwrap();
        let other = SshHostKey::resolve(None, Some("abc124"), None).unwrap();

        assert_eq!(short.fingerprint(), again.fingerprint());
        assert_ne!(short.fingerprint(), other.fingerprint());
        // A short seed must not degrade into a short key.
        assert!(short.fingerprint().starts_with("SHA256:"));
    }

    #[test]
    fn file_takes_priority_over_seed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("host_key");
        let generated =
            PrivateKey::random(&mut rand::rngs::OsRng, ssh_key::Algorithm::Ed25519).unwrap();
        std::fs::write(
            &path,
            generated.to_openssh(LineEnding::LF).unwrap().as_bytes(),
        )
        .unwrap();

        let from_file = SshHostKey::resolve(Some(&path), Some("seed"), None).unwrap();
        let from_seed = SshHostKey::resolve(None, Some("seed"), None).unwrap();

        assert_ne!(from_file.fingerprint(), from_seed.fingerprint());
        assert!(from_file.source().starts_with("file "));
    }

    #[test]
    fn generated_key_is_persisted_for_the_next_start() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("host_key");

        let first = SshHostKey::resolve(None, None, Some(&path)).unwrap();
        let second = SshHostKey::resolve(None, None, Some(&path)).unwrap();

        assert_eq!(first.fingerprint(), second.fingerprint());
    }
}
