use std::fs;
use std::path::Path;
use std::sync::Arc;

use eframe::egui::{self, Color32, Id, Pos2, Rect, Rounding, Sense, Stroke, Ui, Vec2};
#[cfg(target_os = "windows")]
use windows::core::PCWSTR;
#[cfg(target_os = "windows")]
use windows::Win32::Graphics::Gdi::{
    CreateBitmap, CreateDIBSection, DeleteObject, GetDC, ReleaseDC, BITMAPINFO,
    BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS,
};
#[cfg(target_os = "windows")]
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
#[cfg(target_os = "windows")]
use windows::Win32::UI::WindowsAndMessaging::{
    CreateIconIndirect, LoadImageW, HICON, ICONINFO, IMAGE_ICON, LR_DEFAULTSIZE, LR_SHARED,
};

// Canonical CenterStage Audio Logo Palette & Proportions (Warm Obsidian & Champagne Gold)
pub const TILE_OBSIDIAN: Color32 = Color32::from_rgb(20, 17, 15);    // #14110F
pub const BAR_CHAMPAGNE: Color32 = Color32::from_rgb(242, 210, 169); // #F2D2A9
pub const BAR_GOLD: Color32 = Color32::from_rgb(238, 159, 66);       // #EE9F42
pub const BAR_BRONZE: Color32 = Color32::from_rgb(201, 146, 84);     // #C99254
pub const ICO_SIZES: [u32; 7] = [16, 24, 32, 48, 64, 128, 256];

const TILE_MARGIN_NORM: f32 = 0.025;
const TILE_RADIUS_NORM: f32 = 0.235;
const BAR_WIDTH_NORM: f32 = 0.108;
const OUTER_OFFSET_NORM: f32 = 0.275;
const INNER_OFFSET_NORM: f32 = 0.145;
const OUTER_HEIGHT_NORM: f32 = 0.195;
const INNER_HEIGHT_NORM: f32 = 0.425;
const CENTER_HEIGHT_NORM: f32 = 0.650;

/// Paints the unified CenterStage Audio logo mark (warm obsidian rounded tile + brushed gold rim
/// + symmetrical 5-bar champagne/gold equalizer waveform) with subtle soft hover/active glow.
pub fn paint_brand_logo(
    ui: &mut Ui,
    id_salt: &str,
    size: Vec2,
    active: bool,
    time_s: f32,
    reduced_motion: bool,
) {
    let side = size.x.min(size.y).max(12.0);
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(side), Sense::hover());
    let hovered = resp.hovered();
    let glow_mix = ui.ctx().animate_bool_with_time(
        Id::new((id_salt, "brand_glow")),
        hovered || active,
        0.18,
    );
    let p = ui.painter();

    let tile_rect = rect.shrink(side * TILE_MARGIN_NORM);
    let tile_r = tile_rect.width() * TILE_RADIUS_NORM;

    // Optional soft ambient rim glow strictly on hover / active
    if glow_mix > 0.01 {
        let pulse = if active && !reduced_motion {
            0.82 + 0.18 * (time_s * 2.4).sin()
        } else {
            1.0
        };
        let outer_a = ((28.0 * glow_mix * pulse).round() as u8).max(1);
        p.rect_stroke(
            tile_rect.expand(1.5),
            Rounding::same(tile_r + 1.5),
            Stroke::new(2.0_f32, Color32::from_rgba_unmultiplied(242, 210, 169, outer_a)),
        );
    }

    // Matte warm obsidian rounded-square tile (#14110F)
    p.rect_filled(tile_rect, Rounding::same(tile_r), TILE_OBSIDIAN);

    // Soft warm honey-gold radial aura behind center bar inside the tile
    let c = tile_rect.center();
    let glow_boost = 1.0 + 0.25 * glow_mix;
    p.circle_filled(
        c,
        tile_rect.width() * 0.28,
        Color32::from_rgba_unmultiplied(238, 159, 66, (22.0 * glow_boost).min(56.0) as u8),
    );
    p.circle_filled(
        c,
        tile_rect.width() * 0.17,
        Color32::from_rgba_unmultiplied(238, 159, 66, (34.0 * glow_boost).min(78.0) as u8),
    );

    // Thin subtle brushed-champagne border highlight
    let border_alpha = (44.0 + 36.0 * glow_mix).round() as u8;
    p.rect_stroke(
        tile_rect,
        Rounding::same(tile_r),
        Stroke::new(
            (side * 0.042).max(1.0),
            Color32::from_rgba_unmultiplied(234, 200, 158, border_alpha),
        ),
    );

    let bar_w = tile_rect.width() * BAR_WIDTH_NORM;
    let bar_r = bar_w * 0.5;
    let dx_out = tile_rect.width() * OUTER_OFFSET_NORM;
    let dx_in = tile_rect.width() * INNER_OFFSET_NORM;
    let pulse_h = if active && !reduced_motion {
        1.0 + 0.06 * (time_s * 3.0).sin()
    } else {
        1.0
    };

    let bars = [
        (-dx_out, tile_rect.height() * OUTER_HEIGHT_NORM, BAR_BRONZE),
        (-dx_in, tile_rect.height() * INNER_HEIGHT_NORM, BAR_CHAMPAGNE),
        (0.0, tile_rect.height() * CENTER_HEIGHT_NORM * pulse_h, BAR_GOLD),
        (dx_in, tile_rect.height() * INNER_HEIGHT_NORM, BAR_CHAMPAGNE),
        (dx_out, tile_rect.height() * OUTER_HEIGHT_NORM, BAR_BRONZE),
    ];
    for (ox, bh, col) in bars {
        let r = Rect::from_center_size(Pos2::new(c.x + ox, c.y), Vec2::new(bar_w, bh));
        p.rect_filled(r, Rounding::same(bar_r), col);
    }
}

