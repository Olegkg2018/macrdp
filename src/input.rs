//! Ввід: події RDP (скан-коди PC set-1, координати у пікселях робочого столу) → абстрактні дії для Mac.
//! Чиста логіка без залежностей від macOS — тестується скрізь; виконує дії `InputSink` (див. `mac.rs`).
use ironrdp_server::{KeyboardEvent, MouseEvent, RdpServerInputHandler};
use std::collections::HashSet;
use std::sync::{Arc, Mutex};

/// Прапорці модифікаторів у значеннях `CGEventFlags`.
pub const FLAG_SHIFT: u64 = 0x0002_0000;
pub const FLAG_CONTROL: u64 = 0x0004_0000;
pub const FLAG_OPTION: u64 = 0x0008_0000;
pub const FLAG_COMMAND: u64 = 0x0010_0000;
pub const FLAG_CAPS: u64 = 0x0001_0000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Button {
    Left,
    Right,
    Middle,
    Back,
    Forward,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputAction {
    /// Позиція вказівника в пікселях робочого столу (як у кадрі, що бачить клієнт).
    MouseMove { x: u16, y: u16 },
    MouseButton { button: Button, down: bool },
    /// Прокрутка в «рядках»: додатне — вгору/вліво.
    Scroll { dx: i32, dy: i32 },
    /// Віртуальний код клавіші macOS (`CGKeyCode`) і стан модифікаторів після події.
    Key { code: u16, down: bool, flags: u64 },
    Unicode { ch: u16, down: bool },
}

pub trait InputSink: Send {
    fn apply(&mut self, action: InputAction);
}

/// Скан-код PC (set-1) → `CGKeyCode` macOS. `extended` — префікс E0.
pub fn mac_keycode(code: u8, extended: bool) -> Option<u16> {
    let k = if extended {
        match code {
            0x1c => 76,  // Enter цифрової клавіатури
            0x1d => 62,  // правий Ctrl
            0x35 => 75,  // / цифрової
            0x38 => 61,  // правий Alt → Option
            0x47 => 115, // Home
            0x48 => 126, // ↑
            0x49 => 116, // PgUp
            0x4b => 123, // ←
            0x4d => 124, // →
            0x4f => 119, // End
            0x50 => 125, // ↓
            0x51 => 121, // PgDn
            0x53 => 117, // Delete (вперед)
            0x5b => 55,  // лівий Win → Command
            0x5c => 54,  // правий Win → Command
            _ => return None,
        }
    } else {
        match code {
            0x01 => 53, 0x02 => 18, 0x03 => 19, 0x04 => 20, 0x05 => 21, 0x06 => 23, 0x07 => 22, 0x08 => 26, 0x09 => 28, 0x0a => 25, 0x0b => 29,
            0x0c => 27, 0x0d => 24, 0x0e => 51, 0x0f => 48,
            0x10 => 12, 0x11 => 13, 0x12 => 14, 0x13 => 15, 0x14 => 17, 0x15 => 16, 0x16 => 32, 0x17 => 34, 0x18 => 31, 0x19 => 35,
            0x1a => 33, 0x1b => 30, 0x1c => 36, 0x1d => 59,
            0x1e => 0, 0x1f => 1, 0x20 => 2, 0x21 => 3, 0x22 => 5, 0x23 => 4, 0x24 => 38, 0x25 => 40, 0x26 => 37, 0x27 => 41, 0x28 => 39, 0x29 => 50,
            0x2a => 56, 0x2b => 42,
            0x2c => 6, 0x2d => 7, 0x2e => 8, 0x2f => 9, 0x30 => 11, 0x31 => 45, 0x32 => 46, 0x33 => 43, 0x34 => 47, 0x35 => 44, 0x36 => 60,
            0x37 => 67, 0x38 => 58, 0x39 => 49, 0x3a => 57,
            0x3b => 122, 0x3c => 120, 0x3d => 99, 0x3e => 118, 0x3f => 96, 0x40 => 97, 0x41 => 98, 0x42 => 100, 0x43 => 101, 0x44 => 109,
            0x47 => 89, 0x48 => 91, 0x49 => 92, 0x4a => 78, 0x4b => 86, 0x4c => 87, 0x4d => 88, 0x4e => 69, 0x4f => 83, 0x50 => 84, 0x51 => 85,
            0x52 => 82, 0x53 => 65,
            0x57 => 103, 0x58 => 111,
            _ => return None,
        }
    };
    Some(k)
}

fn modifier_flag(mac: u16) -> Option<u64> {
    match mac {
        56 | 60 => Some(FLAG_SHIFT),
        59 | 62 => Some(FLAG_CONTROL),
        58 | 61 => Some(FLAG_OPTION),
        54 | 55 => Some(FLAG_COMMAND),
        _ => None,
    }
}

/// Перекладач подій; пам'ятає, які модифікатори затиснуті.
#[derive(Default)]
pub struct Translator {
    held_mods: HashSet<u16>,
    caps: bool,
}

impl Translator {
    fn flags(&self) -> u64 {
        let mut f = self.held_mods.iter().filter_map(|k| modifier_flag(*k)).fold(0, |a, b| a | b);
        if self.caps {
            f |= FLAG_CAPS;
        }
        f
    }

    fn key(&mut self, code: u8, extended: bool, down: bool) -> Option<InputAction> {
        let mac = mac_keycode(code, extended)?;
        if modifier_flag(mac).is_some() {
            if down { self.held_mods.insert(mac); } else { self.held_mods.remove(&mac); }
        }
        if mac == 57 && down {
            self.caps = !self.caps;
        }
        Some(InputAction::Key { code: mac, down, flags: self.flags() })
    }

    pub fn keyboard(&mut self, ev: &KeyboardEvent) -> Vec<InputAction> {
        match ev {
            KeyboardEvent::Pressed { code, extended } => self.key(*code, *extended, true).into_iter().collect(),
            KeyboardEvent::Released { code, extended } => self.key(*code, *extended, false).into_iter().collect(),
            KeyboardEvent::UnicodePressed(ch) => vec![InputAction::Unicode { ch: *ch, down: true }],
            KeyboardEvent::UnicodeReleased(ch) => vec![InputAction::Unicode { ch: *ch, down: false }],
            KeyboardEvent::Synchronize(_) => vec![],
        }
    }

    pub fn mouse(&mut self, ev: &MouseEvent) -> Vec<InputAction> {
        use Button::*;
        let b = |button, down| vec![InputAction::MouseButton { button, down }];
        match ev {
            MouseEvent::Move { x, y } => vec![InputAction::MouseMove { x: *x, y: *y }],
            MouseEvent::LeftPressed => b(Left, true),
            MouseEvent::LeftReleased => b(Left, false),
            MouseEvent::RightPressed => b(Right, true),
            MouseEvent::RightReleased => b(Right, false),
            MouseEvent::MiddlePressed => b(Middle, true),
            MouseEvent::MiddleReleased => b(Middle, false),
            MouseEvent::Button4Pressed => b(Back, true),
            MouseEvent::Button4Released => b(Back, false),
            MouseEvent::Button5Pressed => b(Forward, true),
            MouseEvent::Button5Released => b(Forward, false),
            // 120 одиниць = один «клік» колеса; мінімум один рядок
            MouseEvent::VerticalScroll { value } => vec![InputAction::Scroll { dx: 0, dy: wheel_lines(i32::from(*value)) }],
            MouseEvent::Scroll { x, y } => vec![InputAction::Scroll { dx: wheel_lines(*x), dy: wheel_lines(*y) }],
            MouseEvent::RelMove { .. } => vec![],
        }
    }

    /// Відпустити все затиснуте (при відключенні клієнта), щоб Mac не лишився з «залипшим» Shift/Cmd.
    pub fn release_all(&mut self) -> Vec<InputAction> {
        let held: Vec<u16> = self.held_mods.drain().collect();
        held.into_iter().map(|code| InputAction::Key { code, down: false, flags: 0 }).collect()
    }
}

fn wheel_lines(v: i32) -> i32 {
    if v == 0 {
        return 0;
    }
    (v.unsigned_abs().min(i32::MAX as u32) as i32 / 120).clamp(1, 20) * v.signum()
}

/// Адаптер для `ironrdp-server`: передає події в `InputSink` (захищений м'ютексом, бо сервер викликає його з різних задач).
#[derive(Clone)]
pub struct RdpInput {
    inner: Arc<Mutex<(Translator, Box<dyn InputSink>)>>,
}

impl RdpInput {
    pub fn new(sink: Box<dyn InputSink>) -> Self {
        Self { inner: Arc::new(Mutex::new((Translator::default(), sink))) }
    }

    pub fn release_all(&self) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let (t, sink) = &mut *g;
        for a in t.release_all() {
            sink.apply(a);
        }
    }
}

