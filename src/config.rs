//! Конфігурація: файл `config.toml` (права 0600) у каталозі даних програми.
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};

pub const MIN_PASSWORD_LEN: usize = 12;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    pub username: String,
    pub password: String,
    pub bind: IpAddr,
    pub port: u16,
    pub fps: u32,
}

impl Config {
    pub fn new(username: &str, password: &str) -> Result<Self> {
        validate_username(username)?;
        validate_password(password)?;
        Ok(Self { username: username.into(), password: password.into(), bind: IpAddr::V4(Ipv4Addr::LOCALHOST), port: 3389, fps: 15 })
    }

    pub fn addr(&self) -> SocketAddr {
        SocketAddr::new(self.bind, self.port)
    }

    /// Чи доступний сервер не лише з цього комп'ютера (тоді потрібен VPN/тунель і попередження).
    pub fn is_exposed(&self) -> bool {
        !self.bind.is_loopback()
    }

    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path).with_context(|| format!("не вдалося прочитати {}", path.display()))?;
        let cfg: Config = toml::from_str(&text).context("неправильний config.toml")?;
        validate_username(&cfg.username)?;
        validate_password(&cfg.password)?;
        if cfg.fps == 0 || cfg.fps > 60 {
            bail!("fps має бути від 1 до 60");
        }
        Ok(cfg)
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        write_private(path, toml::to_string_pretty(self)?.as_bytes())
    }
}

pub fn validate_username(u: &str) -> Result<()> {
    if u.is_empty() || u.len() > 64 || !u.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')) {
        bail!("логін: 1–64 символи (літери, цифри, . _ -)");
    }
    Ok(())
}

pub fn validate_password(p: &str) -> Result<()> {
    if p.chars().count() < MIN_PASSWORD_LEN {
        bail!("пароль має містити щонайменше {MIN_PASSWORD_LEN} символів");
    }
    Ok(())
}

/// Записує файл з правами 0600 (на Unix) ще до запису вмісту.
pub fn write_private(path: &Path, data: &[u8]) -> Result<()> {
    use std::io::Write;
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(path).with_context(|| format!("запис {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        f.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    f.write_all(data)?;
    Ok(())
}

pub fn data_dir() -> PathBuf {
    if let Ok(d) = std::env::var("MACRDP_DIR") {
        return PathBuf::from(d);
    }
    let home = std::env::var("HOME").map(PathBuf::from).unwrap_or_else(|_| PathBuf::from("."));
    if cfg!(target_os = "macos") { home.join("Library/Application Support/macrdp") } else { home.join(".config/macrdp") }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_password_rejected() {
        assert!(Config::new("oleg", "short").is_err());
        assert!(Config::new("oleg", "12345678901").is_err());
        assert!(Config::new("oleg", "123456789012").is_ok());
    }

    #[test]
    fn bad_usernames_rejected() {
        for u in ["", "a b", "a;b", "../x", &"x".repeat(65), "оле г"] {
            assert!(Config::new(u, "a-long-enough-password").is_err(), "{u:?}");
        }
        assert!(Config::new("oleg.k-1_x", "a-long-enough-password").is_ok());
    }

    #[test]
    fn default_binds_to_loopback_only() {
        let c = Config::new("oleg", "a-long-enough-password").unwrap();
        assert!(!c.is_exposed());
        assert_eq!(c.addr().to_string(), "127.0.0.1:3389");
    }

    #[cfg(unix)]
    #[test]
    fn config_file_is_private_and_roundtrips() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("config.toml");
        let c = Config::new("oleg", "a-long-enough-password").unwrap();
        c.save(&p).unwrap();
        assert_eq!(std::fs::metadata(&p).unwrap().permissions().mode() & 0o777, 0o600);
        let back = Config::load(&p).unwrap();
        assert_eq!(back.username, "oleg");
        assert_eq!(back.password, "a-long-enough-password");
    }

    #[test]
    fn load_rejects_weak_or_invalid_files() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("config.toml");
        std::fs::write(&p, "username='oleg'\npassword='short'\nbind='127.0.0.1'\nport=3389\nfps=15\n").unwrap();
        assert!(Config::load(&p).is_err());
        std::fs::write(&p, "username='oleg'\npassword='a-long-enough-password'\nbind='127.0.0.1'\nport=3389\nfps=0\n").unwrap();
        assert!(Config::load(&p).is_err());
    }
}
