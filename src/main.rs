mod capture;
mod config;
mod input;
mod limiter;
#[cfg(target_os = "macos")]
mod mac;
mod server;
mod tls;

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use std::net::IpAddr;
use std::sync::{Arc, Mutex};

#[derive(Parser)]
#[command(name = "macrdp", version, about = "RDP-сервер для macOS: підключення з Windows штатним mstsc.exe")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Створити конфігурацію (логін і пароль ≥ 12 символів; пароль запитується без відлуння)
    Init {
        #[arg(long)]
        user: String,
        /// Читати пароль зі stdin замість запиту (для скриптів)
        #[arg(long)]
        password_stdin: bool,
        #[arg(long, default_value_t = 3389)]
        port: u16,
    },
    /// Запустити сервер
    Run {
        /// Адреса прослуховування. За замовчуванням лише 127.0.0.1 (доступ через SSH-тунель або VPN)
        #[arg(long)]
        bind: Option<IpAddr>,
        /// Тестове джерело кадрів замість екрана Mac (для перевірки без дозволів)
        #[arg(long)]
        synthetic: bool,
    },
    /// Показати відбиток сертифіката (звірте в mstsc при першому підключенні)
    Fingerprint,
    /// Вивести LaunchAgent plist для автозапуску на Mac
    LaunchAgent,
}

fn read_password(from_stdin: bool) -> Result<String> {
    if from_stdin {
        let mut s = String::new();
        std::io::stdin().read_line(&mut s)?;
        return Ok(s.trim_end_matches(['\r', '\n']).to_string());
    }
    let a = rpassword::prompt_password("Пароль: ")?;
    let b = rpassword::prompt_password("Повторіть пароль: ")?;
    if a != b {
        bail!("паролі не збігаються");
    }
    Ok(a)
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt().with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "macrdp=info,ironrdp_server=warn".into())).init();
    let cli = Cli::parse();
    let dir = config::data_dir();
    let cfg_path = dir.join("config.toml");
    match cli.cmd {
        Cmd::Init { user, password_stdin, port } => {
            let mut cfg = config::Config::new(&user, &read_password(password_stdin)?)?;
            cfg.port = port;
            cfg.save(&cfg_path)?;
            let ident = tls::ensure_identity(&dir)?;
            println!("Збережено: {}\nВідбиток сертифіката (SHA-256):\n{}", cfg_path.display(), tls::fingerprint(&ident));
        }
        Cmd::Fingerprint => println!("{}", tls::fingerprint(&tls::ensure_identity(&dir)?)),
        Cmd::LaunchAgent => print!("{}", launch_agent_plist()?),
        Cmd::Run { bind, synthetic } => {
            let mut cfg = config::Config::load(&cfg_path).context("спершу виконайте `macrdp init`")?;
            if let Some(b) = bind {
                cfg.bind = b;
            }
            if cfg.is_exposed() {
                tracing::warn!("сервер слухає {} — переконайтесь, що це VPN-інтерфейс; у відкритий інтернет цей порт виставляти не можна", cfg.bind);
            }
            let ident = tls::ensure_identity(&dir)?;
            let (source, sink) = backend(synthetic)?;
            let limiter = Arc::new(Mutex::new(limiter::AttemptLimiter::standard()));
            let mut srv = server::build(&cfg, &ident, source, input::RdpInput::new(sink), limiter)?;
            tracing::info!("macrdp слухає {} (відбиток {})", cfg.addr(), tls::fingerprint(&ident));
            srv.run().await?;
        }
    }
    Ok(())
}

fn backend(synthetic: bool) -> Result<(capture::SourceFactory, Box<dyn input::InputSink>)> {
    if synthetic {
        let max = std::env::var("MACRDP_SYNTHETIC_FRAMES").ok().and_then(|v| v.parse().ok());
        let f: capture::SourceFactory = Arc::new(move || Ok(Box::new(capture::SyntheticSource::new(1024, 640).limited(max)) as Box<dyn capture::FrameSource>));
        return Ok((f, Box::new(input::RecordingSink::default())));
    }
    #[cfg(target_os = "macos")]
    {
        return mac::backend();
    }
    #[cfg(not(target_os = "macos"))]
    bail!("справжнє захоплення екрана доступне лише на macOS; для перевірки використайте --synthetic")
}

fn launch_agent_plist() -> Result<String> {
    let exe = std::env::current_exe()?;
    Ok(format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>Label</key><string>ua.macrdp</string>
  <key>ProgramArguments</key><array><string>{}</string><string>run</string></array>
  <key>RunAtLoad</key><true/><key>KeepAlive</key><true/>
  <key>StandardErrorPath</key><string>/tmp/macrdp.log</string>
</dict></plist>
"#,
        exe.display()
    ))
}
