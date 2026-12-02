//! Буфер обміну (CLIPRDR): лише текст (CF_UNICODETEXT) в обидва боки. Файли й зображення не передаються.
//! Windows → Mac: клієнт повідомляє про копіювання, ми просимо текст і кладемо його в буфер Mac.
//! Mac → Windows: раз на 400 мс перевіряємо текст у буфері Mac і при зміні повідомляємо клієнта.
use ironrdp_cliprdr::backend::{CliprdrBackend, CliprdrBackendFactory, ClipboardMessage};
use ironrdp_cliprdr::pdu::{
    ClipboardFormat, ClipboardFormatId, ClipboardGeneralCapabilityFlags, FileContentsRequest, FileContentsResponse, FormatDataRequest, FormatDataResponse,
    LockDataId,
};
use ironrdp_server::tokio::sync::mpsc::UnboundedSender;
use ironrdp_server::{CliprdrServerFactory, ServerEvent, ServerEventSender};
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Максимальний розмір тексту, що передається (байтів UTF-8). Більше — ігнорується, а не обрізається.
pub const MAX_TEXT_BYTES: usize = 1 << 20;
pub const POLL_INTERVAL: Duration = Duration::from_millis(400);

/// Доступ до системного буфера обміну (текст).
pub trait ClipboardPort: Send + Sync + 'static {
    fn get_text(&self) -> Option<String>;
    fn set_text(&self, text: &str) -> bool;
}

/// Справжній буфер обміну системи (macOS NSPasteboard через arboard). Без графічної сесії просто повертає None.
pub struct SystemClipboard;

impl ClipboardPort for SystemClipboard {
    fn get_text(&self) -> Option<String> {
        arboard::Clipboard::new().ok()?.get_text().ok()
    }

    fn set_text(&self, text: &str) -> bool {
        arboard::Clipboard::new().and_then(|mut c| c.set_text(text.to_owned())).is_ok()
    }
}

/// Буфер у пам'яті (тести й `--synthetic`).
#[derive(Default)]
pub struct MemClipboard(Mutex<Option<String>>);

impl ClipboardPort for MemClipboard {
    fn get_text(&self) -> Option<String> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn set_text(&self, text: &str) -> bool {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = Some(text.to_owned());
        true
    }
}

fn hash_of(s: &str) -> u64 {
    let mut h = DefaultHasher::new();
    s.hash(&mut h);
    h.finish()
}

/// Windows чекає CRLF, Mac використовує LF.
pub fn to_windows_newlines(s: &str) -> String {
    s.replace("\r\n", "\n").replace('\n', "\r\n")
}

pub fn to_mac_newlines(s: &str) -> String {
    s.replace("\r\n", "\n")
}

type SharedSender = Arc<Mutex<Option<UnboundedSender<ServerEvent>>>>;

pub struct ClipFactory {
    port: Arc<dyn ClipboardPort>,
    sender: SharedSender,
    poll: Duration,
}

impl ClipFactory {
    pub fn new(port: Arc<dyn ClipboardPort>) -> Self {
        Self { port, sender: Arc::default(), poll: POLL_INTERVAL }
    }

    #[cfg(test)]
    fn with_poll(mut self, poll: Duration) -> Self {
        self.poll = poll;
        self
    }
}

impl ServerEventSender for ClipFactory {
    fn set_sender(&mut self, sender: UnboundedSender<ServerEvent>) {
        *self.sender.lock().unwrap_or_else(|e| e.into_inner()) = Some(sender);
    }
}

impl CliprdrBackendFactory for ClipFactory {
    fn build_cliprdr_backend(&self) -> Box<dyn CliprdrBackend> {
        Box::new(ClipBackend {
            port: self.port.clone(),
            sender: self.sender.clone(),
            poll: self.poll,
            last: Arc::default(),
            stop: Arc::new(AtomicBool::new(false)),
            started: false,
            tmp: std::env::temp_dir().to_string_lossy().into_owned(),
        })
    }
}