impl RdpServerInputHandler for RdpInput {
    fn keyboard(&mut self, event: KeyboardEvent) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let (t, sink) = &mut *g;
        for a in t.keyboard(&event) {
            sink.apply(a);
        }
    }

    fn mouse(&mut self, event: MouseEvent) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let (t, sink) = &mut *g;
        for a in t.mouse(&event) {
            sink.apply(a);
        }
    }
}

/// Заглушка для тестів і режиму `--synthetic`: накопичує дії.
#[derive(Clone, Default)]
pub struct RecordingSink(pub Arc<Mutex<Vec<InputAction>>>);

impl InputSink for RecordingSink {
    fn apply(&mut self, action: InputAction) {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).push(action);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(t: &mut Translator, code: u8, ext: bool, down: bool) -> InputAction {
        let ev = if down { KeyboardEvent::Pressed { code, extended: ext } } else { KeyboardEvent::Released { code, extended: ext } };
        t.keyboard(&ev).pop().unwrap()
    }

    #[test]
    fn letters_digits_and_arrows_map_to_mac_codes() {
        assert_eq!(mac_keycode(0x1e, false), Some(0)); // A
        assert_eq!(mac_keycode(0x2c, false), Some(6)); // Z
        assert_eq!(mac_keycode(0x02, false), Some(18)); // 1
        assert_eq!(mac_keycode(0x39, false), Some(49)); // пробіл
        assert_eq!(mac_keycode(0x48, true), Some(126)); // ↑ (E0)
        assert_eq!(mac_keycode(0x48, false), Some(91)); // 8 цифрової (без E0)
        assert_eq!(mac_keycode(0x5b, true), Some(55)); // Win → Cmd
        assert_eq!(mac_keycode(0xff, false), None);
    }

