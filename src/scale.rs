#![cfg_attr(not(target_os = "macos"), allow(dead_code))]
//! Масштабування кадру екрана: усереднення за площею (як «коробковий» фільтр) замість викидання пікселів.
//! Викидання кожного 2-го пікселя робить текст ламаним і «мильним» після розтягування клієнтом; усереднення дає чіткіші краї.
//! Підтримує будь-яке співвідношення, не лише цілочисельне (наприклад 2880×1800 → 1920×1200).
use rayon::prelude::*;

/// Розмір кадру для відправки: не ширше `max_width`, пропорції збережено, обидві сторони парні (потрібно для YUV 4:2:0).
pub fn target_size(iw: usize, ih: usize, max_width: usize) -> (usize, usize) {
    let iw = iw.max(2);
    let ih = ih.max(2);
    let w = iw.min(max_width.max(2));
    let h = ((ih as f64) * (w as f64) / (iw as f64)).round() as usize;
    (w.max(2) & !1, h.max(2) & !1)
}

/// Розмір кадру, що вміщується в робочий стіл клієнта (не більше за нього, пропорції екрана збережено, сторони парні)
/// і не ширший за `max_width`. Сторони кратні 16. Без цього mstsc показує вікно з прокруткою, якщо екран Mac має інші пропорції, ніж монітор Windows.
pub fn fit_size(src_w: usize, src_h: usize, client_w: usize, client_h: usize, max_width: usize) -> (usize, usize) {
    let (sw, sh) = (src_w.max(2) as f64, src_h.max(2) as f64);
    let k = (client_w.max(64) as f64 / sw).min(client_h.max(64) as f64 / sh).min(max_width.max(2) as f64 / sw).min(1.0);
    // кратно 16: H.264 кодує блоками 16×16, і поверхня EGFX не має виходити за межі робочого столу (інакше mstsc ламає картинку)
    let a16 = |v: f64| (((v * k).floor() as usize) & !15).max(16);
    (a16(sw), a16(sh))
}

/// Ваги для одного вихідного пікселя: з якого вхідного починаються й скільки відсотків (у 1/256) дає кожен. Сума = 256.
struct Taps {
    start: Vec<usize>,
    offs: Vec<usize>,
    w: Vec<u16>,
}

fn taps(src_len: usize, dst_len: usize) -> Taps {
    let ratio = src_len as f64 / dst_len as f64;
    let (mut start, mut offs, mut w) = (Vec::with_capacity(dst_len), Vec::with_capacity(dst_len + 1), Vec::new());
    offs.push(0);
    for i in 0..dst_len {
        let (lo, hi) = (i as f64 * ratio, ((i + 1) as f64 * ratio).min(src_len as f64));
        let first = lo.floor() as usize;
        let last = (hi.ceil() as usize).min(src_len).max(first + 1);
        let mut cov: Vec<f64> = (first..last).map(|k| ((k + 1) as f64).min(hi) - (k as f64).max(lo)).map(|c| c.max(0.0)).collect();
        let total: f64 = cov.iter().sum::<f64>().max(1e-9);
        for c in cov.iter_mut() {
            *c = *c / total * 256.0;
        }
        let mut ints: Vec<u16> = cov.iter().map(|c| c.round() as u16).collect();
        let sum: i32 = ints.iter().map(|&v| i32::from(v)).sum();
        // коригуємо округлення на найбільшій вазі, щоб сума була рівно 256
        let big = ints.iter().enumerate().max_by_key(|(_, v)| **v).map(|(i, _)| i).unwrap_or(0);
        ints[big] = (i32::from(ints[big]) + 256 - sum).clamp(0, 256) as u16;
        start.push(first);
        w.extend_from_slice(&ints);
        offs.push(w.len());
    }
    Taps { start, offs, w }
}