impl CliprdrServerFactory for ClipFactory {}

pub struct ClipBackend {
    port: Arc<dyn ClipboardPort>,
    sender: SharedSender,
    poll: Duration,
    /// Хеш останнього тексту, про який ми вже знаємо (щоб не відправляти його назад — «ехо»).
    last: Arc<Mutex<Option<u64>>>,
    stop: Arc<AtomicBool>,
    started: bool,
    tmp: String,
}

impl std::fmt::Debug for ClipBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClipBackend").finish_non_exhaustive() // вміст буфера в журнал не потрапляє
    }
}

ironrdp_core::impl_as_any!(ClipBackend);

impl Drop for ClipBackend {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

fn send(sender: &SharedSender, msg: ClipboardMessage) {
    if let Some(s) = sender.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
        let _ = s.send(ServerEvent::Clipboard(msg));
    }
}

fn text_formats() -> Vec<ClipboardFormat> {
    vec![ClipboardFormat::new(ClipboardFormatId::CF_UNICODETEXT)]
}

impl CliprdrBackend for ClipBackend {
    fn temporary_directory(&self) -> &str {
        &self.tmp
    }

    fn client_capabilities(&self) -> ClipboardGeneralCapabilityFlags {
        ClipboardGeneralCapabilityFlags::USE_LONG_FORMAT_NAMES
    }

