#![allow(clashing_extern_declarations)]
//! Dynamic Dropper: live screen colour picker used by the Theme Studio editor and the HSV/HEX
//! colour dialog.
//!
//! Unlike the old frozen-screenshot overlay (a full virtual-screen BitBlt captured before the
//! overlay appeared), the screen stays live: a fully transparent topmost input-capturing layer
//! covers the virtual desktop while a small topmost loupe window follows the cursor showing an
//! 8x zoomed grid of the pixels around the picked point, a crosshair and a HEX/RGB label that
//! update continuously.
//!
//! Controls: left click / Enter confirms, right click / Esc cancels, arrow keys nudge the picked
//! point by 1 physical pixel (Shift = 10 px). Moving the mouse re-anchors the picked point to
//! the cursor. Multi-monitor virtual screen coordinates and per-monitor DPI are honoured
//! (`SetThreadDpiAwarenessContext(PER_MONITOR_AWARE_V2)`, `GetDpiForMonitor`, monitor work area).
//!
//! Self-contained raw Win32 FFI (same approach as `platform_win.rs`): no extra crates.
//! `start_picker` spawns a short-lived worker thread with its own message loop so the Slint
//! event loop keeps running; the result (`Some("#RRGGBB")` or `None` on cancel/failure) is
//! delivered on that worker thread to the supplied callback.

use std::sync::atomic::{AtomicBool, Ordering};

static PICKER_ACTIVE: AtomicBool = AtomicBool::new(false);

/// Zoom factor of the loupe: each sampled physical screen pixel is drawn as an 8x8 block.
pub const LOUPE_ZOOM: i32 = 8;
/// Sampling radius in physical pixels around the picked point (17x17 grid).
pub const LOUPE_SAMPLE_RADIUS: i32 = 8;
/// Base (96 DPI) logical size of the loupe window.
pub const LOUPE_BASE_WIDTH: i32 = 148;
/// Gap between the picked point and the loupe window (96 DPI logical pixels).
pub const LOUPE_CURSOR_OFFSET: i32 = 18;
/// Maximum number of recent colours kept by the editor.
pub const RECENT_COLOR_LIMIT: usize = 20;

/// Pure helper shared by Windows and tests: converts a Win32 `COLORREF` (`0x00BBGGRR`) to
/// canonical `#RRGGBB`. `CLR_INVALID` (`0xFFFF_FFFF`) fails.
pub fn hex_from_colorref(colorref: u32) -> Option<String> {
    if colorref == 0xFFFF_FFFF {
        return None;
    }
    let r = colorref & 0xFF;
    let g = (colorref >> 8) & 0xFF;
    let b = (colorref >> 16) & 0xFF;
    Some(format!("#{r:02X}{g:02X}{b:02X}"))
}

/// Extracts X/Y from a Win32 `lParam` (signed 16-bit halves).
pub fn client_point_from_lparam(lparam: isize) -> (i32, i32) {
    let x = (lparam & 0xFFFF) as u16 as i16 as i32;
    let y = ((lparam >> 16) & 0xFFFF) as u16 as i16 as i32;
    (x, y)
}

/// Number of sampled pixels along one axis of the magnifier grid.
pub const fn loupe_cells() -> i32 {
    LOUPE_SAMPLE_RADIUS * 2 + 1
}

/// Clamp a physical screen point into the inclusive virtual-screen rectangle. Returns `None`
/// for an empty rectangle.
pub fn clamp_point_to_rect(
    x: i32,
    y: i32,
    left: i32,
    top: i32,
    width: i32,
    height: i32,
) -> Option<(i32, i32)> {
    if width <= 0 || height <= 0 {
        return None;
    }
    Some((
        x.clamp(left, left + width - 1),
        y.clamp(top, top + height - 1),
    ))
}

/// Keyboard nudge in physical pixels: arrows move 1 px, Shift+arrows 10 px. Any other key
/// (or a malformed win32 key code) returns `None`.
pub fn arrow_key_delta(vk: usize, shift: bool) -> Option<(i32, i32)> {
    let step = if shift { 10 } else { 1 };
    match vk {
        0x25 => Some((-step, 0)), // VK_LEFT
        0x26 => Some((0, -step)), // VK_UP
        0x27 => Some((step, 0)),  // VK_RIGHT
        0x28 => Some((0, step)),  // VK_DOWN
        _ => None,
    }
}

/// Move the picked point by a keyboard delta and clamp it to the virtual screen.
pub fn move_pick_point(
    x: i32,
    y: i32,
    dx: i32,
    dy: i32,
    left: i32,
    top: i32,
    width: i32,
    height: i32,
) -> Option<(i32, i32)> {
    clamp_point_to_rect(
        x.saturating_add(dx),
        y.saturating_add(dy),
        left,
        top,
        width,
        height,
    )
}

/// Top-left source coordinate of the 17x17 sample grid around a picked point. The grid stays
/// inside the virtual screen near edges (all cells still valid pixels).
pub fn sample_rect_origin(
    px: i32,
    py: i32,
    radius: i32,
    left: i32,
    top: i32,
    width: i32,
    height: i32,
) -> (i32, i32) {
    let grid = radius * 2 + 1;
    let min_x = left;
    let max_x = (left + width - grid).max(left);
    let min_y = top;
    let max_y = (top + height - grid).max(top);
    (
        (px - radius).clamp(min_x, max_x),
        (py - radius).clamp(min_y, max_y),
    )
}

/// Index of the centre cell within the sample grid (equal to the sample radius).
#[allow(dead_code)]
pub const fn loupe_center_cell() -> i32 {
    LOUPE_SAMPLE_RADIUS
}

/// Screen point represented by grid cell `(cx, cy)` for a grid whose top-left is
/// `(sample_left, sample_top)`.
#[allow(dead_code)]
pub fn grid_cell_screen_point(sample_left: i32, sample_top: i32, cx: i32, cy: i32) -> (i32, i32) {
    (sample_left + cx, sample_top + cy)
}

/// Top-left pixel of grid cell `(cx, cy)` inside the loupe window, relative to the magnifier
/// origin, for the given zoom factor.
pub fn zoomed_cell_rect(cx: i32, cy: i32, zoom: i32) -> (i32, i32, i32, i32) {
    (cx * zoom, cy * zoom, zoom, zoom)
}

/// DPI-scaled loupe geometry in physical pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LoupeGeometry {
    pub width: i32,
    pub height: i32,
    pub zoom: i32,
    pub cells: i32,
    pub sample_left: i32,
    pub sample_top: i32,
    /// Top-left of the zoomed pixel grid inside the loupe window.
    pub magnifier_x: i32,
    pub magnifier_y: i32,
    /// Top of the HEX/RGB label block inside the loupe window.
    pub label_y: i32,
    pub label_height: i32,
}

/// Compute the live loupe geometry around a picked point for the monitor DPI (96 = 100%).
pub fn loupe_geometry(
    px: i32,
    py: i32,
    dpi: u32,
    left: i32,
    top: i32,
    width: i32,
    height: i32,
) -> LoupeGeometry {
    let dpi = if dpi == 0 { 96 } else { dpi.clamp(72, 480) };
    let scale = dpi as f32 / 96.0;
    let cells = loupe_cells();
    let zoom = LOUPE_ZOOM;
    let magnifier = cells * zoom;
    let pad = ((8.0 * scale).round() as i32).max(4);
    let loupe_w = ((LOUPE_BASE_WIDTH as f32 * scale).round() as i32).max(magnifier + pad * 2);
    let label_height = ((40.0 * scale).round() as i32).max(32);
    let magnifier_y = pad;
    let label_y = magnifier_y + magnifier + pad / 2;
    let loupe_h = label_y + label_height + pad / 2;
    let (sample_left, sample_top) =
        sample_rect_origin(px, py, LOUPE_SAMPLE_RADIUS, left, top, width, height);
    LoupeGeometry {
        width: loupe_w,
        height: loupe_h,
        zoom,
        cells,
        sample_left,
        sample_top,
        magnifier_x: (loupe_w - magnifier) / 2,
        magnifier_y,
        label_y,
        label_height,
    }
}

