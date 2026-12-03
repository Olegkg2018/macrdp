mod capture;
mod clip;
mod config;
mod gfx;
mod h264;
mod input;
mod limiter;
mod scale;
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
        /// Не використовувати H.264 (EGFX): лише бітмапи RDP 6.0 — повільніше, але сумісно з будь-яким клієнтом
        #[arg(long)]
        no_h264: bool,
        /// Цільовий бітрейт H.264, Мбіт/с (для повільного каналу зменшіть до 3–4)
        #[arg(long, default_value_t = 12.0)]
        bitrate_mbps: f32,
        /// Найбільше квантування H.264, 10–51: менше — чіткіший текст, але більше трафіку при русі (типово 30)
        #[arg(long, default_value_t = 30)]
        qp_max: u8,
        /// Найбільша ширина кадру в пікселях: екран Retina зменшується до цієї ширини (типово 1920; 2880 — рідна якість, але важче)
        #[arg(long, default_value_t = 1920)]
        max_width: u32,
        /// Не синхронізувати буфер обміну (за замовчуванням передається лише текст в обидва боки)
        #[arg(long)]
        no_clipboard: bool,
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
        Cmd::Run { bind, synthetic, no_h264, bitrate_mbps, qp_max, max_width, no_clipboard } => {
            let mut cfg = config::Config::load(&cfg_path).context("спершу виконайте `macrdp init`")?;
            if let Some(b) = bind {
                cfg.bind = b;
            }
            if cfg.is_exposed() {
                tracing::warn!("сервер слухає {} — переконайтесь, що це VPN-інтерфейс; у відкритий інтернет цей порт виставляти не можна", cfg.bind);
            }
            let ident = tls::ensure_identity(&dir)?;
            let (source, sink, fit) = backend(synthetic, max_width.clamp(640, 3840) as usize)?;
            let clipboard: Option<Arc<dyn clip::ClipboardPort>> = match (no_clipboard, synthetic) {
                (true, _) => None,
                (false, true) => Some(Arc::new(clip::MemClipboard::default())),
                (false, false) => Some(Arc::new(clip::SystemClipboard)),
            };
            let h264 = (!no_h264).then(|| gfx::H264Settings { fps: cfg.fps, bitrate_bps: (bitrate_mbps.clamp(0.5, 50.0) * 1_000_000.0) as u32, qp_max: qp_max.clamp(10, 51) });
            let limiter = Arc::new(Mutex::new(limiter::AttemptLimiter::standard()));
            let mut srv = server::build(&cfg, &ident, source, input::RdpInput::new(sink), limiter, h264, clipboard, fit)?;
            tracing::info!("macrdp слухає {} (відбиток {})", cfg.addr(), tls::fingerprint(&ident));
            srv.run().await?;
        }
    }
    Ok(())
}

fn backend(synthetic: bool, max_width: usize) -> Result<(capture::SourceFactory, Box<dyn input::InputSink>, Option<capture::FitFn>)> {
    if synthetic {
        let max = std::env::var("MACRDP_SYNTHETIC_FRAMES").ok().and_then(|v| v.parse().ok());
        let size = Arc::new(std::sync::Mutex::new((1024u16, 640u16)));
        let for_source = size.clone();
        let f: capture::SourceFactory = Arc::new(move || {
            let (w, h) = *for_source.lock().unwrap_or_else(|e| e.into_inner());
            Ok(Box::new(capture::SyntheticSource::new(w, h).limited(max)) as Box<dyn capture::FrameSource>)
        });
        let fit: capture::FitFn = Arc::new(move |w, h| {
            *size.lock().unwrap_or_else(|e| e.into_inner()) = (w & !1, h & !1);
            (w & !1, h & !1)
        });
        return Ok((f, Box::new(input::RecordingSink::default()), Some(fit)));
    }
    #[cfg(target_os = "macos")]
    {
        return mac::backend(max_width).map(|(f, s, fit)| (f, s, Some(fit)));
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = max_width;
        bail!("справжнє захоплення екрана доступне лише на macOS; для перевірки використайте --synthetic")
    }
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
