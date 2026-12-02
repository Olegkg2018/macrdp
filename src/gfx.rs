//! H.264 через графічний конвеєр RDP (EGFX, AVC420): значно менше трафіку й плавніше за бітмапи RDP 6.0.
//! Якщо клієнт EGFX/AVC420 не підтримує (або кодувальник не запустився), `GfxPath::submit` повертає `NotAvailable`
//! і дисплей працює як раніше — бітмапами.
use crate::capture::Frame;
use crate::h264::H264Encoder;
use anyhow::{Context, Result};
use bytes::Bytes;
use ironrdp_dvc::encode_dvc_messages;
use ironrdp_egfx::pdu::{Avc420Region, CapabilitiesAdvertisePdu, CapabilitySet};
use ironrdp_egfx::server::{GraphicsPipelineHandler, GraphicsPipelineServer};
use ironrdp_server::tokio::sync::mpsc::UnboundedSender;
use ironrdp_server::{EgfxServerMessage, GfxDvcBridge, GfxServerFactory, GfxServerHandle, ServerEvent, ServerEventSender};
use ironrdp_svc::ChannelFlags;
use std::sync::{Arc, Mutex};
use std::time::Instant;

/// Параметри потоку.
#[derive(Clone, Copy, Debug)]
pub struct H264Settings {
    pub fps: u32,
    pub bitrate_bps: u32,
    /// Найбільше квантування H.264 (чим менше, тим чіткіше; 51 — без обмеження).
    pub qp_max: u8,
}

/// Спільний стан між фабрикою (її створює сервер) і дисплеєм: поточний EGFX-канал підключення та канал подій сервера.
#[derive(Default)]
pub struct Shared {
    handle: Mutex<Option<GfxServerHandle>>,
    sender: Mutex<Option<UnboundedSender<ServerEvent>>>,
}

pub type SharedGfx = Arc<Shared>;

struct Quiet;

impl GraphicsPipelineHandler for Quiet {
    fn capabilities_advertise(&mut self, _pdu: &CapabilitiesAdvertisePdu) {}
    fn on_ready(&mut self, _negotiated: &CapabilitySet) {
        tracing::info!("клієнт підтримує графічний конвеєр (EGFX)");
    }
}

pub struct GfxFactory {
    shared: SharedGfx,
}

impl GfxFactory {
    pub fn new(shared: SharedGfx) -> Self {
        Self { shared }
    }
}

impl ServerEventSender for GfxFactory {
    fn set_sender(&mut self, sender: UnboundedSender<ServerEvent>) {
        *self.shared.sender.lock().unwrap_or_else(|e| e.into_inner()) = Some(sender);
    }
}

impl GfxServerFactory for GfxFactory {
    fn build_gfx_handler(&self) -> Box<dyn GraphicsPipelineHandler> {
        Box::new(Quiet)
    }

    /// Нове підключення — новий канал; старий (від попередньої сесії) відкидається.
    fn build_server_with_handle(&self) -> Option<(GfxDvcBridge, GfxServerHandle)> {
        let handle: GfxServerHandle = Arc::new(Mutex::new(GraphicsPipelineServer::new(Box::new(Quiet))));
        *self.shared.handle.lock().unwrap_or_else(|e| e.into_inner()) = Some(handle.clone());
        Some((GfxDvcBridge::new(handle.clone()), handle))
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Кадр відправлено (або свідомо пропущено: екран не змінився / клієнт відстає) — бітмап слати не треба.
    Handled,
    /// EGFX недоступний: слати звичайний бітмап.
    NotAvailable,
}

struct Link {
    handle: GfxServerHandle,
    surface: Option<u16>,
    enc: H264Encoder,
    last: Option<Bytes>,
}

/// Лічильники для рядка статистики в журналі (раз на 10 с): за ним видно, що саме гальмує — кодування, канал чи захоплення.
struct Stats {
    since: Instant,
    frames: u32,
    enc_ms: f64,
    enc_max_ms: f64,
    bytes: usize,
    backpressure: u32,
}

impl Stats {
    fn new() -> Self {
        Self { since: Instant::now(), frames: 0, enc_ms: 0.0, enc_max_ms: 0.0, bytes: 0, backpressure: 0 }
    }

