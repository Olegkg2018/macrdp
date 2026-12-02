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

/// Підбирає розмір робочого столу під вікно клієнта: (ширина, висота клієнта) → (ширина, висота кадру).
pub type FitFn = Arc<dyn Fn(u16, u16) -> (u16, u16) + Send + Sync>;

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
    fit: Option<FitFn>,
}

impl CaptureDisplay {
    pub fn new(factory: SourceFactory, fps: u32, suppressed: Arc<AtomicBool>) -> Result<Self> {
        let size = factory()?.size();
        Ok(Self { factory, size, fps: fps.clamp(1, 60), suppressed, h264: None, fit: None })
    }

    /// Підганяти розмір кадру під вікно клієнта (інакше завжди розмір екрана Mac, і клієнт з іншими пропорціями бачить прокрутку).
    pub fn with_fit(mut self, fit: FitFn) -> Self {
        self.fit = Some(fit);
        self
    }

    /// Увімкнути відправку H.264 через EGFX (якщо клієнт підтримує); інакше — бітмапи.
    pub fn with_h264(mut self, shared: SharedGfx, cfg: H264Settings) -> Self {
        self.h264 = Some((shared, cfg));
        self
    }
}

/// Захоплення працює у власній задачі зі своєю частотою й завжди лишає «найсвіжіший» кадр; кодування бере його, коли звільниться.
/// Так сумарний час кадру — це max(захоплення, кодування), а не їх сума, а запізнілі кадри просто пропускаються.
struct Updates {
    rx: tokio::sync::watch::Receiver<Option<Frame>>,
    task: tokio::task::JoinHandle<()>,
    gfx: Option<GfxPath>,
}

impl Drop for Updates {
    fn drop(&mut self) {
        self.task.abort();
    }
}

const CAPTURE_STATS_EVERY: Duration = Duration::from_secs(10);

async fn capture_loop(mut source: Box<dyn FrameSource>, mut interval: tokio::time::Interval, suppressed: Arc<AtomicBool>, tx: tokio::sync::watch::Sender<Option<Frame>>) {
    let (mut since, mut n, mut sum_ms, mut max_ms) = (std::time::Instant::now(), 0u32, 0.0f64, 0.0f64);
    loop {
        interval.tick().await;
        if suppressed.load(Ordering::Relaxed) {
            continue; // клієнт згорнув вікно: не захоплюємо
        }
        let t0 = std::time::Instant::now();
        match source.next_frame().await {
            Ok(Some(f)) if f.is_valid() => {
                let ms = t0.elapsed().as_secs_f64() * 1000.0;
                (n, sum_ms, max_ms) = (n + 1, sum_ms + ms, max_ms.max(ms));
                if tx.send(Some(f)).is_err() {
                    return; // споживача немає — сесія завершена
                }
            }
            Ok(_) => {}
            Err(e) => {
                tracing::error!("захоплення екрана зупинилось: {e:#}");
                return; // tx закривається, споживач завершить сесію з помилкою
            }
        }
        if since.elapsed() >= CAPTURE_STATS_EVERY {
            if n > 0 {
                tracing::info!("захоплення і масштабування: {:.1} кадр/с, {:.1} мс на кадр (макс {:.0})", f64::from(n) / since.elapsed().as_secs_f64(), sum_ms / f64::from(n), max_ms);
            }
            (since, n, sum_ms, max_ms) = (std::time::Instant::now(), 0, 0.0, 0.0);
        }
    }
}