/// Paints the floating warm brushed-champagne & honey-gold 5-bar equalizer emblem
/// directly on the CenterStage Studio sidebar & headers (no heavy circular border box).
pub fn paint_studio_brand_mark(
    ui: &mut Ui,
    id_salt: &str,
    size: Vec2,
    active: bool,
    time_s: f32,
    reduced_motion: bool,
) {
    let side = size.x.min(size.y).max(16.0);
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(side), Sense::hover());
    let hovered = resp.hovered();
    let glow_mix = ui.ctx().animate_bool_with_time(
        Id::new((id_salt, "studio_brand_glow")),
        hovered || active,
        0.18,
    );
    let p = ui.painter();
    let c = rect.center();

    // Very subtle soft ambient light behind floating bars (zero sharp ring edge)
    let boost = 1.0 + 0.35 * glow_mix;
    p.circle_filled(
        c,
        side * 0.42,
        Color32::from_rgba_unmultiplied(238, 159, 66, (10.0 * boost).min(28.0) as u8),
    );

    let bar_w = (side * 0.132).max(2.4);
    let bar_r = bar_w * 0.5;
    let dx1 = side * 0.20;
    let dx2 = side * 0.38;
    let pulse_c = if active && !reduced_motion {
        1.0 + 0.08 * (time_s * 3.0).sin()
    } else {
        1.0
    };
    let pulse_s = if active && !reduced_motion {
        1.0 + 0.05 * (time_s * 2.4 + 1.1).sin()
    } else {
        1.0
    };

    let bars = [
        (-dx2, side * 0.16, BAR_BRONZE),
        (-dx1, side * 0.44 * pulse_s, BAR_CHAMPAGNE),
        (0.0, side * 0.72 * pulse_c, BAR_GOLD),
        (dx1, side * 0.44 * pulse_s, BAR_CHAMPAGNE),
        (dx2, side * 0.16, BAR_BRONZE),
    ];
    for (ox, bh, col) in bars {
        let r = Rect::from_center_size(Pos2::new(c.x + ox, c.y), Vec2::new(bar_w, bh));
        p.rect_filled(r, Rounding::same(bar_r), col);
    }
}

