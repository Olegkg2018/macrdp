//! macOS: захоплення екрана (xcap) і ввід (CGEvent). Потребує дозволів у «Системні параметри → Приватність»:
//! «Запис екрана» і «Універсальний доступ» для програми, що запускає macrdp (Термінал / LaunchAgent).
use crate::capture::{Frame, FrameSource, SourceFactory};
use crate::input::{Button, InputAction, InputSink};
use anyhow::{anyhow, Result};
use async_trait::async_trait;
use bytes::Bytes;
use core_graphics::event::{CGEvent, CGEventFlags, CGEventTapLocation, CGEventType, CGMouseButton, EventField, ScrollEventUnit};
use core_graphics::event_source::{CGEventSource, CGEventSourceStateID};
use core_graphics::geometry::CGPoint;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Найбільша ширина кадру: ширші (Retina) екрани проріджуються цілим множником, щоб кодування RDP встигало.
const MAX_WIDTH: u32 = 1920;

/// Параметри екрана: розмір «робочого столу» в пікселях кадру і скільки точок macOS у одному пікселі кадру.
#[derive(Clone, Copy)]
struct Geometry {
    width: u16,
    height: u16,
    factor: usize,
    origin_x: f64,
    origin_y: f64,
    points_per_px: f64,
}

fn primary_monitor() -> Result<xcap::Monitor> {
    let all = xcap::Monitor::all().map_err(|e| anyhow!("не вдалося отримати список екранів: {e}"))?;
    all.iter().find(|m| m.is_primary().unwrap_or(false)).cloned().or_else(|| all.into_iter().next()).ok_or_else(|| anyhow!("екранів не знайдено"))
}

fn probe() -> Result<Geometry> {
    let m = primary_monitor()?;
    let img = m.capture_image().map_err(|e| anyhow!("захоплення екрана не вдалося (чи видано дозвіл «Запис екрана»?): {e}"))?;
    let (iw, ih) = (img.width(), img.height());
    let factor = (iw as usize).div_ceil(MAX_WIDTH as usize).max(1);
    let (w, h) = ((iw as usize / factor) as u16, (ih as usize / factor) as u16);
    let pts_w = m.width().map_err(|e| anyhow!("{e}"))? as f64;
    Ok(Geometry {
        width: w,
        height: h,
        factor,
        origin_x: m.x().unwrap_or(0) as f64,
        origin_y: m.y().unwrap_or(0) as f64,
        points_per_px: pts_w / f64::from(w),
    })
}

struct MacSource {
    monitor: xcap::Monitor,
    geo: Geometry,
}

#[async_trait]
impl FrameSource for MacSource {
    fn size(&self) -> (u16, u16) {
        (self.geo.width, self.geo.height)
    }

    async fn next_frame(&mut self) -> Result<Option<Frame>> {
        let (monitor, geo) = (&self.monitor, self.geo);
        let frame = tokio::task::block_in_place(|| -> Result<Option<Frame>> {
            let img = match monitor.capture_image() {
                Ok(i) => i,
                Err(e) => {
                    tracing::debug!("кадр пропущено: {e}");
                    return Ok(None);
                }
            };
            let (iw, ih) = (img.width() as usize, img.height() as usize);
            let (w, h, f) = (usize::from(geo.width), usize::from(geo.height), geo.factor);
            if iw < w * f || ih < h * f {
                return Ok(None); // розмір змінився посеред сесії (інша роздільна здатність) — пропускаємо кадр
            }
            let src = img.as_raw();
            let mut out = vec![0u8; w * h * 4];
            for y in 0..h {
                for x in 0..w {
                    let s = ((y * f) * iw + x * f) * 4;
                    let d = (y * w + x) * 4;
                    out[d] = src[s + 2]; // B
                    out[d + 1] = src[s + 1]; // G
                    out[d + 2] = src[s]; // R
                    out[d + 3] = 255;
                }
            }
            Ok(Some(Frame { width: geo.width, height: geo.height, bgra: Bytes::from(out) }))
        })?;
        Ok(frame)
    }
}

struct MacSink {
    geo: Geometry,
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
                self.pos = CGPoint { x: self.geo.origin_x + f64::from(x) * self.geo.points_per_px, y: self.geo.origin_y + f64::from(y) * self.geo.points_per_px };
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

pub fn backend() -> Result<(SourceFactory, Box<dyn InputSink>)> {
    let geo = probe()?;
    tracing::info!("екран: {}×{} (множник проріджування {}, {:.2} точки на піксель)", geo.width, geo.height, geo.factor, geo.points_per_px);
    let factory: SourceFactory = Arc::new(move || Ok(Box::new(MacSource { monitor: primary_monitor()?, geo }) as Box<dyn FrameSource>));
    let sink = MacSink { geo, pos: CGPoint { x: geo.origin_x, y: geo.origin_y }, left_down: false, right_down: false, last_click: None };
    Ok((factory, Box::new(sink)))
}
