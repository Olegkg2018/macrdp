//! macOS: захоплення екрана (xcap) і ввід (CGEvent). Потребує дозволів у «Системні параметри → Приватність»:
//! «Запис екрана» і «Універсальний доступ» для програми, що запускає macrdp (Термінал / LaunchAgent).
use crate::capture::{FitFn, Frame, FrameSource, SourceFactory};
use crate::input::{Button, InputAction, InputSink};
use crate::scale::Layout;
use anyhow::{anyhow, Result};
use async_trait::async_trait;
use bytes::Bytes;
use core_graphics::event::{CGEvent, CGEventFlags, CGEventTapLocation, CGEventType, CGMouseButton, EventField, ScrollEventUnit};
use core_graphics::event_source::{CGEventSource, CGEventSourceStateID};
use core_graphics::geometry::CGPoint;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Параметри екрана: розмір «робочого столу» в пікселях кадру і скільки точок macOS у одному пікселі кадру.
#[derive(Clone, Copy)]
struct Geometry {
    /// Стіл клієнта й місце екрана Mac у ньому
    layout: Layout,
    /// Розмір знімка екрана в пікселях (для Retina — удвічі більший за кадр)
    src_w: usize,
    src_h: usize,
    origin_x: f64,
    origin_y: f64,
    /// Ширина екрана в точках macOS
    pts_w: f64,
    points_per_px: f64,
}

/// Геометрія спільна для захоплення, вводу й підбору розміру під вікно клієнта (змінюється при підключенні).
type SharedGeo = Arc<Mutex<Geometry>>;

fn geo_of(g: &SharedGeo) -> Geometry {
    *g.lock().unwrap_or_else(|e| e.into_inner())
}

fn primary_monitor() -> Result<xcap::Monitor> {
    let all = xcap::Monitor::all().map_err(|e| anyhow!("не вдалося отримати список екранів: {e}"))?;
    all.iter().find(|m| m.is_primary().unwrap_or(false)).cloned().or_else(|| all.into_iter().next()).ok_or_else(|| anyhow!("екранів не знайдено"))
}

fn probe(max_width: usize) -> Result<Geometry> {
    let m = primary_monitor()?;
    let img = m.capture_image().map_err(|e| anyhow!("захоплення екрана не вдалося (чи видано дозвіл «Запис екрана»?): {e}"))?;
    let (iw, ih) = (img.width(), img.height());
    let (w, h) = crate::scale::target_size(iw as usize, ih as usize, max_width);
    let pts_w = m.width().map_err(|e| anyhow!("{e}"))? as f64;
    Ok(Geometry {
        layout: Layout::exact(w, h),
        src_w: iw as usize,
        src_h: ih as usize,
        origin_x: m.x().unwrap_or(0) as f64,
        origin_y: m.y().unwrap_or(0) as f64,
        pts_w,
        points_per_px: pts_w / w as f64,
    })
}

struct MacSource {
    monitor: xcap::Monitor,
    geo: SharedGeo,
    /// Накопичувачі для рядка статистики: (кадрів, мс на знімок екрана, мс на масштабування, початок вікна)
    stats: (u32, f64, f64, Instant),
}

#[async_trait]
impl FrameSource for MacSource {
    fn size(&self) -> (u16, u16) {
        let l = geo_of(&self.geo).layout;
        (l.canvas_w as u16, l.canvas_h as u16)
    }

    async fn next_frame(&mut self) -> Result<Option<Frame>> {
        let (monitor, geo) = (&self.monitor, geo_of(&self.geo));
        let mut timing = (0.0f64, 0.0f64);
        let frame = tokio::task::block_in_place(|| -> Result<Option<Frame>> {
            let t0 = Instant::now();
            let img = match monitor.capture_image() {
                Ok(i) => i,
                Err(e) => {
                    tracing::debug!("кадр пропущено: {e}");
                    return Ok(None);
                }
            };
            let (iw, ih) = (img.width() as usize, img.height() as usize);
            if (iw, ih) != (geo.src_w, geo.src_h) {
                return Ok(None); // розмір знімка змінився посеред сесії (інша роздільна здатність) — пропускаємо кадр
            }
            let t1 = Instant::now();
            let l = geo.layout;
            let out = l.place(crate::scale::downscale_rgba_to_bgra(img.as_raw(), iw, ih, l.img_w, l.img_h));
            timing = ((t1 - t0).as_secs_f64() * 1000.0, t1.elapsed().as_secs_f64() * 1000.0);
            Ok(Some(Frame { width: l.canvas_w as u16, height: l.canvas_h as u16, bgra: Bytes::from(out) }))
        })?;
        if frame.is_some() {
            let s = &mut self.stats;
            (s.0, s.1, s.2) = (s.0 + 1, s.1 + timing.0, s.2 + timing.1);
            if s.3.elapsed() >= Duration::from_secs(10) {
                let n = f64::from(s.0);
                tracing::info!("з них: знімок екрана macOS {:.1} мс, масштабування {:.1} мс", s.1 / n, s.2 / n);
                self.stats = (0, 0.0, 0.0, Instant::now());
            }
        }
        Ok(frame)
    }
}