/// 64x64 RGBA icon for `egui::ViewportBuilder::with_icon` (window title bar & live taskbar).
pub fn egui_window_icon() -> Arc<egui::IconData> {
    let size = 64u32;
    Arc::new(egui::IconData {
        rgba: render_brand_icon_rgba(size),
        width: size,
        height: size,
    })
}

#[cfg(target_os = "windows")]
/// Loads the crisp embedded EXE multi-size icon for the Win32 system tray,
/// falling back cleanly to generating a native HICON directly from `render_brand_icon_rgba`.
pub fn create_win32_tray_icon() -> HICON {
    unsafe {
        if let Ok(hinst) = GetModuleHandleW(None) {
            if let Ok(h) = LoadImageW(
                hinst,
                PCWSTR(1 as *const u16),
                IMAGE_ICON,
                0,
                0,
                LR_DEFAULTSIZE | LR_SHARED,
            ) {
                if !h.is_invalid() && !h.0.is_null() {
                    return HICON(h.0);
                }
            }
        }
        create_hicon_from_rgba(32).unwrap_or_default()
    }
}

#[cfg(target_os = "windows")]
fn create_hicon_from_rgba(size: u32) -> Option<HICON> {
    let rgba = render_brand_icon_rgba(size);
    let w = size as i32;
    let h = size as i32;

    let mut bmi = BITMAPINFO::default();
    bmi.bmiHeader = BITMAPINFOHEADER {
        biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
        biWidth: w,
        biHeight: -h, // top-down DIB
        biPlanes: 1,
        biBitCount: 32,
        biCompression: BI_RGB.0,
        ..Default::default()
    };

    unsafe {
        let hdc = GetDC(None);
        let mut bits_ptr: *mut std::ffi::c_void = std::ptr::null_mut();
        let Ok(hbm_color) = CreateDIBSection(hdc, &bmi, DIB_RGB_COLORS, &mut bits_ptr, None, 0) else {
            let _ = ReleaseDC(None, hdc);
            return None;
        };
        if !bits_ptr.is_null() {
            let px = std::slice::from_raw_parts_mut(bits_ptr as *mut u8, (size * size * 4) as usize);
            for i in 0..(size * size) as usize {
                px[i * 4] = rgba[i * 4 + 2];     // B
                px[i * 4 + 1] = rgba[i * 4 + 1]; // G
                px[i * 4 + 2] = rgba[i * 4];     // R
                px[i * 4 + 3] = rgba[i * 4 + 3]; // A
            }
        }
        let hbm_mask = CreateBitmap(w, h, 1, 1, None);
        let mut ii = ICONINFO {
            fIcon: true.into(),
            xHotspot: 0,
            yHotspot: 0,
            hbmMask: hbm_mask,
            hbmColor: hbm_color,
        };
        let icon = CreateIconIndirect(&mut ii).ok();
        if !hbm_mask.is_invalid() {
            let _ = DeleteObject(hbm_mask);
        }
        if !hbm_color.is_invalid() {
            let _ = DeleteObject(hbm_color);
        }
        let _ = ReleaseDC(None, hdc);
        icon
    }
}

