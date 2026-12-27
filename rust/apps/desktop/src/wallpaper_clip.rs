//! Reading wallpaper sources from the Windows clipboard (Ctrl+V / Paste button).
//!
//! Windows apps expose copied images in several different clipboard formats, so we probe them
//! from richest to most compatible:
//!
//! 1. `CF_HDROP` - files copied in Explorer or dragged/copied from a browser's image cache.
//!    GIF paths are imported byte-for-byte, so the animation survives.
//! 2. Raw `PNG` and GIF registered formats (`GIF`, `image/gif`, ... and any registered format
//!    whose payload starts with the GIF87a/GIF89a magic). When a browser/app puts the original
//!    GIF bytes on the clipboard we keep the animated GIF.
//! 3. `HTML Format` with an inline `data:image/...;base64,...` image reference (including
//!    `data:image/gif`). Remote `http(s)` image references are not fetched.
//! 4. `CF_DIBV5` / `CF_DIB` (and the `CF_BITMAP` sibling that always travels with them): most
//!    browser "Copy image" actions only provide a static DIB bitmap. We decode it to RGBA and
//!    encode a PNG fallback in `app_data/backgrounds/` - that fallback is a still image, because
//!    the clipboard simply does not carry the animation frames in this case.
//! 5. `CF_UNICODETEXT` that points at an existing local image/GIF file.
//!
//! The pure parsing helpers are compiled and unit-tested on every platform; only the Win32
//! clipboard access itself is `#[cfg(windows)]`.

/// What a clipboard read produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClipPayload {
    /// Local file paths (`CF_HDROP` or a text path) to import as wallpapers.
    Files(Vec<String>),
    /// Raw image bytes (raw PNG/GIF format, HTML data URI or DIB->PNG fallback).
    Image {
        bytes: Vec<u8>,
        ext: &'static str,
        /// True when the payload is an animated GIF copied verbatim.
        animated: bool,
    },
}

/// True when bytes start with the GIF87a/GIF89a signature.
pub fn is_gif(bytes: &[u8]) -> bool {
    bytes.len() >= 6 && (&bytes[..6] == b"GIF87a" || &bytes[..6] == b"GIF89a")
}

/// True when bytes start with the PNG signature.
pub fn is_png(bytes: &[u8]) -> bool {
    bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A])
}

/// Classify a raw registered clipboard format by name + payload for image data.
/// Returns the file extension to store the bytes under.
pub fn classify_raw_image(name: &str, bytes: &[u8]) -> Option<&'static str> {
    let lower = name.to_ascii_lowercase();
    if is_gif(bytes) && (lower.contains("gif") || lower == "image") {
        return Some("gif");
    }
    if is_png(bytes) && (lower == "png" || lower == "image/png" || lower.contains("png")) {
        return Some("png");
    }
    if bytes.len() >= 3
        && bytes[0] == 0xFF
        && bytes[1] == 0xD8
        && bytes[2] == 0xFF
        && lower.contains("jpeg")
    {
        return Some("jpg");
    }
    if bytes.len() >= 12
        && &bytes[..4] == b"RIFF"
        && &bytes[8..12] == b"WEBP"
        && lower.contains("webp")
    {
        return Some("webp");
    }
    None
}

/// Extract an inline base64 `data:image/...` reference from HTML clipboard text.
pub fn extract_html_data_image(html: &str) -> Option<(Vec<u8>, &'static str)> {
    let lower = html.to_ascii_lowercase();
    let mut search_from = 0usize;
    while let Some(rel) = lower[search_from..].find("data:image/") {
        let start = search_from + rel;
        let lower_rest = &lower[start..];
        let Some(semi_rel) = lower_rest.find(";base64,") else {
            search_from = start + 11;
            continue;
        };
        let mime = &lower_rest[11..semi_rel];
        let data_start = start + semi_rel + ";base64,".len();
        let tail = &html[data_start..];
        let end_rel = tail
            .find(|c: char| {
                c == '"' || c == '\'' || c == ')' || c == '>' || c == '<' || c.is_whitespace()
            })
            .unwrap_or(tail.len());
        let encoded = &tail[..end_rel];
        if let Some(bytes) = decode_base64(encoded) {
            if is_gif(&bytes) {
                return Some((bytes, "gif"));
            }
            if is_png(&bytes) {
                return Some((bytes, "png"));
            }
            if bytes.len() >= 3 && bytes[0] == 0xFF && bytes[1] == 0xD8 && bytes[2] == 0xFF {
                return Some((bytes, "jpg"));
            }
            if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
                return Some((bytes, "webp"));
            }
            if mime == "bmp" {
                return Some((bytes, "bmp"));
            }
        }
        search_from = data_start + end_rel.max(1);
    }
    None
}

