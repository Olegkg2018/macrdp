//! H.264-кодувальник кадрів для RDP EGFX (AVC420): BGRA → I420 (BT.709, обмежений діапазон) → openh264.
//! Розмір кодованого кадру вирівнюється до 16 пікселів (вимога EGFX); край добивається повтором крайніх пікселів.
use crate::capture::Frame;
use anyhow::{anyhow, Result};
use openh264::encoder::{BitRate, Encoder, EncoderConfig, FrameRate, RateControlMode, UsageType};
use openh264::formats::YUVBuffer;

/// Вирівнювання до кратного 16.
pub fn align16(v: u16) -> u16 {
    v.div_ceil(16).saturating_mul(16)
}

/// BGRA (рядок = w·4) → I420 розміром pw×ph (pw, ph парні); пікселі за межами кадру повторюють край.
pub fn bgra_to_i420(bgra: &[u8], w: usize, h: usize, pw: usize, ph: usize, out: &mut Vec<u8>) {
    debug_assert!(pw >= w && ph >= h && pw % 2 == 0 && ph % 2 == 0 && bgra.len() == w * h * 4);
    out.clear();
    out.resize(pw * ph * 3 / 2, 0);
    let (y_plane, uv) = out.split_at_mut(pw * ph);
    let (u_plane, v_plane) = uv.split_at_mut(pw * ph / 4);
    let px = |x: usize, y: usize| -> (i32, i32, i32) {
        let i = (y.min(h - 1) * w + x.min(w - 1)) * 4;
        (i32::from(bgra[i + 2]), i32::from(bgra[i + 1]), i32::from(bgra[i]))
    };
    for y in 0..ph {
        for x in 0..pw {
            let (r, g, b) = px(x, y);
            // BT.709, limited range; коефіцієнти ×256
            let yy = ((47 * r + 157 * g + 16 * b + 128) >> 8) + 16;
            y_plane[y * pw + x] = yy.clamp(16, 235) as u8;
        }
    }
    for cy in 0..ph / 2 {
        for cx in 0..pw / 2 {
            let (mut r, mut g, mut b) = (0, 0, 0);
            for (dx, dy) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
                let (pr, pg, pb) = px(cx * 2 + dx, cy * 2 + dy);
                r += pr;
                g += pg;
                b += pb;
            }
            let (r, g, b) = (r / 4, g / 4, b / 4);
            let u = ((-26 * r - 86 * g + 112 * b + 128) >> 8) + 128;
            let v = ((112 * r - 102 * g - 10 * b + 128) >> 8) + 128;
            u_plane[cy * (pw / 2) + cx] = u.clamp(16, 240) as u8;
            v_plane[cy * (pw / 2) + cx] = v.clamp(16, 240) as u8;
        }
    }
}

pub struct H264Encoder {
    enc: Encoder,
    w: usize,
    h: usize,
    pw: usize,
    ph: usize,
}

impl H264Encoder {
    pub fn new(width: u16, height: u16, fps: u32, bitrate_bps: u32) -> Result<Self> {
        if width == 0 || height == 0 {
            return Err(anyhow!("нульовий розмір кадру"));
        }
        let cfg = EncoderConfig::new()
            .usage_type(UsageType::ScreenContentRealTime)
            .rate_control_mode(RateControlMode::Bitrate)
            .bitrate(BitRate::from_bps(bitrate_bps))
            .max_frame_rate(FrameRate::from_hz(fps as f32))
            .skip_frames(true)
            .adaptive_quantization(false)
            .background_detection(false);
        let enc = Encoder::with_api_config(openh264::OpenH264API::from_source(), cfg)?;
        Ok(Self { enc, w: usize::from(width), h: usize::from(height), pw: usize::from(align16(width)), ph: usize::from(align16(height)) })
    }

    /// Розмір кодованого (вирівняного) кадру.
    pub fn coded_size(&self) -> (u16, u16) {
        (self.pw as u16, self.ph as u16)
    }

    /// Наступний кадр має бути IDR (після втрати кадру або нового підключення).
    pub fn force_keyframe(&mut self) {
        self.enc.force_intra_frame();
    }

