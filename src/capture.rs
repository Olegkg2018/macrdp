//! Джерело кадрів і адаптер до `RdpServerDisplay`. Кадр — BGRA, рядок = ширина × 4 байти.
use crate::gfx::{GfxPath, H264Settings, Outcome, SharedGfx};
use anyhow::Result;
use async_trait::async_trait;
use bytes::Bytes;
use ironrdp_server::{BitmapUpdate, DesktopSize, DisplayUpdate, PixelFormat, RdpServerDisplay, RdpServerDisplayUpdates};
use std::num::{NonZeroU16, NonZeroUsize};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

#[derive(Clone)]
pub struct Frame {
    pub width: u16,
    pub height: u16,
    pub bgra: Bytes,
}

impl Frame {
    pub fn is_valid(&self) -> bool {
        self.width > 0 && self.height > 0 && self.bgra.len() == usize::from(self.width) * usize::from(self.height) * 4
    }
}

#[async_trait]
pub trait FrameSource: Send {
    fn size(&self) -> (u16, u16);
    /// Наступний кадр (None — екран не змінювався / тимчасово недоступний).
    async fn next_frame(&mut self) -> Result<Option<Frame>>;
}

pub type SourceFactory = Arc<dyn Fn() -> Result<Box<dyn FrameSource>> + Send + Sync>;

/// Тестове джерело: градієнт із рухомою смугою (не потребує macOS).
pub struct SyntheticSource {
    w: u16,
    h: u16,
    tick: u32,
    /// Після стількох кадрів екран «завмирає» (для тестових клієнтів, що чекають тиші); None — рухається завжди.
    max_ticks: Option<u32>,
}

impl SyntheticSource {
    pub fn new(w: u16, h: u16) -> Self {
        Self { w, h, tick: 0, max_ticks: None }
    }

    pub fn limited(mut self, max_ticks: Option<u32>) -> Self {
        self.max_ticks = max_ticks;
        self
    }

    pub fn render(w: u16, h: u16, tick: u32) -> Frame {
        let (wu, hu) = (usize::from(w), usize::from(h));
        let mut buf = vec![0u8; wu * hu * 4];
        let bar = (tick as usize * 8) % wu.max(1);
        for y in 0..hu {
            for x in 0..wu {
                let i = (y * wu + x) * 4;
                let on = x >= bar && x < bar + 40.min(wu);
                buf[i] = if on { 255 } else { (x * 255 / wu.max(1)) as u8 }; // B
                buf[i + 1] = if on { 255 } else { (y * 255 / hu.max(1)) as u8 }; // G
                buf[i + 2] = if on { 255 } else { 64 }; // R
                buf[i + 3] = 255;
            }
        }
        Frame { width: w, height: h, bgra: Bytes::from(buf) }
    }
}

#[async_trait]
impl FrameSource for SyntheticSource {
    fn size(&self) -> (u16, u16) {
        (self.w, self.h)
    }

    async fn next_frame(&mut self) -> Result<Option<Frame>> {
        if self.max_ticks.is_some_and(|m| self.tick >= m) {
            return Ok(None);
        }
        self.tick = self.tick.wrapping_add(1);
        Ok(Some(Self::render(self.w, self.h, self.tick)))
    }
}

pub struct CaptureDisplay {
    factory: SourceFactory,
    size: (u16, u16),
    fps: u32,
    suppressed: Arc<AtomicBool>,
    h264: Option<(SharedGfx, H264Settings)>,
}

impl CaptureDisplay {
    pub fn new(factory: SourceFactory, fps: u32, suppressed: Arc<AtomicBool>) -> Result<Self> {
        let size = factory()?.size();
        Ok(Self { factory, size, fps: fps.clamp(1, 60), suppressed, h264: None })
    }

    /// Увімкнути відправку H.264 через EGFX (якщо клієнт підтримує); інакше — бітмапи.
    pub fn with_h264(mut self, shared: SharedGfx, cfg: H264Settings) -> Self {
        self.h264 = Some((shared, cfg));
        self
    }
}

struct Updates {
    source: Box<dyn FrameSource>,
    interval: tokio::time::Interval,
    suppressed: Arc<AtomicBool>,
    gfx: Option<GfxPath>,
}

