#![allow(clashing_extern_declarations)]
//! Native desktop eyedropper used by the theme colour dialog (old Kotlin
//! `ScreenColorPicker.jvm.kt`: frozen virtual-screen screenshot + always-on-top overlay,
//! crosshair cursor, left click picks a pixel, Esc/right click cancels).
//!
//! Self-contained raw Win32 FFI (same approach as `platform_win.rs`): no extra crates.
//! `start_picker` spawns a short-lived worker thread with its own message loop so the Slint
//! event loop keeps running; the result (`Some("#RRGGBB")` or `None` on cancel/failure) is
//! delivered on that worker thread to the supplied callback.

use std::sync::atomic::{AtomicBool, Ordering};

static PICKER_ACTIVE: AtomicBool = AtomicBool::new(false);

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

/// Extracts client coordinates from a Win32 mouse `lParam` (signed 16-bit halves).
pub fn client_point_from_lparam(lparam: isize) -> (i32, i32) {
    let x = (lparam & 0xFFFF) as u16 as i16 as i32;
    let y = ((lparam >> 16) & 0xFFFF) as u16 as i16 as i32;
    (x, y)
}

/// Clamp a client point into the frozen screenshot bounds.
pub fn clamp_pick_point(x: i32, y: i32, width: i32, height: i32) -> Option<(i32, i32)> {
    if width <= 0 || height <= 0 {
        return None;
    }
    Some((x.clamp(0, width - 1), y.clamp(0, height - 1)))
}

/// True while a screen picker overlay is open.
pub fn picker_active() -> bool {
    PICKER_ACTIVE.load(Ordering::SeqCst)
}

