//! Самопідписаний сертифікат сервера (створюється один раз) і його відбиток SHA-256 для звірки в mstsc.
use anyhow::{Context, Result};
use ironrdp_server::TlsIdentityCtx;
use sha2::{Digest, Sha256};
use std::path::Path;

pub fn ensure_identity(dir: &Path) -> Result<TlsIdentityCtx> {
    let (cert_p, key_p) = (dir.join("cert.pem"), dir.join("key.pem"));
    if !cert_p.exists() || !key_p.exists() {
        std::fs::create_dir_all(dir)?;
        let ck = rcgen::generate_simple_self_signed(vec!["macrdp".to_string()]).context("створення сертифіката")?;
        crate::config::write_private(&key_p, ck.signing_key.serialize_pem().as_bytes())?;
        crate::config::write_private(&cert_p, ck.cert.pem().as_bytes())?;
    }
    TlsIdentityCtx::init_from_paths(&cert_p, &key_p)
}

pub fn fingerprint(ctx: &TlsIdentityCtx) -> String {
    let der: &[u8] = ctx.certs.first().map(|c| c.as_ref()).unwrap_or(&[]);
    Sha256::digest(der).iter().map(|b| format!("{b:02X}")).collect::<Vec<_>>().join(":")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_is_created_once_and_stable() {
        let dir = tempfile::tempdir().unwrap();
        let a = fingerprint(&ensure_identity(dir.path()).unwrap());
        let b = fingerprint(&ensure_identity(dir.path()).unwrap());
        assert_eq!(a, b);
        assert_eq!(a.split(':').count(), 32);
        assert!(ensure_identity(dir.path()).unwrap().make_acceptor().is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn private_key_is_not_world_readable() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        ensure_identity(dir.path()).unwrap();
        assert_eq!(std::fs::metadata(dir.path().join("key.pem")).unwrap().permissions().mode() & 0o777, 0o600);
    }
}