/// RGBA (рядок = iw·4) → BGRA розміром w×h (альфа = 255).
pub fn downscale_rgba_to_bgra(src: &[u8], iw: usize, ih: usize, w: usize, h: usize) -> Vec<u8> {
    assert!(src.len() >= iw * ih * 4 && w > 0 && h > 0 && iw > 0 && ih > 0);
    let mut out = vec![255u8; w * h * 4];
    if (iw, ih) == (w, h) {
        out.par_chunks_mut(w * 4).zip(src.par_chunks(iw * 4)).for_each(|(o, s)| {
            for (op, sp) in o.chunks_exact_mut(4).zip(s.chunks_exact(4)) {
                op[0] = sp[2];
                op[1] = sp[1];
                op[2] = sp[0];
            }
        });
        return out;
    }
    let (tx, ty) = (taps(iw, w), taps(ih, h));
    // 1-й прохід: по горизонталі (ih рядків × w пікселів), заодно RGBA → BGRA
    let mut mid = vec![0u8; ih * w * 4];
    mid.par_chunks_mut(w * 4).zip(src.par_chunks(iw * 4)).for_each(|(m, s)| {
        for (x, mp) in m.chunks_exact_mut(4).enumerate() {
            let (a, b) = (tx.offs[x], tx.offs[x + 1]);
            let (mut r, mut g, mut bl) = (0u32, 0u32, 0u32);
            for (k, &wt) in tx.w[a..b].iter().enumerate() {
                let p = (tx.start[x] + k) * 4;
                let wt = u32::from(wt);
                r += u32::from(s[p]) * wt;
                g += u32::from(s[p + 1]) * wt;
                bl += u32::from(s[p + 2]) * wt;
            }
            mp[0] = ((bl + 128) >> 8) as u8;
            mp[1] = ((g + 128) >> 8) as u8;
            mp[2] = ((r + 128) >> 8) as u8;
        }
    });
    // 2-й прохід: по вертикалі
    out.par_chunks_mut(w * 4).enumerate().for_each(|(y, o)| {
        let (a, b) = (ty.offs[y], ty.offs[y + 1]);
        for x in 0..w {
            let (mut c0, mut c1, mut c2) = (0u32, 0u32, 0u32);
            for (k, &wt) in ty.w[a..b].iter().enumerate() {
                let p = ((ty.start[y] + k) * w + x) * 4;
                let wt = u32::from(wt);
                c0 += u32::from(mid[p]) * wt;
                c1 += u32::from(mid[p + 1]) * wt;
                c2 += u32::from(mid[p + 2]) * wt;
            }
            let d = x * 4;
            o[d] = ((c0 + 128) >> 8) as u8;
            o[d + 1] = ((c1 + 128) >> 8) as u8;
            o[d + 2] = ((c2 + 128) >> 8) as u8;
        }
    });
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_size_keeps_aspect_and_is_even() {
        assert_eq!(target_size(2880, 1800, 1920), (1920, 1200));
        assert_eq!(target_size(2880, 1800, 4000), (2880, 1800));
        assert_eq!(target_size(1440, 900, 1920), (1440, 900));
        let (w, h) = target_size(3023, 1963, 1500);
        assert!(w % 2 == 0 && h % 2 == 0 && w <= 1500, "{w}x{h}");
        let (w, h) = target_size(1, 1, 10);
        assert!(w >= 2 && h >= 2);
    }

    #[test]
    fn fit_size_never_exceeds_the_client_window() {
        // Mac 16:10 у моніторі 16:9: обмежує висота
        assert_eq!(fit_size(2880, 1800, 1920, 1080, 1920), (1728, 1072));
        // моніторі 16:10 — повна ширина
        assert_eq!(fit_size(2880, 1800, 1920, 1200, 1920), (1920, 1200));
        // клієнт більший за екран: не збільшуємо
        assert_eq!(fit_size(1440, 900, 3840, 2160, 3840), (1440, 896));
        // обмеження max_width працює разом із клієнтом
        let (w, h) = fit_size(2880, 1800, 2560, 1600, 1600);
        assert_eq!((w, h), (1600, 992));
        for (cw, ch) in [(1024, 768), (800, 600), (1366, 768), (5120, 1440), (10, 10)] {
            let (w, h) = fit_size(2880, 1800, cw, ch, 3840);
            assert!(w % 16 == 0 && h % 16 == 0 && w >= 16 && h >= 16, "{cw}x{ch} → {w}x{h}");
            assert!(w <= cw.max(64) && h <= ch.max(64), "{cw}x{ch} → {w}x{h} більше за вікно");
            assert!(cw < 200 || ((w as f64 / h as f64) - 1.6).abs() < 0.05, "пропорції збережено: {w}x{h}");
        }
    }

    #[test]
    fn weights_sum_to_256_for_many_ratios() {
        for (s, d) in [(2880, 1920), (2880, 1440), (1000, 999), (101, 50), (7, 3), (1920, 1920), (5, 4)] {
            let t = taps(s, d);
            for i in 0..d {
                let sum: u32 = t.w[t.offs[i]..t.offs[i + 1]].iter().map(|&v| u32::from(v)).sum();
                assert_eq!(sum, 256, "{s}->{d} пікс.{i}");
                assert!(t.start[i] + (t.offs[i + 1] - t.offs[i]) <= s, "вихід за межі {s}->{d} пікс.{i}");
            }
        }
    }

    fn solid(w: usize, h: usize, r: u8, g: u8, b: u8) -> Vec<u8> {
        [r, g, b, 255].repeat(w * h)
    }

    #[test]
    fn solid_colour_survives_any_ratio_and_channels_are_swapped() {
        for (iw, ih, w, h) in [(300, 200, 200, 134), (100, 60, 50, 30), (101, 57, 50, 28), (64, 64, 64, 64)] {
            let out = downscale_rgba_to_bgra(&solid(iw, ih, 200, 100, 30), iw, ih, w, h);
            assert_eq!(out.len(), w * h * 4);
            assert!(out.chunks_exact(4).all(|p| p == [30, 100, 200, 255]), "{iw}x{ih}→{w}x{h}");
        }
    }

    #[test]
    fn averaging_blends_edges_instead_of_dropping_pixels() {
        // шахівниця 1×1: викидання пікселів дало б усе чорне або усе біле, усереднення — сірий
        let (iw, ih) = (64usize, 64usize);
        let mut src = Vec::new();
        for y in 0..ih {
            for x in 0..iw {
                let v = if (x + y) % 2 == 0 { 0 } else { 255 };
                src.extend_from_slice(&[v, v, v, 255]);
            }
        }
        let out = downscale_rgba_to_bgra(&src, iw, ih, 32, 32);
        assert!(out.chunks_exact(4).all(|p| (120..=135).contains(&p[0])), "очікувався рівний сірий");
    }

    #[test]
    fn sharp_edge_stays_sharp_on_aligned_boundary() {
        // ліва половина чорна, права біла: після зменшення вдвічі межа лишається на тому ж місці без розмиття
        let (iw, ih) = (64usize, 8usize);
        let mut src = Vec::new();
        for _ in 0..ih {
            for x in 0..iw {
                let v = if x < 32 { 0 } else { 255 };
                src.extend_from_slice(&[v, v, v, 255]);
            }
        }
        let out = downscale_rgba_to_bgra(&src, iw, ih, 32, 4);
        let px = |x: usize| out[x * 4];
        assert_eq!(px(15), 0);
        assert_eq!(px(16), 255);
    }

    #[test]
    fn identity_only_swaps_channels() {
        let src = vec![1, 2, 3, 9, 4, 5, 6, 9];
        assert_eq!(downscale_rgba_to_bgra(&src, 2, 1, 2, 1), vec![3, 2, 1, 255, 6, 5, 4, 255]);
    }
}