    fn on_ready(&mut self) {
        if self.started {
            return;
        }
        self.started = true;
        tracing::info!("буфер обміну: канал готовий (текст, до 1 МБ)");
        let (port, sender, last, stop, poll) = (self.port.clone(), self.sender.clone(), self.last.clone(), self.stop.clone(), self.poll);
        std::thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                std::thread::sleep(poll);
                let Some(text) = port.get_text() else { continue };
                if text.is_empty() || text.len() > MAX_TEXT_BYTES {
                    continue;
                }
                let h = hash_of(&text);
                let mut l = last.lock().unwrap_or_else(|e| e.into_inner());
                if *l != Some(h) {
                    *l = Some(h);
                    drop(l);
                    tracing::info!("буфер обміну: на Mac новий текст ({} байт) — повідомляю Windows", text.len());
                    send(&sender, ClipboardMessage::SendInitiateCopy(text_formats()));
                }
            }
        });
    }

    fn on_request_format_list(&mut self) {
        let text = self.port.get_text().filter(|t| !t.is_empty() && t.len() <= MAX_TEXT_BYTES);
        let formats = match text {
            Some(t) => {
                *self.last.lock().unwrap_or_else(|e| e.into_inner()) = Some(hash_of(&t));
                text_formats()
            }
            None => Vec::new(),
        };
        send(&self.sender, ClipboardMessage::SendInitiateCopy(formats));
    }

    fn on_process_negotiated_capabilities(&mut self, _capabilities: ClipboardGeneralCapabilityFlags) {}

    fn on_remote_copy(&mut self, available_formats: &[ClipboardFormat]) {
        let ids: Vec<u32> = available_formats.iter().map(|f| f.id.0).collect();
        if available_formats.iter().any(|f| f.id == ClipboardFormatId::CF_UNICODETEXT) {
            tracing::info!("буфер обміну: Windows скопіював текст (формати {ids:?}) — запитую");
            send(&self.sender, ClipboardMessage::SendInitiatePaste(ClipboardFormatId::CF_UNICODETEXT));
        } else {
            tracing::info!("буфер обміну: Windows скопіював не текст (формати {ids:?}) — ігнорую (передається лише текст)");
        }
    }

    fn on_format_data_request(&mut self, request: FormatDataRequest) {
        tracing::info!("буфер обміну: Windows просить дані (формат {})", request.format.0);
        let reply = match (request.format == ClipboardFormatId::CF_UNICODETEXT, self.port.get_text()) {
            (true, Some(t)) if t.len() <= MAX_TEXT_BYTES => FormatDataResponse::new_unicode_string(&to_windows_newlines(&t)),
            _ => FormatDataResponse::new_error(),
        };
        send(&self.sender, ClipboardMessage::SendFormatData(reply));
    }

    fn on_format_data_response(&mut self, response: FormatDataResponse<'_>) {
        // UTF-16 + завершувальний нуль: не більше ~2 байтів на кожен байт ліміту
        if response.is_error() || response.data().len() > MAX_TEXT_BYTES * 2 + 2 {
            tracing::warn!("буфер обміну: відповідь Windows відхилено (помилка або завеликий розмір: {} байт)", response.data().len());
            return;
        }
        let Ok(text) = response.to_unicode_string() else {
            tracing::warn!("буфер обміну: не вдалося розібрати текст від Windows");
            return;
        };
        let text = to_mac_newlines(text.trim_end_matches('\0'));
        if text.is_empty() || text.len() > MAX_TEXT_BYTES {
            return;
        }
        // спершу запам'ятовуємо, щоб опитування не відправило цей самий текст назад
        *self.last.lock().unwrap_or_else(|e| e.into_inner()) = Some(hash_of(&text));
        if self.port.set_text(&text) {
            tracing::info!("буфер обміну: текст з Windows ({} байт) записано в буфер Mac", text.len());
        } else {
            tracing::warn!("не вдалося записати текст у буфер обміну Mac");
        }
    }

    fn on_file_contents_request(&mut self, _request: FileContentsRequest) {}

    fn on_file_contents_response(&mut self, _response: FileContentsResponse<'_>) {}

    fn on_lock(&mut self, _data_id: LockDataId) {}

    fn on_unlock(&mut self, _data_id: LockDataId) {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use ironrdp_server::tokio::sync::mpsc::{self, UnboundedReceiver};

    fn setup() -> (Arc<MemClipboard>, Box<dyn CliprdrBackend>, UnboundedReceiver<ServerEvent>) {
        let mem = Arc::new(MemClipboard::default());
        let mut f = ClipFactory::new(mem.clone()).with_poll(Duration::from_millis(20));
        let (tx, rx) = mpsc::unbounded_channel();
        f.set_sender(tx);
        (mem, f.build_cliprdr_backend(), rx)
    }

    fn next(rx: &mut UnboundedReceiver<ServerEvent>) -> Option<ClipboardMessage> {
        match rx.try_recv() {
            Ok(ServerEvent::Clipboard(m)) => Some(m),
            _ => None,
        }
    }

    fn wait_msg(rx: &mut UnboundedReceiver<ServerEvent>) -> Option<ClipboardMessage> {
        for _ in 0..100 {
            if let Some(m) = next(rx) {
                return Some(m);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        None
    }

    #[test]
    fn newline_conversion_both_ways() {
        assert_eq!(to_windows_newlines("a\nb\r\nc"), "a\r\nb\r\nc");
        assert_eq!(to_mac_newlines("a\r\nb\nc"), "a\nb\nc");
    }

    #[test]
    fn mac_copy_is_announced_to_windows_once() {
        let (mem, mut b, mut rx) = setup();
        b.on_ready();
        mem.set_text("привіт");
        assert!(matches!(wait_msg(&mut rx), Some(ClipboardMessage::SendInitiateCopy(f)) if f.len() == 1 && f[0].id == ClipboardFormatId::CF_UNICODETEXT));
        std::thread::sleep(Duration::from_millis(150));
        assert!(next(&mut rx).is_none(), "той самий текст повторно не оголошується");
        mem.set_text("інший");
        assert!(matches!(wait_msg(&mut rx), Some(ClipboardMessage::SendInitiateCopy(_))), "новий текст оголошується");
    }

    #[test]
    fn windows_request_gets_text_with_crlf_and_non_text_gets_error() {
        let (mem, mut b, mut rx) = setup();
        mem.set_text("рядок1\nрядок2");
        b.on_format_data_request(FormatDataRequest { format: ClipboardFormatId::CF_UNICODETEXT });
        let Some(ClipboardMessage::SendFormatData(r)) = next(&mut rx) else { panic!("очікувалась відповідь") };
        assert!(!r.is_error());
        assert_eq!(r.to_unicode_string().unwrap().trim_end_matches('\0'), "рядок1\r\nрядок2");
        b.on_format_data_request(FormatDataRequest { format: ClipboardFormatId::CF_HDROP });
        let Some(ClipboardMessage::SendFormatData(r)) = next(&mut rx) else { panic!("очікувалась відповідь") };
        assert!(r.is_error(), "файли не передаємо");
    }

    #[test]
    fn windows_copy_lands_in_mac_clipboard_without_echo() {
        let (mem, mut b, mut rx) = setup();
        b.on_ready();
        b.on_remote_copy(&text_formats());
        assert!(matches!(next(&mut rx), Some(ClipboardMessage::SendInitiatePaste(ClipboardFormatId::CF_UNICODETEXT))));
        b.on_format_data_response(FormatDataResponse::new_unicode_string("привіт\r\nсвіт"));
        assert_eq!(mem.get_text().as_deref(), Some("привіт\nсвіт"));
        std::thread::sleep(Duration::from_millis(200));
        assert!(next(&mut rx).is_none(), "текст із Windows не має відправлятись назад");
    }

    #[test]
    fn non_text_remote_formats_are_ignored() {
        let (_mem, mut b, mut rx) = setup();
        b.on_remote_copy(&[ClipboardFormat::new(ClipboardFormatId::CF_HDROP), ClipboardFormat::new(ClipboardFormatId::CF_BITMAP)]);
        assert!(next(&mut rx).is_none());
    }

    #[test]
    fn oversized_or_error_data_is_rejected() {
        let (mem, mut b, _rx) = setup();
        mem.set_text("було");
        b.on_format_data_response(FormatDataResponse::new_error());
        b.on_format_data_response(FormatDataResponse::new_unicode_string(&"я".repeat(MAX_TEXT_BYTES)));
        assert_eq!(mem.get_text().as_deref(), Some("було"), "завеликий текст і помилка не змінюють буфер");
        b.on_format_data_response(FormatDataResponse::new_data(vec![0x00u8; 3])); // обрізані дані
        assert_eq!(mem.get_text().as_deref(), Some("було"));
    }

    #[test]
    fn oversized_mac_text_is_not_sent() {
        let (mem, mut b, mut rx) = setup();
        b.on_ready();
        mem.set_text(&"a".repeat(MAX_TEXT_BYTES + 1));
        std::thread::sleep(Duration::from_millis(200));
        assert!(next(&mut rx).is_none(), "завеликий текст не оголошується");
        b.on_format_data_request(FormatDataRequest { format: ClipboardFormatId::CF_UNICODETEXT });
        assert!(matches!(next(&mut rx), Some(ClipboardMessage::SendFormatData(r)) if r.is_error()));
    }

    #[test]
    fn polling_stops_when_backend_is_dropped() {
        let (mem, mut b, mut rx) = setup();
        b.on_ready();
        drop(b);
        std::thread::sleep(Duration::from_millis(150));
        mem.set_text("після закриття");
        std::thread::sleep(Duration::from_millis(150));
        assert!(next(&mut rx).is_none(), "після завершення сесії опитування не працює");
        assert_eq!(Arc::strong_count(&mem), 1, "потік опитування звільнив буфер");
    }

    #[test]
    fn debug_output_never_contains_clipboard_text() {
        let (mem, b, _rx) = setup();
        mem.set_text("секретний-пароль-123");
        assert!(!format!("{b:?}").contains("секретний"));
    }
}
