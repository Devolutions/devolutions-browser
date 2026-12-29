//! Deterministic per-domain 16x16 monogram favicons for the tab strip.
//!
//! Generating favicons locally from each tab's host works identically offline, behind corporate proxies, and in
//! `--connect` sessions without leaking browsed domains to any third-party service.

use std::collections::HashMap;

use devolutions_browser_chrome::Favicon;

const SIZE: u32 = 16;
const MAX_ENTRIES: usize = 512;

/// Accessible vibrant badge palette that reads cleanly on both light and dark tab strips.
const PALETTE: [[u8; 3]; 12] = [
    [0x0F, 0x6C, 0xBD], // fluent blue
    [0x10, 0x7C, 0x41], // emerald
    [0xC2, 0x39, 0xB3], // orchid
    [0xD8, 0x3B, 0x01], // vermilion
    [0x00, 0x82, 0x72], // teal
    [0x5C, 0x2D, 0x91], // violet
    [0xCA, 0x50, 0x10], // amber-orange
    [0x03, 0x83, 0x87], // cyan-teal
    [0xC5, 0x0F, 0x1F], // crimson
    [0x4F, 0x6B, 0xED], // indigo
    [0x49, 0x82, 0x05], // olive-green
    [0x88, 0x17, 0x98], // plum
];

/// Caches server-sent PNG favicons (from `NOW_BROWSER_IMAGE_PUT_MSG`) and falls back to generated per-host monogram
/// [`Favicon`] bitmaps when a tab has no cached favicon.
#[derive(Default)]
pub struct FaviconCache {
    by_host: HashMap<String, Favicon>,
    by_image_id: HashMap<u32, Favicon>,
}

impl FaviconCache {
    /// Decodes a server-sent PNG image and stores it under `image_id`.
    pub fn put_image(&mut self, image_id: u32, png: &[u8]) -> bool {
        let Some(icon) = decode_png_favicon(image_id, png) else {
            return false;
        };
        if self.by_image_id.len() >= MAX_ENTRIES && !self.by_image_id.contains_key(&image_id) {
            let remove_count = MAX_ENTRIES / 2;
            let keys: Vec<u32> = self.by_image_id.keys().take(remove_count).copied().collect();
            for key in keys {
                self.by_image_id.remove(&key);
            }
        }
        self.by_image_id.insert(image_id, icon);
        true
    }

    pub fn delete_image(&mut self, image_id: u32) {
        self.by_image_id.remove(&image_id);
    }

    pub fn clear_images(&mut self) {
        self.by_image_id.clear();
    }

    /// Returns the real server-sent favicon for `image_id` when present, else falls back to a host monogram.
    pub fn for_tab(&mut self, image_id: u32, url: &str) -> Option<Favicon> {
        if image_id != 0
            && let Some(icon) = self.by_image_id.get(&image_id)
        {
            return Some(icon.clone());
        }
        self.for_url(url)
    }

    /// Returns a favicon for `url`, or `None` for internal/blank URLs that should keep the default icon.
    pub fn for_url(&mut self, url: &str) -> Option<Favicon> {
        let host = normalized_host(url)?;
        if let Some(existing) = self.by_host.get(&host) {
            return Some(existing.clone());
        }
        let icon = build_monogram_favicon(&host)?;
        if self.by_host.len() >= MAX_ENTRIES {
            let remove_count = MAX_ENTRIES / 2;
            let keys: Vec<String> = self.by_host.keys().take(remove_count).cloned().collect();
            for key in keys {
                self.by_host.remove(&key);
            }
        }
        self.by_host.insert(host, icon.clone());
        Some(icon)
    }
}

/// Extracts a lowercase host without a leading `www.`, returning `None` for non-HTTP(S) or empty hosts.
pub fn normalized_host(url: &str) -> Option<String> {
    let trimmed = url.trim();
    let rest = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))?;
    let authority = rest.split(['/', '?', '#']).next()?;
    let host_port = authority.rsplit('@').next()?;
    let host = if let Some(bracketed) = host_port.strip_prefix('[') {
        bracketed.split(']').next()?
    } else {
        host_port.split(':').next()?
    };
    let lower = host.trim().to_ascii_lowercase();
    let stripped = lower.strip_prefix("www.").unwrap_or(&lower);
    (!stripped.is_empty()).then(|| stripped.to_owned())
}