#[async_trait]
impl RdpServerDisplayUpdates for Updates {
    async fn next_update(&mut self) -> Result<Option<DisplayUpdate>> {
        loop {
            if self.rx.changed().await.is_err() {
                return Err(anyhow::anyhow!("джерело кадрів зупинилось"));
            }
            let Some(f) = self.rx.borrow_and_update().clone() else { continue };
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

    /// Розмір робочого столу: екран Mac, вписаний у вікно клієнта (якщо задано `with_fit`), інакше розмір екрана.
    async fn request_initial_size(&mut self, client: DesktopSize) -> DesktopSize {
        if let Some(fit) = &self.fit {
            self.size = fit(client.width, client.height);
            tracing::info!("вікно клієнта {}×{} → розмір кадру {}×{}", client.width, client.height, self.size.0, self.size.1);
        }
        DesktopSize { width: self.size.0, height: self.size.1 }
    }

    async fn updates(&mut self) -> Result<Box<dyn RdpServerDisplayUpdates>> {
        let source = (self.factory)()?;
        let mut interval = tokio::time::interval(Duration::from_millis(1000 / u64::from(self.fps)));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let gfx = self.h264.as_ref().map(|(shared, cfg)| GfxPath::new(shared.clone(), *cfg));
        let (tx, rx) = tokio::sync::watch::channel(None);
        let task = tokio::spawn(capture_loop(source, interval, self.suppressed.clone(), tx));
        Ok(Box::new(Updates { rx, task, gfx }))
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

    struct Counting {
        n: Arc<std::sync::atomic::AtomicUsize>,
        fail_after: Option<usize>,
    }

    #[async_trait]
    impl FrameSource for Counting {
        fn size(&self) -> (u16, u16) {
            (2, 2)
        }

        async fn next_frame(&mut self) -> Result<Option<Frame>> {
            let k = self.n.fetch_add(1, Ordering::SeqCst) + 1;
            if self.fail_after.is_some_and(|m| k > m) {
                anyhow::bail!("тестова помилка захоплення");
            }
            let mut v = vec![0u8; 16];
            v[0] = k.min(255) as u8;
            Ok(Some(Frame { width: 2, height: 2, bgra: Bytes::from(v) }))
        }
    }

    fn counting_display(n: Arc<std::sync::atomic::AtomicUsize>, fail_after: Option<usize>) -> CaptureDisplay {
        let factory: SourceFactory = Arc::new(move || Ok(Box::new(Counting { n: n.clone(), fail_after: None.or(fail_after) }) as Box<dyn FrameSource>));
        CaptureDisplay::new(factory, 30, Arc::new(AtomicBool::new(false))).unwrap()
    }

    #[tokio::test]
    async fn desktop_size_follows_client_window_when_fit_is_set() {
        let factory: SourceFactory = Arc::new(|| Ok(Box::new(SyntheticSource::new(64, 40)) as Box<dyn FrameSource>));
        let mut d = CaptureDisplay::new(factory.clone(), 30, Arc::new(AtomicBool::new(false))).unwrap();
        let r = d.request_initial_size(DesktopSize { width: 1920, height: 1080 }).await;
        assert_eq!((r.width, r.height), (64, 40), "без fit розмір екрана не змінюється");
        let fit: FitFn = Arc::new(|cw, ch| (cw / 2, ch / 2));
        let mut d = CaptureDisplay::new(factory, 30, Arc::new(AtomicBool::new(false))).unwrap().with_fit(fit);
        let r = d.request_initial_size(DesktopSize { width: 1920, height: 1080 }).await;
        assert_eq!((r.width, r.height), (960, 540));
        assert_eq!((d.size().await.width, d.size().await.height), (960, 540), "size() узгоджений з request_initial_size");
    }

    #[tokio::test(start_paused = true)]
    async fn slow_consumer_gets_the_latest_frame_not_a_backlog() {
        let n = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut d = counting_display(n.clone(), None);
        let mut up = d.updates().await.unwrap();
        tokio::time::sleep(Duration::from_secs(1)).await; // «кодувальник» зайнятий, захоплення йде далі
        match up.next_update().await.unwrap() {
            Some(DisplayUpdate::Bitmap(b)) => assert!(b.data[0] > 10, "має прийти свіжий кадр, а не перший: {}", b.data[0]),
            _ => panic!("очікувався Bitmap"),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn capture_failure_ends_the_session_with_error() {
        let n = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut d = counting_display(n, Some(2));
        let mut up = d.updates().await.unwrap();
        let mut res = Ok(());
        for _ in 0..10 {
            if let Err(e) = up.next_update().await {
                res = Err(e);
                break;
            }
        }
        assert!(res.is_err(), "помилка захоплення має завершити сесію, а не зависнути");
    }

    #[tokio::test(start_paused = true)]
    async fn dropping_updates_stops_capture() {
        let n = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut d = counting_display(n.clone(), None);
        let up = d.updates().await.unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        drop(up);
        tokio::task::yield_now().await;
        let after_drop = n.load(Ordering::SeqCst);
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert_eq!(n.load(Ordering::SeqCst), after_drop, "після завершення сесії захоплення не триває");
    }
}