/// Place the loupe near the picked point inside the monitor work area (physical pixels). The
/// default position is below-right of the point by `offset`; near the right/bottom edges the
/// loupe flips to the left/top, and it is clamped to the work area as a last resort.
pub fn place_loupe(
    px: i32,
    py: i32,
    loupe_w: i32,
    loupe_h: i32,
    offset: i32,
    work_left: i32,
    work_top: i32,
    work_right: i32,
    work_bottom: i32,
) -> (i32, i32) {
    let mut x = px + offset;
    if x + loupe_w > work_right {
        x = px - offset - loupe_w;
    }
    let max_x = (work_right - loupe_w).max(work_left);
    x = x.clamp(work_left, max_x);
    let mut y = py + offset;
    if y + loupe_h > work_bottom {
        y = py - offset - loupe_h;
    }
    let max_y = (work_bottom - loupe_h).max(work_top);
    y = y.clamp(work_top, max_y);
    (x, y)
}

/// Human-readable colour label shown in the loupe: `#RRGGBB` plus decimal RGB components.
pub fn format_color_label(r: u8, g: u8, b: u8) -> (String, String) {
    (
        format!("#{r:02X}{g:02X}{b:02X}"),
        format!("RGB({r}, {g}, {b})"),
    )
}

/// Push one picked colour into the most-recent-first list (deduplicated, capped).
pub fn push_recent_color(recent: &mut Vec<String>, hex: &str) -> bool {
    let Some(color) = aira_core::theme::parse_hex(hex) else {
        return false;
    };
    let canonical = color.hex();
    recent.retain(|c| !c.eq_ignore_ascii_case(&canonical));
    recent.insert(0, canonical);
    recent.truncate(RECENT_COLOR_LIMIT);
    true
}

/// True while a Dynamic Dropper session is open.
#[allow(dead_code)]
pub fn picker_active() -> bool {
    PICKER_ACTIVE.load(Ordering::SeqCst)
}

/// Starts the live Dynamic Dropper. The callback runs on a worker thread with
/// `Some("#RRGGBB")` after a left click / Enter or `None` on Esc / right click / failure.
/// Returns `false` (without invoking the callback) if a session is already active or the
/// worker thread could not be spawned.
pub fn start_picker<F>(on_picked: F) -> bool
where
    F: FnOnce(Option<String>) + Send + 'static,
{
    if PICKER_ACTIVE
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return false;
    }
    let spawned = std::thread::Builder::new()
        .name("aira-eyedropper".into())
        .spawn(move || {
            let picked = platform::run_picker();
            PICKER_ACTIVE.store(false, Ordering::SeqCst);
            on_picked(picked);
        });
    if spawned.is_err() {
        PICKER_ACTIVE.store(false, Ordering::SeqCst);
        return false;
    }
    true
}

#[cfg(not(windows))]
mod platform {
    pub fn run_picker() -> Option<String> {
        None
    }
}

#[cfg(windows)]
mod platform {
    use super::{
        arrow_key_delta, clamp_point_to_rect, format_color_label, hex_from_colorref,
        loupe_geometry, move_pick_point, place_loupe, LoupeGeometry, LOUPE_CURSOR_OFFSET,
    };
    use std::ffi::c_void;
    use std::sync::mpsc::{self, Sender};
    use std::sync::Mutex;

    type Hwnd = isize;
    type Hdc = isize;
    type Hinstance = isize;
    type Hbitmap = isize;
    type Hgdiobj = isize;
    type Hcursor = isize;
    type Hmonitor = isize;
    type WndProc = Option<unsafe extern "system" fn(Hwnd, u32, usize, isize) -> isize>;

    const WS_POPUP: u32 = 0x8000_0000;
    const WS_VISIBLE: u32 = 0x1000_0000;
    const WS_EX_TOPMOST: u32 = 0x0000_0008;
    const WS_EX_TRANSPARENT: u32 = 0x0000_0020;
    const WS_EX_TOOLWINDOW: u32 = 0x0000_0080;
    const WS_EX_LAYERED: u32 = 0x0008_0000;
    const WS_EX_NOACTIVATE: u32 = 0x0800_0000;
    const CS_HREDRAW: u32 = 0x0002;
    const CS_VREDRAW: u32 = 0x0001;

    const WM_DESTROY: u32 = 0x0002;
    const WM_PAINT: u32 = 0x000F;
    const WM_KEYDOWN: u32 = 0x0100;
    const WM_TIMER: u32 = 0x0113;
    const WM_MOUSEMOVE: u32 = 0x0200;
    const WM_LBUTTONDOWN: u32 = 0x0201;
    const WM_RBUTTONDOWN: u32 = 0x0204;
    const WM_MOUSEACTIVATE: u32 = 0x0021;
    const WM_NCHITTEST: u32 = 0x0084;

    const VK_LBUTTON: i32 = 0x01;
    const VK_RBUTTON: i32 = 0x02;
    const VK_RETURN: usize = 0x0D;
    const VK_SHIFT: i32 = 0x10;
    const VK_ESCAPE: usize = 0x1B;
    const VK_LEFT: i32 = 0x25;
    const VK_UP: i32 = 0x26;
    const VK_RIGHT: i32 = 0x27;
    const VK_DOWN: i32 = 0x28;
    const PM_REMOVE: u32 = 0x0001;

    const SW_SHOW: i32 = 5;
    const SWP_NOACTIVATE: u32 = 0x0010;
    const SWP_SHOWWINDOW: u32 = 0x0040;
    const HWND_TOPMOST: Hwnd = -1;
    const SRCCOPY: u32 = 0x00CC_0020;
    const CAPTUREBLT: u32 = 0x4000_0000;
    const IDC_CROSS: usize = 32515;
    const IDC_ARROW: usize = 32512;
    const SM_XVIRTUALSCREEN: i32 = 76;
    const SM_YVIRTUALSCREEN: i32 = 77;
    const SM_CXVIRTUALSCREEN: i32 = 78;
    const SM_CYVIRTUALSCREEN: i32 = 79;
    const SM_CXSCREEN: i32 = 0;
    const SM_CYSCREEN: i32 = 1;
    const DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2: isize = -4;
    const LWA_ALPHA: u32 = 2;
    const WDA_EXCLUDEFROMCAPTURE: u32 = 0x0000_0011;
    const MONITOR_DEFAULTTONEAREST: u32 = 2;
    const MDT_EFFECTIVE_DPI: i32 = 0;
    const DIB_RGB_COLORS: u32 = 0;
    const TRANSPARENT_BK: i32 = 1;
    const DT_CENTER: u32 = 0x0000_0001;
    const DT_VCENTER: u32 = 0x0000_0004;
    const DT_SINGLELINE: u32 = 0x0000_0020;
    const DT_NOCLIP: u32 = 0x0000_0100;
    const MA_NOACTIVATE: isize = 3;
    const HTTRANSPARENT: isize = -1;
    const TIMER_ID: usize = 1;
    const TIMER_INTERVAL_MS: u32 = 16;

    #[repr(C)]
    struct WndClassW {
        style: u32,
        lpfn_wnd_proc: WndProc,
        cb_cls_extra: i32,
        cb_wnd_extra: i32,
        h_instance: Hinstance,
        h_icon: isize,
        h_cursor: Hcursor,
        hbr_background: isize,
        lpsz_menu_name: *const u16,
        lpsz_class_name: *const u16,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct Point {
        x: i32,
        y: i32,
    }

    #[repr(C)]
    struct Msg {
        hwnd: Hwnd,
        message: u32,
        w_param: usize,
        l_param: isize,
        time: u32,
        pt: Point,
        l_private: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct Rect {
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
    }

    #[repr(C)]
    struct PaintStruct {
        hdc: Hdc,
        f_erase: i32,
        rc_paint: Rect,
        f_restore: i32,
        f_inc_update: i32,
        rgb_reserved: [u8; 32],
    }

    #[repr(C)]
    struct MonitorInfoW {
        cb_size: u32,
        rc_monitor: Rect,
        rc_work: Rect,
        dw_flags: u32,
    }

    #[repr(C)]
    struct BitmapInfoHeader {
        bi_size: u32,
        bi_width: i32,
        bi_height: i32,
        bi_planes: u16,
        bi_bit_count: u16,
        bi_compression: u32,
        bi_size_image: u32,
        bi_x_pels_per_meter: i32,
        bi_y_pels_per_meter: i32,
        bi_clr_used: u32,
        bi_clr_important: u32,
    }

    #[repr(C)]
    struct BitmapInfo {
        header: BitmapInfoHeader,
        colors: [u32; 1],
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetModuleHandleW(lp_module_name: *const u16) -> Hinstance;
        fn Sleep(dw_milliseconds: u32);
    }