    /// Закодувати кадр у потік Annex B. None — кодувальник нічого не видав.
    pub fn encode(&mut self, f: &Frame) -> Result<Option<Vec<u8>>> {
        if !f.is_valid() || usize::from(f.width) != self.w || usize::from(f.height) != self.h {
            return Err(anyhow!("кадр {}x{} не підходить кодувальнику {}x{}", f.width, f.height, self.w, self.h));
        }
        let mut buf = Vec::new();
        bgra_to_i420(&f.bgra, self.w, self.h, self.pw, self.ph, &mut buf);
        let yuv = YUVBuffer::from_vec(buf, self.pw, self.ph);
        let out = self.enc.encode(&yuv)?.to_vec();
        Ok(if out.is_empty() { None } else { Some(out) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use openh264::decoder::Decoder;
    use openh264::formats::YUVSource;

    fn solid(w: u16, h: u16, b: u8, g: u8, r: u8) -> Frame {
        let mut v = Vec::with_capacity(usize::from(w) * usize::from(h) * 4);
        for _ in 0..usize::from(w) * usize::from(h) {
            v.extend_from_slice(&[b, g, r, 255]);
        }
        Frame { width: w, height: h, bgra: Bytes::from(v) }
    }

    fn nal_types(stream: &[u8]) -> Vec<u8> {
        let mut t = Vec::new();
        let mut i = 0;
        while i + 3 < stream.len() {
            if stream[i] == 0 && stream[i + 1] == 0 && stream[i + 2] == 1 {
                t.push(stream[i + 3] & 0x1f);
                i += 3;
            } else {
                i += 1;
            }
        }
        t
    }

    #[test]
    fn align16_rounds_up() {
        assert_eq!(align16(16), 16);
        assert_eq!(align16(17), 32);
        assert_eq!(align16(1470), 1472);
        assert_eq!(align16(1), 16);
    }

    #[test]
    fn colour_conversion_known_points() {
        let mut out = Vec::new();
        bgra_to_i420(&[255, 255, 255, 255].repeat(4), 2, 2, 2, 2, &mut out);
        assert_eq!(&out[..4], &[235; 4]);
        assert_eq!((out[4], out[5]), (128, 128));
        bgra_to_i420(&[0, 0, 0, 255].repeat(4), 2, 2, 2, 2, &mut out);
        assert_eq!(&out[..4], &[16; 4]);
        // чисто червоний: V високий, U низький
        bgra_to_i420(&[0, 0, 255, 255].repeat(4), 2, 2, 2, 2, &mut out);
        assert!(out[5] > 200 && out[4] < 110, "U={} V={}", out[4], out[5]);
    }

    #[test]
    fn padding_repeats_edge_and_keeps_size() {
        let mut out = Vec::new();
        bgra_to_i420(&[255, 255, 255, 255].repeat(3 * 3), 3, 3, 16, 16, &mut out);
        assert_eq!(out.len(), 16 * 16 * 3 / 2);
        assert!(out[..256].iter().all(|&y| y == 235), "край має повторюватись, а не бути чорним");
    }

    #[test]
    fn first_frame_is_idr_and_decodes_to_same_colour() {
        let mut e = H264Encoder::new(100, 70, 30, 4_000_000).unwrap();
        assert_eq!(e.coded_size(), (112, 80));
        let s = e.encode(&solid(100, 70, 40, 160, 220)).unwrap().expect("потік");
        assert!(nal_types(&s).contains(&5), "перший кадр має бути IDR: {:?}", nal_types(&s));
        let mut d = Decoder::new().unwrap();
        let y = d.decode(&s).unwrap().expect("декодований кадр");
        assert_eq!(y.dimensions(), (112, 80));
        let mut rgb = vec![0u8; 112 * 80 * 3];
        y.write_rgb8(&mut rgb);
        let i = (35 * 112 + 50) * 3;
        let (r, g, b) = (i32::from(rgb[i]), i32::from(rgb[i + 1]), i32::from(rgb[i + 2]));
        assert!((r - 220).abs() < 12 && (g - 160).abs() < 12 && (b - 40).abs() < 12, "{r},{g},{b}");
    }

    #[test]
    fn following_frames_are_p_and_keyframe_can_be_forced() {
        let mut e = H264Encoder::new(64, 64, 30, 2_000_000).unwrap();
        e.encode(&solid(64, 64, 10, 10, 10)).unwrap();
        let p = e.encode(&solid(64, 64, 60, 10, 10)).unwrap().expect("потік");
        assert!(!nal_types(&p).contains(&5), "другий кадр не має бути IDR: {:?}", nal_types(&p));
        e.force_keyframe();
        let k = e.encode(&solid(64, 64, 10, 200, 10)).unwrap().expect("потік");
        assert!(nal_types(&k).contains(&5), "після force_keyframe потрібен IDR: {:?}", nal_types(&k));
    }

    #[test]
    fn wrong_or_invalid_frame_is_rejected() {
        let mut e = H264Encoder::new(32, 32, 30, 1_000_000).unwrap();
        assert!(e.encode(&solid(48, 32, 0, 0, 0)).is_err(), "розмір змінився");
        assert!(e.encode(&Frame { width: 32, height: 32, bgra: Bytes::from(vec![0; 10]) }).is_err(), "обрізаний буфер");
        assert!(H264Encoder::new(0, 10, 30, 1_000_000).is_err());
    }
}