/// 4x4 MSAA signed-distance rasterizer matching the exact canonical vector geometry & colors.
pub fn render_brand_icon_rgba(size: u32) -> Vec<u8> {
    let s = size.max(1) as usize;
    let mut out = vec![0u8; s * s * 4];
    let sub = 4usize;
    let inv_total = 1.0 / ((sub * sub) as f32);

    let tile_half = 0.5 - TILE_MARGIN_NORM;
    let tile_r = (tile_half * 2.0) * TILE_RADIUS_NORM;
    let tile_s = tile_half * 2.0;
    let border_w = (0.042 * tile_s).max(1.0 / (s as f32));

    let bar_half_w = (tile_s * BAR_WIDTH_NORM) * 0.5;
    let dx_out = tile_s * OUTER_OFFSET_NORM;
    let dx_in = tile_s * INNER_OFFSET_NORM;
    let outer_half_h = (tile_s * OUTER_HEIGHT_NORM) * 0.5;
    let inner_half_h = (tile_s * INNER_HEIGHT_NORM) * 0.5;
    let center_half_h = (tile_s * CENTER_HEIGHT_NORM) * 0.5;

    let aa = 0.52 / (s as f32);

    for py in 0..s {
        for px in 0..s {
            let mut acc_r = 0.0_f32;
            let mut acc_g = 0.0_f32;
            let mut acc_b = 0.0_f32;
            let mut acc_a = 0.0_f32;

            for sy in 0..sub {
                for sx in 0..sub {
                    let u = (px as f32 + (sx as f32 + 0.5) / (sub as f32)) / (s as f32);
                    let v = (py as f32 + (sy as f32 + 0.5) / (sub as f32)) / (s as f32);
                    let x = u - 0.5;
                    let y = v - 0.5;

                    let d_tile = sd_rounded_box(x, y, tile_half, tile_half, tile_r);
                    let tile_cov = smooth_cov(d_tile, aa);
                    if tile_cov <= 0.0001 {
                        continue;
                    }

                    // 1. Matte deep obsidian-espresso fill (#14110F)
                    let mut r = 20.0_f32 / 255.0;
                    let mut g = 17.0_f32 / 255.0;
                    let mut b = 15.0_f32 / 255.0;

                    // 2. Thin subtle champagne-gold glass border highlight inside tile rim
                    if d_tile > -border_w {
                        let rim_edge = 1.0 - ((-d_tile) / border_w).clamp(0.0, 1.0);
                        let top_boost = if y < -tile_half * 0.55 { 0.24 } else { 0.14 };
                        let ba = top_boost * (0.45 + 0.55 * rim_edge);
                        r = r * (1.0 - ba) + (234.0 / 255.0) * ba;
                        g = g * (1.0 - ba) + (200.0 / 255.0) * ba;
                        b = b * (1.0 - ba) + (158.0 / 255.0) * ba;
                    }

                    // 3. Soft warm honey-gold center aura strictly inside tile
                    let dist_c = (x * x + y * y).sqrt();
                    let glow_r = tile_s * 0.34;
                    if dist_c < glow_r {
                        let t = 1.0 - (dist_c / glow_r);
                        let ga = 0.24 * t * t;
                        r = r * (1.0 - ga) + (238.0 / 255.0) * ga;
                        g = g * (1.0 - ga) + (159.0 / 255.0) * ga;
                        b = b * (1.0 - ga) + (66.0 / 255.0) * ga;
                    }

                    // 4. Five centered symmetrical pill-shaped soundwave bars
                    let d_outer = sd_rounded_box(x + dx_out, y, bar_half_w, outer_half_h, bar_half_w)
                        .min(sd_rounded_box(x - dx_out, y, bar_half_w, outer_half_h, bar_half_w));
                    let d_inner = sd_rounded_box(x + dx_in, y, bar_half_w, inner_half_h, bar_half_w)
                        .min(sd_rounded_box(x - dx_in, y, bar_half_w, inner_half_h, bar_half_w));
                    let d_center = sd_rounded_box(x, y, bar_half_w, center_half_h, bar_half_w);

                    let bronze_cov = smooth_cov(d_outer, aa);
                    if bronze_cov > 0.0001 {
                        r = r * (1.0 - bronze_cov) + (201.0 / 255.0) * bronze_cov;
                        g = g * (1.0 - bronze_cov) + (146.0 / 255.0) * bronze_cov;
                        b = b * (1.0 - bronze_cov) + (84.0 / 255.0) * bronze_cov;
                    }

                    let champ_cov = smooth_cov(d_inner, aa);
                    if champ_cov > 0.0001 {
                        r = r * (1.0 - champ_cov) + (242.0 / 255.0) * champ_cov;
                        g = g * (1.0 - champ_cov) + (210.0 / 255.0) * champ_cov;
                        b = b * (1.0 - champ_cov) + (169.0 / 255.0) * champ_cov;
                    }

                    let gold_cov = smooth_cov(d_center, aa);
                    if gold_cov > 0.0001 {
                        r = r * (1.0 - gold_cov) + (238.0 / 255.0) * gold_cov;
                        g = g * (1.0 - gold_cov) + (159.0 / 255.0) * gold_cov;
                        b = b * (1.0 - gold_cov) + (66.0 / 255.0) * gold_cov;
                    }

                    // Premultiplied accumulation
                    acc_r += r * tile_cov;
                    acc_g += g * tile_cov;
                    acc_b += b * tile_cov;
                    acc_a += tile_cov;
                }
            }

            let a = (acc_a * inv_total).clamp(0.0, 1.0);
            let idx = (py * s + px) * 4;
            if a > 0.001 {
                out[idx] = ((acc_r * inv_total / a) * 255.0).round().clamp(0.0, 255.0) as u8;
                out[idx + 1] = ((acc_g * inv_total / a) * 255.0).round().clamp(0.0, 255.0) as u8;
                out[idx + 2] = ((acc_b * inv_total / a) * 255.0).round().clamp(0.0, 255.0) as u8;
                out[idx + 3] = (a * 255.0).round().clamp(0.0, 255.0) as u8;
            }
        }
    }

    out
}