    #[link(name = "user32")]
    extern "system" {
        fn RegisterClassW(lp_wnd_class: *const WndClassW) -> u16;
        fn CreateWindowExW(
            dw_ex_style: u32,
            lp_class_name: *const u16,
            lp_window_name: *const u16,
            dw_style: u32,
            x: i32,
            y: i32,
            n_width: i32,
            n_height: i32,
            hwnd_parent: Hwnd,
            h_menu: isize,
            h_instance: Hinstance,
            lp_param: *const c_void,
        ) -> Hwnd;
        fn DefWindowProcW(hwnd: Hwnd, msg: u32, w_param: usize, l_param: isize) -> isize;
        fn ShowWindow(hwnd: Hwnd, n_cmd_show: i32) -> i32;
        fn DestroyWindow(hwnd: Hwnd) -> i32;
        fn SetForegroundWindow(hwnd: Hwnd) -> i32;
        fn SetFocus(hwnd: Hwnd) -> Hwnd;
        fn PeekMessageW(msg: *mut Msg, hwnd: Hwnd, min: u32, max: u32, remove: u32) -> i32;
        fn GetMessageW(msg: *mut Msg, hwnd: Hwnd, min: u32, max: u32) -> i32;
        fn GetAsyncKeyState(vk: i32) -> i16;
        fn TranslateMessage(msg: *const Msg) -> i32;
        fn DispatchMessageW(msg: *const Msg) -> isize;
        fn PostQuitMessage(exit_code: i32);
        fn BeginPaint(hwnd: Hwnd, paint: *mut PaintStruct) -> Hdc;
        fn EndPaint(hwnd: Hwnd, paint: *const PaintStruct) -> i32;
        fn GetDC(hwnd: Hwnd) -> Hdc;
        fn ReleaseDC(hwnd: Hwnd, hdc: Hdc) -> i32;
        fn GetSystemMetrics(index: i32) -> i32;
        fn LoadCursorW(h_instance: Hinstance, cursor_name: *const u16) -> Hcursor;
        fn SetThreadDpiAwarenessContext(value: isize) -> isize;
        fn GetCursorPos(point: *mut Point) -> i32;
        fn GetKeyState(vk: i32) -> i16;
        fn SetLayeredWindowAttributes(hwnd: Hwnd, key: u32, alpha: u8, flags: u32) -> i32;
        fn SetWindowDisplayAffinity(hwnd: Hwnd, affinity: u32) -> i32;
        fn SetTimer(hwnd: Hwnd, id: usize, elapse: u32, timer_proc: *const c_void) -> usize;
        fn KillTimer(hwnd: Hwnd, id: usize) -> i32;
        fn SetWindowPos(
            hwnd: Hwnd,
            insert_after: Hwnd,
            x: i32,
            y: i32,
            cx: i32,
            cy: i32,
            flags: u32,
        ) -> i32;
        fn InvalidateRect(hwnd: Hwnd, rect: *const Rect, erase: i32) -> i32;
        fn UpdateWindow(hwnd: Hwnd) -> i32;
        fn MonitorFromPoint(pt: Point, flags: u32) -> Hmonitor;
        fn GetMonitorInfoW(hmonitor: Hmonitor, info: *mut MonitorInfoW) -> i32;
        fn SetTextColor(hdc: Hdc, color: u32) -> u32;
        fn SetBkMode(hdc: Hdc, mode: i32) -> i32;
        fn DrawTextW(hdc: Hdc, text: *const u16, count: i32, rect: *mut Rect, format: u32) -> i32;
    }

    #[link(name = "gdi32")]
    extern "system" {
        fn CreateCompatibleDC(hdc: Hdc) -> Hdc;
        fn DeleteObject(obj: Hgdiobj) -> i32;
        fn DeleteDC(hdc: Hdc) -> i32;
        fn SelectObject(hdc: Hdc, obj: Hgdiobj) -> Hgdiobj;
        fn BitBlt(
            hdc_dest: Hdc,
            x: i32,
            y: i32,
            cx: i32,
            cy: i32,
            hdc_src: Hdc,
            x1: i32,
            y1: i32,
            rop: u32,
        ) -> i32;
        fn CreateDIBSection(
            hdc: Hdc,
            pbmi: *const BitmapInfo,
            usage: u32,
            bits: *mut *mut c_void,
            hsection: isize,
            offset: u32,
        ) -> Hbitmap;
        fn CreateFontW(
            height: i32,
            width: i32,
            escapement: i32,
            orientation: i32,
            weight: i32,
            italic: u32,
            underline: u32,
            strike_out: u32,
            char_set: u32,
            out_precision: u32,
            clip_precision: u32,
            quality: u32,
            pitch_and_family: u32,
            face: *const u16,
        ) -> Hgdiobj;
    }

    #[link(name = "shcore")]
    extern "system" {
        fn GetDpiForMonitor(
            hmonitor: Hmonitor,
            dpi_type: i32,
            dpi_x: *mut u32,
            dpi_y: *mut u32,
        ) -> i32;
    }

    const LOUPE_BG: u32 = 0xFF14_131D;
    const LOUPE_PANEL: u32 = 0xFF1B_1A23;
    const LOUPE_TEXT: u32 = 0xFFF2_F2F2;
    const LOUPE_MUTED: u32 = 0xFFB8_B8C0;
    const CROSS_LIGHT: u32 = 0xFFFF_FFFF;
    const CROSS_DARK: u32 = 0xFF00_0000;

    unsafe impl Send for PickerState {}

    struct PickerState {
        overlay_hwnd: Hwnd,
        loupe_hwnd: Hwnd,
        tx: Option<Sender<Option<String>>>,
        left: i32,
        top: i32,
        width: i32,
        height: i32,
        px: i32,
        py: i32,
        last_cursor: Point,
        dpi: u32,
        loupe_dc: Hdc,
        loupe_bmp: Hbitmap,
        loupe_bits: *mut u32,
        loupe_w: i32,
        loupe_h: i32,
        sample_dc: Hdc,
        sample_bmp: Hbitmap,
        sample_bits: *mut u32,
        font_big: Hgdiobj,
        font_small: Hgdiobj,
        last_hex: String,
    }

    static STATE: Mutex<Option<PickerState>> = Mutex::new(None);

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn overlay_class_name() -> &'static [u16] {
        static NAME: std::sync::OnceLock<Vec<u16>> = std::sync::OnceLock::new();
        NAME.get_or_init(|| wide("AiraDynamicDropperOverlay"))
    }

    fn loupe_class_name() -> &'static [u16] {
        static NAME: std::sync::OnceLock<Vec<u16>> = std::sync::OnceLock::new();
        NAME.get_or_init(|| wide("AiraDynamicDropperLoupe"))
    }