fn fnv1a_64(text: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &byte in text.as_bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

fn build_monogram_favicon(host: &str) -> Option<Favicon> {
    let hash = fnv1a_64(host);
    let color = PALETTE[(hash as usize) % PALETTE.len()];
    let glyph_char = host
        .chars()
        .find(|ch| ch.is_ascii_alphanumeric())
        .map_or('W', |ch| ch.to_ascii_uppercase());
    let glyph = glyph_5x7(glyph_char);

    let mut rgba = vec![0u8; (SIZE * SIZE * 4) as usize];
    let half = f32::from(SIZE as u16) * 0.5;
    let box_half = half - 0.5;
    let radius = 3.5_f32;

    // 4x4 supersampled rounded square background.
    for py in 0..SIZE {
        for px in 0..SIZE {
            let mut inside = 0u32;
            for sy in 0..4 {
                for sx in 0..4 {
                    let x = px as f32 + (sx as f32 + 0.5) * 0.25 - half;
                    let y = py as f32 + (sy as f32 + 0.5) * 0.25 - half;
                    let dx = x.abs() - (box_half - radius);
                    let dy = y.abs() - (box_half - radius);
                    let dist = (dx.max(0.0).hypot(dy.max(0.0))) + dx.max(dy).min(0.0) - radius;
                    if dist <= 0.0 {
                        inside += 1;
                    }
                }
            }
            if inside == 0 {
                continue;
            }
            let alpha = ((inside * 255 + 8) / 16) as u8;
            let idx = ((py * SIZE + px) * 4) as usize;
            rgba[idx] = color[0];
            rgba[idx + 1] = color[1];
            rgba[idx + 2] = color[2];
            rgba[idx + 3] = alpha;
        }
    }

    // Crisp white 5x7 glyph scaled 2x vertically/horizontally to 10x10-ish? Actually 2x on 5x7 = 10x14,
    // which fits cleanly inside 16x16 with 3px horizontal and 1px vertical padding!
    // Use 1.5px-feel or crisp 10x10: let's render 5x7 at 2x width (10px) and 1x+bold? Wait: 10x12 (rows 0..7 -> 11px)
    // or pure 2x (10x14) centered at (3, 1) — wait: 1px margin top & bottom is slightly tight on rounded corners;
    // drawing a crisp 6x8 / 8x10 glyph centered at (4, 3) gives generous 3px breathing room on every side!
    // Let's render 5x7 cleanly with bold 2x horizontal/vertical -> 10x10? No, 5x7 at 1x is 5x7; thickening by 1px
    // makes it 6x8 centered at (5, 4), super crisp and legible at 16x16!
    let offset_x = 5u32;
    let offset_y = 4u32;
    for (row, &bits) in glyph.iter().enumerate() {
        for col in 0..5u32 {
            if (bits & (1 << (4 - col))) != 0 {
                for (dx, dy) in [(0, 0), (1, 0), (0, 1)] {
                    let x = offset_x + col + dx;
                    let y = offset_y + row as u32 + dy;
                    if x < SIZE && y < SIZE {
                        let idx = ((y * SIZE + x) * 4) as usize;
                        rgba[idx] = 0xFF;
                        rgba[idx + 1] = 0xFF;
                        rgba[idx + 2] = 0xFF;
                        rgba[idx + 3] = 0xFF;
                    }
                }
            }
        }
    }

    Favicon::from_rgba(hash, SIZE, SIZE, &rgba)
}

/// Decodes a re-encoded PNG sent via `NOW_BROWSER_IMAGE_PUT_MSG` into a [`Favicon`] RGBA bitmap.
fn decode_png_favicon(image_id: u32, bytes: &[u8]) -> Option<Favicon> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    decoder.set_transformations(
        png::Transformations::EXPAND | png::Transformations::STRIP_16 | png::Transformations::ALPHA,
    );
    let mut reader = decoder.read_info().ok()?;
    let buffer_size = reader.output_buffer_size()?;
    if buffer_size == 0 || buffer_size > 1024 * 1024 {
        return None;
    }
    let mut raw = vec![0u8; buffer_size];
    let info = reader.next_frame(&mut raw).ok()?;
    if info.width == 0 || info.height == 0 || info.width > 1024 || info.height > 1024 {
        return None;
    }
    let data = &raw[..info.buffer_size()];
    let rgba: Vec<u8> = match info.color_type {
        png::ColorType::Rgba => data.to_vec(),
        png::ColorType::Rgb => data
            .chunks_exact(3)
            .flat_map(|rgb| [rgb[0], rgb[1], rgb[2], 0xFF])
            .collect(),
        png::ColorType::GrayscaleAlpha => data
            .chunks_exact(2)
            .flat_map(|ga| [ga[0], ga[0], ga[0], ga[1]])
            .collect(),
        png::ColorType::Grayscale => data.iter().flat_map(|&g| [g, g, g, 0xFF]).collect(),
        png::ColorType::Indexed => return None,
    };
    let key = (1u64 << 63) | u64::from(image_id);
    Favicon::from_rgba(key, info.width, info.height, &rgba)
}

