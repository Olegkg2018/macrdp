//! Збирання RDP-сервера: NLA (CredSSP) із вбудованими обліковими даними, ліміт спроб, одна сесія, звільнення модифікаторів.
use crate::capture::{CaptureDisplay, FitFn, SourceFactory};
use crate::clip::{ClipFactory, ClipboardPort};
use crate::config::Config;
use crate::gfx::{GfxFactory, H264Settings, SharedGfx};
use crate::input::RdpInput;
use crate::limiter::AttemptLimiter;
use anyhow::Result;
use ironrdp_server::{ConnectionHandler, Credentials, PostConnectionAction, RdpServer, TlsIdentityCtx};
use std::net::SocketAddr;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Неудачею входу вважається лише відмова CredSSP/NTLM через неправильні облікові дані (`LogonDenied`).
/// Обрив з'єднання клієнтом (mstsc закриває першу спробу, поки ви підтверджуєте сертифікат) — не спроба підбору;
/// інакше крізь SSH-тунель, де всі підключення мають адресу 127.0.0.1, легітимний користувач сам себе заблокував би.
pub fn is_auth_failure(e: &anyhow::Error) -> bool {
    e.chain().any(|c| c.to_string().contains("LogonDenied"))
}

pub struct Gate {
    pub limiter: Arc<Mutex<AttemptLimiter>>,
    pub input: RdpInput,
}

impl ConnectionHandler for Gate {
    fn on_accept(&mut self, peer: SocketAddr) -> bool {
        let blocked = self.limiter.lock().unwrap_or_else(|e| e.into_inner()).is_blocked(peer.ip());
        if blocked {
            tracing::warn!(%peer, "забагато невдалих спроб — з'єднання відхилено");
        }
        !blocked
    }

    fn on_disconnected(&mut self, peer: SocketAddr, _duration: Duration, error: Option<&anyhow::Error>) -> PostConnectionAction {
        self.input.release_all();
        let mut l = self.limiter.lock().unwrap_or_else(|e| e.into_inner());
        match error {
            None => l.record_success(peer.ip()),
            Some(e) if is_auth_failure(e) => {
                l.record_failure(peer.ip());
                tracing::warn!(%peer, "невдала спроба входу (неправильний логін або пароль)");
            }
            Some(e) => tracing::info!(%peer, "з'єднання завершено з помилкою (не вхід за паролем, у ліміт не рахується): {e:#}"),
        }
        PostConnectionAction::Continue
    }
}

pub fn build(cfg: &Config, ident: &TlsIdentityCtx, source: SourceFactory, input: RdpInput, limiter: Arc<Mutex<AttemptLimiter>>, h264: Option<H264Settings>, clipboard: Option<Arc<dyn ClipboardPort>>, fit: Option<FitFn>) -> Result<RdpServer> {
    let honor = fit.is_some();
    let suppressed = Arc::new(AtomicBool::new(false));
    let mut display = CaptureDisplay::new(source, cfg.fps, suppressed.clone())?;
    if let Some(f) = fit {
        display = display.with_fit(f);
    }
    let shared: SharedGfx = Arc::default();
    if let Some(h) = h264 {
        display = display.with_h264(shared.clone(), h);
    }
    let acceptor = ident.make_acceptor()?;
    let mut server = RdpServer::builder()
        .with_addr(cfg.addr())
        .with_hybrid(acceptor, ident.pub_key.clone())
        .with_input_handler(input.clone())
        .with_display_handler(display)
        .with_connection_handler(Some(Box::new(Gate { limiter, input })))
        .with_display_suppressed_handle(suppressed)
        // Без цього сервер оголошує клієнту попередній розмір столу ще ДО `request_initial_size`, і кадри з ним не збігаються
        // (mstsc показує порожній екран). Вмикаємо лише коли дисплей справді підлаштовується під клієнта.
        .with_honor_client_desktop_size(honor)
        .with_cliprdr_factory(clipboard.map(|p| Box::new(ClipFactory::new(p)) as Box<dyn ironrdp_server::CliprdrServerFactory>))
        .with_gfx_factory(h264.map(|_| Box::new(GfxFactory::new(shared)) as Box<dyn ironrdp_server::GfxServerFactory>))
        .build();
    server.set_credentials(Some(Credentials { username: cfg.username.clone(), password: cfg.password.clone(), domain: None }));
    Ok(server)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::{RdpInput, RecordingSink};
    use anyhow::anyhow;

    fn gate() -> (Gate, SocketAddr) {
        let g = Gate { limiter: Arc::new(Mutex::new(AttemptLimiter::standard())), input: RdpInput::new(Box::new(RecordingSink::default())) };
        (g, "127.0.0.1:50000".parse().unwrap())
    }

    fn denied() -> anyhow::Error {
        anyhow!("LogonDenied: no candidate credential matched").context("[Credssp server error] custom error")
    }

    fn eof() -> anyhow::Error {
        anyhow!("peer closed connection without sending TLS close_notify").context("[read frame by hint] custom error")
    }

    #[test]
    fn only_wrong_password_is_an_auth_failure() {
        assert!(is_auth_failure(&denied()));
        assert!(!is_auth_failure(&eof()));
        assert!(!is_auth_failure(&anyhow!("щось інше")));
    }

    #[test]
    fn client_aborts_never_lock_the_user_out() {
        let (mut g, peer) = gate();
        for _ in 0..50 {
            g.on_disconnected(peer, Duration::from_millis(300), Some(&eof()));
        }
        assert!(g.on_accept(peer), "обриви клієнта не мають блокувати адресу");
    }

    #[test]
    fn five_wrong_passwords_block_and_success_resets() {
        let (mut g, peer) = gate();
        for _ in 0..4 {
            g.on_disconnected(peer, Duration::from_secs(1), Some(&denied()));
        }
        g.on_disconnected(peer, Duration::from_secs(1), None); // вдалий вхід скидає лічильник
        for _ in 0..4 {
            g.on_disconnected(peer, Duration::from_secs(1), Some(&denied()));
        }
        assert!(g.on_accept(peer), "4 невдачі після скидання — ще не блокування");
        g.on_disconnected(peer, Duration::from_secs(1), Some(&denied()));
        assert!(!g.on_accept(peer), "5-та поспіль невдача блокує адресу");
    }

    #[test]
    fn long_session_ending_with_wrong_password_error_still_counts_only_as_auth_failure() {
        // тривалість більше не впливає: рахується лише тип помилки
        let (mut g, peer) = gate();
        for _ in 0..5 {
            g.on_disconnected(peer, Duration::from_secs(3600), Some(&denied()));
        }
        assert!(!g.on_accept(peer));
    }
}