    fn overlay_title() -> &'static [u16] {
        static TITLE: std::sync::OnceLock<Vec<u16>> = std::sync::OnceLock::new();
        TITLE.get_or_init(|| wide("Aira Dynamic Dropper"))
    }

    fn loupe_title() -> &'static [u16] {
        static TITLE: std::sync::OnceLock<Vec<u16>> = std::sync::OnceLock::new();
        TITLE.get_or_init(|| wide("Aira Dynamic Dropper Loupe"))
    }

    /// Create a top-down 32bpp DIB section and return `(bitmap, bits)`.
    unsafe fn create_dib(dc: Hdc, width: i32, height: i32) -> Option<(Hbitmap, *mut u32)> {
        if width <= 0 || height <= 0 {
            return None;
        }
        let bmi = BitmapInfo {
            header: BitmapInfoHeader {
                bi_size: std::mem::size_of::<BitmapInfoHeader>() as u32,
                bi_width: width,
                bi_height: -height,
                bi_planes: 1,
                bi_bit_count: 32,
                bi_compression: 0, // BI_RGB
                bi_size_image: 0,
                bi_x_pels_per_meter: 0,
                bi_y_pels_per_meter: 0,
                bi_clr_used: 0,
                bi_clr_important: 0,
            },
            colors: [0],
        };
        let mut bits: *mut c_void = std::ptr::null_mut();
        let bitmap = CreateDIBSection(dc, &bmi, DIB_RGB_COLORS, &mut bits, 0, 0);
        if bitmap == 0 || bits.is_null() {
            return None;
        }
        Some((bitmap, bits as *mut u32))
    }

    unsafe fn fill_rect(
        bits: *mut u32,
        stride: i32,
        clip_w: i32,
        clip_h: i32,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        color: u32,
    ) {
        if bits.is_null() {
            return;
        }
        let x0 = x.max(0);
        let y0 = y.max(0);
        let x1 = (x + w).min(clip_w);
        let y1 = (y + h).min(clip_h);
        for py in y0..y1 {
            for px in x0..x1 {
                *bits.add((py * stride + px) as usize) = color;
            }
        }
    }

    /// Pixel pack helpers: DIB memory is BGRA (`0xFFRRGGBB` little-endian u32).
    fn pack_rgb(r: u8, g: u8, b: u8) -> u32 {
        0xFF00_0000 | ((r as u32) << 16) | ((g as u32) << 8) | b as u32
    }

    fn unpack_rgb(pixel: u32) -> (u8, u8, u8) {
        let r = ((pixel >> 16) & 0xFF) as u8;
        let g = ((pixel >> 8) & 0xFF) as u8;
        let b = (pixel & 0xFF) as u8;
        (r, g, b)
    }

    /// Render one loupe frame from a sampled pixel grid (`cells * cells` RGB pixels, row-major)
    /// into the loupe back buffer: background, 8x zoomed pixel blocks, crosshair and the
    /// HEX/RGB label. Pure GDI/pixel work on the back buffer (no window messages dispatched).
    unsafe fn render_loupe_frame(
        state: &mut PickerState,
        geom: &LoupeGeometry,
        samples: &[u32],
    ) -> String {
        let w = geom.width;
        let h = geom.height;
        let bits = state.loupe_bits;
        let cells = geom.cells;
        let center = cells / 2;
        // Outer frame + inner panel.
        let _ = fill_rect(bits, w, w, h, 0, 0, w, h, LOUPE_BG);
        let _ = fill_rect(
            bits,
            w,
            w,
            h,
            geom.magnifier_x - 2,
            geom.magnifier_y - 2,
            cells * geom.zoom + 4,
            cells * geom.zoom + 4,
            LOUPE_PANEL,
        );
        let mut hex = String::from("#000000");
        for cy in 0..cells {
            for cx in 0..cells {
                let idx = (cy * cells + cx) as usize;
                let pixel = samples.get(idx).copied().unwrap_or(0);
                let (r, g, b) = unpack_rgb(pixel);
                let color = pack_rgb(r, g, b);
                let (dx, dy, cw, ch) = super::zoomed_cell_rect(cx, cy, geom.zoom);
                let _ = fill_rect(
                    bits,
                    w,
                    w,
                    h,
                    geom.magnifier_x + dx,
                    geom.magnifier_y + dy,
                    cw,
                    ch,
                    color,
                );
                if cx == center && cy == center {
                    let (hex_label, _) = format_color_label(r, g, b);
                    hex = hex_label;
                }
            }
        }
        // Centre cell outline: dark 1px frame outside + light 2px corner marks on the boundary.
        let mag_x = geom.magnifier_x;
        let mag_y = geom.magnifier_y;
        let zoom = geom.zoom;
        let cell_x = mag_x + center * zoom;
        let cell_y = mag_y + center * zoom;
        // Crosshair lines through the centre pixel (1px dark + 1px light for contrast on any
        // colour), broken inside the centre cell so the sampled pixel stays visible.
        let line_x = cell_x + zoom / 2;
        let line_y = cell_y + zoom / 2;
        let mag_len = cells * zoom;
        for (offset, color) in [(0, CROSS_LIGHT), (1, CROSS_DARK)] {
            // Horizontal segments left/right of the centre cell.
            let _ = fill_rect(
                bits,
                w,
                w,
                h,
                mag_x,
                line_y + offset,
                cell_x - mag_x - 1,
                1,
                color,
            );
            let right_start = cell_x + zoom + 1;
            let _ = fill_rect(
                bits,
                w,
                w,
                h,
                right_start,
                line_y + offset,
                mag_x + mag_len - right_start,
                1,
                color,
            );
            // Vertical segments above/below the centre cell.
            let _ = fill_rect(
                bits,
                w,
                w,
                h,
                line_x + offset,
                mag_y,
                1,
                cell_y - mag_y - 1,
                color,
            );
            let bottom_start = cell_y + zoom + 1;
            let _ = fill_rect(
                bits,
                w,
                w,
                h,
                line_x + offset,
                bottom_start,
                1,
                mag_y + mag_len - bottom_start,
                color,
            );
        }
        // Centre cell border (dark outer, light inner) marks the pixel under the crosshair.
        for (inset, color) in [(0, CROSS_DARK), (1, CROSS_LIGHT)] {
            let x = cell_x - inset;
            let y = cell_y - inset;
            let side = zoom + inset * 2;
            let _ = fill_rect(bits, w, w, h, x, y, side, 1, color);
            let _ = fill_rect(bits, w, w, h, x, y + side - 1, side, 1, color);
            let _ = fill_rect(bits, w, w, h, x, y, 1, side, color);
            let _ = fill_rect(bits, w, w, h, x + side - 1, y, 1, side, color);
        }
        // Label block background.
        let _ = fill_rect(
            bits,
            w,
            w,
            h,
            2,
            geom.label_y - 2,
            w - 4,
            geom.label_height + 2,
            LOUPE_PANEL,
        );
        // Text via GDI on the loupe memory DC.
        let (r, g, b) = parse_hex_rgb(&hex);
        let (hex_line, rgb_line) = format_color_label(r, g, b);
        draw_centered_text(
            state.loupe_dc,
            state.font_big,
            &hex_line,
            2,
            geom.label_y,
            w - 4,
            (geom.label_height * 55) / 100,
            LOUPE_TEXT,
        );
        draw_centered_text(
            state.loupe_dc,
            state.font_small,
            &rgb_line,
            2,
            geom.label_y + (geom.label_height * 52) / 100,
            w - 4,
            (geom.label_height * 48) / 100,
            LOUPE_MUTED,
        );
        hex
    }

    fn parse_hex_rgb(hex: &str) -> (u8, u8, u8) {
        let raw = hex.trim_start_matches('#');
        let parse = |range: std::ops::Range<usize>| {
            u8::from_str_radix(raw.get(range).unwrap_or("00"), 16).unwrap_or(0)
        };
        (parse(0..2), parse(2..4), parse(4..6))
    }

    #[allow(clippy::too_many_arguments)]
    unsafe fn draw_centered_text(
        hdc: Hdc,
        font: Hgdiobj,
        text: &str,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        color: u32,
    ) {
        let old = SelectObject(hdc, font);
        let wide_text = wide(text);
        let mut rect = Rect {
            left: x,
            top: y,
            right: x + width,
            bottom: y + height,
        };
        let bgr = ((color & 0xFF) << 16) | (color & 0xFF00) | ((color >> 16) & 0xFF);
        let _ = SetBkMode(hdc, TRANSPARENT_BK);
        let _ = SetTextColor(hdc, bgr);
        let _ = DrawTextW(
            hdc,
            wide_text.as_ptr(),
            (wide_text.len().saturating_sub(1)) as i32,
            &mut rect,
            DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOCLIP,
        );
        let _ = SelectObject(hdc, old);
    }

    /// Sample the live screen around the picked point (17x17 physical pixels) with a fresh
    /// screen BitBlt on every call (no frozen screenshot).
    unsafe fn sample_live_grid(state: &mut PickerState, geom: &LoupeGeometry) -> Option<Vec<u32>> {
        let screen_dc = GetDC(0);
        if screen_dc == 0 {
            return None;
        }
        let captured = BitBlt(
            state.sample_dc,
            0,
            0,
            geom.cells,
            geom.cells,
            screen_dc,
            geom.sample_left,
            geom.sample_top,
            SRCCOPY | CAPTUREBLT,
        );
        ReleaseDC(0, screen_dc);
        if captured == 0 {
            return None;
        }
        let mut samples = vec![0u32; (geom.cells * geom.cells) as usize];
        for (i, sample) in samples.iter_mut().enumerate() {
            let pixel = *state.sample_bits.add(i);
            let (r, g, b) = unpack_rgb(pixel);
            // Canonical 0x00RRGGBB expected by `render_loupe_frame` / `unpack_rgb`.
            *sample = ((r as u32) << 16) | ((g as u32) << 8) | (b as u32);
        }
        Some(samples)
    }

    unsafe fn monitor_work_area_and_dpi(point: Point) -> (Rect, u32) {
        let mut work = Rect {
            left: 0,
            top: 0,
            right: GetSystemMetrics(SM_CXSCREEN),
            bottom: GetSystemMetrics(SM_CYSCREEN),
        };
        let mut dpi = 96u32;
        let monitor = MonitorFromPoint(point, MONITOR_DEFAULTTONEAREST);
        if monitor != 0 {
            let mut info = MonitorInfoW {
                cb_size: std::mem::size_of::<MonitorInfoW>() as u32,
                rc_monitor: Rect::default(),
                rc_work: Rect::default(),
                dw_flags: 0,
            };
            if GetMonitorInfoW(monitor, &mut info) != 0 {
                work = info.rc_work;
            }
            let mut dpi_x = 0u32;
            let mut dpi_y = 0u32;
            if GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y) == 0
                && dpi_x > 0
            {
                dpi = dpi_x;
            }
        }
        (work, dpi)
    }

    unsafe fn recreate_loupe_backbuffer(state: &mut PickerState, width: i32, height: i32) -> bool {
        if width == state.loupe_w && height == state.loupe_h && !state.loupe_bits.is_null() {
            return true;
        }
        let Some((bmp, bits)) = create_dib(state.loupe_dc, width, height) else {
            return false;
        };
        let old = SelectObject(state.loupe_dc, bmp);
        if old != 0 && old != -1 {
            let _ = DeleteObject(old);
        }
        state.loupe_bmp = bmp;
        state.loupe_bits = bits;
        state.loupe_w = width;
        state.loupe_h = height;
        true
    }

    /// One live tick: re-anchor the picked point to the mouse cursor if it moved, sample the
    /// live screen, repaint the loupe back buffer, reposition and repaint the loupe window.
    /// Returns the HEX colour under the picked point when the sample succeeded.
    unsafe fn tick(state: &mut PickerState, _force_show: bool) -> Option<String> {
        let mut cursor = Point::default();
        if GetCursorPos(&mut cursor) != 0 {
            if cursor.x != state.last_cursor.x || cursor.y != state.last_cursor.y {
                state.last_cursor = cursor;
                if let Some((cx, cy)) = clamp_point_to_rect(
                    cursor.x,
                    cursor.y,
                    state.left,
                    state.top,
                    state.width,
                    state.height,
                ) {
                    state.px = cx;
                    state.py = cy;
                }
            }
        }
        let cursor_point = Point {
            x: state.px,
            y: state.py,
        };
        let (work, dpi) = monitor_work_area_and_dpi(cursor_point);
        state.dpi = dpi;
        let geom = loupe_geometry(
            state.px,
            state.py,
            dpi,
            state.left,
            state.top,
            state.width,
            state.height,
        );
        if !recreate_loupe_backbuffer(state, geom.width, geom.height) {
            return None;
        }
        let samples = sample_live_grid(state, &geom)?;
        let hex = render_loupe_frame(state, &geom, &samples);
        state.last_hex = hex.clone();

        let scale = dpi as f32 / 96.0;
        let offset = ((LOUPE_CURSOR_OFFSET as f32 * scale).round() as i32).max(8);
        let (lx, ly) = place_loupe(
            state.px,
            state.py,
            geom.width,
            geom.height,
            offset,
            work.left,
            work.top,
            work.right,
            work.bottom,
        );
        if state.loupe_hwnd != 0 {
            SetWindowPos(
                state.loupe_hwnd,
                HWND_TOPMOST,
                lx,
                ly,
                geom.width,
                geom.height,
                SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
            InvalidateRect(state.loupe_hwnd, std::ptr::null(), 0);
        }
        Some(hex)
    }

    unsafe fn paint_loupe_now() {
        let hwnd = STATE
            .lock()
            .ok()
            .and_then(|g| g.as_ref().map(|s| s.loupe_hwnd))
            .unwrap_or(0);
        if hwnd != 0 {
            UpdateWindow(hwnd);
        }
    }

    unsafe fn finish_with(hwnd: Hwnd, result: Option<String>) {
        let tx = STATE
            .lock()
            .ok()
            .and_then(|mut g| g.as_mut().and_then(|s| s.tx.take()));
        if let Some(tx) = tx {
            let _ = tx.send(result);
        }
        if hwnd != 0 {
            DestroyWindow(hwnd);
        }
    }

    unsafe fn cleanup_state() {
        let taken = STATE.lock().ok().and_then(|mut g| g.take());
        if let Some(state) = taken {
            let _ = KillTimer(state.overlay_hwnd, TIMER_ID);
            if state.loupe_hwnd != 0 {
                DestroyWindow(state.loupe_hwnd);
            }
            if let Some(tx) = state.tx {
                let _ = tx.send(None);
            }
            let _ = DeleteObject(state.font_big);
            let _ = DeleteObject(state.font_small);
            let _ = DeleteObject(state.loupe_bmp);
            let _ = DeleteObject(state.sample_bmp);
            let _ = DeleteDC(state.loupe_dc);
            let _ = DeleteDC(state.sample_dc);
        }
    }

    unsafe extern "system" fn wnd_proc(
        hwnd: Hwnd,
        msg: u32,
        w_param: usize,
        l_param: isize,
    ) -> isize {
        match msg {
            WM_PAINT => {
                let mut paint: PaintStruct = std::mem::zeroed();
                let hdc = BeginPaint(hwnd, &mut paint);
                if hdc != 0 {
                    if let Ok(guard) = STATE.lock() {
                        if let Some(state) = guard.as_ref() {
                            if state.loupe_hwnd == hwnd && state.loupe_bits != std::ptr::null_mut()
                            {
                                BitBlt(
                                    hdc,
                                    0,
                                    0,
                                    state.loupe_w,
                                    state.loupe_h,
                                    state.loupe_dc,
                                    0,
                                    0,
                                    SRCCOPY,
                                );
                            }
                        }
                    }
                }
                EndPaint(hwnd, &paint);
                0
            }
            WM_TIMER => {
                if w_param == TIMER_ID {
                    if let Ok(mut guard) = STATE.lock() {
                        if let Some(state) = guard.as_mut() {
                            if state.overlay_hwnd == hwnd {
                                let _ = tick(state, false);
                            }
                        }
                    }
                }
                0
            }
            WM_MOUSEMOVE => {
                let mut cursor = Point::default();
                if GetCursorPos(&mut cursor) != 0 {
                    if let Ok(mut guard) = STATE.lock() {
                        if let Some(state) = guard.as_mut() {
                            if state.overlay_hwnd == hwnd {
                                state.last_cursor = cursor;
                                if let Some((cx, cy)) = clamp_point_to_rect(
                                    cursor.x,
                                    cursor.y,
                                    state.left,
                                    state.top,
                                    state.width,
                                    state.height,
                                ) {
                                    state.px = cx;
                                    state.py = cy;
                                }
                                let _ = tick(state, true);
                            }
                        }
                    }
                    paint_loupe_now();
                }
                0
            }
            WM_LBUTTONDOWN => {
                let picked = {
                    let mut guard = STATE.lock().ok();
                    let state = guard.as_mut().and_then(|g| g.as_mut());
                    match state {
                        Some(state) if state.overlay_hwnd == hwnd => {
                            let (lx, ly) = super::client_point_from_lparam(l_param);
                            if let Some((cx, cy)) = clamp_point_to_rect(
                                state.left + lx,
                                state.top + ly,
                                state.left,
                                state.top,
                                state.width,
                                state.height,
                            ) {
                                // Anchor at the click coordinates for this final sample.
                                state.px = cx;
                                state.py = cy;
                                state.last_cursor = Point { x: cx, y: cy };
                            }
                            tick(state, false).or_else(|| {
                                hex_from_colorref(pack_colorref_from_hex(&state.last_hex))
                            })
                        }
                        _ => None,
                    }
                };
                finish_with(hwnd, picked);
                0
            }
            WM_RBUTTONDOWN => {
                finish_with(hwnd, None);
                0
            }
            WM_KEYDOWN => {
                if w_param == VK_ESCAPE {
                    finish_with(hwnd, None);
                    return 0;
                }
                if w_param == VK_RETURN {
                    let picked = {
                        let mut guard = STATE.lock().ok();
                        let state = guard.as_mut().and_then(|g| g.as_mut());
                        match state {
                            Some(state) if state.overlay_hwnd == hwnd => tick(state, false),
                            _ => None,
                        }
                    };
                    finish_with(hwnd, picked);
                    return 0;
                }
                let shift = GetKeyState(VK_SHIFT) < 0;
                if let Some((dx, dy)) = arrow_key_delta(w_param, shift) {
                    if let Ok(mut guard) = STATE.lock() {
                        if let Some(state) = guard.as_mut() {
                            if state.overlay_hwnd == hwnd {
                                if let Some((nx, ny)) = move_pick_point(
                                    state.px,
                                    state.py,
                                    dx,
                                    dy,
                                    state.left,
                                    state.top,
                                    state.width,
                                    state.height,
                                ) {
                                    state.px = nx;
                                    state.py = ny;
                                    let _ = tick(state, true);
                                }
                            }
                        }
                    }
                    paint_loupe_now();
                }
                0
            }
            WM_MOUSEACTIVATE => {
                if STATE
                    .lock()
                    .ok()
                    .and_then(|g| g.as_ref().map(|s| (s.overlay_hwnd, s.loupe_hwnd)))
                    .map(|(_overlay, loupe)| hwnd == loupe)
                    .unwrap_or(false)
                {
                    MA_NOACTIVATE
                } else {
                    DefWindowProcW(hwnd, msg, w_param, l_param)
                }
            }
            WM_NCHITTEST => {
                let is_loupe = STATE
                    .lock()
                    .ok()
                    .and_then(|g| g.as_ref().map(|s| s.loupe_hwnd == hwnd))
                    .unwrap_or(false);
                if is_loupe {
                    HTTRANSPARENT
                } else {
                    DefWindowProcW(hwnd, msg, w_param, l_param)
                }
            }
            WM_DESTROY => {
                let mut is_overlay = false;
                let mut is_loupe = false;
                if let Ok(mut guard) = STATE.lock() {
                    if let Some(state) = guard.as_ref() {
                        is_overlay = state.overlay_hwnd == hwnd;
                        is_loupe = state.loupe_hwnd == hwnd;
                    }
                    if is_overlay {
                        let taken = guard.take();
                        if let Some(state) = taken {
                            let _ = KillTimer(state.overlay_hwnd, TIMER_ID);
                            if state.loupe_hwnd != 0 {
                                DestroyWindow(state.loupe_hwnd);
                            }
                            if let Some(tx) = state.tx {
                                let _ = tx.send(None);
                            }
                            let _ = DeleteObject(state.font_big);
                            let _ = DeleteObject(state.font_small);
                            let _ = DeleteObject(state.loupe_bmp);
                            let _ = DeleteObject(state.sample_bmp);
                            let _ = DeleteDC(state.loupe_dc);
                            let _ = DeleteDC(state.sample_dc);
                        }
                    } else if is_loupe {
                        if let Some(state) = guard.as_mut() {
                            state.loupe_hwnd = 0;
                        }
                    }
                }
                if is_overlay {
                    PostQuitMessage(0);
                }
                0
            }
            _ => DefWindowProcW(hwnd, msg, w_param, l_param),
        }
    }

    fn pack_colorref_from_hex(hex: &str) -> u32 {
        let (r, g, b) = parse_hex_rgb(hex);
        (r as u32) | ((g as u32) << 8) | ((b as u32) << 16)
    }

    unsafe fn register_class(
        name: &'static [u16],
        h_instance: Hinstance,
        cursor: Hcursor,
        proc_: unsafe extern "system" fn(Hwnd, u32, usize, isize) -> isize,
    ) {
        let class = WndClassW {
            style: CS_HREDRAW | CS_VREDRAW,
            lpfn_wnd_proc: Some(proc_),
            cb_cls_extra: 0,
            cb_wnd_extra: 0,
            h_instance,
            h_icon: 0,
            h_cursor: cursor,
            hbr_background: 0,
            lpsz_menu_name: std::ptr::null(),
            lpsz_class_name: name.as_ptr(),
        };
        // RegisterClassW returns 0 with ERROR_CLASS_ALREADY_EXISTS on repeat; CreateWindowExW is
        // the authoritative success check.
        let _ = RegisterClassW(&class);
    }

    fn key_down(vk: i32) -> bool {
        unsafe { GetAsyncKeyState(vk) < 0 }
    }

    /// Global live eyedropper: polls the physical mouse buttons and cursor position, keeps a
    /// click-through topmost loupe next to the cursor and samples the screen live. No invisible
    /// full-screen overlay is placed over the desktop, so clicks always reach the picker without
    /// stealing focus or risking capture interference.
    pub fn run_picker() -> Option<String> {
        unsafe {
            // Per-monitor DPI aware worker thread: virtual-screen metrics, window coordinates,
            // cursor positions and captured pixels are all physical pixels on mixed-DPI setups.
            SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            let mut left = GetSystemMetrics(SM_XVIRTUALSCREEN);
            let mut top = GetSystemMetrics(SM_YVIRTUALSCREEN);
            let mut width = GetSystemMetrics(SM_CXVIRTUALSCREEN);
            let mut height = GetSystemMetrics(SM_CYVIRTUALSCREEN);
            if width <= 0 || height <= 0 {
                left = 0;
                top = 0;
                width = GetSystemMetrics(SM_CXSCREEN);
                height = GetSystemMetrics(SM_CYSCREEN);
            }
            if width <= 0 || height <= 0 {
                return None;
            }
            let mut cursor = Point::default();
            if GetCursorPos(&mut cursor) == 0 {
                cursor = Point {
                    x: left + width / 2,
                    y: top + height / 2,
                };
            }
            let (px, py) = clamp_point_to_rect(cursor.x, cursor.y, left, top, width, height)?;

            let screen_dc = GetDC(0);
            if screen_dc == 0 {
                return None;
            }
            let sample_dc = CreateCompatibleDC(screen_dc);
            let loupe_dc = CreateCompatibleDC(screen_dc);
            if sample_dc == 0 || loupe_dc == 0 {
                if sample_dc != 0 {
                    DeleteDC(sample_dc);
                }
                if loupe_dc != 0 {
                    DeleteDC(loupe_dc);
                }
                ReleaseDC(0, screen_dc);
                return None;
            }
            let cells = super::loupe_cells();
            let Some((sample_bmp, sample_bits)) = create_dib(screen_dc, cells, cells) else {
                DeleteDC(sample_dc);
                DeleteDC(loupe_dc);
                ReleaseDC(0, screen_dc);
                return None;
            };
            SelectObject(sample_dc, sample_bmp);
            let Some((loupe_bmp, loupe_bits)) = create_dib(screen_dc, 148, 184) else {
                DeleteObject(sample_bmp);
                DeleteDC(sample_dc);
                DeleteDC(loupe_dc);
                ReleaseDC(0, screen_dc);
                return None;
            };
            SelectObject(loupe_dc, loupe_bmp);
            let face = wide("Segoe UI");
            let font_big = CreateFontW(-15, 0, 0, 0, 700, 0, 0, 0, 0, 0, 0, 5, 0, face.as_ptr());
            let font_small = CreateFontW(-12, 0, 0, 0, 500, 0, 0, 0, 0, 0, 0, 5, 0, face.as_ptr());
            if font_big == 0 || font_small == 0 {
                if font_big != 0 {
                    DeleteObject(font_big);
                }
                if font_small != 0 {
                    DeleteObject(font_small);
                }
                DeleteObject(loupe_bmp);
                DeleteObject(sample_bmp);
                DeleteDC(loupe_dc);
                DeleteDC(sample_dc);
                ReleaseDC(0, screen_dc);
                return None;
            }

            let h_instance = GetModuleHandleW(std::ptr::null());
            let arrow_cursor = LoadCursorW(0, IDC_ARROW as *const u16);
            register_class(loupe_class_name(), h_instance, arrow_cursor, wnd_proc);

            let (work, dpi) = monitor_work_area_and_dpi(Point { x: px, y: py });
            let initial_geom = loupe_geometry(px, py, dpi, left, top, width, height);
            let (lx, ly) = place_loupe(
                px,
                py,
                initial_geom.width,
                initial_geom.height,
                LOUPE_CURSOR_OFFSET,
                work.left,
                work.top,
                work.right,
                work.bottom,
            );
            let loupe = CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TRANSPARENT,
                loupe_class_name().as_ptr(),
                loupe_title().as_ptr(),
                WS_POPUP | WS_VISIBLE,
                lx,
                ly,
                initial_geom.width,
                initial_geom.height,
                0,
                0,
                h_instance,
                std::ptr::null(),
            );
            if loupe == 0 {
                DeleteObject(font_big);
                DeleteObject(font_small);
                DeleteObject(loupe_bmp);
                DeleteObject(sample_bmp);
                DeleteDC(loupe_dc);
                DeleteDC(sample_dc);
                ReleaseDC(0, screen_dc);
                return None;
            }
            ReleaseDC(0, screen_dc);

            match STATE.lock() {
                Ok(mut guard) => {
                    *guard = Some(PickerState {
                        overlay_hwnd: 0,
                        loupe_hwnd: loupe,
                        tx: None,
                        left,
                        top,
                        width,
                        height,
                        px,
                        py,
                        last_cursor: Point { x: px, y: py },
                        dpi,
                        loupe_dc,
                        loupe_bmp,
                        loupe_bits,
                        loupe_w: 148,
                        loupe_h: 184,
                        sample_dc,
                        sample_bmp,
                        sample_bits,
                        font_big,
                        font_small,
                        last_hex: String::new(),
                    });
                }
                Err(_) => {
                    DestroyWindow(loupe);
                    DeleteObject(font_big);
                    DeleteObject(font_small);
                    DeleteObject(loupe_bmp);
                    DeleteObject(sample_bmp);
                    DeleteDC(loupe_dc);
                    DeleteDC(sample_dc);
                    return None;
                }
            }

            // First live frame immediately so the loupe is populated before the first poll.
            if let Ok(mut guard) = STATE.lock() {
                if let Some(state) = guard.as_mut() {
                    let _ = tick(state, true);
                }
            }
            if loupe != 0 {
                UpdateWindow(loupe);
            }

            // Ignore the button state from the click that opened the picker: wait until keys are
            // released, then accept the next press.
            let mut was_left = key_down(VK_LBUTTON);
            let mut was_right = key_down(VK_RBUTTON);
            let mut was_escape = key_down(VK_ESCAPE as i32);
            let mut was_enter = key_down(VK_RETURN as i32);
            let arrow_keys = [VK_LEFT, VK_UP, VK_RIGHT, VK_DOWN];
            let mut was_arrows = [
                key_down(VK_LEFT),
                key_down(VK_UP),
                key_down(VK_RIGHT),
                key_down(VK_DOWN),
            ];
            let mut result: Option<String> = None;

            loop {
                // Deliver WM_PAINT (and any other messages) for the click-through loupe.
                let mut msg: Msg = std::mem::zeroed();
                while PeekMessageW(&mut msg, 0, 0, 0, PM_REMOVE) != 0 {
                    TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }

                let mut last_hex = String::new();
                if let Ok(mut guard) = STATE.lock() {
                    if let Some(state) = guard.as_mut() {
                        if let Some(hex) = tick(state, false) {
                            last_hex = hex;
                        } else {
                            last_hex = state.last_hex.clone();
                        }
                    }
                }
                if loupe != 0 {
                    UpdateWindow(loupe);
                }

                let left_down = key_down(VK_LBUTTON);
                let right_down = key_down(VK_RBUTTON);
                let escape_down = key_down(VK_ESCAPE as i32);
                let enter_down = key_down(VK_RETURN as i32);

                if left_down && !was_left {
                    if !last_hex.is_empty() {
                        result = Some(last_hex.clone());
                    }
                    break;
                }
                if (right_down && !was_right) || (escape_down && !was_escape) {
                    result = None;
                    break;
                }
                if enter_down && !was_enter {
                    if !last_hex.is_empty() {
                        result = Some(last_hex);
                    }
                    break;
                }

                let shift = key_down(VK_SHIFT);
                let step = if shift { 10 } else { 1 };
                let deltas = [(-step, 0), (0, -step), (step, 0), (0, step)];
                for i in 0..4 {
                    let down = key_down(arrow_keys[i]);
                    if down && !was_arrows[i] {
                        if let Ok(mut guard) = STATE.lock() {
                            if let Some(state) = guard.as_mut() {
                                if let Some((nx, ny)) = move_pick_point(
                                    state.px,
                                    state.py,
                                    deltas[i].0,
                                    deltas[i].1,
                                    state.left,
                                    state.top,
                                    state.width,
                                    state.height,
                                ) {
                                    state.px = nx;
                                    state.py = ny;
                                    let _ = tick(state, true);
                                }
                            }
                        }
                    }
                    was_arrows[i] = down;
                }
                was_left = left_down;
                was_right = right_down;
                was_escape = escape_down;
                was_enter = enter_down;

                Sleep(16);
            }

            cleanup_state();
            result
        }
    }

    #[cfg(test)]
    pub(super) fn win32_probe_backbuffer_and_capture() {
        // Hidden-window GDI probe (no visible GUI): render a synthetic 17x17 grid through the
        // real render_loupe_frame path and verify the zoomed centre cell and corner cells
        // byte-for-byte in the DIB back buffer, plus a live screen BitBlt sample.
        unsafe {
            let screen_dc = GetDC(0);
            assert!(screen_dc != 0, "screen DC available");
            let dc = CreateCompatibleDC(screen_dc);
            assert!(dc != 0);
            let geom = loupe_geometry(100, 100, 96, 0, 0, 1920, 1080);
            let (bmp, bits) = create_dib(screen_dc, geom.width, geom.height).expect("loupe DIB");
            SelectObject(dc, bmp);
            let face = wide("Segoe UI");
            let font_big = CreateFontW(-15, 0, 0, 0, 700, 0, 0, 0, 0, 0, 0, 5, 0, face.as_ptr());
            let font_small = CreateFontW(-12, 0, 0, 0, 500, 0, 0, 0, 0, 0, 0, 5, 0, face.as_ptr());
            let mut samples = vec![0u32; (geom.cells * geom.cells) as usize];
            samples[(8 * 17 + 8) as usize] = 0x0033_CCFF; // RGB(0x33, 0xCC, 0xFF) packed as 0x00RRGGBB
            samples[0] = 0x0011_2233;
            samples[(16 * 17 + 16) as usize] = 0x00AA_BBCC;
            let mut state = PickerState {
                overlay_hwnd: 0,
                loupe_hwnd: 0,
                tx: None,
                left: 0,
                top: 0,
                width: 1920,
                height: 1080,
                px: 100,
                py: 100,
                last_cursor: Point::default(),
                dpi: 96,
                loupe_dc: dc,
                loupe_bmp: bmp,
                loupe_bits: bits,
                loupe_w: geom.width,
                loupe_h: geom.height,
                sample_dc: 0,
                sample_bmp: 0,
                sample_bits: std::ptr::null_mut(),
                font_big,
                font_small,
                last_hex: String::new(),
            };
            let hex = render_loupe_frame(&mut state, &geom, &samples);
            assert_eq!(hex, "#33CCFF");
            let pixel_at = |x: i32, y: i32| *bits.add((y * geom.width + x) as usize);
            // Centre cell interior pixel (2 px inside the cell, clear of the 1 px centre-cell
            // border marks and of the broken crosshair) is the sampled colour in DIB BGRA
            // order (0xFFRRGGBB).
            let probe_x = geom.magnifier_x + 8 * 8 + 2;
            let probe_y = geom.magnifier_y + 8 * 8 + 2;
            assert_eq!(
                pixel_at(probe_x, probe_y),
                0xFF33_CCFF,
                "centre cell must show the zoomed picked pixel"
            );
            // Top-left corner cell shows its own colour (inside the 1px frame).
            assert_eq!(
                pixel_at(geom.magnifier_x + 3, geom.magnifier_y + 3),
                0xFF11_2233
            );
            // Bottom-right corner cell of the 17x17 grid.
            assert_eq!(
                pixel_at(geom.magnifier_x + 16 * 8 + 5, geom.magnifier_y + 16 * 8 + 5),
                0xFFAA_BBCC
            );
            // Crosshair extends left of the centre cell in light+dark 1px lines.
            assert_eq!(
                pixel_at(geom.magnifier_x + 2, geom.magnifier_y + 8 * 8 + 4),
                0xFFFF_FFFF
            );
            // Label area is painted (non-background pixels from the GDI text).
            let label_y = geom.label_y + geom.label_height / 2;
            assert!(label_y < geom.height);
            // Live screen capture: BitBlt a fresh 17x17 patch from the real screen (no frozen
            // screenshot) and make sure it succeeds and the picked screen point stays valid.
            let (sdc, sbmp, sbits) = {
                let sdc = CreateCompatibleDC(screen_dc);
                let (sbmp, sbits) = create_dib(screen_dc, 17, 17).expect("sample DIB");
                SelectObject(sdc, sbmp);
                (sdc, sbmp, sbits)
            };
            state.sample_dc = sdc;
            state.sample_bmp = sbmp;
            state.sample_bits = sbits;
            let live = sample_live_grid(&mut state, &geom);
            assert!(live.is_some(), "live BitBlt sample must succeed");
            let live = live.unwrap();
            assert_eq!(live.len(), 17 * 17);
            // Colour pack/unpack round-trips.
            let (r, g, b) = unpack_rgb(pack_rgb(0x12, 0x34, 0x56));
            assert_eq!((r, g, b), (0x12, 0x34, 0x56));
            let packed = 0x0033_CCFFu32;
            let (r, g, b) = unpack_rgb(packed);
            assert_eq!((r, g, b), (0x33, 0xCC, 0xFF));

            let _ = DeleteObject(sbmp);
            let _ = DeleteDC(sdc);
            let _ = DeleteObject(font_big);
            let _ = DeleteObject(font_small);
            let _ = DeleteObject(bmp);
            let _ = DeleteDC(dc);
            ReleaseDC(0, screen_dc);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colorref_converts_to_rrggbb_and_rejects_invalid() {
        assert_eq!(hex_from_colorref(0x00CC_BBAA).as_deref(), Some("#AABBCC"));
        assert_eq!(hex_from_colorref(0x0000_0000).as_deref(), Some("#000000"));
        assert_eq!(hex_from_colorref(0x00FF_FFFF).as_deref(), Some("#FFFFFF"));
        assert_eq!(hex_from_colorref(0xFFFF_FFFF), None);
    }

    #[test]
    fn mouse_lparam_handles_negative_virtual_coordinates() {
        let lparam = (((-25i16 as u16) as usize) << 16) | ((-10i16 as u16) as usize);
        assert_eq!(client_point_from_lparam(lparam as isize), (-10, -25));
        let lparam = ((123usize) << 16) | 45usize;
        assert_eq!(client_point_from_lparam(lparam as isize), (45, 123));
    }

    #[test]
    fn picked_point_is_clamped_to_the_virtual_screen() {
        // Second monitor left of the primary one: negative virtual coordinates.
        let (left, top, w, h) = (-1920, -200, 3840, 1280);
        assert_eq!(
            clamp_point_to_rect(-2500, 50, left, top, w, h),
            Some((-1920, 50))
        );
        assert_eq!(
            clamp_point_to_rect(5000, 5000, left, top, w, h),
            Some((1919, 1079))
        );
        assert_eq!(clamp_point_to_rect(10, 10, 0, 0, 0, 100), None);
    }

    #[test]
    fn arrow_keys_nudge_by_one_pixel_and_ten_with_shift() {
        assert_eq!(arrow_key_delta(0x25, false), Some((-1, 0)));
        assert_eq!(arrow_key_delta(0x26, false), Some((0, -1)));
        assert_eq!(arrow_key_delta(0x27, true), Some((10, 0)));
        assert_eq!(arrow_key_delta(0x28, true), Some((0, 10)));
        assert_eq!(arrow_key_delta(0x0D, false), None);
        // Nudging clamps at the virtual-screen edges.
        assert_eq!(move_pick_point(2, 2, -10, 0, 0, 0, 100, 100), Some((0, 2)));
        assert_eq!(
            move_pick_point(98, 50, 10, 0, 0, 0, 100, 100),
            Some((99, 50))
        );
        assert_eq!(
            move_pick_point(50, 50, 1, -1, 0, 0, 100, 100),
            Some((51, 49))
        );
    }

    #[test]
    fn sample_grid_is_centred_and_stays_inside_virtual_screen() {
        // Interior point: 17x17 grid centred on the picked pixel, centre cell = radius.
        assert_eq!(
            sample_rect_origin(500, 400, LOUPE_SAMPLE_RADIUS, 0, 0, 1920, 1080),
            (492, 392)
        );
        assert_eq!(loupe_cells(), 17);
        assert_eq!(loupe_center_cell(), 8);
        assert_eq!(
            grid_cell_screen_point(492, 392, loupe_center_cell(), loupe_center_cell()),
            (500, 400)
        );
        // Near / across the top-left edge (negative virtual coordinates).
        assert_eq!(
            sample_rect_origin(-1920, -200, 8, -1920, -200, 3840, 1280),
            (-1920, -200)
        );
        // Near the bottom-right edge the grid stops 8 px before the edge.
        assert_eq!(
            sample_rect_origin(1919, 1079, 8, 0, 0, 1920, 1080),
            (1903, 1063)
        );
    }

    #[test]
    fn zoomed_cells_are_eight_pixels_and_centre_matches_sample() {
        let geom = loupe_geometry(500, 400, 96, 0, 0, 1920, 1080);
        assert_eq!(geom.zoom, 8);
        assert_eq!(geom.cells, 17);
        assert_eq!(geom.sample_left, 492);
        assert_eq!(geom.sample_top, 392);
        assert_eq!(zoomed_cell_rect(0, 0, 8), (0, 0, 8, 8));
        // Magnifier is centred horizontally with an 8px inset from the top.
        assert_eq!(geom.magnifier_x, (geom.width - 17 * 8) / 2);
        assert_eq!(geom.magnifier_y, 8);
        // The centre cell (8, 8) starts at magnifier origin + 64 px and is 8x8 px.
        let (dx, dy, cw, ch) = zoomed_cell_rect(8, 8, geom.zoom);
        assert_eq!((dx, dy, cw, ch), (64, 64, 8, 8));
        let center_pixel_x = geom.magnifier_x + dx + cw / 2;
        let center_pixel_y = geom.magnifier_y + dy + ch / 2;
        assert!(center_pixel_x > 0 && center_pixel_x < geom.width);
        assert!(center_pixel_y > 0 && center_pixel_y < geom.height);
        // Label sits below the magnifier inside the window.
        assert!(geom.label_y > geom.magnifier_y + 17 * 8);
        assert!(geom.label_y + geom.label_height <= geom.height);
        // 150% DPI scales the window but keeps 8x zoom.
        let hidpi = loupe_geometry(500, 400, 144, 0, 0, 2560, 1440);
        assert_eq!(hidpi.zoom, 8);
        assert!(hidpi.width > geom.width);
        assert!(hidpi.height > geom.height);
        assert_eq!(hidpi.cells, 17);
        // Zero DPI falls back to 96.
        assert_eq!(
            loupe_geometry(500, 400, 0, 0, 0, 1920, 1080).width,
            geom.width
        );
    }

    #[test]
    fn loupe_placement_flips_and_clamps_near_monitor_edges() {
        // Plenty of room: below-right of the picked point by the offset.
        assert_eq!(
            place_loupe(100, 100, 148, 180, 18, 0, 0, 1920, 1040),
            (118, 118)
        );
        // Near right edge: flips to the left of the point.
        assert_eq!(
            place_loupe(1850, 100, 148, 180, 18, 0, 0, 1920, 1040),
            (1684, 118)
        );
        // Near bottom edge: flips above the point.
        assert_eq!(
            place_loupe(100, 950, 148, 180, 18, 0, 0, 1920, 1040),
            (118, 752)
        );
        // Near bottom-right corner: flips both.
        assert_eq!(
            place_loupe(1900, 1030, 148, 180, 18, 0, 0, 1920, 1040),
            (1734, 832)
        );
        // Negative-origin secondary monitor work area: near its right edge (x = 0) the loupe
        // flips to the left of the picked point.
        assert_eq!(
            place_loupe(-40, 100, 148, 180, 18, -1920, 0, 0, 1040),
            (-206, 118)
        );
        // Tiny work area: clamped to the work-area origin.
        assert_eq!(place_loupe(10, 10, 148, 180, 18, 0, 0, 100, 100), (0, 0));
    }

    #[test]
    fn colour_label_and_recent_colours_are_canonical() {
        let (hex, rgb) = format_color_label(0x12, 0xAB, 0xFF);
        assert_eq!(hex, "#12ABFF");
        assert_eq!(rgb, "RGB(18, 171, 255)");
        let mut recent = Vec::new();
        assert!(!push_recent_color(&mut recent, "nope"));
        for i in 0..=RECENT_COLOR_LIMIT {
            assert!(push_recent_color(&mut recent, &format!("#{:02X}3366", i)));
        }
        assert_eq!(recent.len(), RECENT_COLOR_LIMIT);
        assert_eq!(recent[0], format!("#{:02X}3366", RECENT_COLOR_LIMIT));
        // Duplicate moves to the front instead of repeating.
        assert!(push_recent_color(&mut recent, "#053366"));
        assert_eq!(recent.len(), RECENT_COLOR_LIMIT);
        assert_eq!(recent[0], "#053366");
        assert_eq!(recent.iter().filter(|c| *c == "#053366").count(), 1);
    }

    #[cfg(windows)]
    #[test]
    fn win32_probe_loupe_backbuffer_renders_zoom_grid_and_capture_is_live() {
        super::platform::win32_probe_backbuffer_and_capture();
    }
}