struct MacSink {
    geo: SharedGeo,
    pos: CGPoint,
    left_down: bool,
    right_down: bool,
    last_click: Option<(Instant, i64)>,
}

impl MacSink {
    fn source() -> Option<CGEventSource> {
        CGEventSource::new(CGEventSourceStateID::HIDSystemState).ok()
    }

    fn post_mouse(&self, ty: CGEventType, button: CGMouseButton, clicks: Option<i64>) {
        let Some(src) = Self::source() else { return };
        if let Ok(ev) = CGEvent::new_mouse_event(src, ty, self.pos, button) {
            if let Some(c) = clicks {
                ev.set_integer_value_field(EventField::MOUSE_EVENT_CLICK_STATE, c);
            }
            ev.post(CGEventTapLocation::HID);
        }
    }
}

impl InputSink for MacSink {
    fn apply(&mut self, action: InputAction) {
        match action {
            InputAction::MouseMove { x, y } => {
                let g = geo_of(&self.geo);
                let (x, y) = g.layout.to_image(x, y);
                self.pos = CGPoint { x: g.origin_x + x as f64 * g.points_per_px, y: g.origin_y + y as f64 * g.points_per_px };
                let (ty, b) = if self.left_down {
                    (CGEventType::LeftMouseDragged, CGMouseButton::Left)
                } else if self.right_down {
                    (CGEventType::RightMouseDragged, CGMouseButton::Right)
                } else {
                    (CGEventType::MouseMoved, CGMouseButton::Left)
                };
                self.post_mouse(ty, b, None);
            }
            InputAction::MouseButton { button, down } => match button {
                Button::Left => {
                    let clicks = if down {
                        let now = Instant::now();
                        let n = match self.last_click {
                            Some((t, n)) if now.duration_since(t) < Duration::from_millis(450) => n + 1,
                            _ => 1,
                        };
                        self.last_click = Some((now, n));
                        n
                    } else {
                        self.last_click.map(|(_, n)| n).unwrap_or(1)
                    };
                    self.left_down = down;
                    self.post_mouse(if down { CGEventType::LeftMouseDown } else { CGEventType::LeftMouseUp }, CGMouseButton::Left, Some(clicks));
                }
                Button::Right => {
                    self.right_down = down;
                    self.post_mouse(if down { CGEventType::RightMouseDown } else { CGEventType::RightMouseUp }, CGMouseButton::Right, Some(1));
                }
                Button::Middle => self.post_mouse(if down { CGEventType::OtherMouseDown } else { CGEventType::OtherMouseUp }, CGMouseButton::Center, Some(1)),
                Button::Back | Button::Forward => {}
            },
            InputAction::Scroll { dx, dy } => {
                let Some(src) = Self::source() else { return };
                if let Ok(ev) = CGEvent::new_scroll_event(src, ScrollEventUnit::LINE, 2, dy, dx, 0) {
                    ev.post(CGEventTapLocation::HID);
                }
            }
            InputAction::Key { code, down, flags } => {
                let Some(src) = Self::source() else { return };
                if let Ok(ev) = CGEvent::new_keyboard_event(src, code, down) {
                    ev.set_flags(CGEventFlags::from_bits_truncate(flags));
                    ev.post(CGEventTapLocation::HID);
                }
            }
            InputAction::Unicode { ch, down } => {
                let Some(src) = Self::source() else { return };
                if let Ok(ev) = CGEvent::new_keyboard_event(src, 0, down) {
                    ev.set_string_from_utf16_unchecked(&[ch]);
                    ev.post(CGEventTapLocation::HID);
                }
            }
        }
    }
}

pub fn backend(max_width: usize) -> Result<(SourceFactory, Box<dyn InputSink>, FitFn)> {
    let geo = probe(max_width)?;
    tracing::info!("екран: знімок {}×{} → кадр {}×{} ({:.2} точки macOS на піксель кадру)", geo.src_w, geo.src_h, geo.layout.img_w, geo.layout.img_h, geo.points_per_px);
    let shared: SharedGeo = Arc::new(Mutex::new(geo));
    let for_source = shared.clone();
    let factory: SourceFactory = Arc::new(move || Ok(Box::new(MacSource { monitor: primary_monitor()?, geo: for_source.clone(), stats: (0, 0.0, 0.0, Instant::now()) }) as Box<dyn FrameSource>));
    let for_fit = shared.clone();
    let fit: FitFn = Arc::new(move |cw, ch| {
        let mut g = for_fit.lock().unwrap_or_else(|e| e.into_inner());
        let l = Layout::for_client(g.src_w, g.src_h, usize::from(cw), usize::from(ch), max_width);
        g.layout = l;
        g.points_per_px = g.pts_w / l.img_w as f64;
        tracing::info!("екран Mac у вікні клієнта: {}×{}, поля {}×{}", l.img_w, l.img_h, l.off_x, l.off_y);
        (l.canvas_w as u16, l.canvas_h as u16)
    });
    let sink = MacSink { geo: shared, pos: CGPoint { x: geo.origin_x, y: geo.origin_y }, left_down: false, right_down: false, last_click: None };
    Ok((factory, Box::new(sink), fit))
}
