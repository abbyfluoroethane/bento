//! The two SSH keys of a deployment, made on first use: the one the frontend
//! shows its users, and the one it logs into VMs with.

use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::Path;
use std::sync::Arc;

use russh::keys::{Algorithm, PrivateKey, ssh_key};

use crate::error::{Context, Result};
use crate::types::secret_hash;

pub const HOST_KEY: &str = "ssh_host_ed25519_key";
pub const FRONTEND_KEY: &str = "frontend_ed25519_key";

pub fn load_or_create(directory: &Path, file: &str) -> Result<Arc<PrivateKey>> {
    let path = directory.join(file);
    // Only the key directory is private. QEMU's user must pass its parent.
    if !directory.exists() {
        std::fs::create_dir_all(directory.parent().unwrap_or(directory))?;
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(directory)?;
    }
    if !path.exists() {
        let key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519)?;
        let text = key.to_openssh(ssh_key::LineEnding::LF)?;
        let partial = path.with_extension(std::process::id().to_string());
        let mut file =
            std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&partial)?;
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        // `serve` and `sshd` can start together. A link never replaces the
        // key that the other one wrote.
        let _ = std::fs::hard_link(&partial, &path);
        std::fs::remove_file(&partial)?;
    }
    let text = std::fs::read_to_string(&path).with_context(|| path.display().to_string())?;
    let key =
        russh::keys::decode_secret_key(&text, None).with_context(|| path.display().to_string())?;
    Ok(Arc::new(key))
}

/// The key as a line of `authorized_keys`.
pub fn public_line(key: &PrivateKey) -> Result<String> {
    let mut public = key.public_key().clone();
    public.set_comment("bento-frontend");
    Ok(public.to_openssh()?.trim().to_owned())
}

/// The secret that Bento's own processes share, derived from the frontend
/// key. Whoever can read that key can log into every VM already.
pub fn internal_key(frontend: &PrivateKey) -> Result<String> {
    let secret = frontend.to_bytes()?;
    Ok(secret_hash(&format!("bento-internal:{}", crate::types::hex(&*secret))))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_key_is_made_once() {
        let directory = tempfile::tempdir().unwrap();
        let first = load_or_create(directory.path(), HOST_KEY).unwrap();
        let second = load_or_create(directory.path(), HOST_KEY).unwrap();
        assert_eq!(first.public_key(), second.public_key());
        assert_eq!(internal_key(&first).unwrap(), internal_key(&second).unwrap());
        let other = load_or_create(directory.path(), FRONTEND_KEY).unwrap();
        assert_ne!(internal_key(&first).unwrap(), internal_key(&other).unwrap());
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 2);
    }
}
