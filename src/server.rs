//! Збирання RDP-сервера: NLA (CredSSP) із вбудованими обліковими даними, ліміт спроб, одна сесія, звільнення модифікаторів.
use crate::capture::{CaptureDisplay, SourceFactory};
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

/// Коротке з'єднання, що завершилось помилкою, — це невдала спроба входу (поганий пароль, обрив під час CredSSP).
pub const FAILED_LOGIN_MAX_SECS: u64 = 30;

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

    fn on_disconnected(&mut self, peer: SocketAddr, duration: Duration, error: Option<&anyhow::Error>) -> PostConnectionAction {
        self.input.release_all();
        let mut l = self.limiter.lock().unwrap_or_else(|e| e.into_inner());
        match error {
            None => l.record_success(peer.ip()),
            Some(e) if duration.as_secs() < FAILED_LOGIN_MAX_SECS => {
                l.record_failure(peer.ip());
                tracing::warn!(%peer, "невдала спроба входу або обрив під час входу: {e}");
            }
            Some(e) => tracing::info!(%peer, "сесію завершено з помилкою: {e}"),
        }
        PostConnectionAction::Continue
    }
}

pub fn build(cfg: &Config, ident: &TlsIdentityCtx, source: SourceFactory, input: RdpInput, limiter: Arc<Mutex<AttemptLimiter>>, h264: Option<H264Settings>) -> Result<RdpServer> {
    let suppressed = Arc::new(AtomicBool::new(false));
    let mut display = CaptureDisplay::new(source, cfg.fps, suppressed.clone())?;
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
        .with_gfx_factory(h264.map(|_| Box::new(GfxFactory::new(shared)) as Box<dyn ironrdp_server::GfxServerFactory>))
        .build();
    server.set_credentials(Some(Credentials { username: cfg.username.clone(), password: cfg.password.clone(), domain: None }));
    Ok(server)
}