/// 5x7 bitmap glyphs for uppercase ASCII letters and digits.
fn glyph_5x7(ch: char) -> [u8; 7] {
    match ch {
        'A' => [0b01110, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001],
        'B' => [0b11110, 0b10001, 0b10001, 0b11110, 0b10001, 0b10001, 0b11110],
        'C' => [0b01110, 0b10001, 0b10000, 0b10000, 0b10000, 0b10001, 0b01110],
        'D' => [0b11100, 0b10010, 0b10001, 0b10001, 0b10001, 0b10010, 0b11100],
        'E' => [0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b11111],
        'F' => [0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b10000],
        'G' => [0b01110, 0b10001, 0b10000, 0b10111, 0b10001, 0b10001, 0b01110],
        'H' => [0b10001, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001],
        'I' => [0b01110, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110],
        'J' => [0b00111, 0b00010, 0b00010, 0b00010, 0b10010, 0b10010, 0b01100],
        'K' => [0b10001, 0b10010, 0b10100, 0b11000, 0b10100, 0b10010, 0b10001],
        'L' => [0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b11111],
        'M' => [0b10001, 0b11011, 0b10101, 0b10101, 0b10001, 0b10001, 0b10001],
        'N' => [0b10001, 0b11001, 0b10101, 0b10011, 0b10001, 0b10001, 0b10001],
        'O' => [0b01110, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110],
        'P' => [0b11110, 0b10001, 0b10001, 0b11110, 0b10000, 0b10000, 0b10000],
        'Q' => [0b01110, 0b10001, 0b10001, 0b10001, 0b10101, 0b10010, 0b01101],
        'R' => [0b11110, 0b10001, 0b10001, 0b11110, 0b10100, 0b10010, 0b10001],
        'S' => [0b01111, 0b10000, 0b10000, 0b01110, 0b00001, 0b00001, 0b11110],
        'T' => [0b11111, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100],
        'U' => [0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110],
        'V' => [0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01010, 0b00100],
        'W' => [0b10001, 0b10001, 0b10001, 0b10101, 0b10101, 0b11011, 0b10001],
        'X' => [0b10001, 0b10001, 0b01010, 0b00100, 0b01010, 0b10001, 0b10001],
        'Y' => [0b10001, 0b10001, 0b01010, 0b00100, 0b00100, 0b00100, 0b00100],
        'Z' => [0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b10000, 0b11111],
        '0' => [0b01110, 0b10001, 0b10011, 0b10101, 0b11001, 0b10001, 0b01110],
        '1' => [0b00100, 0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110],
        '2' => [0b01110, 0b10001, 0b00001, 0b00110, 0b01000, 0b10000, 0b11111],
        '3' => [0b11110, 0b00001, 0b00001, 0b01110, 0b00001, 0b00001, 0b11110],
        '4' => [0b00010, 0b00110, 0b01010, 0b10010, 0b11111, 0b00010, 0b00010],
        '5' => [0b11111, 0b10000, 0b11110, 0b00001, 0b00001, 0b10001, 0b01110],
        '6' => [0b01110, 0b10000, 0b11110, 0b10001, 0b10001, 0b10001, 0b01110],
        '7' => [0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b01000, 0b01000],
        '8' => [0b01110, 0b10001, 0b10001, 0b01110, 0b10001, 0b10001, 0b01110],
        '9' => [0b01110, 0b10001, 0b10001, 0b01111, 0b00001, 0b00001, 0b01110],
        _ => [0b01110, 0b10001, 0b00010, 0b00100, 0b00100, 0b00000, 0b00100],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalized_host_strips_www_and_ignores_internal_urls() {
        assert_eq!(
            normalized_host("https://www.GitHub.com/devolutions"),
            Some("github.com".to_owned())
        );
        assert_eq!(
            normalized_host("http://localhost:8080/test"),
            Some("localhost".to_owned())
        );
        assert_eq!(normalized_host("about:blank"), None);
        assert_eq!(normalized_host(""), None);
    }

    #[test]
    fn cache_returns_stable_favicons_per_host() {
        let mut cache = FaviconCache::default();
        let a = cache.for_url("https://www.devolutions.net/docs").unwrap();
        let b = cache.for_url("https://devolutions.net/blog").unwrap();
        let c = cache.for_url("https://github.com/").unwrap();
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert!(cache.for_url("about:blank").is_none());
    }

    #[test]
    fn cache_evicts_entries_when_full() {
        let mut cache = FaviconCache::default();
        for i in 0..(MAX_ENTRIES + 100) {
            assert!(cache.for_url(&format!("https://site-{i}.example")).is_some());
        }
        assert!(cache.by_host.len() <= MAX_ENTRIES);
    }

    #[test]
    fn cache_decodes_server_png_favicons_and_falls_back_when_deleted() {
        let mut png_bytes = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut png_bytes, 2, 2);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            let mut writer = encoder.write_header().expect("header");
            writer
                .write_image_data(&[255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 255, 255])
                .expect("pixels");
        }
        let mut cache = FaviconCache::default();
        assert!(cache.put_image(7, &png_bytes));
        assert!(!cache.put_image(8, b"not a png"));
        let from_image = cache.for_tab(7, "https://example.com").expect("server favicon");
        let monogram = cache.for_tab(0, "https://example.com").expect("monogram");
        assert_ne!(from_image, monogram);
        cache.delete_image(7);
        assert_eq!(cache.for_tab(7, "https://example.com"), Some(monogram));
    }
}