    fn report_if_due(&mut self, size: (u16, u16)) {
        let secs = self.since.elapsed().as_secs_f64();
        if secs < STATS_EVERY_SECS {
            return;
        }
        if self.frames > 0 || self.backpressure > 0 {
            let n = f64::from(self.frames.max(1));
            tracing::info!(
                "H.264 {}×{}: {:.1} кадр/с, кодування {:.1} мс (макс {:.0}), {:.1} Мбіт/с, пропущено через відставання клієнта: {}",
                size.0,
                size.1,
                f64::from(self.frames) / secs,
                self.enc_ms / n,
                self.enc_max_ms,
                self.bytes as f64 * 8.0 / secs / 1e6,
                self.backpressure
            );
        }
        *self = Self::new();
    }
}

const STATS_EVERY_SECS: f64 = 10.0;

/// Відправник H.264-кадрів для однієї сесії.
pub struct GfxPath {
    shared: SharedGfx,
    cfg: H264Settings,
    link: Option<Link>,
    started: Instant,
    stats: Stats,
    /// Кодувальник зламався — до кінця сесії працюємо бітмапами.
    broken: bool,
}

const QP: u8 = 24;

impl GfxPath {
    pub fn new(shared: SharedGfx, cfg: H264Settings) -> Self {
        Self { shared, cfg, link: None, started: Instant::now(), stats: Stats::new(), broken: false }
    }