/// Small tolerant base64 decoder (whitespace ignored, padding optional).
pub fn decode_base64(input: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let mut buffer: u32 = 0;
    let mut bits: u32 = 0;
    for b in input.bytes() {
        let value = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            b'=' => break,
            b' ' | b'\n' | b'\r' | b'\t' => continue,
            _ => return None,
        };
        buffer = (buffer << 6) | value as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buffer >> bits) & 0xFF) as u8);
        }
    }
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

fn read_u32(dib: &[u8], offset: usize) -> Option<u32> {
    dib.get(offset..offset + 4)
        .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

fn read_i32(dib: &[u8], offset: usize) -> Option<i32> {
    read_u32(dib, offset).map(|v| v as i32)
}

fn read_u16(dib: &[u8], offset: usize) -> Option<u16> {
    dib.get(offset..offset + 2)
        .map(|b| u16::from_le_bytes([b[0], b[1]]))
}

fn mask_channel(pixel: u32, mask: u32) -> u8 {
    if mask == 0 {
        return 0;
    }
    let shift = mask.trailing_zeros();
    let max = mask >> shift;
    if max == 0 {
        return 0;
    }
    let value = (pixel & mask) >> shift;
    ((value as u64 * 255 + (max as u64) / 2) / max as u64) as u8
}

/// Decode a packed `CF_DIB` / `CF_DIBV5` / `CF_DIBV5` bitmap (no `BITMAPFILEHEADER`) into
/// tightly packed RGBA8 pixels. Supports uncompressed 24/32-bit DIBs and BI_BITFIELDS
/// (16/32-bit) with explicit channel masks, top-down and bottom-up row order.
pub fn dib_to_rgba(dib: &[u8]) -> Result<(Vec<u8>, u32, u32), String> {
    const BI_RGB: u32 = 0;
    const BI_BITFIELDS: u32 = 3;
    const BI_ALPHABITFIELDS: u32 = 6;
    let header_size =
        read_u32(dib, 0).ok_or_else(|| "DIB header is truncated".to_string())? as usize;
    if header_size < 40 || header_size > dib.len() {
        return Err("unsupported DIB header".to_string());
    }
    let width = read_i32(dib, 4).ok_or_else(|| "DIB width missing".to_string())?;
    let raw_height = read_i32(dib, 8).ok_or_else(|| "DIB height missing".to_string())?;
    let bpp = read_u16(dib, 14).ok_or_else(|| "DIB bit depth missing".to_string())? as u32;
    let compression = read_u32(dib, 16).unwrap_or(0);
    let top_down = raw_height < 0;
    let height = raw_height.unsigned_abs();
    let width_u = width.max(0) as u32;
    if width_u == 0 || height == 0 || width_u > 16_384 || height > 16_384 {
        return Err("clipboard bitmap has an unsupported size".to_string());
    }
    if !matches!(bpp, 16 | 24 | 32) {
        return Err(format!("unsupported clipboard bitmap depth: {bpp} bpp"));
    }
    let mut r_mask = 0u32;
    let mut g_mask = 0u32;
    let mut b_mask = 0u32;
    let mut a_mask = 0u32;
    match compression {
        BI_RGB => {
            if bpp != 24 && bpp != 32 {
                return Err("unsupported uncompressed clipboard bitmap depth".to_string());
            }
        }
        BI_BITFIELDS | BI_ALPHABITFIELDS => {
            if header_size >= 108 {
                r_mask = read_u32(dib, 40).unwrap_or(0);
                g_mask = read_u32(dib, 44).unwrap_or(0);
                b_mask = read_u32(dib, 48).unwrap_or(0);
                a_mask = read_u32(dib, 52).unwrap_or(0);
            } else {
                r_mask = read_u32(dib, 40).unwrap_or(0);
                g_mask = read_u32(dib, 44).unwrap_or(0);
                b_mask = read_u32(dib, 48).unwrap_or(0);
                if compression == BI_ALPHABITFIELDS {
                    a_mask = read_u32(dib, 52).unwrap_or(0);
                }
            }
            if r_mask == 0 || g_mask == 0 || b_mask == 0 {
                return Err("clipboard bitmap is missing colour masks".to_string());
            }
        }
        other => return Err(format!("unsupported clipboard bitmap compression: {other}")),
    }
    let bytes_per_pixel = (bpp / 8) as usize;
    let stride = (((width_u as usize) * (bpp as usize) + 31) / 32) * 4;
    let pixel_offset = if compression == BI_RGB && header_size == 40 {
        header_size
    } else {
        // BITMAPINFOHEADER masks (BI_BITFIELDS) sit right after the header; V4/V5 masks are
        // inside the header; a colour table is never present for 16/24/32 bpp.
        let extra_masks = if header_size == 40 {
            match compression {
                BI_BITFIELDS => 12,
                BI_ALPHABITFIELDS => 16,
                _ => 0,
            }
        } else {
            0
        };
        header_size + extra_masks
    };
    let needed = pixel_offset
        .checked_add(
            stride
                .checked_mul(height as usize)
                .ok_or("bitmap too large")?,
        )
        .ok_or("bitmap too large")?;
    if needed > dib.len() {
        return Err("clipboard bitmap pixel data is truncated".to_string());
    }
    let mut rgba = vec![0u8; (width_u as usize) * (height as usize) * 4];
    let mut all_alpha_zero = true;
    for y in 0..height as usize {
        let src_y = if top_down { y } else { height as usize - 1 - y };
        let row = pixel_offset + src_y * stride;
        for x in 0..width_u as usize {
            let p = row + x * bytes_per_pixel;
            let (r, g, b, a) = match compression {
                BI_RGB if bpp == 24 => (dib[p + 2], dib[p + 1], dib[p], 255),
                BI_RGB => (dib[p + 2], dib[p + 1], dib[p], dib[p + 3]),
                _ => {
                    let raw = if bpp == 16 {
                        u16::from_le_bytes([dib[p], dib[p + 1]]) as u32
                    } else {
                        u32::from_le_bytes([dib[p], dib[p + 1], dib[p + 2], dib[p + 3]])
                    };
                    let a = if a_mask != 0 {
                        mask_channel(raw, a_mask)
                    } else {
                        255
                    };
                    (
                        mask_channel(raw, r_mask),
                        mask_channel(raw, g_mask),
                        mask_channel(raw, b_mask),
                        a,
                    )
                }
            };
            if a != 0 {
                all_alpha_zero = false;
            }
            let di = (y * width_u as usize + x) * 4;
            rgba[di] = r;
            rgba[di + 1] = g;
            rgba[di + 2] = b;
            rgba[di + 3] = a;
        }
    }
    // Many 32-bit BI_RGB DIBs leave the fourth byte unused (zero). Treat a fully zero alpha
    // channel as opaque instead of turning the whole image invisible.
    if all_alpha_zero && compression == BI_RGB && bpp == 32 {
        for px in rgba.chunks_exact_mut(4) {
            px[3] = 255;
        }
    }
    Ok((rgba, width_u, height))
}

/// Encode RGBA8 pixels as PNG bytes (static fallback for `CF_DIB` clipboard images).
pub fn rgba_to_png(rgba: Vec<u8>, width: u32, height: u32) -> Result<Vec<u8>, String> {
    let image = image::RgbaImage::from_raw(width, height, rgba)
        .ok_or_else(|| "bitmap buffer does not match its dimensions".to_string())?;
    let mut cursor = std::io::Cursor::new(Vec::new());
    image::DynamicImage::ImageRgba8(image)
        .write_to(&mut cursor, image::ImageFormat::Png)
        .map_err(|e| format!("cannot encode clipboard image: {e}"))?;
    Ok(cursor.into_inner())
}

/// Convert a DIB clipboard payload into a PNG fallback ready to store as a wallpaper.
pub fn dib_to_png(dib: &[u8]) -> Result<Vec<u8>, String> {
    let (rgba, w, h) = dib_to_rgba(dib)?;
    rgba_to_png(rgba, w, h)
}

/// True when a copied text value is a path to an existing local image file.
pub fn text_as_existing_image_path(text: &str) -> Option<String> {
    let trimmed = text.trim().trim_matches('"');
    if trimmed.is_empty() || trimmed.len() > 4096 || trimmed.contains('\n') {
        return None;
    }
    let path = std::path::Path::new(trimmed);
    if !path.is_file() {
        return None;
    }
    let ext = path
        .extension()
        .and_then(|e| e.to_str())?
        .to_ascii_lowercase();
    if matches!(
        ext.as_str(),
        "png" | "jpg" | "jpeg" | "webp" | "gif" | "bmp"
    ) {
        Some(trimmed.to_string())
    } else {
        None
    }
}

#[cfg(windows)]
mod win {
    use super::*;
    use std::ffi::c_void;

    type Handle = *mut c_void;

    const CF_BITMAP: u32 = 2;
    const CF_DIB: u32 = 8;
    const CF_UNICODETEXT: u32 = 13;
    const CF_HDROP: u32 = 15;
    const CF_DIBV5: u32 = 17;
    const MAX_CLIP_BYTES: usize = 64 * 1024 * 1024;

    #[link(name = "user32")]
    extern "system" {
        fn OpenClipboard(hwnd: Handle) -> i32;
        fn CloseClipboard() -> i32;
        fn GetClipboardData(format: u32) -> Handle;
        fn EnumClipboardFormats(format: u32) -> u32;
        fn GetClipboardFormatNameW(format: u32, name: *mut u16, cch: i32) -> i32;
    }
    #[link(name = "shell32")]
    extern "system" {
        fn DragQueryFileW(hdrop: Handle, file: u32, buf: *mut u16, cch: u32) -> u32;
    }
    extern "system" {
        fn GlobalLock(handle: Handle) -> *mut c_void;
        fn GlobalUnlock(handle: Handle) -> i32;
        fn GlobalSize(handle: Handle) -> usize;
    }

    fn global_bytes(handle: Handle) -> Option<Vec<u8>> {
        if handle.is_null() {
            return None;
        }
        unsafe {
            let size = GlobalSize(handle);
            if size == 0 || size > MAX_CLIP_BYTES {
                return None;
            }
            let ptr = GlobalLock(handle);
            if ptr.is_null() {
                return None;
            }
            let bytes = std::slice::from_raw_parts(ptr as *const u8, size).to_vec();
            GlobalUnlock(handle);
            Some(bytes)
        }
    }

    fn format_name(format: u32) -> Option<String> {
        let mut buf = vec![0u16; 128];
        let len = unsafe { GetClipboardFormatNameW(format, buf.as_mut_ptr(), buf.len() as i32) };
        if len <= 0 {
            return None;
        }
        buf.truncate(len as usize);
        Some(String::from_utf16_lossy(&buf))
    }

    fn hdrop_files(hdrop: Handle) -> Vec<String> {
        let mut files = Vec::new();
        unsafe {
            let count = DragQueryFileW(hdrop, u32::MAX, std::ptr::null_mut(), 0);
            for index in 0..count.min(64) {
                let len = DragQueryFileW(hdrop, index, std::ptr::null_mut(), 0);
                if len == 0 || len > 32_768 {
                    continue;
                }
                let mut buf = vec![0u16; len as usize + 1];
                let copied = DragQueryFileW(hdrop, index, buf.as_mut_ptr(), len + 1);
                if copied > 0 {
                    buf.truncate(copied as usize);
                    files.push(String::from_utf16_lossy(&buf));
                }
            }
        }
        files
    }

    fn unicode_text(handle: Handle) -> Option<String> {
        if handle.is_null() {
            return None;
        }
        unsafe {
            let size = GlobalSize(handle);
            if size < 2 || size > 1024 * 1024 {
                return None;
            }
            let ptr = GlobalLock(handle);
            if ptr.is_null() {
                return None;
            }
            let units = std::slice::from_raw_parts(ptr as *const u16, size / 2);
            let end = units.iter().position(|&c| c == 0).unwrap_or(units.len());
            let text = String::from_utf16_lossy(&units[..end]);
            GlobalUnlock(handle);
            Some(text)
        }
    }

    fn read_open_clipboard() -> Result<ClipPayload, String> {
        unsafe {
            // 1. Copied/dragged files (Explorer, browser cached images) - preserves GIF bytes.
            let hdrop = GetClipboardData(CF_HDROP);
            if !hdrop.is_null() {
                let files = hdrop_files(hdrop);
                if !files.is_empty() {
                    return Ok(ClipPayload::Files(files));
                }
            }

            // Enumerate every available format once and keep the handles valid until we close.
            let mut formats: Vec<(u32, Option<String>)> = Vec::new();
            let mut format = 0u32;
            loop {
                format = EnumClipboardFormats(format);
                if format == 0 {
                    break;
                }
                formats.push((format, format_name(format)));
                if formats.len() > 512 {
                    break;
                }
            }

            // 2a. Raw PNG format.
            for (id, name) in &formats {
                if let Some(name) = name {
                    if name.eq_ignore_ascii_case("PNG") || name.eq_ignore_ascii_case("image/png") {
                        if let Some(bytes) = global_bytes(GetClipboardData(*id)) {
                            if is_png(&bytes) {
                                return Ok(ClipPayload::Image {
                                    bytes,
                                    ext: "png",
                                    animated: false,
                                });
                            }
                        }
                    }
                }
            }

            // 2b. Named GIF/image formats (GIF, image/gif, gif image, ...).
            for (id, name) in &formats {
                let Some(name) = name else { continue };
                if formats_eq_any(name, &["gif", "image/gif", "gif image", "image"]) {
                    if let Some(bytes) = global_bytes(GetClipboardData(*id)) {
                        if let Some(ext) = classify_raw_image(name, &bytes) {
                            return Ok(ClipPayload::Image {
                                bytes,
                                ext,
                                animated: ext == "gif",
                            });
                        }
                    }
                }
            }

            // 2c. Any other registered format whose payload is a GIF/PNG/JPEG/WebP image.
            for (id, name) in &formats {
                let Some(name) = name else { continue };
                let lower = name.to_ascii_lowercase();
                if !(lower.contains("gif")
                    || lower.contains("image")
                    || lower.contains("png")
                    || lower.contains("photo"))
                {
                    continue;
                }
                if let Some(bytes) = global_bytes(GetClipboardData(*id)) {
                    if let Some(ext) = classify_raw_image(name, &bytes) {
                        return Ok(ClipPayload::Image {
                            bytes,
                            ext,
                            animated: ext == "gif",
                        });
                    }
                }
            }

            // 3. HTML clipboard with inline data:image/...;base64 reference.
            for (id, name) in &formats {
                let Some(name) = name else { continue };
                if name.eq_ignore_ascii_case("HTML Format") {
                    if let Some(bytes) = global_bytes(GetClipboardData(*id)) {
                        let text = String::from_utf8_lossy(&bytes);
                        if let Some((data, ext)) = extract_html_data_image(&text) {
                            return Ok(ClipPayload::Image {
                                bytes: data,
                                ext,
                                animated: ext == "gif",
                            });
                        }
                    }
                }
            }

            // 4. Static bitmap fallback: CF_DIBV5 / CF_DIB (CF_BITMAP always travels with it).
            let _ = CF_BITMAP;
            for format_id in [CF_DIBV5, CF_DIB] {
                let handle = GetClipboardData(format_id);
                if handle.is_null() {
                    continue;
                }
                if let Some(bytes) = global_bytes(handle) {
                    match dib_to_png(&bytes) {
                        Ok(png) => {
                            return Ok(ClipPayload::Image {
                                bytes: png,
                                ext: "png",
                                animated: false,
                            });
                        }
                        Err(e) => {
                            eprintln!("[wallpaper-clip] clipboard bitmap format {format_id}: {e}");
                        }
                    }
                }
            }

            // 5. Plain text that is a path to an existing local image file.
            if let Some(text) = unicode_text(GetClipboardData(CF_UNICODETEXT)) {
                if let Some(path) = text_as_existing_image_path(&text) {
                    return Ok(ClipPayload::Files(vec![path]));
                }
            }

            Err("CLIPBOARD_HAS_NO_IMAGE".to_string())
        }
    }

    fn formats_eq_any(name: &str, candidates: &[&str]) -> bool {
        candidates.iter().any(|c| name.eq_ignore_ascii_case(c))
    }

    /// Read the best wallpaper payload currently on the Windows clipboard.
    pub fn read_clipboard_wallpaper() -> Result<ClipPayload, String> {
        let mut last_error = String::new();
        for attempt in 0..8 {
            let opened = unsafe { OpenClipboard(std::ptr::null_mut()) };
            if opened != 0 {
                let result = read_open_clipboard();
                unsafe {
                    CloseClipboard();
                }
                return result;
            }
            last_error = format!("OpenClipboard failed (attempt {})", attempt + 1);
            std::thread::sleep(std::time::Duration::from_millis(18));
        }
        Err(last_error)
    }
}

#[cfg(windows)]
pub use win::read_clipboard_wallpaper;

#[cfg(not(windows))]
pub fn read_clipboard_wallpaper() -> Result<ClipPayload, String> {
    Err("clipboard image import is only implemented on Windows".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dib_32(width: i32, height: i32, top_down: bool, pixels_bgra: &[[u8; 4]]) -> Vec<u8> {
        let mut dib = vec![0u8; 40];
        dib[0..4].copy_from_slice(&40u32.to_le_bytes());
        dib[4..8].copy_from_slice(&width.to_le_bytes());
        let h = if top_down { -height } else { height };
        dib[8..12].copy_from_slice(&h.to_le_bytes());
        dib[12..14].copy_from_slice(&1u16.to_le_bytes());
        dib[14..16].copy_from_slice(&32u16.to_le_bytes());
        for px in pixels_bgra {
            dib.extend_from_slice(px);
        }
        dib
    }

    #[test]
    fn dib_32bpp_bottom_up_and_top_down_decode_to_rgba() {
        // Bottom-up rows are stored bottom row first.
        let bottom_up = dib_32(
            2,
            2,
            false,
            &[
                [3, 2, 1, 255],
                [30, 20, 10, 255],
                [6, 5, 4, 255],
                [60, 50, 40, 255],
            ],
        );
        let (rgba, w, h) = dib_to_rgba(&bottom_up).unwrap();
        assert_eq!((w, h), (2, 2));
        // Top row in output is the last stored row.
        assert_eq!(&rgba[0..4], &[4, 5, 6, 255]);
        assert_eq!(&rgba[12..16], &[10, 20, 30, 255]);

        let top_down = dib_32(
            2,
            2,
            true,
            &[
                [3, 2, 1, 255],
                [30, 20, 10, 255],
                [6, 5, 4, 255],
                [60, 50, 40, 255],
            ],
        );
        let (rgba_td, _, _) = dib_to_rgba(&top_down).unwrap();
        assert_eq!(&rgba_td[0..4], &[1, 2, 3, 255]);
        assert_eq!(&rgba_td[12..16], &[40, 50, 60, 255]);
    }

    #[test]
    fn dib_24bpp_bgra_zero_alpha_becomes_opaque_and_encodes_png() {
        let mut dib = vec![0u8; 40];
        dib[0..4].copy_from_slice(&40u32.to_le_bytes());
        dib[4..8].copy_from_slice(&1i32.to_le_bytes());
        dib[8..12].copy_from_slice(&1i32.to_le_bytes());
        dib[12..14].copy_from_slice(&1u16.to_le_bytes());
        dib[14..16].copy_from_slice(&24u16.to_le_bytes());
        dib.extend_from_slice(&[10, 20, 30, 0]); // BGR + padding to 4 bytes
        let (rgba, _, _) = dib_to_rgba(&dib).unwrap();
        assert_eq!(rgba, vec![30, 20, 10, 255]);

        let mut dib32 = dib_32(1, 1, true, &[[5, 6, 7, 0]]);
        let (rgba32, _, _) = dib_to_rgba(&dib32).unwrap();
        assert_eq!(rgba32, vec![7, 6, 5, 255]);
        let png = dib_to_png(&dib32).unwrap();
        assert!(is_png(&png));
        dib32.clear();
        let _ = dib32;
    }

    #[test]
    fn dib_bitfields_with_masks_decode_channels() {
        // 32-bit BI_BITFIELDS with XRGB masks in a 108-byte V4 header.
        let mut dib = vec![0u8; 108];
        dib[0..4].copy_from_slice(&108u32.to_le_bytes());
        dib[4..8].copy_from_slice(&1i32.to_le_bytes());
        dib[8..12].copy_from_slice(&1i32.to_le_bytes());
        dib[12..14].copy_from_slice(&1u16.to_le_bytes());
        dib[14..16].copy_from_slice(&32u16.to_le_bytes());
        dib[16..20].copy_from_slice(&3u32.to_le_bytes());
        dib[40..44].copy_from_slice(&0x00FF_0000u32.to_le_bytes());
        dib[44..48].copy_from_slice(&0x0000_FF00u32.to_le_bytes());
        dib[48..52].copy_from_slice(&0x0000_00FFu32.to_le_bytes());
        dib[52..56].copy_from_slice(&0u32.to_le_bytes());
        dib.extend_from_slice(&0x0012_3456u32.to_le_bytes());
        let (rgba, _, _) = dib_to_rgba(&dib).unwrap();
        assert_eq!(rgba, vec![0x12, 0x34, 0x56, 255]);
    }

    #[test]
    fn html_data_uri_and_base64_decode_gif_and_png() {
        let gif_bytes = b"GIF89a\x01\x00\x01\x00\x00\x00\x00;";
        let encoded = {
            // Standard base64 encoder for the test fixture.
            const TABLE: &[u8] =
                b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
            let mut out = String::new();
            for chunk in gif_bytes.chunks(3) {
                let b = [
                    chunk[0],
                    *chunk.get(1).unwrap_or(&0),
                    *chunk.get(2).unwrap_or(&0),
                ];
                out.push(TABLE[(b[0] >> 2) as usize] as char);
                out.push(TABLE[(((b[0] & 3) << 4) | (b[1] >> 4)) as usize] as char);
                out.push(if chunk.len() > 1 {
                    TABLE[(((b[1] & 15) << 2) | (b[2] >> 6)) as usize] as char
                } else {
                    '='
                });
                out.push(if chunk.len() > 2 {
                    TABLE[(b[2] & 63) as usize] as char
                } else {
                    '='
                });
            }
            out
        };
        let html = format!(
            "<html><body><!--StartFragment--><img src=\"data:image/gif;base64,{encoded}\"><!--EndFragment--></body></html>"
        );
        let (bytes, ext) = extract_html_data_image(&html).expect("data URI extracted");
        assert_eq!(ext, "gif");
        assert_eq!(bytes, gif_bytes);
        assert!(extract_html_data_image("<img src=\"https://example.com/a.gif\">").is_none());
        assert_eq!(decode_base64("aGVsbG8=").unwrap(), b"hello");
    }

    #[test]
    fn raw_format_classification_prefers_actual_magic() {
        let gif = b"GIF89a....";
        assert_eq!(classify_raw_image("GIF", gif), Some("gif"));
        assert_eq!(classify_raw_image("image/gif", gif), Some("gif"));
        assert_eq!(classify_raw_image("GIF", b"not a gif"), None);
        let png = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0, 0];
        assert_eq!(classify_raw_image("PNG", &png), Some("png"));
        assert_eq!(classify_raw_image("HTML Format", &png), None);
    }

    #[test]
    fn copied_text_path_is_only_accepted_for_existing_images() {
        let unique = std::env::temp_dir().join(format!(
            "aira-clip-test-{}-{}.gif",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::write(&unique, b"GIF89a").unwrap();
        let path = unique.to_string_lossy().into_owned();
        assert_eq!(
            text_as_existing_image_path(&format!("  \"{path}\"  ")),
            Some(path.clone())
        );
        let txt = unique.with_extension("txt");
        std::fs::write(&txt, b"hi").unwrap();
        assert!(text_as_existing_image_path(&txt.to_string_lossy()).is_none());
        assert!(text_as_existing_image_path("https://example.com/a.png").is_none());
        let _ = std::fs::remove_file(&unique);
        let _ = std::fs::remove_file(&txt);
    }
}