#[inline]
fn sd_rounded_box(px: f32, py: f32, half_w: f32, half_h: f32, radius: f32) -> f32 {
    let qx = px.abs() - (half_w - radius);
    let qy = py.abs() - (half_h - radius);
    let ox = qx.max(0.0);
    let oy = qy.max(0.0);
    (ox * ox + oy * oy).sqrt() + qx.max(qy).min(0.0) - radius
}

#[inline]
fn smooth_cov(dist: f32, aa: f32) -> f32 {
    let t = (0.5 - dist / (2.0 * aa)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// Encodes a clean multi-size `.ico` file (`16, 24, 32, 48, 64, 128` 32bpp DIB + `256` PNG)
/// strictly from `render_brand_icon_rgba`.
pub fn build_multi_size_ico() -> Vec<u8> {
    let mut frames: Vec<(u32, Vec<u8>)> = Vec::with_capacity(ICO_SIZES.len());
    for &sz in &ICO_SIZES {
        let rgba = render_brand_icon_rgba(sz);
        let payload = if sz >= 256 {
            encode_rgba_as_png(sz, &rgba)
        } else {
            encode_rgba_as_ico_dib(sz, &rgba)
        };
        frames.push((sz, payload));
    }

    let count = frames.len() as u16;
    let header_bytes = 6usize + (frames.len() * 16);
    let mut out = Vec::with_capacity(header_bytes + 65536);

    // ICONDIR
    out.extend_from_slice(&0u16.to_le_bytes()); // reserved
    out.extend_from_slice(&1u16.to_le_bytes()); // type = 1 (ICON)
    out.extend_from_slice(&count.to_le_bytes());

    let mut offset = header_bytes as u32;
    for (sz, payload) in &frames {
        let dim = if *sz >= 256 { 0u8 } else { *sz as u8 };
        out.push(dim); // bWidth
        out.push(dim); // bHeight
        out.push(0);   // bColorCount
        out.push(0);   // bReserved
        out.extend_from_slice(&1u16.to_le_bytes());  // wPlanes
        out.extend_from_slice(&32u16.to_le_bytes()); // wBitCount
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(&offset.to_le_bytes());
        offset += payload.len() as u32;
    }

    for (_, payload) in frames {
        out.extend_from_slice(&payload);
    }
    out
}

fn encode_rgba_as_ico_dib(sz: u32, rgba: &[u8]) -> Vec<u8> {
    let w = sz as usize;
    let h = sz as usize;
    let and_stride = ((w + 31) / 32) * 4;
    let xor_size = w * h * 4;
    let and_size = and_stride * h;
    let mut buf = Vec::with_capacity(40 + xor_size + and_size);

    // BITMAPINFOHEADER
    buf.extend_from_slice(&40u32.to_le_bytes());
    buf.extend_from_slice(&(sz as i32).to_le_bytes());
    buf.extend_from_slice(&((sz * 2) as i32).to_le_bytes());
    buf.extend_from_slice(&1u16.to_le_bytes());
    buf.extend_from_slice(&32u16.to_le_bytes());
    buf.extend_from_slice(&0u32.to_le_bytes());
    buf.extend_from_slice(&(xor_size as u32).to_le_bytes());
    buf.extend_from_slice(&0i32.to_le_bytes());
    buf.extend_from_slice(&0i32.to_le_bytes());
    buf.extend_from_slice(&0u32.to_le_bytes());
    buf.extend_from_slice(&0u32.to_le_bytes());

    // Bottom-up BGRA XOR bitmap
    for y in (0..h).rev() {
        for x in 0..w {
            let i = (y * w + x) * 4;
            buf.push(rgba[i + 2]);
            buf.push(rgba[i + 1]);
            buf.push(rgba[i]);
            buf.push(rgba[i + 3]);
        }
    }

    // Bottom-up 1bpp AND mask (1 = transparent pixel where alpha == 0)
    for y in (0..h).rev() {
        let mut row = vec![0u8; and_stride];
        for x in 0..w {
            if rgba[(y * w + x) * 4 + 3] == 0 {
                row[x / 8] |= 1 << (7 - (x % 8));
            }
        }
        buf.extend_from_slice(&row);
    }

    buf
}

fn encode_rgba_as_png(sz: u32, rgba: &[u8]) -> Vec<u8> {
    let w = sz as usize;
    let h = sz as usize;
    let mut raw = Vec::with_capacity(h * (1 + w * 4));
    for y in 0..h {
        raw.push(0); // filter type 0
        raw.extend_from_slice(&rgba[y * w * 4..(y + 1) * w * 4]);
    }

    // Uncompressed valid zlib stream wrapping raw scanlines in 65535-byte stored DEFLATE blocks
    let mut zlib = Vec::with_capacity(raw.len() + 64);
    zlib.push(0x78);
    zlib.push(0x01);
    let chunks: Vec<&[u8]> = raw.chunks(65535).collect();
    for (idx, chunk) in chunks.iter().enumerate() {
        let is_last = idx + 1 == chunks.len();
        zlib.push(if is_last { 0x01 } else { 0x00 });
        let len = chunk.len() as u16;
        let nlen = !len;
        zlib.extend_from_slice(&len.to_le_bytes());
        zlib.extend_from_slice(&nlen.to_le_bytes());
        zlib.extend_from_slice(chunk);
    }
    zlib.extend_from_slice(&adler32(&raw).to_be_bytes());

    let mut png = Vec::with_capacity(zlib.len() + 128);
    png.extend_from_slice(&[137, 80, 78, 71, 13, 10, 26, 10]);

    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&sz.to_be_bytes());
    ihdr.extend_from_slice(&sz.to_be_bytes());
    ihdr.push(8); // bit depth
    ihdr.push(6); // RGBA color type
    ihdr.push(0);
    ihdr.push(0);
    ihdr.push(0);
    write_png_chunk(&mut png, b"IHDR", &ihdr);
    write_png_chunk(&mut png, b"IDAT", &zlib);
    write_png_chunk(&mut png, b"IEND", &[]);
    png
}

fn write_png_chunk(dst: &mut Vec<u8>, tag: &[u8; 4], data: &[u8]) {
    dst.extend_from_slice(&(data.len() as u32).to_be_bytes());
    dst.extend_from_slice(tag);
    dst.extend_from_slice(data);
    let mut crc_buf = Vec::with_capacity(4 + data.len());
    crc_buf.extend_from_slice(tag);
    crc_buf.extend_from_slice(data);
    dst.extend_from_slice(&crc32(&crc_buf).to_be_bytes());
}

fn adler32(data: &[u8]) -> u32 {
    let mut s1 = 1u32;
    let mut s2 = 0u32;
    for &b in data {
        s1 = (s1 + b as u32) % 65521;
        s2 = (s2 + s1) % 65521;
    }
    (s2 << 16) | s1
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

/// Canonical SVG matching the exact normalized coordinates and warm obsidian/champagne-gold colors.
pub fn build_brand_svg() -> &'static str {
    r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 256 256" fill="none">
  <defs>
    <radialGradient id="goldGlow" cx="50%" cy="50%" r="36%">
      <stop offset="0%" stop-color="#EE9F42" stop-opacity="0.32"/>
      <stop offset="100%" stop-color="#EE9F42" stop-opacity="0"/>
    </radialGradient>
  </defs>
  <rect x="6.4" y="6.4" width="243.2" height="243.2" rx="57.15" fill="#14110F" stroke="#EAC89E" stroke-opacity="0.22" stroke-width="10"/>
  <circle cx="128" cy="128" r="82" fill="url(#goldGlow)"/>
  <rect x="48.0" y="104.3" width="26.2" height="47.4" rx="13.1" fill="#C99254"/>
  <rect x="79.6" y="76.3" width="26.2" height="103.4" rx="13.1" fill="#F2D2A9"/>
  <rect x="114.9" y="48.9" width="26.2" height="158.2" rx="13.1" fill="#EE9F42"/>
  <rect x="150.2" y="76.3" width="26.2" height="103.4" rx="13.1" fill="#F2D2A9"/>
  <rect x="181.8" y="104.3" width="26.2" height="47.4" rx="13.1" fill="#C99254"/>
</svg>
"##
}

#[allow(dead_code)]
pub fn write_brand_assets(assets_dir: &Path) -> std::io::Result<()> {
    fs::create_dir_all(assets_dir)?;
    let ico = build_multi_size_ico();
    fs::write(assets_dir.join("centerstage.ico"), &ico)?;
    fs::write(assets_dir.join("favicon.ico"), &ico)?;
    fs::write(assets_dir.join("centerstage.svg"), build_brand_svg())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_brand_ico_has_all_seven_sizes_and_valid_headers() {
        let ico = build_multi_size_ico();
        assert_eq!(&ico[0..6], &[0, 0, 1, 0, 7, 0]);
        let mut parsed_sizes = Vec::new();
        for i in 0..7 {
            let off = 6 + i * 16;
            let w = if ico[off] == 0 { 256u32 } else { ico[off] as u32 };
            let h = if ico[off + 1] == 0 { 256u32 } else { ico[off + 1] as u32 };
            assert_eq!(w, h);
            let data_size = u32::from_le_bytes(ico[off + 8..off + 12].try_into().unwrap()) as usize;
            let data_off = u32::from_le_bytes(ico[off + 12..off + 16].try_into().unwrap()) as usize;
            assert!(data_off + data_size <= ico.len());
            if w == 256 {
                assert_eq!(&ico[data_off..data_off + 4], &[137, 80, 78, 71]);
            } else {
                assert_eq!(u32::from_le_bytes(ico[data_off..data_off + 4].try_into().unwrap()), 40);
            }
            parsed_sizes.push(w);
        }
        assert_eq!(parsed_sizes, ICO_SIZES.to_vec());

        if let Some(root) = option_env!("CARGO_MANIFEST_DIR") {
            let assets = Path::new(root).join("assets");
            let ico_p = assets.join("centerstage.ico");
            let fav_p = assets.join("favicon.ico");
            let svg_p = assets.join("centerstage.svg");
            if fs::read(&ico_p).ok().as_deref() != Some(ico.as_slice())
                || fs::read(&fav_p).ok().as_deref() != Some(ico.as_slice())
                || fs::read_to_string(&svg_p).ok().as_deref() != Some(build_brand_svg())
            {
                write_brand_assets(&assets).expect("write assets");
            }
            assert_eq!(fs::read(&ico_p).unwrap(), ico);
            assert_eq!(fs::read(&fav_p).unwrap(), ico);
            assert_eq!(fs::read_to_string(&svg_p).unwrap(), build_brand_svg());
        }
    }

    #[test]
    fn test_brand_svg_uses_exact_theme_colors() {
        let svg = build_brand_svg();
        assert!(svg.contains("#14110F"));
        assert!(svg.contains("#F2D2A9"));
        assert!(svg.contains("#EE9F42"));
    }
}