#[async_trait]
impl RdpServerDisplayUpdates for Updates {
    async fn next_update(&mut self) -> Result<Option<DisplayUpdate>> {
        loop {
            self.interval.tick().await;
            if self.suppressed.load(Ordering::Relaxed) {
                continue; // клієнт згорнув вікно: не копимо кадри
            }
            let Some(f) = self.source.next_frame().await? else { continue };
            if !f.is_valid() {
                continue;
            }
            if let Some(g) = self.gfx.as_mut() {
                match tokio::task::block_in_place(|| g.submit(&f)) {
                    Ok(Outcome::Handled) => continue,
                    Ok(Outcome::NotAvailable) => {}
                    Err(e) => {
                        tracing::warn!("H.264 вимкнено до кінця сесії: {e:#}");
                        g.disable();
                    }
                }
            }
            let (Some(w), Some(h), Some(stride)) = (NonZeroU16::new(f.width), NonZeroU16::new(f.height), NonZeroUsize::new(usize::from(f.width) * 4)) else {
                continue;
            };
            return Ok(Some(DisplayUpdate::Bitmap(BitmapUpdate { x: 0, y: 0, width: w, height: h, format: PixelFormat::BgrA32, data: f.bgra, stride })));
        }
    }
}

#[async_trait]
impl RdpServerDisplay for CaptureDisplay {
    async fn size(&mut self) -> DesktopSize {
        DesktopSize { width: self.size.0, height: self.size.1 }
    }

    /// Розмір робочого столу завжди дорівнює розміру екрана Mac: клієнт масштабує сам.
    async fn request_initial_size(&mut self, _client: DesktopSize) -> DesktopSize {
        DesktopSize { width: self.size.0, height: self.size.1 }
    }

    async fn updates(&mut self) -> Result<Box<dyn RdpServerDisplayUpdates>> {
        let source = (self.factory)()?;
        let mut interval = tokio::time::interval(Duration::from_millis(1000 / u64::from(self.fps)));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let gfx = self.h264.as_ref().map(|(shared, cfg)| GfxPath::new(shared.clone(), *cfg));
        Ok(Box::new(Updates { source, interval, suppressed: self.suppressed.clone(), gfx }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn synthetic_frames_are_valid_and_change() {
        let a = SyntheticSource::render(64, 32, 1);
        let b = SyntheticSource::render(64, 32, 2);
        assert!(a.is_valid() && b.is_valid());
        assert_ne!(a.bgra, b.bgra);
    }

    #[tokio::test]
    async fn limited_source_goes_static() {
        let mut s = SyntheticSource::new(8, 8).limited(Some(2));
        assert!(s.next_frame().await.unwrap().is_some());
        assert!(s.next_frame().await.unwrap().is_some());
        assert!(s.next_frame().await.unwrap().is_none());
    }

    #[test]
    fn invalid_frames_detected() {
        assert!(!Frame { width: 0, height: 0, bgra: Bytes::new() }.is_valid());
        assert!(!Frame { width: 2, height: 2, bgra: Bytes::from(vec![0; 15]) }.is_valid());
    }

    #[tokio::test(start_paused = true)]
    async fn updates_yield_bitmaps_and_respect_suppression() {
        let suppressed = Arc::new(AtomicBool::new(false));
        let factory: SourceFactory = Arc::new(|| Ok(Box::new(SyntheticSource::new(16, 8)) as Box<dyn FrameSource>));
        let mut d = CaptureDisplay::new(factory, 30, suppressed.clone()).unwrap();
        assert_eq!(d.size().await.width, 16);
        let mut up = d.updates().await.unwrap();
        match up.next_update().await.unwrap() {
            Some(DisplayUpdate::Bitmap(b)) => assert_eq!((b.width.get(), b.height.get()), (16, 8)),
            _ => panic!("очікувався Bitmap"),
        }
        suppressed.store(true, Ordering::Relaxed);
        let r = tokio::time::timeout(Duration::from_secs(1), up.next_update()).await;
        assert!(r.is_err(), "поки клієнт згорнутий, кадрів бути не повинно");
    }
}