    #[test]
    fn mapping_has_no_duplicate_targets_for_plain_keys() {
        let mut seen = std::collections::HashMap::new();
        for code in 0u8..=0x7f {
            if let Some(m) = mac_keycode(code, false) {
                if let Some(prev) = seen.insert(m, code) {
                    panic!("коди {prev:#x} і {code:#x} дають однаковий mac-код {m}");
                }
            }
        }
    }

    #[test]
    fn shift_flag_is_set_while_held_and_cleared_after() {
        let mut t = Translator::default();
        assert_eq!(key(&mut t, 0x2a, false, true), InputAction::Key { code: 56, down: true, flags: FLAG_SHIFT });
        assert_eq!(key(&mut t, 0x1e, false, true), InputAction::Key { code: 0, down: true, flags: FLAG_SHIFT });
        key(&mut t, 0x1e, false, false);
        assert_eq!(key(&mut t, 0x2a, false, false), InputAction::Key { code: 56, down: false, flags: 0 });
    }

    #[test]
    fn ctrl_c_keeps_control_flag() {
        let mut t = Translator::default();
        key(&mut t, 0x1d, false, true);
        assert_eq!(key(&mut t, 0x2e, false, true), InputAction::Key { code: 8, down: true, flags: FLAG_CONTROL });
    }

    #[test]
    fn release_all_frees_stuck_modifiers() {
        let mut t = Translator::default();
        key(&mut t, 0x2a, false, true);
        key(&mut t, 0x5b, true, true);
        let rel = t.release_all();
        assert_eq!(rel.len(), 2);
        assert!(rel.iter().all(|a| matches!(a, InputAction::Key { down: false, .. })));
        assert_eq!(key(&mut t, 0x1e, false, true), InputAction::Key { code: 0, down: true, flags: 0 });
    }

    #[test]
    fn unknown_keys_are_ignored_not_panicking() {
        let mut t = Translator::default();
        assert!(t.keyboard(&KeyboardEvent::Pressed { code: 0xee, extended: true }).is_empty());
    }

    #[test]
    fn mouse_buttons_move_and_wheel() {
        let mut t = Translator::default();
        assert_eq!(t.mouse(&MouseEvent::Move { x: 10, y: 20 }), vec![InputAction::MouseMove { x: 10, y: 20 }]);
        assert_eq!(t.mouse(&MouseEvent::LeftPressed), vec![InputAction::MouseButton { button: Button::Left, down: true }]);
        assert_eq!(t.mouse(&MouseEvent::RightReleased), vec![InputAction::MouseButton { button: Button::Right, down: false }]);
        assert_eq!(t.mouse(&MouseEvent::VerticalScroll { value: 120 }), vec![InputAction::Scroll { dx: 0, dy: 1 }]);
        assert_eq!(t.mouse(&MouseEvent::VerticalScroll { value: -240 }), vec![InputAction::Scroll { dx: 0, dy: -2 }]);
        assert_eq!(t.mouse(&MouseEvent::VerticalScroll { value: 30 }), vec![InputAction::Scroll { dx: 0, dy: 1 }]);
        assert!(t.mouse(&MouseEvent::RelMove { x: 5, y: 5 }).is_empty());
    }

    #[test]
    fn huge_wheel_values_are_clamped() {
        assert_eq!(wheel_lines(i32::MAX), 20);
        assert_eq!(wheel_lines(i32::MIN + 1), -20);
        assert_eq!(wheel_lines(0), 0);
    }

    #[test]
    fn rdp_input_forwards_to_sink() {
        let rec = RecordingSink::default();
        let mut inp = RdpInput::new(Box::new(rec.clone()));
        inp.keyboard(KeyboardEvent::Pressed { code: 0x1e, extended: false });
        inp.mouse(MouseEvent::Move { x: 1, y: 2 });
        let got = rec.0.lock().unwrap().clone();
        assert_eq!(got, vec![InputAction::Key { code: 0, down: true, flags: 0 }, InputAction::MouseMove { x: 1, y: 2 }]);
    }
}