    fn current_handle(&self) -> Option<GfxServerHandle> {
        self.shared.handle.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn flush(shared: &Shared, server: &mut GraphicsPipelineServer) -> Result<()> {
        let Some(channel) = server.channel_id() else { return Ok(()) };
        let msgs = server.drain_output();
        if msgs.is_empty() {
            return Ok(());
        }
        let messages = encode_dvc_messages(channel, msgs, ChannelFlags::SHOW_PROTOCOL).context("кодування EGFX")?;
        let sender = shared.sender.lock().unwrap_or_else(|e| e.into_inner()).clone().context("канал подій сервера недоступний")?;
        sender.send(ServerEvent::Egfx(EgfxServerMessage::SendMessages { messages })).map_err(|_| anyhow::anyhow!("сервер закрив канал подій"))?;
        Ok(())
    }

    /// Після помилки до кінця сесії працюємо бітмапами.
    pub fn disable(&mut self) {
        self.broken = true;
    }

    /// Кодування — блокуюче й важке, тому викликати з `block_in_place`/окремого потоку.
    pub fn submit(&mut self, f: &Frame) -> Result<Outcome> {
        if self.broken {
            return Ok(Outcome::NotAvailable);
        }
        let Some(handle) = self.current_handle() else { return Ok(Outcome::NotAvailable) };
        // нове підключення (інший канал) — починаємо з чистого аркуша
        if self.link.as_ref().is_some_and(|l| !Arc::ptr_eq(&l.handle, &handle)) {
            self.link = None;
        }
        {
            let server = handle.lock().unwrap_or_else(|e| e.into_inner());
            if !server.is_ready() || !server.supports_avc420() {
                return Ok(Outcome::NotAvailable);
            }
            if server.should_backpressure() {
                self.stats.backpressure += 1;
                self.stats.report_if_due(self.link.as_ref().map_or((f.width, f.height), |l| l.enc.coded_size()));
                return Ok(Outcome::Handled); // клієнт ще не підтвердив попередні кадри — цей пропускаємо
            }
        }
        if self.link.is_none() {
            let enc = match H264Encoder::new(f.width, f.height, self.cfg.fps, self.cfg.bitrate_bps, self.cfg.qp_max) {
                Ok(e) => e,
                Err(e) => {
                    tracing::warn!("H.264 недоступний, працюю бітмапами: {e:#}");
                    self.broken = true;
                    return Ok(Outcome::NotAvailable);
                }
            };
            self.link = Some(Link { handle: handle.clone(), surface: None, enc, last: None });
        }
        let link = self.link.as_mut().expect("щойно створено");
        if link.last.as_ref().is_some_and(|p| *p == f.bgra) {
            return Ok(Outcome::Handled); // екран не змінився
        }
        if link.surface.is_none() {
            let (cw, ch) = link.enc.coded_size();
            let mut server = handle.lock().unwrap_or_else(|e| e.into_inner());
            server.set_output_dimensions(f.width, f.height);
            let id = server.create_surface(cw, ch).context("не вдалося створити поверхню EGFX")?;
            server.map_surface_to_output(id, 0, 0);
            Self::flush(&self.shared, &mut server)?;
            link.surface = Some(id);
            link.enc.force_keyframe();
        }
        let t0 = Instant::now();
        let Some(stream) = link.enc.encode(f)? else { return Ok(Outcome::Handled) };
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        self.stats.frames += 1;
        self.stats.enc_ms += ms;
        self.stats.enc_max_ms = self.stats.enc_max_ms.max(ms);
        self.stats.bytes += stream.len();
        let surface = link.surface.expect("створено вище");
        let ts = self.started.elapsed().as_millis() as u32;
        let mut server = handle.lock().unwrap_or_else(|e| e.into_inner());
        let region = Avc420Region::full_frame(f.width, f.height, QP);
        if server.send_avc420_frame(surface, &stream, &[region], ts).is_none() {
            // кадр загубився, а кодувальник уже пішов далі — наступний має бути ключовим, інакше картинка «попливе»
            link.enc.force_keyframe();
            link.last = None;
            return Ok(Outcome::Handled);
        }
        link.last = Some(f.bgra.clone());
        Self::flush(&self.shared, &mut server)?;
        self.stats.report_if_due(link.enc.coded_size());
        Ok(Outcome::Handled)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::SyntheticSource;
    use ironrdp_dvc::DvcProcessor;
    use ironrdp_egfx::pdu::{CapabilitiesV81Flags, GfxPdu};
    use ironrdp_server::tokio::sync::mpsc;

    fn frame(tick: u32) -> Frame {
        SyntheticSource::render(96, 64, tick)
    }

    /// Підключення «клієнта»: сервер EGFX отримує CapabilitiesAdvertise з AVC420.
    fn negotiate(avc: bool) -> (GfxServerHandle, SharedGfx, mpsc::UnboundedReceiver<ServerEvent>) {
        let shared: SharedGfx = Arc::default();
        let (tx, rx) = mpsc::unbounded_channel();
        let mut factory = GfxFactory::new(shared.clone());
        factory.set_sender(tx);
        let (_bridge, handle) = factory.build_server_with_handle().unwrap();
        {
            let mut s = handle.lock().unwrap();
            s.start(7).unwrap();
            let flags = if avc { CapabilitiesV81Flags::AVC420_ENABLED } else { CapabilitiesV81Flags::empty() };
            let adv = GfxPdu::CapabilitiesAdvertise(CapabilitiesAdvertisePdu::from_typed(&[CapabilitySet::V8_1 { flags }]));
            let bytes = ironrdp_core::encode_vec(&adv).unwrap();
            s.process(7, &bytes).unwrap();
        }
        (handle, shared, rx)
    }

    fn drain(rx: &mut mpsc::UnboundedReceiver<ServerEvent>) -> usize {
        let mut n = 0;
        while let Ok(ev) = rx.try_recv() {
            if let ServerEvent::Egfx(EgfxServerMessage::SendMessages { messages }) = ev {
                n += messages.len();
            }
        }
        n
    }

    #[test]
    fn without_channel_falls_back_to_bitmaps() {
        let mut p = GfxPath::new(Arc::default(), H264Settings { fps: 30, bitrate_bps: 1_000_000, qp_max: 38 });
        assert_eq!(p.submit(&frame(0)).unwrap(), Outcome::NotAvailable);
    }

    #[test]
    fn client_without_avc420_falls_back() {
        let (_h, shared, mut rx) = negotiate(false);
        let mut p = GfxPath::new(shared, H264Settings { fps: 30, bitrate_bps: 1_000_000, qp_max: 38 });
        assert_eq!(p.submit(&frame(0)).unwrap(), Outcome::NotAvailable);
        assert_eq!(drain(&mut rx), 0, "нічого не має відправлятись, якщо клієнт не вміє H.264");
    }

    #[test]
    fn first_frame_creates_surface_then_sends_video() {
        let (_h, shared, mut rx) = negotiate(true);
        let mut p = GfxPath::new(shared, H264Settings { fps: 30, bitrate_bps: 2_000_000, qp_max: 38 });
        assert_eq!(p.submit(&frame(0)).unwrap(), Outcome::Handled);
        // ResetGraphics + CreateSurface + MapSurface + StartFrame + WireToSurface + EndFrame (+ можливі додаткові)
        assert!(drain(&mut rx) >= 6, "очікувалась послідовність створення поверхні й кадру");
    }

    #[test]
    fn unchanged_screen_sends_nothing_and_changed_one_sends_again() {
        let (h, shared, mut rx) = negotiate(true);
        let mut p = GfxPath::new(shared, H264Settings { fps: 30, bitrate_bps: 2_000_000, qp_max: 38 });
        p.submit(&frame(0)).unwrap();
        drain(&mut rx);
        // клієнт підтвердив кадр, інакше спрацює відставання
        h.lock().unwrap().process(7, &ack(1)).unwrap();
        assert_eq!(p.submit(&frame(0)).unwrap(), Outcome::Handled);
        assert_eq!(drain(&mut rx), 0, "кадр не змінився — трафіку немає");
        assert_eq!(p.submit(&frame(5)).unwrap(), Outcome::Handled);
        assert!(drain(&mut rx) >= 3, "змінений кадр: StartFrame + дані + EndFrame");
    }

    fn ack(frame_id: u32) -> Vec<u8> {
        use ironrdp_egfx::pdu::{FrameAcknowledgePdu, QueueDepth};
        let pdu = GfxPdu::FrameAcknowledge(FrameAcknowledgePdu { queue_depth: QueueDepth::Unavailable, frame_id, total_frames_decoded: frame_id });
        ironrdp_core::encode_vec(&pdu).unwrap()
    }

    #[test]
    fn backpressure_skips_frames_instead_of_flooding() {
        let (_h, shared, mut rx) = negotiate(true);
        let mut p = GfxPath::new(shared, H264Settings { fps: 30, bitrate_bps: 2_000_000, qp_max: 38 });
        // клієнт нічого не підтверджує: після ліміту кадрів у польоті нові не відправляються
        let mut sent_rounds = 0;
        for t in 0..20 {
            assert_eq!(p.submit(&frame(t)).unwrap(), Outcome::Handled);
            if drain(&mut rx) > 0 {
                sent_rounds += 1;
            }
        }
        assert!(sent_rounds > 0 && sent_rounds <= 4, "кадрів у польоті має бути обмежена кількість, а не {sent_rounds}");
    }

    #[test]
    fn new_connection_starts_over() {
        let (_h1, shared, mut rx) = negotiate(true);
        let mut p = GfxPath::new(shared.clone(), H264Settings { fps: 30, bitrate_bps: 2_000_000, qp_max: 38 });
        p.submit(&frame(0)).unwrap();
        drain(&mut rx);
        // друге підключення: фабрика створює новий канал
        let mut factory = GfxFactory::new(shared.clone());
        let (tx, mut rx2) = mpsc::unbounded_channel();
        factory.set_sender(tx);
        let (_b, h2) = factory.build_server_with_handle().unwrap();
        {
            let mut s = h2.lock().unwrap();
            s.start(9).unwrap();
            let adv = GfxPdu::CapabilitiesAdvertise(CapabilitiesAdvertisePdu::from_typed(&[CapabilitySet::V8_1 { flags: CapabilitiesV81Flags::AVC420_ENABLED }]));
            s.process(9, &ironrdp_core::encode_vec(&adv).unwrap()).unwrap();
        }
        assert_eq!(p.submit(&frame(0)).unwrap(), Outcome::Handled);
        assert!(drain(&mut rx2) >= 6, "нова сесія має заново створити поверхню та почати з ключового кадру");
        assert_eq!(drain(&mut rx), 0, "у старий канал більше нічого не йде");
    }
}