/// Starts the fullscreen frozen-screenshot picker. The callback runs on a worker thread with
/// `Some("#RRGGBB")` after a left click or `None` on Esc/right click/capture failure.
/// Returns `false` (without invoking the callback) if a picker is already active or the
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
    use super::{clamp_pick_point, client_point_from_lparam, hex_from_colorref};
    use std::ffi::c_void;
    use std::sync::mpsc::{self, Sender};
    use std::sync::{Mutex, OnceLock};

    type Hwnd = isize;
    type Hdc = isize;
    type Hinstance = isize;
    type Hbitmap = isize;
    type Hcursor = isize;
    type WndProc = Option<unsafe extern "system" fn(Hwnd, u32, usize, isize) -> isize>;

    const WS_POPUP: u32 = 0x8000_0000;
    const WS_VISIBLE: u32 = 0x1000_0000;
    const WS_EX_TOPMOST: u32 = 0x0000_0008;
    const WS_EX_TOOLWINDOW: u32 = 0x0000_0080;
    const CS_HREDRAW: u32 = 0x0002;
    const CS_VREDRAW: u32 = 0x0001;

    const WM_DESTROY: u32 = 0x0002;
    const WM_PAINT: u32 = 0x000F;
    const WM_KEYDOWN: u32 = 0x0100;
    const WM_LBUTTONDOWN: u32 = 0x0201;
    const WM_RBUTTONDOWN: u32 = 0x0204;
    const VK_ESCAPE: usize = 0x1B;

    const SW_SHOW: i32 = 5;
    const SRCCOPY: u32 = 0x00CC_0020;
    const CAPTUREBLT: u32 = 0x4000_0000;
    const IDC_CROSS: usize = 32515;
    const SM_XVIRTUALSCREEN: i32 = 76;
    const SM_YVIRTUALSCREEN: i32 = 77;
    const SM_CXVIRTUALSCREEN: i32 = 78;
    const SM_CYVIRTUALSCREEN: i32 = 79;
    const SM_CXSCREEN: i32 = 0;
    const SM_CYSCREEN: i32 = 1;
    const DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2: isize = -4;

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

    #[link(name = "kernel32")]
    extern "system" {
        fn GetModuleHandleW(lp_module_name: *const u16) -> Hinstance;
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
        fn UpdateWindow(hwnd: Hwnd) -> i32;
        fn DestroyWindow(hwnd: Hwnd) -> i32;
        fn SetForegroundWindow(hwnd: Hwnd) -> i32;
        fn SetFocus(hwnd: Hwnd) -> Hwnd;
        fn GetMessageW(msg: *mut Msg, hwnd: Hwnd, min: u32, max: u32) -> i32;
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
    }

    #[link(name = "gdi32")]
    extern "system" {
        fn CreateCompatibleDC(hdc: Hdc) -> Hdc;
        fn CreateCompatibleBitmap(hdc: Hdc, cx: i32, cy: i32) -> Hbitmap;
        fn SelectObject(hdc: Hdc, obj: isize) -> isize;
        fn DeleteObject(obj: isize) -> i32;
        fn DeleteDC(hdc: Hdc) -> i32;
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
        fn GetPixel(hdc: Hdc, x: i32, y: i32) -> u32;
    }

    struct Overlay {
        mem_dc: Hdc,
        bitmap: Hbitmap,
        width: i32,
        height: i32,
        tx: Option<Sender<Option<String>>>,
    }

    // The Win32 handles are only touched on the picker worker thread; the WndProc runs on that
    // same thread. The Mutex only provides interior mutability for the static.
    unsafe impl Send for Overlay {}

    static OVERLAY: Mutex<Option<Overlay>> = Mutex::new(None);
    static CLASS_REGISTERED: OnceLock<()> = OnceLock::new();

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn class_name() -> &'static [u16] {
        static NAME: OnceLock<Vec<u16>> = OnceLock::new();
        NAME.get_or_init(|| wide("AiraScreenEyedropperOverlay"))
    }

    fn window_title() -> &'static [u16] {
        static TITLE: OnceLock<Vec<u16>> = OnceLock::new();
        TITLE.get_or_init(|| wide("Aira color picker"))
    }

    fn deliver(result: Option<String>) {
        let tx = OVERLAY
            .lock()
            .ok()
            .and_then(|mut g| g.as_mut().and_then(|o| o.tx.take()));
        if let Some(tx) = tx {
            let _ = tx.send(result);
        }
    }

    fn cleanup_overlay() {
        let taken = OVERLAY.lock().ok().and_then(|mut g| g.take());
        if let Some(overlay) = taken {
            if let Some(tx) = overlay.tx {
                let _ = tx.send(None);
            }
            unsafe {
                DeleteObject(overlay.bitmap);
                DeleteDC(overlay.mem_dc);
            }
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
                    if let Ok(guard) = OVERLAY.lock() {
                        if let Some(overlay) = guard.as_ref() {
                            BitBlt(
                                hdc,
                                0,
                                0,
                                overlay.width,
                                overlay.height,
                                overlay.mem_dc,
                                0,
                                0,
                                SRCCOPY,
                            );
                        }
                    }
                }
                EndPaint(hwnd, &paint);
                0
            }
            WM_LBUTTONDOWN => {
                let (x, y) = client_point_from_lparam(l_param);
                let picked = OVERLAY.lock().ok().and_then(|guard| {
                    let overlay = guard.as_ref()?;
                    let (px, py) = clamp_pick_point(x, y, overlay.width, overlay.height)?;
                    let colorref = GetPixel(overlay.mem_dc, px, py);
                    hex_from_colorref(colorref)
                });
                deliver(picked);
                DestroyWindow(hwnd);
                0
            }
            WM_RBUTTONDOWN => {
                deliver(None);
                DestroyWindow(hwnd);
                0
            }
            WM_KEYDOWN => {
                if w_param == VK_ESCAPE {
                    deliver(None);
                    DestroyWindow(hwnd);
                }
                0
            }
            WM_DESTROY => {
                cleanup_overlay();
                PostQuitMessage(0);
                0
            }
            _ => DefWindowProcW(hwnd, msg, w_param, l_param),
        }
    }

    fn ensure_class_registered(h_instance: Hinstance) -> bool {
        let _ = CLASS_REGISTERED.get_or_init(|| {
            let class = WndClassW {
                style: CS_HREDRAW | CS_VREDRAW,
                lpfn_wnd_proc: Some(wnd_proc),
                cb_cls_extra: 0,
                cb_wnd_extra: 0,
                h_instance,
                h_icon: 0,
                h_cursor: unsafe { LoadCursorW(0, IDC_CROSS as *const u16) },
                hbr_background: 0,
                lpsz_menu_name: std::ptr::null(),
                lpsz_class_name: class_name().as_ptr(),
            };
            unsafe {
                RegisterClassW(&class);
            }
        });
        // RegisterClassW returns 0 with ERROR_CLASS_ALREADY_EXISTS on repeat; CreateWindowExW
        // below is the authoritative success check.
        true
    }

    pub fn run_picker() -> Option<String> {
        unsafe {
            // Make the worker thread per-monitor DPI aware so virtual-screen metrics, window
            // coordinates and captured pixels are all in physical pixels on mixed-DPI setups.
            SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            let mut origin_x = GetSystemMetrics(SM_XVIRTUALSCREEN);
            let mut origin_y = GetSystemMetrics(SM_YVIRTUALSCREEN);
            let mut width = GetSystemMetrics(SM_CXVIRTUALSCREEN);
            let mut height = GetSystemMetrics(SM_CYVIRTUALSCREEN);
            if width <= 0 || height <= 0 {
                origin_x = 0;
                origin_y = 0;
                width = GetSystemMetrics(SM_CXSCREEN);
                height = GetSystemMetrics(SM_CYSCREEN);
            }
            if width <= 0 || height <= 0 {
                return None;
            }

            // Freeze the whole virtual desktop once, before the overlay is shown.
            let screen_dc = GetDC(0);
            if screen_dc == 0 {
                return None;
            }
            let mem_dc = CreateCompatibleDC(screen_dc);
            if mem_dc == 0 {
                ReleaseDC(0, screen_dc);
                return None;
            }
            let bitmap = CreateCompatibleBitmap(screen_dc, width, height);
            if bitmap == 0 {
                DeleteDC(mem_dc);
                ReleaseDC(0, screen_dc);
                return None;
            }
            SelectObject(mem_dc, bitmap);
            let captured = BitBlt(
                mem_dc,
                0,
                0,
                width,
                height,
                screen_dc,
                origin_x,
                origin_y,
                SRCCOPY | CAPTUREBLT,
            );
            ReleaseDC(0, screen_dc);
            if captured == 0 {
                DeleteObject(bitmap);
                DeleteDC(mem_dc);
                return None;
            }

            let h_instance = GetModuleHandleW(std::ptr::null());
            ensure_class_registered(h_instance);
            let hwnd = CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
                class_name().as_ptr(),
                window_title().as_ptr(),
                WS_POPUP | WS_VISIBLE,
                origin_x,
                origin_y,
                width,
                height,
                0,
                0,
                h_instance,
                std::ptr::null(),
            );
            if hwnd == 0 {
                DeleteObject(bitmap);
                DeleteDC(mem_dc);
                return None;
            }

            let (tx, rx) = mpsc::channel::<Option<String>>();
            if let Ok(mut guard) = OVERLAY.lock() {
                *guard = Some(Overlay {
                    mem_dc,
                    bitmap,
                    width,
                    height,
                    tx: Some(tx),
                });
            } else {
                DestroyWindow(hwnd);
                DeleteObject(bitmap);
                DeleteDC(mem_dc);
                return None;
            }

            ShowWindow(hwnd, SW_SHOW);
            UpdateWindow(hwnd);
            SetForegroundWindow(hwnd);
            SetFocus(hwnd);

            let mut msg: Msg = std::mem::zeroed();
            loop {
                let result = GetMessageW(&mut msg, 0, 0, 0);
                if result <= 0 {
                    break;
                }
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            // Safety net if the loop ended without WM_DESTROY (e.g. GetMessage error).
            cleanup_overlay();
            rx.try_recv().ok().flatten()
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
    fn pick_point_clamps_to_captured_bitmap() {
        assert_eq!(clamp_pick_point(-5, 10, 100, 50), Some((0, 10)));
        assert_eq!(clamp_pick_point(500, 500, 100, 50), Some((99, 49)));
        assert_eq!(clamp_pick_point(0, 0, 0, 10), None);
    }
}
