//! Self-contained Windows desktop integration layer for Aira.
//!
//! This module intentionally depends only on `std` + raw `extern "system"` Win32 FFI so it can be
//! dropped into the desktop binary (or compiled standalone with `rustc`) without adding crates.
//! It wraps:
//!
//! * a hidden message window ([`MessageWindow`]) that dispatches tray, hotkey and `WM_COPYDATA`
//!   events to a Rust callback or an `mpsc` channel,
//! * a system tray icon ([`TrayIcon`]) via `Shell_NotifyIconW` with tooltip/balloon/state updates,
//!   a left-click callback parser and a right-click popup menu matching the old Aira tray menu,
//! * global hotkeys ([`HotkeyManager`]) via `RegisterHotKey` / `UnregisterHotKey`, mapped onto a
//!   [`HotkeyAction`] enum plus the old in-window shortcut mapping,
//! * single-instance guarding with a named mutex and argument/deep-link forwarding through
//!   `WM_COPYDATA`,
//! * `aira://` protocol registration under `HKCU\Software\Classes\aira` (and legacy `wavora://`
//!   cleanup), with a pure deep-link parser/validator,
//! * per-user autostart through `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`,
//! * window state persistence (`window_state.json` next to the Rust app data, with an on-screen
//!   sanity check before restoring saved coordinates).
//!
//! Non-Windows targets get the same public API with no-op stubs so shared code keeps compiling.
//!
//! Not implemented here (deliberately out of scope): Windows SMTC / WinRT media-session
//! integration, system media-key routing (unless the app explicitly registers a `HotkeyBinding`
//! with one of the `vk::MEDIA_*` codes), COM/WinRT, toast notifications beyond tray balloons, and
//! arbitrary crash reporting.
//!
//! Typical wiring from `main.rs` (the handler runs on the window's message-pump thread):
//!
//! ```ignore
//! let (msg_win, rx) = platform_win::MessageWindow::with_channel()?;
//! let mut tray = platform_win::TrayIcon::new(
//!     msg_win.hwnd(),
//!     platform_win::TRAY_DEFAULT_ICON_ID,
//!     "Aira",
//! )?;
//! let mut hotkeys = platform_win::HotkeyManager::new(msg_win.hwnd());
//! let _ = hotkeys.register_defaults(); // some combos may be taken by other apps
//! let _ = platform_win::register_aira_protocol();
//! ```

#![allow(dead_code)]

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};

#[cfg(windows)]
use std::collections::HashMap;
#[cfg(windows)]
use std::sync::{Arc, Mutex, OnceLock};

// ---------------------------------------------------------------------------------------------
// Public handle aliases (plain integers keep the API usable without raw pointers in main.rs)
// ---------------------------------------------------------------------------------------------

/// Win32 `HWND` as an integer (`0` means null). Slint's raw window handle can be passed directly.
pub type Hwnd = isize;
/// Win32 `HINSTANCE`/`HMODULE` as an integer.
pub type Hinstance = isize;
/// Win32 `HICON` as an integer.
pub type Hicon = isize;

// ---------------------------------------------------------------------------------------------
// Common Win32 constants (also handy for callers)
// ---------------------------------------------------------------------------------------------

pub const WM_NULL: u32 = 0x0000;
pub const WM_DESTROY: u32 = 0x0002;
pub const WM_CLOSE: u32 = 0x0010;
pub const WM_COPYDATA: u32 = 0x004A;
pub const WM_CONTEXTMENU: u32 = 0x007B;
pub const WM_HOTKEY: u32 = 0x0312;
pub const WM_APPCOMMAND: u32 = 0x0319;
/// Shell file drag & drop notification (requires `DragAcceptFiles(hwnd, TRUE)`).
pub const WM_DROPFILES: u32 = 0x0233;
pub const WM_XBUTTONDOWN: u32 = 0x020B;
pub const WM_XBUTTONUP: u32 = 0x020C;
pub const WM_USER: u32 = 0x0400;
pub const WM_APP: u32 = 0x8000;

// Legacy tray callback mouse messages (lParam of a pre-Version-4 tray callback).
pub const WM_LBUTTONUP: u32 = 0x0202;
pub const WM_LBUTTONDBLCLK: u32 = 0x0203;
pub const WM_RBUTTONUP: u32 = 0x0205;

pub const MOD_ALT: u32 = 0x0001;
pub const MOD_CONTROL: u32 = 0x0002;
pub const MOD_SHIFT: u32 = 0x0004;
pub const MOD_WIN: u32 = 0x0008;
pub const MOD_NOREPEAT: u32 = 0x4000;

pub const NIN_SELECT: u32 = WM_USER + 0;
pub const NIN_KEYSELECT: u32 = WM_USER + 1;
pub const NIN_BALLOONSHOW: u32 = WM_USER + 2;
pub const NIN_BALLOONHIDE: u32 = WM_USER + 3;
pub const NIN_BALLOONTIMEOUT: u32 = WM_USER + 4;
pub const NIN_BALLOONUSERCLICK: u32 = WM_USER + 5;
pub const NIN_POPUPOPEN: u32 = WM_USER + 6;
pub const NIN_POPUPCLOSE: u32 = WM_USER + 7;

pub const NIIF_NONE: u32 = 0x00;
pub const NIIF_INFO: u32 = 0x01;
pub const NIIF_WARNING: u32 = 0x02;
pub const NIIF_ERROR: u32 = 0x03;

/// Callback message sent by our tray icon to its owner window.
pub const TRAY_CALLBACK_MESSAGE: u32 = WM_APP + 1;
/// Default tray icon id.
pub const TRAY_DEFAULT_ICON_ID: u32 = 1;

/// Window class used by [`MessageWindow`].
pub const MESSAGE_WINDOW_CLASS: &str = "AiraDesktopMessageWindowClass";
/// Window title used by [`MessageWindow`] (also used by `FindWindowW`).
pub const MESSAGE_WINDOW_TITLE: &str = "AiraDesktopMessageWindow";
/// `dwData` marker for our `WM_COPYDATA` payloads ("AIRA" in little-endian ASCII).
pub const COPYDATA_MAGIC: usize = 0x4149_5241;
/// Upper bound for accepted/forwarded `WM_COPYDATA` payloads.
pub const MAX_COPYDATA_BYTES: usize = 64 * 1024;
/// How long [`forward_to_existing_instance`] waits for the first instance.
pub const COPYDATA_TIMEOUT_MS: u32 = 2000;

/// Named mutex used by [`SingleInstanceGuard::acquire_default`].
pub const DEFAULT_SINGLE_INSTANCE_MUTEX: &str = "Local\\Aira.Desktop.SingleInstance";

/// URI scheme registered for deep links.
pub const PROTOCOL_SCHEME: &str = "aira";
/// Legacy scheme removed during registration.
pub const LEGACY_PROTOCOL_SCHEME: &str = "wavora";
/// Registry root under `HKEY_CURRENT_USER` for protocol handlers.
pub const PROTOCOL_REGISTRY_ROOT: &str = "Software\\Classes";

/// Value name written to the Windows `Run` key.
pub const AUTOSTART_VALUE_NAME: &str = "Aira";
/// Per-user autostart key.
pub const AUTOSTART_RUN_KEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
/// Task Manager / Startup Apps disabled-flag key.
pub const AUTOSTART_APPROVED_KEY: &str =
    "Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\StartupApproved\\Run";

pub const DEFAULT_WINDOW_WIDTH: u32 = 1280;
pub const DEFAULT_WINDOW_HEIGHT: u32 = 780;
/// Minimum logical window width in dp (`1191.dp` in the old desktop app).
pub const MIN_WINDOW_WIDTH: u32 = 1191;
/// Minimum logical window height in dp (`779.dp` in the old desktop app).
pub const MIN_WINDOW_HEIGHT: u32 = 779;
/// Upper bound accepted for persisted window dimensions.
pub const MAX_WINDOW_DIMENSION: u32 = 16_384;

// ---------------------------------------------------------------------------------------------
// Error type
// ---------------------------------------------------------------------------------------------

const UNSUPPORTED_ERROR_CODE: u32 = 0;

/// Error returned by Win32-backed helpers. `context` names the operation, `code` is the Win32
/// error / `GetLastError` value (or the OS error code for file IO).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlatformError {
    context: &'static str,
    code: u32,
}

impl PlatformError {
    pub const fn new(context: &'static str, code: u32) -> Self {
        Self { context, code }
    }

    pub const fn context(&self) -> &'static str {
        self.context
    }

    pub const fn code(&self) -> u32 {
        self.code
    }

    #[cfg(windows)]
    fn last_error(context: &'static str) -> Self {
        Self {
            context,
            code: unsafe { GetLastError() },
        }
    }

    #[cfg(windows)]
    fn from_win32(context: &'static str, code: i32) -> Self {
        Self {
            context,
            code: code as u32,
        }
    }

    #[cfg(windows)]
    fn from_io(context: &'static str, err: &std::io::Error) -> Self {
        Self {
            context,
            code: err.raw_os_error().unwrap_or(0) as u32,
        }
    }

    #[cfg(not(windows))]
    fn from_io(context: &'static str, _err: &std::io::Error) -> Self {
        Self { context, code: 0 }
    }

    #[cfg(not(windows))]
    fn unsupported(context: &'static str) -> Self {
        Self {
            context,
            code: UNSUPPORTED_ERROR_CODE,
        }
    }
}

impl fmt::Display for PlatformError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if cfg!(windows) {
            write!(f, "{} failed (Win32 error {})", self.context, self.code)
        } else if self.code == UNSUPPORTED_ERROR_CODE {
            write!(f, "{} is not supported on this platform", self.context)
        } else {
            write!(f, "{} failed (error {})", self.context, self.code)
        }
    }
}

impl std::error::Error for PlatformError {}

// ---------------------------------------------------------------------------------------------
// Raw Win32 FFI (Windows only)
// ---------------------------------------------------------------------------------------------

#[cfg(windows)]
type WinHwnd = *mut std::ffi::c_void;
#[cfg(windows)]
type WinHandle = *mut std::ffi::c_void;
#[cfg(windows)]
type WinHinstance = *mut std::ffi::c_void;
#[cfg(windows)]
type WinHicon = *mut std::ffi::c_void;
#[cfg(windows)]
type WinHmenu = *mut std::ffi::c_void;
#[cfg(windows)]
type WinHkey = *mut std::ffi::c_void;
#[cfg(windows)]
type WinHcursor = *mut std::ffi::c_void;
#[cfg(windows)]
type WinHbrush = *mut std::ffi::c_void;

#[cfg(windows)]
const HKEY_CURRENT_USER: WinHkey = 0xFFFF_FFFF_8000_0001usize as WinHkey;
#[cfg(windows)]
const KEY_READ: u32 = 0x20019;
#[cfg(windows)]
const KEY_WRITE: u32 = 0x20006;
#[cfg(windows)]
const KEY_SET_VALUE: u32 = 0x0002;
#[cfg(windows)]
const REG_SZ: u32 = 1;
#[cfg(windows)]
const ERROR_SUCCESS: i32 = 0;
#[cfg(windows)]
const ERROR_FILE_NOT_FOUND: i32 = 2;
#[cfg(windows)]
const ERROR_CLASS_ALREADY_EXISTS: u32 = 1410;
#[cfg(windows)]
const ERROR_ALREADY_EXISTS: u32 = 183;

#[cfg(windows)]
const WS_OVERLAPPEDWINDOW: u32 = 0x00CF_0000;
#[cfg(windows)]
const CS_HREDRAW: u32 = 0x0002;
#[cfg(windows)]
const CS_VREDRAW: u32 = 0x0001;
#[cfg(windows)]
const IDC_ARROW: usize = 32512;
#[cfg(windows)]
const IDI_APPLICATION: usize = 32512;
#[cfg(windows)]
const IMAGE_ICON: u32 = 1;
#[cfg(windows)]
const LR_DEFAULTCOLOR: u32 = 0x0000;
#[cfg(windows)]
const LR_LOADFROMFILE: u32 = 0x0010;
#[cfg(windows)]
const SM_CXSMICON: i32 = 49;
#[cfg(windows)]
const SM_CYSMICON: i32 = 50;
#[cfg(windows)]
const MONITOR_DEFAULTTONULL: u32 = 0x0000;
#[cfg(windows)]
const SMTO_ABORTIFHUNG: u32 = 0x0002;

#[cfg(windows)]
const NIM_ADD: u32 = 0x0000;
#[cfg(windows)]
const NIM_MODIFY: u32 = 0x0001;
#[cfg(windows)]
const NIM_DELETE: u32 = 0x0002;
#[cfg(windows)]
const NIM_SETVERSION: u32 = 0x0004;
#[cfg(windows)]
const NIF_MESSAGE: u32 = 0x0001;
#[cfg(windows)]
const NIF_ICON: u32 = 0x0002;
#[cfg(windows)]
const NIF_TIP: u32 = 0x0004;
#[cfg(windows)]
const NIF_STATE: u32 = 0x0008;
#[cfg(windows)]
const NIF_INFO: u32 = 0x0010;
#[cfg(windows)]
const NIF_SHOWTIP: u32 = 0x0080;
#[cfg(windows)]
const NIS_HIDDEN: u32 = 0x0001;
#[cfg(windows)]
const NOTIFYICON_VERSION_4: u32 = 4;

#[cfg(windows)]
const MF_STRING: u32 = 0x0000;
#[cfg(windows)]
const MF_GRAYED: u32 = 0x0001;
#[cfg(windows)]
const MF_CHECKED: u32 = 0x0008;
#[cfg(windows)]
const MF_SEPARATOR: u32 = 0x0800;
#[cfg(windows)]
const TPM_RIGHTBUTTON: u32 = 0x0002;
#[cfg(windows)]
const TPM_NONOTIFY: u32 = 0x0080;
#[cfg(windows)]
const TPM_RETURNCMD: u32 = 0x0100;

#[cfg(windows)]
type WndProc = Option<unsafe extern "system" fn(WinHwnd, u32, usize, isize) -> isize>;

#[cfg(windows)]
#[repr(C)]
struct WndClassExW {
    cb_size: u32,
    style: u32,
    lpfn_wnd_proc: WndProc,
    cb_cls_extra: i32,
    cb_wnd_extra: i32,
    h_instance: WinHinstance,
    h_icon: WinHicon,
    h_cursor: WinHcursor,
    hbr_background: WinHbrush,
    lpsz_menu_name: *const u16,
    lpsz_class_name: *const u16,
    h_icon_sm: WinHicon,
}

#[cfg(windows)]
#[repr(C)]
struct Guid {
    data1: u32,
    data2: u16,
    data3: u16,
    data4: [u8; 8],
}

/// `NOTIFYICONDATAW` (Vista+ layout, 976 bytes on x64).
#[cfg(windows)]
#[repr(C)]
struct NotifyIconDataW {
    cb_size: u32,
    hwnd: WinHwnd,
    u_id: u32,
    u_flags: u32,
    u_callback_message: u32,
    h_icon: WinHicon,
    sz_tip: [u16; 128],
    dw_state: u32,
    dw_state_mask: u32,
    sz_info: [u16; 256],
    u_version: u32,
    sz_info_title: [u16; 64],
    dw_info_flags: u32,
    guid_item: Guid,
    h_balloon_icon: WinHicon,
}

#[cfg(windows)]
#[repr(C)]
struct CopyDataStruct {
    dw_data: usize,
    cb_data: u32,
    lp_data: *const std::ffi::c_void,
}

#[cfg(windows)]
#[repr(C)]
struct Point {
    x: i32,
    y: i32,
}

#[cfg(windows)]
#[repr(C)]
struct Rect {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

#[cfg(windows)]
#[link(name = "kernel32")]
extern "system" {
    fn GetLastError() -> u32;
    fn SetLastError(err: u32);
    fn CloseHandle(handle: WinHandle) -> i32;
    fn CreateMutexW(
        attrs: *const std::ffi::c_void,
        initial_owner: i32,
        name: *const u16,
    ) -> WinHandle;
    fn GetModuleHandleW(name: *const u16) -> WinHinstance;
    fn GetCurrentThreadId() -> u32;
}

#[cfg(windows)]
#[link(name = "gdi32")]
extern "system" {
    fn CreateBitmap(
        width: i32,
        height: i32,
        planes: u32,
        bits_per_pixel: u32,
        bits: *const std::ffi::c_void,
    ) -> WinHandle;
    fn DeleteObject(object: WinHandle) -> i32;
}

#[link(name = "user32")]
extern "system" {
    fn SetMenuItemBitmaps(
        menu: WinHmenu,
        item: u32,
        flags: u32,
        unchecked: WinHandle,
        checked: WinHandle,
    ) -> i32;

    fn IsWindowVisible(hwnd: WinHwnd) -> i32;

    fn RegisterClassExW(wc: *const WndClassExW) -> u16;
    fn CreateWindowExW(
        ex_style: u32,
        class_name: *const u16,
        window_name: *const u16,
        style: u32,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        parent: WinHwnd,
        menu: WinHmenu,
        instance: WinHinstance,
        param: *mut std::ffi::c_void,
    ) -> WinHwnd;
    fn DestroyWindow(hwnd: WinHwnd) -> i32;
    fn DefWindowProcW(hwnd: WinHwnd, msg: u32, wparam: usize, lparam: isize) -> isize;
    fn FindWindowW(class_name: *const u16, window_name: *const u16) -> WinHwnd;
    fn SendMessageTimeoutW(
        hwnd: WinHwnd,
        msg: u32,
        wparam: usize,
        lparam: isize,
        flags: u32,
        timeout: u32,
        result: *mut usize,
    ) -> isize;
    fn RegisterHotKey(hwnd: WinHwnd, id: i32, modifiers: u32, vk: u32) -> i32;
    fn UnregisterHotKey(hwnd: WinHwnd, id: i32) -> i32;
    fn LoadIconW(instance: WinHinstance, name: *const u16) -> WinHicon;
    fn CreateIconFromResourceEx(
        bits: *const u8,
        size: u32,
        is_icon: i32,
        version: u32,
        cx: i32,
        cy: i32,
        flags: u32,
    ) -> WinHicon;
    fn LoadImageW(
        instance: WinHinstance,
        name: *const u16,
        ty: u32,
        cx: i32,
        cy: i32,
        flags: u32,
    ) -> WinHandle;
    fn DestroyIcon(icon: WinHicon) -> i32;
    fn GetSystemMetrics(index: i32) -> i32;
    fn LoadCursorW(instance: WinHinstance, name: *const u16) -> WinHcursor;
    fn CreatePopupMenu() -> WinHmenu;
    fn AppendMenuW(menu: WinHmenu, flags: u32, id: usize, item: *const u16) -> i32;
    fn TrackPopupMenuEx(
        menu: WinHmenu,
        flags: u32,
        x: i32,
        y: i32,
        hwnd: WinHwnd,
        params: *const std::ffi::c_void,
    ) -> i32;
    fn DestroyMenu(menu: WinHmenu) -> i32;
    fn SetForegroundWindow(hwnd: WinHwnd) -> i32;
    fn ShowWindow(hwnd: WinHwnd, cmd: i32) -> i32;
    fn IsIconic(hwnd: WinHwnd) -> i32;
    fn BringWindowToTop(hwnd: WinHwnd) -> i32;
    fn PostMessageW(hwnd: WinHwnd, msg: u32, wparam: usize, lparam: isize) -> i32;
    fn GetCursorPos(point: *mut Point) -> i32;
    fn MonitorFromRect(rect: *const Rect, flags: u32) -> WinHandle;
    fn SetWindowPos(
        hwnd: WinHwnd,
        insert_after: WinHwnd,
        x: i32,
        y: i32,
        cx: i32,
        cy: i32,
        flags: u32,
    ) -> i32;
    fn GetWindowLongPtrW(hwnd: WinHwnd, index: i32) -> isize;
    fn SetWindowLongPtrW(hwnd: WinHwnd, index: i32, value: isize) -> isize;
    fn GetForegroundWindow() -> WinHwnd;
    fn GetClientRect(hwnd: WinHwnd, rect: *mut Rect) -> i32;
    fn ClientToScreen(hwnd: WinHwnd, point: *mut Point) -> i32;
    fn GetClassNameW(hwnd: WinHwnd, buf: *mut u16, len: i32) -> i32;
    fn GetWindowThreadProcessId(hwnd: WinHwnd, pid: *mut u32) -> u32;
    fn AttachThreadInput(id_attach: u32, id_attach_to: u32, attach: i32) -> i32;
    fn GetWindowRect(hwnd: WinHwnd, rect: *mut Rect) -> i32;
    fn GetAsyncKeyState(vk: i32) -> i16;
    fn keybd_event(vk: u8, scan: u8, flags: u32, extra: usize);
    fn SystemParametersInfoW(
        action: u32,
        param: u32,
        data: *mut std::ffi::c_void,
        win_ini: u32,
    ) -> i32;
}

#[cfg(windows)]
#[link(name = "dwmapi")]
extern "system" {
    #[link_name = "DwmSetWindowAttribute"]
    fn dwm_set_window_attribute(
        hwnd: WinHwnd,
        attr: u32,
        value: *const std::ffi::c_void,
        size: u32,
    ) -> i32;
}

#[cfg(windows)]
#[repr(C)]
struct OpenFileNameW {
    l_struct_size: u32,
    hwnd_owner: WinHwnd,
    h_instance: WinHinstance,
    lpstr_filter: *const u16,
    lpstr_custom_filter: *mut u16,
    n_max_cust_filter: u32,
    n_filter_index: u32,
    lpstr_file: *mut u16,
    n_max_file: u32,
    lpstr_file_title: *mut u16,
    n_max_file_title: u32,
    lpstr_initial_dir: *const u16,
    lpstr_title: *const u16,
    flags: u32,
    n_file_offset: u16,
    n_file_extension: u16,
    lpstr_def_ext: *const u16,
    l_cust_data: isize,
    lpfn_hook: *mut std::ffi::c_void,
    lp_template_name: *const u16,
    pv_reserved: *mut std::ffi::c_void,
    dw_reserved: u32,
    flags_ex: u32,
}

#[cfg(windows)]
#[link(name = "comdlg32")]
extern "system" {
    fn GetSaveFileNameW(ofn: *mut OpenFileNameW) -> i32;
    fn GetOpenFileNameW(ofn: *mut OpenFileNameW) -> i32;
}

/// Native Windows "Save backup" dialog (old desktop Compose file picker).
#[cfg(windows)]
pub fn pick_save_file(default_name: &str, ext: &str, title: &str, locale: &str) -> Option<String> {
    pick_file_dialog(default_name, ext, title, true, locale)
}

/// Native Windows "Open backup" dialog.
#[cfg(windows)]
pub fn pick_open_file(ext: &str, title: &str, locale: &str) -> Option<String> {
    pick_file_dialog("", ext, title, false, locale)
}

/// Native Windows "Open image" dialog for the custom app background (photo or animated GIF).
/// Accepts PNG/JPG/JPEG/WebP/GIF/BMP.
#[cfg(windows)]
pub fn pick_image_file(title: &str, locale: &str) -> Option<String> {
    pick_file_dialog("", "image", title, false, locale)
}

#[cfg(not(windows))]
pub fn pick_image_file(_title: &str, _locale: &str) -> Option<String> {
    None
}

#[cfg(windows)]
fn pick_file_dialog(
    default_name: &str,
    ext: &str,
    title: &str,
    save: bool,
    locale: &str,
) -> Option<String> {
    const OFN_OVERWRITEPROMPT: u32 = 0x0000_0002;
    const OFN_HIDEREADONLY: u32 = 0x0000_0004;
    const OFN_NOCHANGEDIR: u32 = 0x0000_0008;
    const OFN_PATHMUSTEXIST: u32 = 0x0000_0800;
    const OFN_FILEMUSTEXIST: u32 = 0x0000_1000;
    const OFN_EXPLORER: u32 = 0x0008_0000;

    let mut file: Vec<u16> = vec![0u16; 4096];
    for (dst, ch) in file.iter_mut().zip(default_name.encode_utf16()) {
        *dst = ch;
    }
    let all_files = crate::localization::host_text(locale, "file_filter_all");
    let filter_text = if ext == "image" {
        format!(
            "{}\0*.png;*.jpg;*.jpeg;*.webp;*.gif;*.bmp\0{}\0*.*\0",
            crate::localization::host_text(locale, "file_filter_images"),
            all_files
        )
    } else {
        format!(
            "{}\0*.{ext}\0{}\0*.*\0",
            crate::localization::host_format(locale, "file_filter_backup", &[ext]),
            all_files
        )
    };
    let filter_wide = wide(&filter_text);
    let title_wide = wide(title);
    let ext_wide = wide(if ext == "image" { "png" } else { ext });
    let mut ofn: OpenFileNameW = unsafe { std::mem::zeroed() };
    ofn.l_struct_size = std::mem::size_of::<OpenFileNameW>() as u32;
    ofn.hwnd_owner = std::ptr::null_mut();
    ofn.lpstr_filter = filter_wide.as_ptr();
    ofn.n_filter_index = 1;
    ofn.lpstr_file = file.as_mut_ptr();
    ofn.n_max_file = file.len() as u32;
    ofn.lpstr_title = title_wide.as_ptr();
    ofn.lpstr_def_ext = ext_wide.as_ptr();
    ofn.flags = OFN_EXPLORER
        | OFN_PATHMUSTEXIST
        | OFN_HIDEREADONLY
        | OFN_NOCHANGEDIR
        | if save {
            OFN_OVERWRITEPROMPT
        } else {
            OFN_FILEMUSTEXIST
        };
    let ok = unsafe {
        if save {
            GetSaveFileNameW(&mut ofn)
        } else {
            GetOpenFileNameW(&mut ofn)
        }
    };
    if ok == 0 {
        return None;
    }
    let end = file.iter().position(|&c| c == 0).unwrap_or(file.len());
    Some(String::from_utf16_lossy(&file[..end]))
}

/// Native Windows folder chooser (used by the "Download folder" preference).
#[cfg(windows)]
pub fn pick_folder(title: &str) -> Option<String> {
    #[repr(C)]
    struct BrowseInfoW {
        hwnd_owner: WinHwnd,
        pidl_root: *const std::ffi::c_void,
        psz_display_name: *mut u16,
        lpsz_title: *const u16,
        ul_flags: u32,
        lpfn: *const std::ffi::c_void,
        l_param: isize,
        i_image: i32,
    }
    #[link(name = "shell32")]
    extern "system" {
        fn SHBrowseForFolderW(bi: *mut BrowseInfoW) -> *mut std::ffi::c_void;
        fn SHGetPathFromIDListW(pidl: *const std::ffi::c_void, path: *mut u16) -> i32;
    }
    #[link(name = "ole32")]
    extern "system" {
        fn CoTaskMemFree(pv: *mut std::ffi::c_void);
    }
    const BIF_RETURNONLYFSDIRS: u32 = 0x0000_0001;
    const BIF_EDITBOX: u32 = 0x0000_0010;
    const BIF_NEWDIALOGSTYLE: u32 = 0x0000_0040;

    let title_wide = wide(title);
    let mut display = vec![0u16; 260];
    let mut bi = BrowseInfoW {
        hwnd_owner: std::ptr::null_mut(),
        pidl_root: std::ptr::null(),
        psz_display_name: display.as_mut_ptr(),
        lpsz_title: title_wide.as_ptr(),
        ul_flags: BIF_RETURNONLYFSDIRS | BIF_EDITBOX | BIF_NEWDIALOGSTYLE,
        lpfn: std::ptr::null(),
        l_param: 0,
        i_image: 0,
    };
    let pidl = unsafe { SHBrowseForFolderW(&mut bi) };
    if pidl.is_null() {
        return None;
    }
    let mut path = vec![0u16; 4096];
    let ok = unsafe { SHGetPathFromIDListW(pidl, path.as_mut_ptr()) };
    unsafe { CoTaskMemFree(pidl) };
    if ok == 0 {
        return None;
    }
    let end = path.iter().position(|&c| c == 0).unwrap_or(path.len());
    if end == 0 {
        return None;
    }
    Some(String::from_utf16_lossy(&path[..end]))
}

#[cfg(not(windows))]
pub fn pick_folder(_title: &str) -> Option<String> {
    None
}

#[cfg(not(windows))]
pub fn pick_save_file(
    _default_name: &str,
    _ext: &str,
    _title: &str,
    _locale: &str,
) -> Option<String> {
    None
}

#[cfg(not(windows))]
pub fn pick_open_file(_ext: &str, _title: &str, _locale: &str) -> Option<String> {
    None
}

/// Windows 10/11 native caption colors following the Aira theme (old `WindowsTitleBar.apply`).
#[cfg(windows)]
pub fn apply_titlebar_theme(hwnd: Hwnd, dark: bool, caption: u32, text: u32, border: u32) {
    if hwnd == 0 {
        return;
    }
    let handle = hwnd as WinHwnd;
    let dark_value: i32 = if dark { 1 } else { 0 };
    let size = std::mem::size_of::<i32>() as u32;
    unsafe {
        let _ = dwm_set_window_attribute(handle, 20, (&dark_value as *const i32).cast(), size);
        let _ = dwm_set_window_attribute(handle, 19, (&dark_value as *const i32).cast(), size);
        for (attr, value) in [(35u32, caption), (36u32, text), (34u32, border)] {
            let _ = dwm_set_window_attribute(handle, attr, (&value as *const u32).cast(), size);
        }
    }
}

#[cfg(not(windows))]
pub fn apply_titlebar_theme(_hwnd: Hwnd, _dark: bool, _caption: u32, _text: u32, _border: u32) {}

#[cfg(windows)]
#[link(name = "shell32")]
extern "system" {
    fn Shell_NotifyIconW(message: u32, data: *const NotifyIconDataW) -> i32;
}

#[cfg(windows)]
#[link(name = "advapi32")]
extern "system" {
    fn RegCreateKeyExW(
        hkey: WinHkey,
        subkey: *const u16,
        reserved: u32,
        class: *mut u16,
        options: u32,
        sam: u32,
        security: *const std::ffi::c_void,
        result: *mut WinHkey,
        disposition: *mut u32,
    ) -> i32;
    fn RegOpenKeyExW(
        hkey: WinHkey,
        subkey: *const u16,
        options: u32,
        sam: u32,
        result: *mut WinHkey,
    ) -> i32;
    fn RegSetValueExW(
        hkey: WinHkey,
        value_name: *const u16,
        reserved: u32,
        ty: u32,
        data: *const u8,
        cb_data: u32,
    ) -> i32;
    fn RegQueryValueExW(
        hkey: WinHkey,
        value_name: *const u16,
        reserved: *mut u32,
        ty: *mut u32,
        data: *mut u8,
        cb_data: *mut u32,
    ) -> i32;
    fn RegDeleteValueW(hkey: WinHkey, value_name: *const u16) -> i32;
    fn RegDeleteTreeW(hkey: WinHkey, subkey: *const u16) -> i32;
    fn RegCloseKey(hkey: WinHkey) -> i32;
}

// ---------------------------------------------------------------------------------------------
// Small UTF-16 helper shared by tooltips/menus/registry
// ---------------------------------------------------------------------------------------------

/// Copy `s` into `dst` as NUL-terminated UTF-16, truncating to fit and stopping at interior NULs.
fn copy_utf16_truncated(dst: &mut [u16], s: &str) {
    dst.fill(0);
    if dst.is_empty() {
        return;
    }
    let max_units = dst.len() - 1;
    let mut written = 0usize;
    for unit in s.encode_utf16() {
        if unit == 0 || written >= max_units {
            break;
        }
        dst[written] = unit;
        written += 1;
    }
    dst[written] = 0;
}

#[cfg(windows)]
fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

// ---------------------------------------------------------------------------------------------
// Hotkeys: modifiers, virtual keys, action mapping and default bindings (pure logic)
// ---------------------------------------------------------------------------------------------

/// Common virtual-key codes for building custom [`HotkeyBinding`]s.
pub mod vk {
    pub const RETURN: u32 = 0x0D;
    pub const SPACE: u32 = 0x20;
    pub const LEFT: u32 = 0x25;
    pub const UP: u32 = 0x26;
    pub const RIGHT: u32 = 0x27;
    pub const DOWN: u32 = 0x28;
    pub const F: u32 = 0x46;
    pub const K: u32 = 0x4B;
    pub const L: u32 = 0x4C;
    pub const M: u32 = 0x4D;
    pub const N: u32 = 0x4E;
    pub const P: u32 = 0x50;
    pub const R: u32 = 0x52;
    pub const S: u32 = 0x53;
    pub const F11: u32 = 0x7A;
    pub const VOLUME_MUTE: u32 = 0xAD;
    pub const VOLUME_DOWN: u32 = 0xAE;
    pub const VOLUME_UP: u32 = 0xAF;
    pub const MEDIA_NEXT_TRACK: u32 = 0xB0;
    pub const MEDIA_PREV_TRACK: u32 = 0xB1;
    pub const MEDIA_STOP: u32 = 0xB2;
    pub const MEDIA_PLAY_PAUSE: u32 = 0xB3;
}

/// Bit flags matching `RegisterHotKey`'s `fsModifiers`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct HotkeyModifiers {
    bits: u32,
}

impl HotkeyModifiers {
    pub const NONE: Self = Self { bits: 0 };
    pub const ALT: Self = Self { bits: MOD_ALT };
    pub const CONTROL: Self = Self { bits: MOD_CONTROL };
    pub const CTRL: Self = Self::CONTROL;
    pub const SHIFT: Self = Self { bits: MOD_SHIFT };
    pub const WIN: Self = Self { bits: MOD_WIN };
    pub const NO_REPEAT: Self = Self { bits: MOD_NOREPEAT };

    pub const fn from_bits(bits: u32) -> Self {
        Self { bits }
    }

    pub const fn bits(self) -> u32 {
        self.bits
    }

    pub const fn contains(self, other: Self) -> bool {
        (self.bits & other.bits) == other.bits
    }
}

impl std::ops::BitOr for HotkeyModifiers {
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self {
        Self {
            bits: self.bits | rhs.bits,
        }
    }
}

/// Actions a global hotkey (or the legacy in-window shortcut handler) can trigger.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HotkeyAction {
    PlayPause,
    Next,
    Previous,
    VolumeUp,
    VolumeDown,
    Mute,
    Like,
    Search,
    Fullscreen,
    SeekBackward,
    SeekForward,
    Shuffle,
    Repeat,
}

/// Dedicated `RegisterHotKey` id for the host's unmodified F11 fullscreen binding.
/// It is distinct from [`HotkeyAction::Fullscreen`]'s canonical id (9, bound to Ctrl+Alt+F)
/// so both bindings can be registered and both still decode to [`HotkeyAction::Fullscreen`].
pub const FULLSCREEN_F11_HOTKEY_ID: i32 = 14;

/// Stable `RegisterHotKey` id for a binding. Most bindings use their action's canonical id;
/// the F11 fullscreen alias gets [`FULLSCREEN_F11_HOTKEY_ID`] so it cannot collide with
/// Ctrl+Alt+F.
pub const fn hotkey_binding_id(action: HotkeyAction, _modifiers: HotkeyModifiers, vk: u32) -> i32 {
    match (action, vk) {
        (HotkeyAction::Fullscreen, vk::F11) => FULLSCREEN_F11_HOTKEY_ID,
        _ => action.id(),
    }
}

impl HotkeyAction {
    /// All actions in registration-id order.
    pub const ALL: [HotkeyAction; 13] = [
        HotkeyAction::PlayPause,
        HotkeyAction::Next,
        HotkeyAction::Previous,
        HotkeyAction::VolumeUp,
        HotkeyAction::VolumeDown,
        HotkeyAction::Mute,
        HotkeyAction::Like,
        HotkeyAction::Search,
        HotkeyAction::Fullscreen,
        HotkeyAction::SeekBackward,
        HotkeyAction::SeekForward,
        HotkeyAction::Shuffle,
        HotkeyAction::Repeat,
    ];

    /// Stable `RegisterHotKey` id (1..=13, inside the 0x0000..=0xBFFF application range).
    pub const fn id(self) -> i32 {
        match self {
            HotkeyAction::PlayPause => 1,
            HotkeyAction::Next => 2,
            HotkeyAction::Previous => 3,
            HotkeyAction::VolumeUp => 4,
            HotkeyAction::VolumeDown => 5,
            HotkeyAction::Mute => 6,
            HotkeyAction::Like => 7,
            HotkeyAction::Search => 8,
            HotkeyAction::Fullscreen => 9,
            HotkeyAction::SeekBackward => 10,
            HotkeyAction::SeekForward => 11,
            HotkeyAction::Shuffle => 12,
            HotkeyAction::Repeat => 13,
        }
    }

    /// Map a `WM_HOTKEY` id back to an action. Includes the F11 fullscreen alias id.
    pub fn from_id(id: i32) -> Option<Self> {
        if id == FULLSCREEN_F11_HOTKEY_ID {
            return Some(HotkeyAction::Fullscreen);
        }
        Self::ALL.iter().copied().find(|action| action.id() == id)
    }

    /// Mapping of the old Aira in-window shortcuts (`AppShortcuts.kt`):
    /// Space = play/pause, Left/Right = seek, N/P = next/previous, Up/Down = volume +/-,
    /// M = mute, L = like, Ctrl+K / Ctrl+F = search. F11 is added as a fullscreen fallback.
    ///
    /// As in the old handler, modifiers other than the exact Ctrl+K/Ctrl+F chords are rejected;
    /// Shift is intentionally ignored (the old handler only checked Ctrl/Alt/Meta).
    pub fn from_legacy_key(vk: u32, ctrl: bool, alt: bool, shift: bool) -> Option<Self> {
        let _ = shift;
        if ctrl && !alt && (vk == vk::K || vk == vk::F) {
            return Some(HotkeyAction::Search);
        }
        if ctrl || alt {
            return None;
        }
        match vk {
            vk::SPACE => Some(HotkeyAction::PlayPause),
            vk::LEFT => Some(HotkeyAction::SeekBackward),
            vk::RIGHT => Some(HotkeyAction::SeekForward),
            vk::N => Some(HotkeyAction::Next),
            vk::P => Some(HotkeyAction::Previous),
            vk::UP => Some(HotkeyAction::VolumeUp),
            vk::DOWN => Some(HotkeyAction::VolumeDown),
            vk::M => Some(HotkeyAction::Mute),
            vk::L => Some(HotkeyAction::Like),
            vk::F11 => Some(HotkeyAction::Fullscreen),
            _ => None,
        }
    }
}

/// Parse a `WM_HOTKEY` `wParam` into an action.
pub fn parse_wm_hotkey(wparam: usize) -> Option<HotkeyAction> {
    i32::try_from(wparam).ok().and_then(HotkeyAction::from_id)
}

/// One global hotkey registration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HotkeyBinding {
    pub id: i32,
    pub action: HotkeyAction,
    pub modifiers: HotkeyModifiers,
    pub vk: u32,
}

impl HotkeyBinding {
    /// Build a binding using the action's canonical id (or the dedicated F11 fullscreen alias
    /// id for `Fullscreen` + `vk::F11`) so bindings stay collision-free.
    pub const fn new(action: HotkeyAction, modifiers: HotkeyModifiers, vk: u32) -> Self {
        Self {
            id: hotkey_binding_id(action, modifiers, vk),
            action,
            modifiers,
            vk,
        }
    }
}

/// Default global hotkeys. Because plain Space/N/P/etc. cannot be registered globally without
/// hijacking typing in other apps, these mirror the old in-window shortcuts under Ctrl+Alt.
pub fn default_hotkey_bindings() -> Vec<HotkeyBinding> {
    let mods = HotkeyModifiers::CONTROL | HotkeyModifiers::ALT | HotkeyModifiers::NO_REPEAT;
    vec![
        HotkeyBinding::new(HotkeyAction::PlayPause, mods, vk::SPACE),
        HotkeyBinding::new(HotkeyAction::Next, mods, vk::N),
        HotkeyBinding::new(HotkeyAction::Previous, mods, vk::P),
        HotkeyBinding::new(HotkeyAction::VolumeUp, mods, vk::UP),
        HotkeyBinding::new(HotkeyAction::VolumeDown, mods, vk::DOWN),
        HotkeyBinding::new(HotkeyAction::Mute, mods, vk::M),
        HotkeyBinding::new(HotkeyAction::Like, mods, vk::L),
        HotkeyBinding::new(HotkeyAction::Search, mods, vk::K),
        HotkeyBinding::new(HotkeyAction::Fullscreen, mods, vk::F),
        HotkeyBinding::new(HotkeyAction::SeekBackward, mods, vk::LEFT),
        HotkeyBinding::new(HotkeyAction::SeekForward, mods, vk::RIGHT),
        HotkeyBinding::new(HotkeyAction::Shuffle, mods, vk::S),
        HotkeyBinding::new(HotkeyAction::Repeat, mods, vk::R),
    ]
}

// ---------------------------------------------------------------------------------------------
// Tray callback + menu types (pure logic)
// ---------------------------------------------------------------------------------------------

/// Parsed tray icon notification event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayNotification {
    /// Left click / `NIN_SELECT`.
    Select,
    /// Keyboard activation of the tray icon (`NIN_KEYSELECT`).
    KeySelect,
    /// Legacy double click (`WM_LBUTTONDBLCLK`).
    DoubleClick,
    /// Right click / `WM_CONTEXTMENU`; show the popup menu.
    ContextMenu,
    BalloonShow,
    BalloonHide,
    Timeout,
    BalloonUserClick,
    Unknown(u32),
}

/// Decoded tray callback: event, icon id and screen coordinates (Version 4 only; legacy callbacks
/// report `x = y = 0`, use [`cursor_position`] there).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TrayCallback {
    pub event: TrayNotification,
    pub icon_id: u16,
    pub x: i32,
    pub y: i32,
}

/// Heuristic used by [`MessageWindow`] to tell Version-4 callbacks (event in `LOWORD(lParam)`)
/// from legacy ones (`lParam` is a mouse message). Our own tray icon requests version 4.
pub fn tray_callback_is_v4(lparam: isize) -> bool {
    let low = (lparam as usize & 0xFFFF) as u32;
    matches!(
        low,
        NIN_SELECT
            | NIN_KEYSELECT
            | NIN_BALLOONSHOW
            | NIN_BALLOONHIDE
            | NIN_BALLOONTIMEOUT
            | NIN_BALLOONUSERCLICK
            | NIN_POPUPOPEN
            | NIN_POPUPCLOSE
            | WM_CONTEXTMENU
    )
}

/// Parse a tray callback message. With `version4` (requested via `NIM_SETVERSION`):
/// `LOWORD(lParam)` = event, `HIWORD(lParam)` = icon id, `LOWORD(wParam)`/`HIWORD(wParam)` = x/y.
/// Legacy: `wParam` = icon id, `lParam` = mouse message.
pub fn parse_tray_callback(wparam: usize, lparam: isize, version4: bool) -> Option<TrayCallback> {
    if version4 {
        let lp = lparam as usize;
        let code = (lp & 0xFFFF) as u32;
        let icon_id = ((lp >> 16) & 0xFFFF) as u16;
        let x = (wparam & 0xFFFF) as u16 as i16 as i32;
        let y = ((wparam >> 16) & 0xFFFF) as u16 as i16 as i32;
        let event = match code {
            NIN_SELECT => TrayNotification::Select,
            NIN_KEYSELECT => TrayNotification::KeySelect,
            NIN_BALLOONSHOW => TrayNotification::BalloonShow,
            NIN_BALLOONHIDE => TrayNotification::BalloonHide,
            NIN_BALLOONTIMEOUT => TrayNotification::Timeout,
            NIN_BALLOONUSERCLICK => TrayNotification::BalloonUserClick,
            WM_CONTEXTMENU => TrayNotification::ContextMenu,
            other => TrayNotification::Unknown(other),
        };
        return Some(TrayCallback {
            event,
            icon_id,
            x,
            y,
        });
    }

    let msg = (lparam as u32) & 0xFFFF;
    let icon_id = (wparam & 0xFFFF) as u16;
    let event = match msg {
        WM_LBUTTONUP => TrayNotification::Select,
        WM_LBUTTONDBLCLK => TrayNotification::DoubleClick,
        WM_RBUTTONUP => TrayNotification::ContextMenu,
        NIN_BALLOONSHOW => TrayNotification::BalloonShow,
        NIN_BALLOONHIDE => TrayNotification::BalloonHide,
        NIN_BALLOONTIMEOUT => TrayNotification::Timeout,
        NIN_BALLOONUSERCLICK => TrayNotification::BalloonUserClick,
        _ => return None,
    };
    Some(TrayCallback {
        event,
        icon_id,
        x: 0,
        y: 0,
    })
}

/// Actions returned by the tray right-click popup menu (mirrors the old Aira tray entries).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayMenuAction {
    OpenApp,
    PlayPause,
    Previous,
    Next,
    Like,
    Shuffle,
    Repeat,
    ToggleMiniPlayer,
    Quit,
}

impl TrayMenuAction {
    pub const fn command_id(self) -> u32 {
        match self {
            TrayMenuAction::OpenApp => 1,
            TrayMenuAction::PlayPause => 2,
            TrayMenuAction::Previous => 3,
            TrayMenuAction::Next => 4,
            TrayMenuAction::Like => 5,
            TrayMenuAction::Shuffle => 6,
            TrayMenuAction::Repeat => 7,
            TrayMenuAction::ToggleMiniPlayer => 8,
            TrayMenuAction::Quit => 9,
        }
    }

    pub fn from_command_id(id: u32) -> Option<Self> {
        match id {
            1 => Some(TrayMenuAction::OpenApp),
            2 => Some(TrayMenuAction::PlayPause),
            3 => Some(TrayMenuAction::Previous),
            4 => Some(TrayMenuAction::Next),
            5 => Some(TrayMenuAction::Like),
            6 => Some(TrayMenuAction::Shuffle),
            7 => Some(TrayMenuAction::Repeat),
            8 => Some(TrayMenuAction::ToggleMiniPlayer),
            9 => Some(TrayMenuAction::Quit),
            _ => None,
        }
    }
}

/// Dynamic state that controls tray menu labels/checkmarks/enabled items.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TrayMenuState {
    pub window_visible: bool,
    pub is_playing: bool,
    pub previous_enabled: bool,
    pub next_enabled: bool,
    pub mini_player_open: bool,
    pub liked: bool,
}

impl Default for TrayMenuState {
    fn default() -> Self {
        Self {
            window_visible: true,
            is_playing: false,
            previous_enabled: true,
            next_enabled: true,
            mini_player_open: false,
            liked: false,
        }
    }
}

/// Labels for the tray popup menu (English defaults; override for localization).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrayMenuLabels {
    pub open_app: String,
    pub play: String,
    pub pause: String,
    pub previous: String,
    pub next: String,
    pub like: String,
    pub unlike: String,
    pub shuffle: String,
    pub repeat: String,
    pub open_mini_player: String,
    pub close_mini_player: String,
    pub quit: String,
    pub now_playing: String,
    pub paused: String,
}

impl Default for TrayMenuLabels {
    fn default() -> Self {
        Self {
            open_app: "Open Aira".into(),
            play: "Play".into(),
            pause: "Pause".into(),
            previous: "Previous".into(),
            next: "Next".into(),
            like: "Like".into(),
            unlike: "Unlike".into(),
            shuffle: "Shuffle".into(),
            repeat: "Repeat".into(),
            open_mini_player: "Open mini player".into(),
            close_mini_player: "Close mini player".into(),
            quit: "Quit".into(),
            now_playing: "Now playing".into(),
            paused: "Paused".into(),
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Events emitted by the hidden message window
// ---------------------------------------------------------------------------------------------

/// Browser-style navigation direction triggered by mouse back/forward buttons.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseNavDirection {
    Back,
    Forward,
}

/// Decode `WM_XBUTTONDOWN` / `WM_XBUTTONUP`'s `HIWORD(wParam)`: XBUTTON1 = Back, XBUTTON2 = Forward.
pub fn parse_xbutton_navigation(msg: u32, wparam: usize) -> Option<MouseNavDirection> {
    if msg != WM_XBUTTONDOWN && msg != WM_XBUTTONUP {
        return None;
    }
    match ((wparam >> 16) & 0xFFFF) as u16 {
        0x0001 => Some(MouseNavDirection::Back),
        0x0002 => Some(MouseNavDirection::Forward),
        _ => None,
    }
}

/// Decode `WM_APPCOMMAND`'s `lParam` (`GET_APPCOMMAND_LPARAM`): browser backward/forward.
pub fn parse_appcommand_navigation(lparam: isize) -> Option<MouseNavDirection> {
    let command = (((lparam >> 16) as u16) & 0x0FFF) as u32;
    match command {
        1 => Some(MouseNavDirection::Back), // APPCOMMAND_BROWSER_BACKWARD
        2 => Some(MouseNavDirection::Forward), // APPCOMMAND_BROWSER_FORWARD
        _ => None,
    }
}

/// Event delivered by [`MessageWindow`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WindowEvent {
    /// A registered hotkey with a canonical [`HotkeyAction`] id was pressed.
    Hotkey(HotkeyAction),
    /// Tray icon callback (left click, right click/context menu, balloon click, ...).
    Tray(TrayCallback),
    /// `WM_COPYDATA` payload with [`COPYDATA_MAGIC`] from another instance.
    CopyData(String),
    /// Browser-style mouse Back/Forward button (Windows XBUTTON1/2 or APPCOMMAND).
    MouseNav(MouseNavDirection),
    /// Files dropped onto the main window from Explorer or a browser (`WM_DROPFILES`).
    FilesDropped(Vec<String>),
    /// The message window was destroyed.
    Destroyed,
}

// ---------------------------------------------------------------------------------------------
// Deep link parsing / validation (pure logic, unit-tested)
// ---------------------------------------------------------------------------------------------

const MAX_DEEP_LINK_LEN: usize = 4096;
const MAX_ID_LEN: usize = 512;
const MAX_SEARCH_LEN: usize = 512;

/// Error returned by [`parse_deep_link`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeepLinkError {
    Empty,
    TooLong(usize),
    InvalidCharacter,
    UnsupportedScheme(String),
    MissingHost,
    InvalidHost(String),
    UserInfoNotAllowed,
    InvalidPort,
    InvalidPercentEncoding,
    InvalidUtf8,
    MissingParameter(&'static str),
    InvalidParameter(&'static str),
    InvalidOpenTarget,
}

impl fmt::Display for DeepLinkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DeepLinkError::Empty => write!(f, "deep link is empty"),
            DeepLinkError::TooLong(n) => write!(f, "deep link is too long ({n} bytes)"),
            DeepLinkError::InvalidCharacter => {
                write!(f, "deep link contains whitespace or control characters")
            }
            DeepLinkError::UnsupportedScheme(scheme) => {
                write!(f, "unsupported URL scheme: {scheme}")
            }
            DeepLinkError::MissingHost => write!(f, "deep link has no host"),
            DeepLinkError::InvalidHost(host) => write!(f, "invalid host: {host}"),
            DeepLinkError::UserInfoNotAllowed => {
                write!(f, "user info in URL authority is not allowed")
            }
            DeepLinkError::InvalidPort => write!(f, "invalid port"),
            DeepLinkError::InvalidPercentEncoding => write!(f, "invalid percent-encoding"),
            DeepLinkError::InvalidUtf8 => {
                write!(f, "percent-encoded data is not valid UTF-8")
            }
            DeepLinkError::MissingParameter(p) => {
                write!(f, "missing required deep link parameter: {p}")
            }
            DeepLinkError::InvalidParameter(p) => {
                write!(f, "invalid deep link parameter: {p}")
            }
            DeepLinkError::InvalidOpenTarget => {
                write!(f, "open-app url parameter is not a valid http(s)/aira URL")
            }
        }
    }
}

impl std::error::Error for DeepLinkError {}

/// Parsed route of a supported deep link.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeepLinkRoute {
    /// `aira://open-app` with no `url` parameter (just restore the app).
    Restore,
    /// `aira://open-app?url=<encoded>` (open an external/aira URL).
    Open {
        url: String,
    },
    Track {
        id: String,
    },
    Album {
        id: String,
    },
    Playlist {
        id: String,
    },
    Artist {
        id: String,
    },
    Channel {
        id: String,
    },
    Watch {
        video_id: String,
    },
    Search {
        query: String,
    },
    Notification {
        id: String,
    },
    /// Valid `aira://` host this parser does not know yet, still convertible to an aira.app URL.
    Unknown {
        host: String,
        path: String,
        query: String,
    },
    /// Any other valid `http(s)` URL passed through unchanged.
    External {
        url: String,
    },
}

impl DeepLinkRoute {
    pub fn name(&self) -> &'static str {
        match self {
            DeepLinkRoute::Restore => "restore",
            DeepLinkRoute::Open { .. } => "open",
            DeepLinkRoute::Track { .. } => "track",
            DeepLinkRoute::Album { .. } => "album",
            DeepLinkRoute::Playlist { .. } => "playlist",
            DeepLinkRoute::Artist { .. } => "artist",
            DeepLinkRoute::Channel { .. } => "channel",
            DeepLinkRoute::Watch { .. } => "watch",
            DeepLinkRoute::Search { .. } => "search",
            DeepLinkRoute::Notification { .. } => "notification",
            DeepLinkRoute::Unknown { .. } => "unknown",
            DeepLinkRoute::External { .. } => "external",
        }
    }
}

/// Validated deep link.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeepLink {
    /// Trimmed input string.
    pub raw: String,
    /// URL the old desktop handler would have forwarded to the app:
    /// `aira://`/`wavora://` routes become `https://aira.app/app/<host>[/path][?query]`,
    /// `open-app?url=` unwraps to the inner URL, web URLs pass through unchanged.
    pub canonical_url: String,
    /// Structured route.
    pub route: DeepLinkRoute,
}

impl DeepLink {
    pub fn parse(input: &str) -> Result<Self, DeepLinkError> {
        parse_deep_link(input)
    }

    pub fn is_legacy_scheme(&self) -> bool {
        self.raw
            .get(..9)
            .map(|prefix| prefix.eq_ignore_ascii_case("wavora://"))
            .unwrap_or(false)
    }
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn percent_decode(input: &str, plus_as_space: bool) -> Result<String, DeepLinkError> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'%' => {
                if i + 2 >= bytes.len() {
                    return Err(DeepLinkError::InvalidPercentEncoding);
                }
                let hi = hex_val(bytes[i + 1]).ok_or(DeepLinkError::InvalidPercentEncoding)?;
                let lo = hex_val(bytes[i + 2]).ok_or(DeepLinkError::InvalidPercentEncoding)?;
                out.push((hi << 4) | lo);
                i += 3;
            }
            b'+' if plus_as_space => {
                out.push(b' ');
                i += 1;
            }
            other => {
                out.push(other);
                i += 1;
            }
        }
    }
    String::from_utf8(out).map_err(|_| DeepLinkError::InvalidUtf8)
}

fn parse_query_pairs(raw: &str) -> Result<Vec<(String, String)>, DeepLinkError> {
    if raw.is_empty() {
        return Ok(Vec::new());
    }
    let mut pairs = Vec::new();
    for part in raw.split('&') {
        if part.is_empty() {
            continue;
        }
        let (key_raw, value_raw) = match part.split_once('=') {
            Some((k, v)) => (k, v),
            None => (part, ""),
        };
        pairs.push((
            percent_decode(key_raw, true)?,
            percent_decode(value_raw, true)?,
        ));
    }
    Ok(pairs)
}

fn validate_url_syntax(input: &str) -> Result<(), DeepLinkError> {
    if input.is_empty() {
        return Err(DeepLinkError::Empty);
    }
    if input.len() > MAX_DEEP_LINK_LEN {
        return Err(DeepLinkError::TooLong(input.len()));
    }
    if input.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(DeepLinkError::InvalidCharacter);
    }
    Ok(())
}

fn split_scheme(input: &str) -> Result<(&str, &str), DeepLinkError> {
    let Some((scheme, rest)) = input.split_once("://") else {
        let bare = input.split(':').next().unwrap_or("");
        return Err(DeepLinkError::UnsupportedScheme(bare.to_string()));
    };
    let bytes = scheme.as_bytes();
    let valid = !bytes.is_empty()
        && bytes[0].is_ascii_alphabetic()
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(*b, b'+' | b'-' | b'.'));
    if valid {
        Ok((scheme, rest))
    } else {
        Err(DeepLinkError::UnsupportedScheme(scheme.to_string()))
    }
}

struct ParsedAuthorityUrl {
    host: String,
    raw_query: String,
    path_suffix: String,
    segments: Vec<String>,
    query: Vec<(String, String)>,
}

fn is_valid_host(host: &str) -> bool {
    if host.is_empty() || host.len() > 253 {
        return false;
    }
    if host.starts_with('-')
        || host.ends_with('-')
        || host.starts_with('.')
        || host.ends_with('.')
        || host.contains("..")
    {
        return false;
    }
    host.bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.')
}

fn parse_authority_url(rest: &str) -> Result<ParsedAuthorityUrl, DeepLinkError> {
    let rest = rest.split_once('#').map(|(a, _)| a).unwrap_or(rest);
    let (before_query, raw_query) = match rest.split_once('?') {
        Some((a, b)) => (a, b),
        None => (rest, ""),
    };
    let (authority, raw_path) = match before_query.split_once('/') {
        Some((a, b)) => (a, b),
        None => (before_query, ""),
    };
    if authority.is_empty() {
        return Err(DeepLinkError::MissingHost);
    }
    if authority.contains('@') {
        return Err(DeepLinkError::UserInfoNotAllowed);
    }
    let host_raw = if let Some((h, p)) = authority.split_once(':') {
        if p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()) {
            return Err(DeepLinkError::InvalidPort);
        }
        let port: u32 = p.parse().map_err(|_| DeepLinkError::InvalidPort)?;
        if port == 0 || port > 65535 {
            return Err(DeepLinkError::InvalidPort);
        }
        h
    } else {
        authority
    };
    let host = host_raw.to_ascii_lowercase();
    if host.is_empty() {
        return Err(DeepLinkError::MissingHost);
    }
    if !is_valid_host(&host) {
        return Err(DeepLinkError::InvalidHost(host));
    }
    let mut segments = Vec::new();
    for seg in raw_path.split('/').filter(|s| !s.is_empty()) {
        segments.push(percent_decode(seg, false)?);
    }
    let trimmed_path = raw_path.trim_matches('/');
    let path_suffix = if trimmed_path.is_empty() {
        String::new()
    } else {
        format!("/{trimmed_path}")
    };
    let query = parse_query_pairs(raw_query)?;
    Ok(ParsedAuthorityUrl {
        host,
        raw_query: raw_query.to_string(),
        path_suffix,
        segments,
        query,
    })
}

fn query_param<'a>(pairs: &'a [(String, String)], names: &[&str]) -> Option<&'a str> {
    for name in names {
        if let Some((_, value)) = pairs.iter().find(|(key, _)| key == name) {
            return Some(value.as_str());
        }
    }
    None
}

fn validate_id(raw: &str, label: &'static str) -> Result<String, DeepLinkError> {
    let id = raw.trim();
    if id.is_empty() || id.len() > MAX_ID_LEN {
        return Err(DeepLinkError::InvalidParameter(label));
    }
    if !id
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~'))
    {
        return Err(DeepLinkError::InvalidParameter(label));
    }
    Ok(id.to_string())
}

fn validate_text(
    raw: &str,
    label: &'static str,
    max_chars: usize,
) -> Result<String, DeepLinkError> {
    let text = raw.trim();
    if text.is_empty() || text.chars().count() > max_chars {
        return Err(DeepLinkError::InvalidParameter(label));
    }
    if text.chars().any(|c| c.is_control()) {
        return Err(DeepLinkError::InvalidParameter(label));
    }
    Ok(text.to_string())
}

fn id_from_request(
    pairs: &[(String, String)],
    names: &[&str],
    segments: &[String],
    label: &'static str,
) -> Result<String, DeepLinkError> {
    if let Some(value) = query_param(pairs, names) {
        return validate_id(value, label);
    }
    if let Some(first) = segments.first() {
        return validate_id(first, label);
    }
    Err(DeepLinkError::MissingParameter(label))
}

fn validate_open_target(url: &str) -> Result<(), DeepLinkError> {
    if url.is_empty() || url.len() > MAX_DEEP_LINK_LEN {
        return Err(DeepLinkError::InvalidOpenTarget);
    }
    if url.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(DeepLinkError::InvalidOpenTarget);
    }
    let Some((scheme, rest)) = url.split_once("://") else {
        return Err(DeepLinkError::InvalidOpenTarget);
    };
    let scheme = scheme.to_ascii_lowercase();
    if !matches!(scheme.as_str(), "http" | "https" | "aira" | "wavora") {
        return Err(DeepLinkError::InvalidOpenTarget);
    }
    if rest.is_empty() || rest.starts_with('/') {
        return Err(DeepLinkError::InvalidOpenTarget);
    }
    Ok(())
}

fn route_for_aira_host(
    host: &str,
    segments: &[String],
    pairs: &[(String, String)],
    path_suffix: &str,
    raw_query: &str,
) -> Result<DeepLinkRoute, DeepLinkError> {
    match host {
        "open-app" => match query_param(pairs, &["url"]) {
            None => Ok(DeepLinkRoute::Restore),
            Some(url) => {
                let url = url.trim();
                validate_open_target(url)?;
                Ok(DeepLinkRoute::Open {
                    url: url.to_string(),
                })
            }
        },
        "watch" => Ok(DeepLinkRoute::Watch {
            video_id: id_from_request(pairs, &["v", "id"], segments, "v")?,
        }),
        "track" => Ok(DeepLinkRoute::Track {
            id: id_from_request(pairs, &["id", "track", "v"], segments, "id")?,
        }),
        "album" => Ok(DeepLinkRoute::Album {
            id: id_from_request(pairs, &["id", "album"], segments, "id")?,
        }),
        "playlist" => Ok(DeepLinkRoute::Playlist {
            id: id_from_request(pairs, &["list", "id"], segments, "list")?,
        }),
        "artist" => Ok(DeepLinkRoute::Artist {
            id: id_from_request(pairs, &["id", "artist"], segments, "id")?,
        }),
        "channel" | "c" => Ok(DeepLinkRoute::Channel {
            id: id_from_request(pairs, &["id", "channel", "channel_id"], segments, "id")?,
        }),
        "notification" => {
            let id = if let Some(value) = query_param(pairs, &["id", "notification"]) {
                validate_id(value, "id")?
            } else if let Some(first) = segments.first() {
                validate_id(first, "id")?
            } else {
                // The legacy handler opened the notifications screen for `aira://notification`
                // without requiring an id; keep accepting that form.
                String::new()
            };
            Ok(DeepLinkRoute::Notification { id })
        }
        "search" => {
            if let Some(q) = query_param(pairs, &["q", "query"]) {
                Ok(DeepLinkRoute::Search {
                    query: validate_text(q, "q", MAX_SEARCH_LEN)?,
                })
            } else if !segments.is_empty() {
                let joined = segments.join("/");
                Ok(DeepLinkRoute::Search {
                    query: validate_text(&joined, "q", MAX_SEARCH_LEN)?,
                })
            } else {
                Err(DeepLinkError::MissingParameter("q"))
            }
        }
        other => Ok(DeepLinkRoute::Unknown {
            host: other.to_string(),
            path: path_suffix.to_string(),
            query: raw_query.to_string(),
        }),
    }
}

fn parse_web_deep_link(trimmed: &str, rest: &str) -> Result<DeepLink, DeepLinkError> {
    let parsed = parse_authority_url(rest)?;
    let host = parsed.host.as_str();
    let route = if matches!(host, "aira.app" | "www.aira.app")
        && parsed.segments.first().map(|s| s.as_str()) == Some("app")
    {
        if parsed.segments.len() >= 2 {
            let app_host = parsed.segments[1].as_str();
            let remaining = &parsed.segments[2..];
            let sub_path = if remaining.is_empty() {
                String::new()
            } else {
                format!("/{}", remaining.join("/"))
            };
            route_for_aira_host(
                app_host,
                remaining,
                &parsed.query,
                &sub_path,
                &parsed.raw_query,
            )?
        } else {
            DeepLinkRoute::External {
                url: trimmed.to_string(),
            }
        }
    } else if host == "youtu.be" {
        match parsed.segments.first() {
            Some(id) => DeepLinkRoute::Watch {
                video_id: validate_id(id, "v")?,
            },
            None => DeepLinkRoute::External {
                url: trimmed.to_string(),
            },
        }
    } else if matches!(
        host,
        "youtube.com" | "www.youtube.com" | "m.youtube.com" | "music.youtube.com"
    ) {
        match parsed.segments.first().map(|s| s.as_str()) {
            Some("watch") => match query_param(&parsed.query, &["v"]) {
                Some(v) => DeepLinkRoute::Watch {
                    video_id: validate_id(v, "v")?,
                },
                None => DeepLinkRoute::External {
                    url: trimmed.to_string(),
                },
            },
            Some("playlist") => match query_param(&parsed.query, &["list"]) {
                Some(v) => DeepLinkRoute::Playlist {
                    id: validate_id(v, "list")?,
                },
                None => DeepLinkRoute::External {
                    url: trimmed.to_string(),
                },
            },
            Some("channel") => match parsed.segments.get(1) {
                Some(v) => DeepLinkRoute::Channel {
                    id: validate_id(v, "id")?,
                },
                None => DeepLinkRoute::External {
                    url: trimmed.to_string(),
                },
            },
            _ => DeepLinkRoute::External {
                url: trimmed.to_string(),
            },
        }
    } else {
        DeepLinkRoute::External {
            url: trimmed.to_string(),
        }
    };
    Ok(DeepLink {
        raw: trimmed.to_string(),
        canonical_url: trimmed.to_string(),
        route,
    })
}

/// Parse and validate an `aira://` / legacy `wavora://` deep link, an `https://aira.app/app/...`
/// route, a YouTube link, or any other valid `http(s)` URL (`External`).
pub fn parse_deep_link(input: &str) -> Result<DeepLink, DeepLinkError> {
    let trimmed = strip_arg_wrapping_quotes(input);
    if trimmed.is_empty() {
        return Err(DeepLinkError::Empty);
    }
    validate_url_syntax(trimmed)?;
    let (scheme_raw, rest) = split_scheme(trimmed)?;
    let scheme = scheme_raw.to_ascii_lowercase();
    match scheme.as_str() {
        "aira" | "wavora" => {
            let parsed = parse_authority_url(rest)?;
            let route = route_for_aira_host(
                &parsed.host,
                &parsed.segments,
                &parsed.query,
                &parsed.path_suffix,
                &parsed.raw_query,
            )?;
            let canonical_url = match &route {
                DeepLinkRoute::Restore => String::new(),
                DeepLinkRoute::Open { url } => url.clone(),
                _ => {
                    let mut out =
                        format!("https://aira.app/app/{}{}", parsed.host, parsed.path_suffix);
                    if !parsed.raw_query.is_empty() {
                        out.push('?');
                        out.push_str(&parsed.raw_query);
                    }
                    out
                }
            };
            Ok(DeepLink {
                raw: trimmed.to_string(),
                canonical_url,
                route,
            })
        }
        "http" | "https" => parse_web_deep_link(trimmed, rest),
        other => Err(DeepLinkError::UnsupportedScheme(other.to_string())),
    }
}

// ---------------------------------------------------------------------------------------------
// Launch argument helpers (pure logic)
// ---------------------------------------------------------------------------------------------

/// Strip surrounding whitespace and one or more layers of matching single/double quotes that
/// Windows may leave in an argument (or that callers pass when testing a quoted command line).
fn strip_arg_wrapping_quotes(mut arg: &str) -> &str {
    loop {
        let trimmed = arg.trim();
        let bytes = trimmed.as_bytes();
        if bytes.len() >= 2 {
            let first = bytes[0];
            let last = bytes[bytes.len() - 1];
            if (first == b'"' && last == b'"') || (first == b'\'' && last == b'\'') {
                arg = &trimmed[1..trimmed.len() - 1];
                continue;
            }
        }
        return trimmed;
    }
}

fn starts_with_scheme_ignore_case(s: &str, scheme: &str) -> bool {
    let sb = s.as_bytes();
    let pb = scheme.as_bytes();
    sb.len() >= pb.len() && sb[..pb.len()].eq_ignore_ascii_case(pb)
}

fn is_deep_link_candidate(s: &str) -> bool {
    starts_with_scheme_ignore_case(s, "aira://")
        || starts_with_scheme_ignore_case(s, "wavora://")
        || starts_with_scheme_ignore_case(s, "http://")
        || starts_with_scheme_ignore_case(s, "https://")
}

fn extract_deep_link_candidate(arg: &str) -> Option<&str> {
    let mut candidate = strip_arg_wrapping_quotes(arg);
    for prefix in ["--url=", "-url=", "--deeplink=", "--deep-link="] {
        if starts_with_scheme_ignore_case(candidate, prefix) {
            candidate = strip_arg_wrapping_quotes(&candidate[prefix.len()..]);
            break;
        }
    }
    if is_deep_link_candidate(candidate) {
        return Some(candidate);
    }
    // Also handle a composite quoted command-line tail such as `--silent "aira://..."`.
    let lower = candidate.to_ascii_lowercase();
    for scheme in ["aira://", "wavora://", "http://", "https://"] {
        let mut from = 0usize;
        while let Some(rel) = lower[from..].find(scheme) {
            let idx = from + rel;
            let boundary = if idx == 0 {
                true
            } else {
                let prev = candidate.as_bytes()[idx - 1];
                prev.is_ascii_whitespace() || matches!(prev, b'"' | b'\'' | b'=' | b'(')
            };
            if boundary {
                let tail = &candidate[idx..];
                let end = tail
                    .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | ')'))
                    .unwrap_or(tail.len());
                let found = strip_arg_wrapping_quotes(&tail[..end]);
                if is_deep_link_candidate(found) {
                    return Some(found);
                }
            }
            from = idx + scheme.len();
            if from >= lower.len() {
                break;
            }
        }
    }
    None
}

/// Old Aira launched hidden to tray with any of `--silent`, `--quiet`, `--minimized`.
/// Quoted/whitespace-padded arguments (e.g. `"\"--silent\""`) are normalized too.
pub fn is_silent_start_arg(arg: &str) -> bool {
    matches!(
        strip_arg_wrapping_quotes(arg).to_ascii_lowercase().as_str(),
        "--silent" | "--quiet" | "--minimized"
    )
}

pub fn has_silent_flag<S: AsRef<str>>(args: &[S]) -> bool {
    args.iter().any(|arg| is_silent_start_arg(arg.as_ref()))
}

/// First argument containing an `aira://`, `wavora://`, `http://` or `https://` URL
/// (case-insensitive). Surrounding quotes/whitespace and `--url=` style prefixes are stripped;
/// non-link arguments are skipped.
pub fn find_deep_link_arg<'a, S: AsRef<str> + 'a>(args: &'a [S]) -> Option<&'a str> {
    args.iter()
        .map(|a| a.as_ref())
        .find_map(extract_deep_link_candidate)
}

/// Find the first deep-link argument and parse/validate it. Useful for cold-start handling.
pub fn parse_deep_link_from_args<S: AsRef<str>>(
    args: &[S],
) -> Option<Result<DeepLink, DeepLinkError>> {
    find_deep_link_arg(args).map(parse_deep_link)
}

// ---------------------------------------------------------------------------------------------
// Command quoting / protocol + autostart value builders (pure logic)
// ---------------------------------------------------------------------------------------------

/// Quote an executable path for a Windows command line (`REG_SZ` Run value / shell command).
fn quote_executable_str(exe: &str) -> String {
    let cleaned: String = exe.chars().filter(|&c| c != '"' && c != '\0').collect();
    format!("\"{cleaned}\"")
}

/// Quote an executable path for a Windows command line.
pub fn quote_executable(exe: &Path) -> String {
    quote_executable_str(&exe.to_string_lossy())
}

/// `"<exe>" "%1"` – the `shell\open\command` value.
pub fn protocol_open_command(exe: &Path) -> String {
    format!("{} \"%1\"", quote_executable(exe))
}

/// `"<exe>",0` – the `DefaultIcon` value.
pub fn protocol_icon_value(exe: &Path) -> String {
    format!("{},0", quote_executable(exe))
}

/// `"<exe>"` or `"<exe>" --silent` – the `Run` value.
pub fn build_autostart_command(exe: &Path, silent: bool) -> String {
    let mut command = quote_executable(exe);
    if silent {
        command.push_str(" --silent");
    }
    command
}

/// Case-insensitive, separator-normalized "does this registered command point at `exe`?" check
/// (same logic as the old `WindowsProtocolRegistrar.isAlreadyRegistered`).
pub fn command_matches_exe(stored_command: &str, exe: &Path) -> bool {
    let stored = stored_command.replace('\\', "/").to_ascii_lowercase();
    let exe_norm = exe
        .to_string_lossy()
        .replace('\\', "/")
        .trim()
        .trim_matches('"')
        .to_ascii_lowercase();
    !exe_norm.is_empty() && stored.contains(&exe_norm)
}

/// Registry-safe scheme check (letters/digits/`+`/`-`/`.`, starts with a letter, max 64 chars).
pub fn protocol_scheme_valid(scheme: &str) -> bool {
    let bytes = scheme.as_bytes();
    if bytes.is_empty() || bytes.len() > 64 {
        return false;
    }
    if !bytes[0].is_ascii_alphabetic() {
        return false;
    }
    bytes
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || matches!(*b, b'+' | b'-' | b'.'))
}

fn check_protocol_scheme(scheme: &str) -> Result<(), PlatformError> {
    if protocol_scheme_valid(scheme) {
        Ok(())
    } else {
        Err(PlatformError::new("protocol scheme", 0))
    }
}

// ---------------------------------------------------------------------------------------------
// Window state persistence (pure JSON subset + file IO)
// ---------------------------------------------------------------------------------------------

/// Persisted main-window placement. Defaults match the old `Aira/MainWindow` preferences
/// (1280x780, position unset, not maximized).
///
/// Unit convention: `x`/`y` are physical screen pixels (matching Slint's
/// `Window::position()` / `WindowPosition::Physical`). `width`/`height` are stored as written
/// by the host; Slint's `Window::size()` returns physical pixels, while `LogicalSize::new`
/// expects logical pixels (dp). Callers restoring through `LogicalSize` must convert with
/// [`WindowState::physical_to_logical`] / [`physical_to_logical_px`] using the current
/// `scale_factor`, or restore through `PhysicalSize` instead. Dimensions are clamped to
/// [`MIN_WINDOW_WIDTH`] x [`MIN_WINDOW_HEIGHT`] (`1191x779` dp) by [`WindowState::sanitized`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowState {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub maximized: bool,
}

impl Default for WindowState {
    fn default() -> Self {
        Self {
            x: -1,
            y: -1,
            width: DEFAULT_WINDOW_WIDTH,
            height: DEFAULT_WINDOW_HEIGHT,
            maximized: false,
        }
    }
}

fn normalized_scale_factor(scale_factor: f32) -> f64 {
    if scale_factor.is_finite() && scale_factor > 0.0 {
        scale_factor as f64
    } else {
        1.0
    }
}

/// Convert physical pixels reported by Slint (`Window::size()`) to logical pixels (dp) for
/// `LogicalSize`/`set_size`. Rounds to the nearest pixel; non-positive/NaN scales are treated
/// as `1.0`.
pub fn physical_to_logical_px(physical: u32, scale_factor: f32) -> u32 {
    let scaled = (physical as f64) / normalized_scale_factor(scale_factor);
    scaled.round().clamp(0.0, u32::MAX as f64) as u32
}

/// Convert logical pixels (dp) to physical pixels (`PhysicalSize`). Rounds to nearest pixel;
/// non-positive/NaN scales are treated as `1.0`.
pub fn logical_to_physical_px(logical: u32, scale_factor: f32) -> u32 {
    let scaled = (logical as f64) * normalized_scale_factor(scale_factor);
    scaled.round().clamp(0.0, u32::MAX as f64) as u32
}

impl WindowState {
    /// Whether `x`/`y` look like a real saved position (not `-1,-1`, not minimized `-32000`).
    pub fn has_saved_position(&self) -> bool {
        self.x != -1
            && self.y != -1
            && self.x > -10_000
            && self.y > -10_000
            && self.x < 100_000
            && self.y < 100_000
    }

    /// Clamp dimensions to sane bounds (minimum 1191x779, maximum 16384) and clear unusable
    /// coordinates.
    pub fn sanitized(&self) -> Self {
        let mut out = *self;
        out.width = out.width.clamp(MIN_WINDOW_WIDTH, MAX_WINDOW_DIMENSION);
        out.height = out.height.clamp(MIN_WINDOW_HEIGHT, MAX_WINDOW_DIMENSION);
        if !out.has_saved_position() {
            out.x = -1;
            out.y = -1;
        }
        out
    }

    /// Interpret stored `width`/`height` as physical pixels and convert them to logical pixels
    /// for Slint `LogicalSize`. `x`/`y` stay physical screen coordinates.
    pub fn physical_to_logical(self, scale_factor: f32) -> Self {
        Self {
            width: physical_to_logical_px(self.width, scale_factor),
            height: physical_to_logical_px(self.height, scale_factor),
            ..self
        }
    }

    /// Interpret stored `width`/`height` as logical pixels (dp) and convert them to physical
    /// pixels for Slint `PhysicalSize`. `x`/`y` stay physical screen coordinates.
    pub fn logical_to_physical(self, scale_factor: f32) -> Self {
        Self {
            width: logical_to_physical_px(self.width, scale_factor),
            height: logical_to_physical_px(self.height, scale_factor),
            ..self
        }
    }

    /// Clamp `width`/`height` to a monitor work area (useful for multi-monitor restore). Enforces
    /// the normal minimum first, then caps at the usable work area when it is non-zero.
    pub fn fit_to_work_area(self, work_width: u32, work_height: u32) -> Self {
        let mut out = self.sanitized();
        if work_width > 0 {
            out.width = out.width.min(work_width);
        }
        if work_height > 0 {
            out.height = out.height.min(work_height);
        }
        out
    }
}

/// Error returned by [`window_state_from_json`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowStateError(pub String);

impl fmt::Display for WindowStateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid window state: {}", self.0)
    }
}

impl std::error::Error for WindowStateError {}

fn ws_err(message: impl Into<String>) -> WindowStateError {
    WindowStateError(message.into())
}

/// Serialize [`WindowState`] to a small JSON object.
pub fn window_state_to_json(state: &WindowState) -> String {
    format!(
        "{{\n  \"x\": {},\n  \"y\": {},\n  \"width\": {},\n  \"height\": {},\n  \"maximized\": {}\n}}\n",
        state.x,
        state.y,
        state.width,
        state.height,
        if state.maximized { "true" } else { "false" }
    )
}

/// Parse the flat JSON object produced by [`window_state_to_json`]. Missing fields fall back to
/// defaults, unknown fields are ignored, malformed input is rejected.
pub fn window_state_from_json(input: &str) -> Result<WindowState, WindowStateError> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(ws_err("empty input"));
    }
    let inner = trimmed
        .strip_prefix('{')
        .and_then(|s| s.strip_suffix('}'))
        .ok_or_else(|| ws_err("expected a JSON object"))?
        .trim();
    let mut state = WindowState::default();
    if inner.is_empty() {
        return Ok(state);
    }
    for part in inner.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let (key_raw, value_raw) = part
            .split_once(':')
            .ok_or_else(|| ws_err(format!("expected key:value, got {part:?}")))?;
        let key = key_raw.trim().trim_matches('"');
        let value = value_raw.trim();
        if key.is_empty() || value.is_empty() {
            return Err(ws_err(format!("invalid field {part:?}")));
        }
        match key {
            "x" => {
                state.x = value
                    .parse::<i32>()
                    .map_err(|_| ws_err(format!("invalid x value {value:?}")))?;
            }
            "y" => {
                state.y = value
                    .parse::<i32>()
                    .map_err(|_| ws_err(format!("invalid y value {value:?}")))?;
            }
            "width" => {
                state.width = value
                    .parse::<u32>()
                    .map_err(|_| ws_err(format!("invalid width value {value:?}")))?;
            }
            "height" => {
                state.height = value
                    .parse::<u32>()
                    .map_err(|_| ws_err(format!("invalid height value {value:?}")))?;
            }
            "maximized" => {
                state.maximized = match value {
                    "true" => true,
                    "false" => false,
                    _ => return Err(ws_err(format!("invalid maximized value {value:?}"))),
                };
            }
            _ => {}
        }
    }
    Ok(state)
}

/// Default state file: `<LOCALAPPDATA>\Aira\rust\window_state.json` (same app-data directory as
/// the Rust core), falling back to `$HOME/.aira/rust` or `.aira-rust`.
pub fn window_state_path() -> PathBuf {
    let base = match std::env::var("LOCALAPPDATA") {
        Ok(local) if !local.trim().is_empty() => PathBuf::from(local).join("Aira").join("rust"),
        _ => match std::env::var("HOME") {
            Ok(home) if !home.trim().is_empty() => PathBuf::from(home).join(".aira").join("rust"),
            _ => PathBuf::from(".aira-rust"),
        },
    };
    base.join("window_state.json")
}

/// Write the state atomically (temp file + rename), creating parent directories.
pub fn save_window_state_to(path: &Path, state: &WindowState) -> Result<(), PlatformError> {
    let state = state.sanitized();
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .map_err(|e| PlatformError::from_io("create_dir_all(window_state)", &e))?;
        }
    }
    let json = window_state_to_json(&state);
    let mut tmp_os = path.as_os_str().to_os_string();
    tmp_os.push(".tmp");
    let tmp = PathBuf::from(tmp_os);
    std::fs::write(&tmp, json.as_bytes())
        .map_err(|e| PlatformError::from_io("write(window_state)", &e))?;
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(PlatformError::from_io("rename(window_state)", &e));
    }
    Ok(())
}

/// Save to the default app-data path.
pub fn save_window_state(state: &WindowState) -> Result<(), PlatformError> {
    save_window_state_to(&window_state_path(), state)
}

/// Read a state file. Missing or corrupt files yield `Ok(None)` (defaults are used instead).
pub fn load_window_state_from(path: &Path) -> Result<Option<WindowState>, PlatformError> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(window_state_from_json(&text)
            .ok()
            .map(|state| state.sanitized())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(PlatformError::from_io("read(window_state)", &e)),
    }
}

/// Load the saved state from the default path, if present and valid.
pub fn load_window_state() -> Option<WindowState> {
    load_window_state_from(&window_state_path()).ok().flatten()
}

/// Reset a saved position that is no longer on any connected screen (old `isWindowRectOnScreen`).
pub fn restore_window_state_on_display(state: &WindowState) -> WindowState {
    let mut out = state.sanitized();
    if out.has_saved_position()
        && !is_window_rect_visible_on_screen(out.x, out.y, out.width, out.height)
    {
        out.x = -1;
        out.y = -1;
    }
    out
}

/// Load and validate the state ready for window creation (defaults if nothing saved).
pub fn restore_window_state() -> WindowState {
    let state = load_window_state().unwrap_or_default();
    restore_window_state_on_display(&state)
}

// The island is anchored to the primary display. Check client bounds so a
// maximized window with non-client chrome does not count as fullscreen.
#[cfg(any(windows, test))]
fn covers_primary(x: i32, y: i32, w: i32, h: i32, screen_w: i32, screen_h: i32) -> bool {
    screen_w > 0 && screen_h > 0 && x <= 0 && y <= 0
        && x.saturating_add(w) >= screen_w && y.saturating_add(h) >= screen_h
}

#[cfg(windows)]
pub fn fullscreen_on_island_display() -> bool {
    // All buffers below are stack-owned and valid for each synchronous Win32 call.
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.is_null() || IsWindowVisible(hwnd) == 0 || IsIconic(hwnd) != 0 {
            return false;
        }
        let mut class = [0u16; 64];
        let n = GetClassNameW(hwnd, class.as_mut_ptr(), class.len() as i32);
        if n <= 0 || ["Progman", "WorkerW", "Shell_TrayWnd", "Shell_SecondaryTrayWnd"]
            .iter().any(|name| name.encode_utf16().eq(class[..n as usize].iter().copied()))
        {
            return false;
        }
        let mut bounds = Rect { left: 0, top: 0, right: 0, bottom: 0 };
        let mut origin = Point { x: 0, y: 0 };
        GetClientRect(hwnd, &mut bounds) != 0 && ClientToScreen(hwnd, &mut origin) != 0
            && covers_primary(origin.x, origin.y, bounds.right, bounds.bottom,
                GetSystemMetrics(0), GetSystemMetrics(1))
    }
}

#[cfg(not(windows))]
pub fn fullscreen_on_island_display() -> bool { false }

#[test]
fn island_detects_fullscreen_only_on_its_own_display() {
    assert!(covers_primary(0, 0, 1920, 1080, 1920, 1080));
    assert!(!covers_primary(0, 30, 1920, 1050, 1920, 1080));
    assert!(!covers_primary(1920, 0, 2560, 1440, 1920, 1080));
    assert!(!covers_primary(-1920, 0, 1920, 1080, 1920, 1080));
}

/// Width of the primary monitor in physical pixels (used to center the Dynamic Island).
#[cfg(windows)]
pub fn primary_monitor_width() -> i32 {
    unsafe { GetSystemMetrics(0) }
}

#[cfg(not(windows))]
pub fn primary_monitor_width() -> i32 {
    1920
}

/// Apply frameless floating-window chrome to the Slint Dynamic Island window and place it at
/// `(x, y)` with physical size `(width, height)`: tool window (no taskbar button), never activated,
/// always on top, Windows 11 rounded corners.
#[cfg(windows)]
pub fn configure_island_window(title: &str, x: i32, y: i32, width: i32, height: i32) -> bool {
    const GWL_EXSTYLE: i32 = -20;
    const WS_EX_TOOLWINDOW: isize = 0x0000_0080;
    const WS_EX_TOPMOST: isize = 0x0000_0008;
    const WS_EX_NOACTIVATE: isize = 0x0800_0000;
    const WS_EX_APPWINDOW: isize = 0x0004_0000;
    const SWP_NOACTIVATE: u32 = 0x0010;
    const SWP_SHOWWINDOW: u32 = 0x0040;
    const DWMWA_WINDOW_CORNER_PREFERENCE: u32 = 33;
    const DWMWCP_ROUND: u32 = 2;
    let name = wide(title);
    let hwnd = unsafe { FindWindowW(std::ptr::null(), name.as_ptr()) };
    if hwnd.is_null() {
        return false;
    }
    unsafe {
        let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        let ex = (ex | WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE) & !WS_EX_APPWINDOW;
        SetWindowLongPtrW(hwnd, GWL_EXSTYLE, ex);
        let pref: u32 = 1;
        let _ = dwm_set_window_attribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            (&pref as *const u32).cast(),
            std::mem::size_of::<u32>() as u32,
        );
        let topmost = (-1isize) as WinHwnd;
        SetWindowPos(
            hwnd,
            topmost,
            x,
            y,
            width,
            height,
            SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );
    }
    true
}

#[cfg(not(windows))]
pub fn configure_island_window(_title: &str, _x: i32, _y: i32, _width: i32, _height: i32) -> bool {
    false
}

/// Window title of the custom Slint tray popup (must match `TrayPopupWindow.title` in app.slint).
pub const TRAY_POPUP_TITLE: &str = "Aira Tray Menu";

/// Pure placement helper for the custom tray popup: anchor the popup's left edge near the
/// cursor/tray icon so it opens toward the RIGHT, above the cursor when there is room (Windows
/// notification area sits at the bottom of the screen), and clamp to the monitor work area so it
/// never leaves the right/bottom edge. `cursor` and `size` are screen pixels; `work` is
/// `(left, top, right, bottom)`.
pub fn tray_popup_position(
    cursor: (i32, i32),
    size: (i32, i32),
    work: (i32, i32, i32, i32),
) -> (i32, i32) {
    const MARGIN: i32 = 8;
    const ANCHOR_OFFSET: i32 = 16;
    let (wl, wt, wr, wb) = work;
    let max_x = (wr - size.0 - MARGIN).max(wl + MARGIN);
    let max_y = (wb - size.1 - MARGIN).max(wt + MARGIN);
    // Left edge near the cursor (slightly overlapping the icon), extending to the right.
    // Near the right edge of the work area the clamp keeps the whole popup on screen.
    let x = (cursor.0 - ANCHOR_OFFSET).clamp(wl + MARGIN, max_x);
    let mut y = cursor.1 - size.1 - MARGIN;
    // If the cursor is near the top (e.g. a vertical taskbar on the left), open below it instead.
    if y < wt + MARGIN {
        y = cursor.1 + ANCHOR_OFFSET;
    }
    let y = y.clamp(wt + MARGIN, max_y);
    (x, y)
}

/// Logical width of the custom Slint tray popup (`TrayPopupWindow.width` in app.slint).
pub const TRAY_POPUP_LOGICAL_WIDTH: f32 = 248.0;

/// Logical height of the custom Slint tray popup. Mirrors `TrayPopupWindow.menu-height`:
/// 311 px base menu + 43 px for the "Open Aira" row when the main window is hidden
/// + 67 px for the active-track header (58 px row + 9 px divider) when a track is loaded.
pub fn tray_popup_logical_height(window_visible: bool, has_track: bool) -> f32 {
    let mut height = 311.0;
    if !window_visible {
        height += 43.0;
    }
    if has_track {
        height += 67.0;
    }
    height
}

/// Work area of the primary monitor in physical pixels `(left, top, right, bottom)`.
#[cfg(windows)]
pub fn primary_work_area() -> (i32, i32, i32, i32) {
    const SPI_GETWORKAREA: u32 = 0x0030;
    let mut rect = Rect {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    let ok =
        unsafe { SystemParametersInfoW(SPI_GETWORKAREA, 0, (&mut rect as *mut Rect).cast(), 0) };
    if ok != 0 && rect.right > rect.left && rect.bottom > rect.top {
        (rect.left, rect.top, rect.right, rect.bottom)
    } else {
        (0, 0, unsafe { GetSystemMetrics(0) }, unsafe {
            GetSystemMetrics(1)
        })
    }
}

#[cfg(not(windows))]
pub fn primary_work_area() -> (i32, i32, i32, i32) {
    (0, 0, 1920, 1080)
}

/// Compute the tray popup position in physical pixels for the current cursor/work area.
pub fn tray_popup_position_at_cursor(cursor: (i32, i32), size: (i32, i32)) -> (i32, i32) {
    tray_popup_position(cursor, size, primary_work_area())
}

/// Configure the Slint tray popup as a tool window (no taskbar entry), always-on-top, at the
/// requested position. Called after the Slint window is shown so the HWND exists.
#[cfg(windows)]
pub fn configure_tray_popup_window(title: &str, x: i32, y: i32, width: i32, height: i32) -> bool {
    const GWL_EXSTYLE: i32 = -20;
    const WS_EX_TOOLWINDOW: isize = 0x0000_0080;
    const WS_EX_TOPMOST: isize = 0x0000_0008;
    const WS_EX_APPWINDOW: isize = 0x0004_0000;
    const SWP_NOACTIVATE: u32 = 0x0010;
    const SWP_SHOWWINDOW: u32 = 0x0040;
    const DWMWA_WINDOW_CORNER_PREFERENCE: u32 = 33;
    const DWMWCP_ROUND: u32 = 2;
    let name = wide(title);
    let hwnd = unsafe { FindWindowW(std::ptr::null(), name.as_ptr()) };
    if hwnd.is_null() {
        return false;
    }
    unsafe {
        let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        let ex = (ex | WS_EX_TOOLWINDOW | WS_EX_TOPMOST) & !WS_EX_APPWINDOW;
        SetWindowLongPtrW(hwnd, GWL_EXSTYLE, ex);
        let pref: u32 = DWMWCP_ROUND;
        let _ = dwm_set_window_attribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            (&pref as *const u32).cast(),
            std::mem::size_of::<u32>() as u32,
        );
        let topmost = (-1isize) as WinHwnd;
        SetWindowPos(
            hwnd,
            topmost,
            x,
            y,
            width,
            height,
            SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );
        SetForegroundWindow(hwnd);
    }
    true
}

#[cfg(not(windows))]
pub fn configure_tray_popup_window(
    _title: &str,
    _x: i32,
    _y: i32,
    _width: i32,
    _height: i32,
) -> bool {
    false
}

/// Whether the given HWND currently owns the foreground (used to dismiss the tray popup when the
/// user clicks elsewhere). Returns `true` on non-Windows so the popup is not auto-dismissed.
#[cfg(windows)]
pub fn is_foreground_window(hwnd: Hwnd) -> bool {
    if hwnd == 0 {
        return false;
    }
    unsafe { GetForegroundWindow() == hwnd as WinHwnd }
}

#[cfg(not(windows))]
pub fn is_foreground_window(_hwnd: Hwnd) -> bool {
    true
}

/// True when the top-level window with `title` currently owns the foreground.
#[cfg(windows)]
pub fn is_window_title_foreground(title: &str) -> bool {
    let name = wide(title);
    let hwnd = unsafe { FindWindowW(std::ptr::null(), name.as_ptr()) };
    if hwnd.is_null() {
        return false;
    }
    unsafe { GetForegroundWindow() == hwnd }
}

#[cfg(not(windows))]
pub fn is_window_title_foreground(_title: &str) -> bool {
    true
}

/// Activate an existing top-level window by title (used by the tray popup to take focus so the
/// outside-click dismissal check works).
#[cfg(windows)]
pub fn focus_window_by_title(title: &str) -> bool {
    let name = wide(title);
    let hwnd = unsafe { FindWindowW(std::ptr::null(), name.as_ptr()) };
    if hwnd.is_null() {
        return false;
    }
    unsafe {
        ShowWindow(hwnd, 5);
        SetWindowPos(
            hwnd,
            (-1isize) as WinHwnd,
            0,
            0,
            0,
            0,
            0x0001 | 0x0002 | 0x0040, // NOSIZE | NOMOVE | SHOWWINDOW
        );
        // A process woken by a shell tray callback may not own the foreground lock.
        // Attach to the current foreground input queue and nudge the Alt key (the
        // documented SetForegroundWindow restriction escape hatch) so keyboard and
        // outside-click dismissal work, while the popup stays visible regardless.
        let fg = GetForegroundWindow();
        let mut fg_pid = 0u32;
        let fg_tid = if !fg.is_null() {
            GetWindowThreadProcessId(fg, &mut fg_pid)
        } else {
            0
        };
        let cur_tid = GetCurrentThreadId();
        let attached =
            fg_tid != 0 && fg_tid != cur_tid && AttachThreadInput(cur_tid, fg_tid, 1) != 0;
        keybd_event(0x12, 0, 0, 0);
        keybd_event(0x12, 0, 2, 0);
        BringWindowToTop(hwnd);
        SetForegroundWindow(hwnd);
        if attached {
            AttachThreadInput(cur_tid, fg_tid, 0);
        }
    }
    true
}

/// True when any mouse button is currently down (used to dismiss a tray popup that could not
/// take foreground because of the Windows foreground lock).
#[cfg(windows)]
pub fn any_mouse_button_down() -> bool {
    unsafe {
        let left = GetAsyncKeyState(0x01) as u16 & 0x8000 != 0;
        let right = GetAsyncKeyState(0x02) as u16 & 0x8000 != 0;
        left || right
    }
}

#[cfg(not(windows))]
pub fn any_mouse_button_down() -> bool {
    false
}

/// True when the cursor is inside the top-level window with `title`.
#[cfg(windows)]
pub fn cursor_over_window_title(title: &str) -> bool {
    let name = wide(title);
    let hwnd = unsafe { FindWindowW(std::ptr::null(), name.as_ptr()) };
    if hwnd.is_null() {
        return false;
    }
    let mut pt = Point { x: 0, y: 0 };
    let mut rect = Rect {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    unsafe {
        GetCursorPos(&mut pt);
        if GetWindowRect(hwnd, &mut rect) == 0 {
            return false;
        }
    }
    pt.x >= rect.left && pt.x < rect.right && pt.y >= rect.top && pt.y < rect.bottom
}

#[cfg(not(windows))]
pub fn cursor_over_window_title(_title: &str) -> bool {
    false
}

#[cfg(not(windows))]
pub fn focus_window_by_title(_title: &str) -> bool {
    false
}

// ---------------------------------------------------------------------------------------------
// Windows implementation: hidden message window
// ---------------------------------------------------------------------------------------------

#[cfg(windows)]
type WindowHandler = Arc<dyn Fn(WindowEvent) + Send + Sync + 'static>;

#[cfg(windows)]
fn window_handlers() -> &'static Mutex<HashMap<Hwnd, WindowHandler>> {
    static HANDLERS: OnceLock<Mutex<HashMap<Hwnd, WindowHandler>>> = OnceLock::new();
    HANDLERS.get_or_init(|| Mutex::new(HashMap::new()))
}

#[cfg(windows)]
pub struct MessageWindow {
    hwnd: Hwnd,
}

#[cfg(windows)]
impl MessageWindow {
    /// Create a hidden top-level window that dispatches hotkey/tray/`WM_COPYDATA` events to
    /// `handler` on the window's message-pump thread. The handler must be fast and must not block
    /// on UI locks; use an `mpsc::Sender` (see [`MessageWindow::with_channel`]) to forward events.
    pub fn new<F>(handler: F) -> Result<Self, PlatformError>
    where
        F: Fn(WindowEvent) + Send + Sync + 'static,
    {
        let handler: WindowHandler = Arc::new(handler);
        Self::create(handler)
    }

    /// Convenience: create the window and receive its events from a channel.
    pub fn with_channel() -> Result<(Self, Receiver<WindowEvent>), PlatformError> {
        let (tx, rx) = mpsc::channel();
        let window = Self::new(move |event| {
            let _ = tx.send(event);
        })?;
        Ok((window, rx))
    }

    fn create(handler: WindowHandler) -> Result<Self, PlatformError> {
        unsafe {
            register_message_class()?;
            let instance = GetModuleHandleW(std::ptr::null());
            if instance.is_null() {
                return Err(PlatformError::last_error("GetModuleHandleW"));
            }
            let class_name = wide(MESSAGE_WINDOW_CLASS);
            let window_title = wide(MESSAGE_WINDOW_TITLE);
            let hwnd = CreateWindowExW(
                0,
                class_name.as_ptr(),
                window_title.as_ptr(),
                WS_OVERLAPPEDWINDOW,
                0,
                0,
                0,
                0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                instance,
                std::ptr::null_mut(),
            );
            if hwnd.is_null() {
                return Err(PlatformError::last_error("CreateWindowExW"));
            }
            let key = hwnd as Hwnd;
            let inserted = match window_handlers().lock() {
                Ok(mut map) => {
                    map.insert(key, handler);
                    true
                }
                Err(_) => false,
            };
            if !inserted {
                DestroyWindow(hwnd);
                return Err(PlatformError::new("window handler registry", 0));
            }
            Ok(Self { hwnd: key })
        }
    }

    pub fn hwnd(&self) -> Hwnd {
        self.hwnd
    }
}

#[cfg(windows)]
impl Drop for MessageWindow {
    fn drop(&mut self) {
        if self.hwnd != 0 {
            unsafe {
                DestroyWindow(self.hwnd as WinHwnd);
            }
            if let Ok(mut map) = window_handlers().lock() {
                map.remove(&self.hwnd);
            }
            self.hwnd = 0;
        }
    }
}

#[cfg(windows)]
unsafe fn register_message_class() -> Result<(), PlatformError> {
    let instance = GetModuleHandleW(std::ptr::null());
    if instance.is_null() {
        return Err(PlatformError::last_error("GetModuleHandleW"));
    }
    let class_name = wide(MESSAGE_WINDOW_CLASS);
    let wc = WndClassExW {
        cb_size: std::mem::size_of::<WndClassExW>() as u32,
        style: CS_HREDRAW | CS_VREDRAW,
        lpfn_wnd_proc: Some(message_window_proc),
        cb_cls_extra: 0,
        cb_wnd_extra: 0,
        h_instance: instance,
        h_icon: std::ptr::null_mut(),
        h_cursor: LoadCursorW(std::ptr::null_mut(), IDC_ARROW as usize as *const u16),
        hbr_background: std::ptr::null_mut(),
        lpsz_menu_name: std::ptr::null(),
        lpsz_class_name: class_name.as_ptr(),
        h_icon_sm: std::ptr::null_mut(),
    };
    SetLastError(0);
    let atom = RegisterClassExW(&wc);
    if atom == 0 {
        let err = GetLastError();
        if err != ERROR_CLASS_ALREADY_EXISTS {
            return Err(PlatformError::new("RegisterClassExW", err));
        }
    }
    Ok(())
}

#[cfg(windows)]
unsafe fn dispatch_window_event(hwnd: WinHwnd, event: WindowEvent) {
    let handler = window_handlers()
        .lock()
        .ok()
        .and_then(|map| map.get(&(hwnd as Hwnd)).cloned());
    if let Some(handler) = handler {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| handler(event)));
    }
}

#[cfg(windows)]
fn mouse_nav_prev_procs() -> &'static Mutex<HashMap<Hwnd, isize>> {
    static PREV: OnceLock<Mutex<HashMap<Hwnd, isize>>> = OnceLock::new();
    PREV.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Intercept Windows browser-style mouse navigation messages on an existing window (the main
/// Slint/winit window): `WM_XBUTTONDOWN` with XBUTTON1/XBUTTON2 and `WM_APPCOMMAND` with
/// `APPCOMMAND_BROWSER_BACKWARD`/`FORWARD`. Winit only maps XBUTTON to a pointer event that
/// Slint has no focused control for, so handling it at the native window proc gives reliable
/// navigation from any hovered widget. Returns `false` when the window could not be subclassed.
/// Enable shell file drag & drop (`WM_DROPFILES`) on the main window. Must be paired with
/// [`install_mouse_navigation_hook`] on the same HWND, whose subclass proc forwards the dropped
/// file paths as [`WindowEvent::FilesDropped`]. Browsers that drop cached image files on Windows
/// (Chrome/Edge/Firefox) go through the same shell path.
#[cfg(windows)]
pub fn enable_file_drop(hwnd: Hwnd) -> bool {
    if hwnd == 0 {
        return false;
    }
    #[link(name = "shell32")]
    extern "system" {
        fn DragAcceptFiles(hwnd: WinHwnd, accept: i32);
    }
    unsafe {
        DragAcceptFiles(hwnd as WinHwnd, 1);
    }
    true
}

#[cfg(not(windows))]
pub fn enable_file_drop(_hwnd: Hwnd) -> bool {
    false
}

#[cfg(windows)]
pub fn install_mouse_navigation_hook<F>(hwnd: Hwnd, handler: F) -> bool
where
    F: Fn(WindowEvent) + Send + Sync + 'static,
{
    if hwnd == 0 {
        return false;
    }
    match window_handlers().lock() {
        Ok(mut map) => {
            map.insert(hwnd, Arc::new(handler));
        }
        Err(_) => return false,
    }
    let Ok(mut prev_map) = mouse_nav_prev_procs().lock() else {
        return false;
    };
    if prev_map.contains_key(&hwnd) {
        return true;
    }
    const GWLP_WNDPROC: i32 = -4;
    unsafe {
        SetLastError(0);
        let prev = SetWindowLongPtrW(
            hwnd as WinHwnd,
            GWLP_WNDPROC,
            main_window_mouse_nav_proc as *const () as usize as isize,
        );
        if prev == 0 && GetLastError() != 0 {
            return false;
        }
        prev_map.insert(hwnd, prev);
    }
    true
}

#[cfg(windows)]
unsafe extern "system" fn main_window_mouse_nav_proc(
    hwnd: WinHwnd,
    msg: u32,
    wparam: usize,
    lparam: isize,
) -> isize {
    if msg == WM_DROPFILES && wparam != 0 {
        if let Some(files) = dropped_files_from_hdrop(wparam as *mut std::ffi::c_void) {
            dispatch_window_event(hwnd, WindowEvent::FilesDropped(files));
        }
        return 0;
    }
    let direction = match msg {
        WM_XBUTTONDOWN => parse_xbutton_navigation(msg, wparam),
        WM_XBUTTONUP => {
            if parse_xbutton_navigation(msg, wparam).is_some() {
                return 1;
            }
            None
        }
        WM_APPCOMMAND => parse_appcommand_navigation(lparam),
        _ => None,
    };
    if let Some(direction) = direction {
        dispatch_window_event(hwnd, WindowEvent::MouseNav(direction));
        return 1;
    }
    let prev = mouse_nav_prev_procs()
        .lock()
        .ok()
        .and_then(|map| map.get(&(hwnd as Hwnd)).copied());
    match prev {
        Some(prev) if prev != 0 => {
            let prev_proc: unsafe extern "system" fn(WinHwnd, u32, usize, isize) -> isize =
                std::mem::transmute(prev);
            prev_proc(hwnd, msg, wparam, lparam)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

/// Read every dropped file path from a shell `HDROP` handle and release it (`DragFinish`).
#[cfg(windows)]
unsafe fn dropped_files_from_hdrop(hdrop: *mut std::ffi::c_void) -> Option<Vec<String>> {
    #[link(name = "shell32")]
    extern "system" {
        fn DragQueryFileW(hdrop: *mut std::ffi::c_void, file: u32, buf: *mut u16, cch: u32) -> u32;
        fn DragFinish(hdrop: *mut std::ffi::c_void);
    }
    if hdrop.is_null() {
        return None;
    }
    let count = DragQueryFileW(hdrop, u32::MAX, std::ptr::null_mut(), 0);
    let mut files = Vec::new();
    for index in 0..count {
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
    DragFinish(hdrop);
    if files.is_empty() {
        None
    } else {
        Some(files)
    }
}

#[cfg(windows)]
unsafe fn copy_data_payload(lparam: isize) -> Option<String> {
    if lparam == 0 {
        return None;
    }
    let cds = &*(lparam as *const CopyDataStruct);
    if cds.dw_data != COPYDATA_MAGIC || cds.cb_data as usize > MAX_COPYDATA_BYTES {
        return None;
    }
    if cds.cb_data == 0 {
        return Some(String::new());
    }
    if cds.lp_data.is_null() {
        return None;
    }
    let bytes = std::slice::from_raw_parts(cds.lp_data as *const u8, cds.cb_data as usize);
    Some(String::from_utf8_lossy(bytes).into_owned())
}

#[cfg(windows)]
unsafe extern "system" fn message_window_proc(
    hwnd: WinHwnd,
    msg: u32,
    wparam: usize,
    lparam: isize,
) -> isize {
    match msg {
        WM_HOTKEY => {
            if let Some(action) = parse_wm_hotkey(wparam) {
                dispatch_window_event(hwnd, WindowEvent::Hotkey(action));
            }
            0
        }
        TRAY_CALLBACK_MESSAGE => {
            let version4 = tray_callback_is_v4(lparam);
            if let Some(callback) = parse_tray_callback(wparam, lparam, version4) {
                dispatch_window_event(hwnd, WindowEvent::Tray(callback));
            }
            0
        }
        WM_COPYDATA => match copy_data_payload(lparam) {
            Some(payload) => {
                dispatch_window_event(hwnd, WindowEvent::CopyData(payload));
                1
            }
            None => 0,
        },
        WM_DESTROY => {
            dispatch_window_event(hwnd, WindowEvent::Destroyed);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

// ---------------------------------------------------------------------------------------------
// Windows implementation: icons + tray icon
// ---------------------------------------------------------------------------------------------

#[cfg(windows)]
pub fn current_module_handle() -> Result<Hinstance, PlatformError> {
    let handle = unsafe { GetModuleHandleW(std::ptr::null()) };
    if handle.is_null() {
        Err(PlatformError::last_error("GetModuleHandleW"))
    } else {
        Ok(handle as Hinstance)
    }
}

/// Main Aira window must behave like an ordinary top-level window: never linger above other
/// applications. Slint/Windows or a helper step could leave `WS_EX_TOPMOST` set, so clear it and
/// re-insert the window below topmost windows. The Dynamic Island and tray popup keep their own
/// always-on-top styling via `configure_island_window` / `configure_tray_popup_window`.
#[cfg(windows)]
pub fn ensure_window_not_topmost(hwnd: Hwnd) {
    const GWL_EXSTYLE: i32 = -20;
    const WS_EX_TOPMOST: isize = 0x0000_0008;
    const HWND_NOTOPMOST: WinHwnd = (-2isize) as WinHwnd;
    const SWP_NOSIZE: u32 = 0x0001;
    const SWP_NOMOVE: u32 = 0x0002;
    const SWP_NOACTIVATE: u32 = 0x0010;
    const SWP_NOOWNERZORDER: u32 = 0x0200;
    if hwnd == 0 {
        return;
    }
    let hwnd = hwnd as WinHwnd;
    unsafe {
        let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        if ex & WS_EX_TOPMOST != 0 {
            // Re-insert below topmost windows without activating or moving the main window.
            SetWindowPos(
                hwnd,
                HWND_NOTOPMOST,
                0,
                0,
                0,
                0,
                SWP_NOSIZE | SWP_NOMOVE | SWP_NOACTIVATE | SWP_NOOWNERZORDER,
            );
            // Some shells can leave the extended style bit behind; clear it explicitly.
            let ex_after = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
            if ex_after & WS_EX_TOPMOST != 0 {
                SetWindowLongPtrW(hwnd, GWL_EXSTYLE, ex_after & !WS_EX_TOPMOST);
            }
        }
    }
}

#[cfg(not(windows))]
pub fn ensure_window_not_topmost(_hwnd: Hwnd) {}

/// Restore a main window from minimized/hidden state and bring it to the foreground, matching
/// old DesktopApp's restoreWindow + focus effect (`deiconify`, `toFront`, `requestFocus`).
#[cfg(windows)]
pub fn restore_and_focus_window(hwnd: Hwnd) {
    if hwnd == 0 {
        return;
    }
    let hwnd = hwnd as WinHwnd;
    ensure_window_not_topmost(hwnd as Hwnd);
    unsafe {
        if IsIconic(hwnd) != 0 {
            ShowWindow(hwnd, 9); // SW_RESTORE
        } else {
            ShowWindow(hwnd, 5); // SW_SHOW
        }
        BringWindowToTop(hwnd);
        SetForegroundWindow(hwnd);
    }
}

#[cfg(not(windows))]
pub fn restore_and_focus_window(_hwnd: Hwnd) {}

/// Force the main window out of / back into the taskbar and screen (used by tray left-click
/// and close-to-tray so hiding is immediate even if the UI toolkit's visibility flag lags).
#[cfg(windows)]
pub fn set_native_window_visible(hwnd: Hwnd, visible: bool) {
    if hwnd == 0 {
        return;
    }
    unsafe {
        if visible {
            ShowWindow(hwnd as WinHwnd, 5); // SW_SHOW
        } else {
            ShowWindow(hwnd as WinHwnd, 0); // SW_HIDE
        }
    }
}

#[cfg(not(windows))]
pub fn set_native_window_visible(_hwnd: Hwnd, _visible: bool) {}

/// Current Win32 visibility (`IsWindowVisible`) for the main window.
#[cfg(windows)]
pub fn is_native_window_visible(hwnd: Hwnd) -> bool {
    if hwnd == 0 {
        return false;
    }
    unsafe { IsWindowVisible(hwnd as WinHwnd) != 0 }
}

#[cfg(not(windows))]
pub fn is_native_window_visible(_hwnd: Hwnd) -> bool {
    false
}

/// Load the Aira application icon (old `circle_app_icon.ico`) from embedded ICO bytes, choosing
/// the 32x32 entry for the notification-area tray.
#[cfg(windows)]
pub fn load_app_icon(ico: &[u8]) -> Result<Hicon, PlatformError> {
    if ico.len() < 6
        || u16::from_le_bytes([ico[0], ico[1]]) != 0
        || u16::from_le_bytes([ico[2], ico[3]]) != 1
    {
        return Err(PlatformError::new("load_app_icon(header)", 0));
    }
    let count = u16::from_le_bytes([ico[4], ico[5]]) as usize;
    let table_end = 6usize.saturating_add(count.saturating_mul(16));
    if count == 0 || table_end > ico.len() {
        return Err(PlatformError::new("load_app_icon(table)", 0));
    }
    let mut chosen: Option<(usize, usize, usize, i32, i32)> = None;
    for i in 0..count {
        let off = 6 + i * 16;
        let width = if ico[off] == 0 {
            256
        } else {
            ico[off] as usize
        };
        let height = if ico[off + 1] == 0 {
            256
        } else {
            ico[off + 1] as usize
        };
        let bytes =
            u32::from_le_bytes([ico[off + 8], ico[off + 9], ico[off + 10], ico[off + 11]]) as usize;
        let image_off =
            u32::from_le_bytes([ico[off + 12], ico[off + 13], ico[off + 14], ico[off + 15]])
                as usize;
        if image_off
            .checked_add(bytes)
            .map(|end| end <= ico.len())
            .unwrap_or(false)
        {
            let entry = (image_off, bytes, width, width as i32, height as i32);
            if chosen.is_none() || (width == 32 && height == 32) {
                chosen = Some(entry);
                if width == 32 && height == 32 {
                    break;
                }
            }
        }
    }
    let Some((offset, length, _w, cx, cy)) = chosen else {
        return Err(PlatformError::new("load_app_icon(entries)", 0));
    };
    let handle = unsafe {
        CreateIconFromResourceEx(
            ico[offset..offset + length].as_ptr(),
            length as u32,
            1,
            0x0003_0000,
            cx,
            cy,
            0,
        )
    };
    if handle.is_null() {
        Err(PlatformError::last_error("CreateIconFromResourceEx"))
    } else {
        Ok(handle as Hicon)
    }
}

#[cfg(not(windows))]
pub fn load_app_icon(_ico: &[u8]) -> Result<Hicon, PlatformError> {
    Err(PlatformError::unsupported("load_app_icon"))
}

#[cfg(windows)]
pub fn load_default_app_icon() -> Result<Hicon, PlatformError> {
    let icon = unsafe { LoadIconW(std::ptr::null_mut(), IDI_APPLICATION as usize as *const u16) };
    if icon.is_null() {
        Err(PlatformError::last_error("LoadIconW"))
    } else {
        Ok(icon as Hicon)
    }
}

/// Load an `RT_GROUP_ICON` from `instance` (small-icon size). Owned: free with [`destroy_icon`].
#[cfg(windows)]
pub fn load_icon_from_resource(
    instance: Hinstance,
    resource_id: u16,
) -> Result<Hicon, PlatformError> {
    if resource_id == 0 {
        return Err(PlatformError::new("load_icon_from_resource", 0));
    }
    let cx = unsafe { GetSystemMetrics(SM_CXSMICON) };
    let cy = unsafe { GetSystemMetrics(SM_CYSMICON) };
    let handle = unsafe {
        LoadImageW(
            instance as WinHinstance,
            resource_id as usize as *const u16,
            IMAGE_ICON,
            if cx > 0 { cx } else { 16 },
            if cy > 0 { cy } else { 16 },
            LR_DEFAULTCOLOR,
        )
    };
    if handle.is_null() {
        Err(PlatformError::last_error("LoadImageW(resource)"))
    } else {
        Ok(handle as Hicon)
    }
}

/// Apply the executable's embedded `RT_GROUP_ICON` (id 1) to the main window as both the
/// large and small icon. Windows uses these for the taskbar, Alt+Tab and the window header;
/// without them a newly shown Slint window (and the media flyout fallback) shows a generic icon.
#[cfg(windows)]
pub fn apply_window_icon(hwnd: Hwnd, resource_id: u16) {
    const WM_SETICON: u32 = 0x0080;
    const ICON_SMALL: usize = 0;
    const ICON_BIG: usize = 1;
    const SM_CXICON: i32 = 11;
    const SM_CYICON: i32 = 12;
    #[link(name = "user32")]
    extern "system" {
        fn SendMessageW(hwnd: WinHwnd, msg: u32, wparam: usize, lparam: isize) -> isize;
    }
    if hwnd == 0 || resource_id == 0 {
        return;
    }
    let instance = unsafe { GetModuleHandleW(std::ptr::null()) };
    for (which, cx_metric, cy_metric, fallback) in [
        (ICON_BIG, SM_CXICON, SM_CYICON, 32),
        (ICON_SMALL, SM_CXSMICON, SM_CYSMICON, 16),
    ] {
        let cx = unsafe { GetSystemMetrics(cx_metric) };
        let cy = unsafe { GetSystemMetrics(cy_metric) };
        let handle = unsafe {
            LoadImageW(
                instance,
                resource_id as usize as *const u16,
                IMAGE_ICON,
                if cx > 0 { cx } else { fallback },
                if cy > 0 { cy } else { fallback },
                LR_DEFAULTCOLOR,
            )
        };
        if !handle.is_null() {
            unsafe {
                SendMessageW(hwnd as WinHwnd, WM_SETICON, which, handle as isize);
            }
        }
    }
}

#[cfg(not(windows))]
pub fn apply_window_icon(_hwnd: Hwnd, _resource_id: u16) {}

/// Load an `.ico`/image file as an icon of `size` px. Owned: free with [`destroy_icon`].
#[cfg(windows)]
pub fn load_icon_from_file(path: &Path, size: i32) -> Result<Hicon, PlatformError> {
    let path_wide = wide(&path.to_string_lossy());
    let side = if size > 0 { size } else { 16 };
    let handle = unsafe {
        LoadImageW(
            std::ptr::null_mut(),
            path_wide.as_ptr(),
            IMAGE_ICON,
            side,
            side,
            LR_LOADFROMFILE | LR_DEFAULTCOLOR,
        )
    };
    if handle.is_null() {
        Err(PlatformError::last_error("LoadImageW(file)"))
    } else {
        Ok(handle as Hicon)
    }
}

#[cfg(windows)]
pub fn destroy_icon(icon: Hicon) {
    if icon != 0 {
        unsafe {
            DestroyIcon(icon as WinHicon);
        }
    }
}

/// Screen-space cursor position (for legacy tray callbacks that do not carry coordinates).
#[cfg(windows)]
pub fn cursor_position() -> Option<(i32, i32)> {
    let mut pt = Point { x: 0, y: 0 };
    let ok = unsafe { GetCursorPos(&mut pt) };
    if ok != 0 {
        Some((pt.x, pt.y))
    } else {
        None
    }
}

#[cfg(windows)]
pub struct TrayIcon {
    owner: Hwnd,
    icon_id: u32,
    icon: Hicon,
    owns_icon: bool,
    tooltip: String,
    added: bool,
    visible: bool,
    version4: bool,
}

#[cfg(windows)]
impl TrayIcon {
    /// Add a tray icon using the shared stock application icon.
    pub fn new(owner: Hwnd, icon_id: u32, tooltip: &str) -> Result<Self, PlatformError> {
        let icon = load_default_app_icon()?;
        Self::with_icon(owner, icon_id, tooltip, icon, false)
    }

    /// Add a tray icon with a caller-supplied `HICON`. `owns_icon` makes the tray destroy the
    /// icon on replacement/drop (`load_icon_from_resource`/`load_icon_from_file` icons are owned).
    pub fn with_icon(
        owner: Hwnd,
        icon_id: u32,
        tooltip: &str,
        icon: Hicon,
        owns_icon: bool,
    ) -> Result<Self, PlatformError> {
        if owner == 0 {
            return Err(PlatformError::new("TrayIcon::with_icon(owner hwnd)", 0));
        }
        if icon == 0 {
            return Err(PlatformError::new("TrayIcon::with_icon(icon)", 0));
        }
        let mut tray = Self {
            owner,
            icon_id,
            icon,
            owns_icon: false,
            tooltip: tooltip.to_string(),
            added: false,
            visible: true,
            version4: false,
        };
        tray.add()?;
        tray.owns_icon = owns_icon;
        Ok(tray)
    }

    pub fn owner(&self) -> Hwnd {
        self.owner
    }

    pub fn icon_id(&self) -> u32 {
        self.icon_id
    }

    pub fn is_added(&self) -> bool {
        self.added
    }

    pub fn is_version4(&self) -> bool {
        self.version4
    }

    pub fn is_visible(&self) -> bool {
        self.visible
    }

    fn base_data(&self, flags: u32) -> NotifyIconDataW {
        let mut nid: NotifyIconDataW = unsafe { std::mem::zeroed() };
        nid.cb_size = std::mem::size_of::<NotifyIconDataW>() as u32;
        nid.hwnd = self.owner as WinHwnd;
        nid.u_id = self.icon_id;
        nid.u_flags = flags;
        nid.u_callback_message = TRAY_CALLBACK_MESSAGE;
        nid.h_icon = self.icon as WinHicon;
        copy_utf16_truncated(&mut nid.sz_tip, &self.tooltip);
        nid
    }

    fn add(&mut self) -> Result<(), PlatformError> {
        let nid = self.base_data(NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP);
        let ok = unsafe { Shell_NotifyIconW(NIM_ADD, &nid) };
        if ok == 0 {
            return Err(PlatformError::last_error("Shell_NotifyIconW(NIM_ADD)"));
        }
        self.added = true;
        let mut version = self.base_data(0);
        version.u_version = NOTIFYICON_VERSION_4;
        let ok = unsafe { Shell_NotifyIconW(NIM_SETVERSION, &version) };
        self.version4 = ok != 0;
        Ok(())
    }

    fn modify(&self, flags: u32) -> Result<(), PlatformError> {
        if !self.added {
            return Err(PlatformError::new(
                "Shell_NotifyIconW(NIM_MODIFY): not added",
                0,
            ));
        }
        let nid = self.base_data(flags);
        let ok = unsafe { Shell_NotifyIconW(NIM_MODIFY, &nid) };
        if ok == 0 {
            Err(PlatformError::last_error("Shell_NotifyIconW(NIM_MODIFY)"))
        } else {
            Ok(())
        }
    }

    pub fn set_tooltip(&mut self, tooltip: &str) -> Result<(), PlatformError> {
        let previous = std::mem::replace(&mut self.tooltip, tooltip.to_string());
        match self.modify(NIF_TIP | NIF_SHOWTIP) {
            Ok(()) => Ok(()),
            Err(err) => {
                self.tooltip = previous;
                Err(err)
            }
        }
    }

    pub fn set_icon(&mut self, icon: Hicon, owns_icon: bool) -> Result<(), PlatformError> {
        if icon == 0 {
            return Err(PlatformError::new("TrayIcon::set_icon", 0));
        }
        let old_icon = self.icon;
        let old_owns = self.owns_icon;
        self.icon = icon;
        self.owns_icon = owns_icon;
        match self.modify(NIF_ICON) {
            Ok(()) => {
                if old_owns && old_icon != 0 && old_icon != icon {
                    destroy_icon(old_icon);
                }
                Ok(())
            }
            Err(err) => {
                self.icon = old_icon;
                self.owns_icon = old_owns;
                Err(err)
            }
        }
    }

    pub fn set_visible(&mut self, visible: bool) -> Result<(), PlatformError> {
        if !self.added {
            return Err(PlatformError::new(
                "Shell_NotifyIconW(NIM_MODIFY state): not added",
                0,
            ));
        }
        let mut nid = self.base_data(NIF_STATE);
        nid.dw_state = if visible { 0 } else { NIS_HIDDEN };
        nid.dw_state_mask = NIS_HIDDEN;
        let ok = unsafe { Shell_NotifyIconW(NIM_MODIFY, &nid) };
        if ok == 0 {
            Err(PlatformError::last_error(
                "Shell_NotifyIconW(NIM_MODIFY state)",
            ))
        } else {
            self.visible = visible;
            Ok(())
        }
    }

    /// Show a balloon notification (`flags` = [`NIIF_NONE`], [`NIIF_INFO`], [`NIIF_WARNING`],
    /// [`NIIF_ERROR`]).
    pub fn show_balloon(
        &mut self,
        title: &str,
        body: &str,
        flags: u32,
    ) -> Result<(), PlatformError> {
        if !self.added {
            return Err(PlatformError::new(
                "Shell_NotifyIconW(NIM_MODIFY info): not added",
                0,
            ));
        }
        let mut nid = self.base_data(NIF_INFO);
        copy_utf16_truncated(&mut nid.sz_info_title, title);
        copy_utf16_truncated(&mut nid.sz_info, body);
        nid.dw_info_flags = flags;
        let ok = unsafe { Shell_NotifyIconW(NIM_MODIFY, &nid) };
        if ok == 0 {
            Err(PlatformError::last_error(
                "Shell_NotifyIconW(NIM_MODIFY info)",
            ))
        } else {
            Ok(())
        }
    }

    /// Remove the icon from the notification area (idempotent).
    pub fn remove(&mut self) -> Result<(), PlatformError> {
        if !self.added {
            return Ok(());
        }
        let mut nid: NotifyIconDataW = unsafe { std::mem::zeroed() };
        nid.cb_size = std::mem::size_of::<NotifyIconDataW>() as u32;
        nid.hwnd = self.owner as WinHwnd;
        nid.u_id = self.icon_id;
        let ok = unsafe { Shell_NotifyIconW(NIM_DELETE, &nid) };
        self.added = false;
        if ok == 0 {
            Err(PlatformError::last_error("Shell_NotifyIconW(NIM_DELETE)"))
        } else {
            Ok(())
        }
    }

    /// Show the right-click popup menu at screen coordinates `(x, y)` and return the chosen
    /// action, or `None` if dismissed. Menu order mirrors the old Aira tray: Open app (only when
    /// hidden), Play/Pause, Previous, Next, Like, Shuffle, Repeat, mini-player toggle, Quit.
    pub fn show_menu(
        &self,
        x: i32,
        y: i32,
        state: &TrayMenuState,
        labels: &TrayMenuLabels,
    ) -> Option<TrayMenuAction> {
        if self.owner == 0 {
            return None;
        }
        unsafe {
            let menu = CreatePopupMenu();
            if menu.is_null() {
                return None;
            }
            let mut icon_bitmaps: Vec<WinHandle> = Vec::new();
            if !state.window_visible {
                append_menu_item(menu, TrayMenuAction::OpenApp, &labels.open_app, MF_STRING);
                attach_tray_icon(
                    menu,
                    TrayMenuAction::OpenApp,
                    state.is_playing,
                    &mut icon_bitmaps,
                );
                AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
            }
            append_menu_item(
                menu,
                TrayMenuAction::PlayPause,
                if state.is_playing {
                    &labels.pause
                } else {
                    &labels.play
                },
                MF_STRING,
            );
            append_menu_item(
                menu,
                TrayMenuAction::Previous,
                &labels.previous,
                if state.previous_enabled {
                    MF_STRING
                } else {
                    MF_STRING | MF_GRAYED
                },
            );
            append_menu_item(
                menu,
                TrayMenuAction::Next,
                &labels.next,
                if state.next_enabled {
                    MF_STRING
                } else {
                    MF_STRING | MF_GRAYED
                },
            );
            append_menu_item(
                menu,
                TrayMenuAction::Like,
                if state.liked {
                    &labels.unlike
                } else {
                    &labels.like
                },
                if state.liked {
                    MF_STRING | MF_CHECKED
                } else {
                    MF_STRING
                },
            );
            append_menu_item(menu, TrayMenuAction::Shuffle, &labels.shuffle, MF_STRING);
            append_menu_item(menu, TrayMenuAction::Repeat, &labels.repeat, MF_STRING);
            for a in [
                TrayMenuAction::PlayPause,
                TrayMenuAction::Previous,
                TrayMenuAction::Next,
                TrayMenuAction::Like,
                TrayMenuAction::Shuffle,
                TrayMenuAction::Repeat,
            ] {
                attach_tray_icon(menu, a, state.is_playing, &mut icon_bitmaps);
            }
            AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
            append_menu_item(
                menu,
                TrayMenuAction::ToggleMiniPlayer,
                if state.mini_player_open {
                    &labels.close_mini_player
                } else {
                    &labels.open_mini_player
                },
                MF_STRING,
            );
            AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
            append_menu_item(menu, TrayMenuAction::Quit, &labels.quit, MF_STRING);
            for a in [TrayMenuAction::ToggleMiniPlayer, TrayMenuAction::Quit] {
                attach_tray_icon(menu, a, state.is_playing, &mut icon_bitmaps);
            }

            let owner = self.owner as WinHwnd;
            SetForegroundWindow(owner);
            let command = TrackPopupMenuEx(
                menu,
                TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_NONOTIFY,
                x,
                y,
                owner,
                std::ptr::null(),
            );
            PostMessageW(owner, WM_NULL, 0, 0);
            DestroyMenu(menu);
            for bmp in icon_bitmaps {
                DeleteObject(bmp);
            }
            if command <= 0 {
                None
            } else {
                TrayMenuAction::from_command_id(command as u32)
            }
        }
    }
}

#[cfg(windows)]
fn tray_action_bitmap(action: TrayMenuAction, playing: bool) -> WinHandle {
    // 16x16 monochrome (1 bpp) menu glyph; row-major, two bytes per row.
    let mut bits = [0u8; 32];
    let set = |bits: &mut [u8; 32], x: i32, y: i32| {
        if (0..16).contains(&x) && (0..16).contains(&y) {
            let idx = (y as usize) * 2 + (x as usize) / 8;
            bits[idx] |= 0x80 >> ((x as usize) % 8);
        }
    };
    let line = |bits: &mut [u8; 32], x0: i32, y0: i32, x1: i32, y1: i32| {
        let dx = (x1 - x0).abs();
        let dy = -(y1 - y0).abs();
        let sx = if x0 < x1 { 1 } else { -1 };
        let sy = if y0 < y1 { 1 } else { -1 };
        let mut err = dx + dy;
        let mut x = x0;
        let mut y = y0;
        loop {
            set(bits, x, y);
            if x == x1 && y == y1 {
                break;
            }
            let e2 = 2 * err;
            if e2 >= dy {
                err += dy;
                x += sx;
            }
            if e2 <= dx {
                err += dx;
                y += sy;
            }
        }
    };
    match action {
        TrayMenuAction::OpenApp => {
            for x in 2..14 {
                set(&mut bits, x, 2);
                set(&mut bits, x, 13);
            }
            for y in 2..14 {
                set(&mut bits, 2, y);
                set(&mut bits, 13, y);
            }
            for x in 5..11 {
                set(&mut bits, x, 6);
            }
            for y in 8..12 {
                set(&mut bits, 5, y);
                set(&mut bits, 10, y);
            }
        }
        TrayMenuAction::Quit => {
            line(&mut bits, 3, 3, 12, 12);
            line(&mut bits, 12, 3, 3, 12);
            line(&mut bits, 4, 3, 13, 12);
            line(&mut bits, 11, 3, 2, 12);
        }
        TrayMenuAction::PlayPause if playing => {
            for y in 3..13 {
                for x in [4, 5, 6, 9, 10, 11] {
                    set(&mut bits, x, y);
                }
            }
        }
        TrayMenuAction::PlayPause => {
            for y in 3..13 {
                let w = ((y - 3).min(12 - y) / 2) + 1;
                for x in 5..(5 + w + 2) {
                    set(&mut bits, x, y);
                }
            }
            line(&mut bits, 5, 3, 11, 8);
            line(&mut bits, 11, 8, 5, 12);
        }
        TrayMenuAction::Previous => {
            for y in 3..13 {
                for x in [3, 4, 5] {
                    set(&mut bits, x, y);
                }
            }
            for y in 3..13 {
                let w = ((y - 3).min(12 - y) / 2) + 1;
                for x in (12 - w)..13 {
                    set(&mut bits, x, y);
                }
            }
        }
        TrayMenuAction::Next => {
            for y in 3..13 {
                for x in [10, 11, 12] {
                    set(&mut bits, x, y);
                }
            }
            for y in 3..13 {
                let w = ((y - 3).min(12 - y) / 2) + 1;
                for x in 3..(3 + w + 2) {
                    set(&mut bits, x, y);
                }
            }
        }
        TrayMenuAction::Like => {
            let rows: [&[u8]; 16] = [
                b"................",
                b"................",
                b"..####...####...",
                b".######.######..",
                b"################",
                b"################",
                b"################",
                b".##############.",
                b"..############..",
                b"...##########...",
                b"....########....",
                b".....######.....",
                b"......####......",
                b".......##.......",
                b"................",
                b"................",
            ];
            for (y, row) in rows.iter().enumerate() {
                for (x, c) in row.iter().enumerate() {
                    if *c == b'#' {
                        set(&mut bits, x as i32, y as i32);
                    }
                }
            }
        }
        TrayMenuAction::Shuffle => {
            line(&mut bits, 2, 4, 12, 11);
            line(&mut bits, 2, 11, 12, 4);
            line(&mut bits, 10, 3, 13, 4);
            line(&mut bits, 10, 12, 13, 11);
        }
        TrayMenuAction::Repeat => {
            line(&mut bits, 3, 5, 12, 5);
            line(&mut bits, 12, 5, 10, 3);
            line(&mut bits, 12, 5, 10, 7);
            line(&mut bits, 13, 10, 4, 10);
            line(&mut bits, 4, 10, 6, 8);
            line(&mut bits, 4, 10, 6, 12);
        }
        TrayMenuAction::ToggleMiniPlayer => {
            for x in 2..14 {
                set(&mut bits, x, 4);
                set(&mut bits, x, 11);
            }
            for y in 4..12 {
                set(&mut bits, 2, y);
                set(&mut bits, 13, y);
            }
            for x in 5..11 {
                set(&mut bits, x, 8);
            }
        }
    }
    unsafe { CreateBitmap(16, 16, 1, 1, bits.as_ptr() as *const std::ffi::c_void) }
}

#[cfg(windows)]
unsafe fn attach_tray_icon(
    menu: WinHmenu,
    action: TrayMenuAction,
    playing: bool,
    cleanup: &mut Vec<WinHandle>,
) {
    const MF_BYCOMMAND: u32 = 0x0000_0000;
    let bmp = tray_action_bitmap(action, playing);
    if !bmp.is_null() {
        SetMenuItemBitmaps(menu, action.command_id(), MF_BYCOMMAND, bmp, bmp);
        cleanup.push(bmp);
    }
}

#[cfg(windows)]
unsafe fn append_menu_item(menu: WinHmenu, action: TrayMenuAction, text: &str, flags: u32) {
    let wide_text = wide(text);
    AppendMenuW(
        menu,
        flags,
        action.command_id() as usize,
        wide_text.as_ptr(),
    );
}

#[cfg(windows)]
impl Drop for TrayIcon {
    fn drop(&mut self) {
        let _ = self.remove();
        if self.owns_icon && self.icon != 0 {
            destroy_icon(self.icon);
            self.icon = 0;
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Windows implementation: global hotkeys + manager
// ---------------------------------------------------------------------------------------------

/// Register a global hotkey on `hwnd`. `id` must be in `1..=0xBFFF`.
#[cfg(windows)]
pub fn register_hotkey(
    hwnd: Hwnd,
    id: i32,
    modifiers: HotkeyModifiers,
    vk: u32,
) -> Result<(), PlatformError> {
    if !(1..=0xBFFF).contains(&id) {
        return Err(PlatformError::new("RegisterHotKey(id out of range)", 0));
    }
    let ok = unsafe { RegisterHotKey(hwnd as WinHwnd, id, modifiers.bits(), vk) };
    if ok == 0 {
        Err(PlatformError::last_error("RegisterHotKey"))
    } else {
        Ok(())
    }
}

#[cfg(windows)]
pub fn unregister_hotkey(hwnd: Hwnd, id: i32) -> Result<(), PlatformError> {
    let ok = unsafe { UnregisterHotKey(hwnd as WinHwnd, id) };
    if ok == 0 {
        Err(PlatformError::last_error("UnregisterHotKey"))
    } else {
        Ok(())
    }
}

#[cfg(windows)]
pub struct HotkeyManager {
    hwnd: Hwnd,
    registered: Vec<i32>,
}

#[cfg(windows)]
impl HotkeyManager {
    pub fn new(hwnd: Hwnd) -> Self {
        Self {
            hwnd,
            registered: Vec::new(),
        }
    }

    pub fn hwnd(&self) -> Hwnd {
        self.hwnd
    }

    pub fn registered_ids(&self) -> &[i32] {
        &self.registered
    }

    /// Register a binding. Registering the same id twice is a no-op.
    pub fn register(&mut self, binding: &HotkeyBinding) -> Result<(), PlatformError> {
        if self.hwnd == 0 {
            return Err(PlatformError::new("RegisterHotKey(owner hwnd)", 0));
        }
        if self.registered.contains(&binding.id) {
            return Ok(());
        }
        register_hotkey(self.hwnd, binding.id, binding.modifiers, binding.vk)?;
        self.registered.push(binding.id);
        Ok(())
    }

    /// Register [`default_hotkey_bindings`], returning one result per action. Combinations already
    /// owned by other apps fail individually without aborting the rest.
    pub fn register_defaults(&mut self) -> Vec<(HotkeyAction, Result<(), PlatformError>)> {
        default_hotkey_bindings()
            .into_iter()
            .map(|binding| {
                let result = self.register(&binding);
                (binding.action, result)
            })
            .collect()
    }

    pub fn unregister(&mut self, id: i32) -> Result<(), PlatformError> {
        let Some(pos) = self.registered.iter().position(|&item| item == id) else {
            return Ok(());
        };
        let result = unregister_hotkey(self.hwnd, id);
        self.registered.remove(pos);
        result
    }

    pub fn unregister_all(&mut self) {
        let ids = std::mem::take(&mut self.registered);
        for id in ids {
            if self.hwnd != 0 {
                let _ = unregister_hotkey(self.hwnd, id);
            }
        }
    }

    pub fn is_registered(&self, action: HotkeyAction) -> bool {
        self.registered.contains(&action.id())
            || (action == HotkeyAction::Fullscreen
                && self.registered.contains(&FULLSCREEN_F11_HOTKEY_ID))
    }
}

#[cfg(windows)]
impl Drop for HotkeyManager {
    fn drop(&mut self) {
        self.unregister_all();
    }
}

// ---------------------------------------------------------------------------------------------
// Windows implementation: single instance + WM_COPYDATA forwarding
// ---------------------------------------------------------------------------------------------

/// Named-mutex single-instance guard. First instance owns `is_first_instance() == true`; a second
/// instance gets `false` and should forward its arguments then exit.
#[cfg(windows)]
pub struct SingleInstanceGuard {
    handle: WinHandle,
    first: bool,
    name: String,
}

#[cfg(windows)]
impl SingleInstanceGuard {
    pub fn acquire_default() -> Result<Self, PlatformError> {
        Self::acquire(DEFAULT_SINGLE_INSTANCE_MUTEX)
    }

    pub fn acquire(name: &str) -> Result<Self, PlatformError> {
        let name_wide = wide(name);
        unsafe {
            SetLastError(0);
            let handle = CreateMutexW(std::ptr::null(), 0, name_wide.as_ptr());
            if handle.is_null() {
                return Err(PlatformError::last_error("CreateMutexW"));
            }
            let already_exists = GetLastError() == ERROR_ALREADY_EXISTS;
            Ok(Self {
                handle,
                first: !already_exists,
                name: name.to_string(),
            })
        }
    }

    pub fn is_first_instance(&self) -> bool {
        self.first
    }

    pub fn name(&self) -> &str {
        &self.name
    }
}

#[cfg(windows)]
impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe {
                CloseHandle(self.handle);
            }
            self.handle = std::ptr::null_mut();
        }
    }
}

/// Find the first instance's hidden [`MessageWindow`].
#[cfg(windows)]
pub fn find_message_window() -> Option<Hwnd> {
    let class_name = wide(MESSAGE_WINDOW_CLASS);
    let hwnd = unsafe { FindWindowW(class_name.as_ptr(), std::ptr::null()) };
    if hwnd.is_null() {
        None
    } else {
        Some(hwnd as Hwnd)
    }
}

/// Send `payload` (UTF-8, e.g. a deep link or command-line tail) to a specific window via
/// `WM_COPYDATA` with a 2 s hang timeout. Returns `true` only if the receiver returned `TRUE`.
#[cfg(windows)]
pub fn forward_payload_to_window(hwnd: Hwnd, payload: &str) -> bool {
    if hwnd == 0 {
        return false;
    }
    let bytes = payload.as_bytes();
    if bytes.len() > MAX_COPYDATA_BYTES {
        return false;
    }
    let cds = CopyDataStruct {
        dw_data: COPYDATA_MAGIC,
        cb_data: bytes.len() as u32,
        lp_data: if bytes.is_empty() {
            std::ptr::null()
        } else {
            bytes.as_ptr() as *const std::ffi::c_void
        },
    };
    let mut result: usize = 0;
    let ok = unsafe {
        SendMessageTimeoutW(
            hwnd as WinHwnd,
            WM_COPYDATA,
            0,
            &cds as *const CopyDataStruct as isize,
            SMTO_ABORTIFHUNG,
            COPYDATA_TIMEOUT_MS,
            &mut result,
        )
    };
    ok != 0 && result != 0
}

/// Find the running first instance and hand it `payload` (empty string restores the window).
#[cfg(windows)]
pub fn forward_to_existing_instance(payload: &str) -> bool {
    match find_message_window() {
        Some(hwnd) => forward_payload_to_window(hwnd, payload),
        None => false,
    }
}

// ---------------------------------------------------------------------------------------------
// Windows implementation: registry helpers + protocol registration + autostart
// ---------------------------------------------------------------------------------------------

#[cfg(windows)]
fn reg_set_string(subkey: &str, value_name: &str, data: &str) -> Result<(), PlatformError> {
    let sub_wide = wide(subkey);
    let value_wide = wide(value_name);
    let data_wide: Vec<u16> = data.encode_utf16().chain(std::iter::once(0)).collect();
    let mut hkey: WinHkey = std::ptr::null_mut();
    let mut disposition: u32 = 0;
    let status = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            sub_wide.as_ptr(),
            0,
            std::ptr::null_mut(),
            0,
            KEY_WRITE,
            std::ptr::null(),
            &mut hkey,
            &mut disposition,
        )
    };
    if status != ERROR_SUCCESS {
        return Err(PlatformError::from_win32("RegCreateKeyExW", status));
    }
    let cb_data = (data_wide.len() * std::mem::size_of::<u16>()) as u32;
    let status = unsafe {
        RegSetValueExW(
            hkey,
            value_wide.as_ptr(),
            0,
            REG_SZ,
            data_wide.as_ptr() as *const u8,
            cb_data,
        )
    };
    unsafe {
        RegCloseKey(hkey);
    }
    if status != ERROR_SUCCESS {
        return Err(PlatformError::from_win32("RegSetValueExW", status));
    }
    Ok(())
}

#[cfg(windows)]
fn reg_get_string(subkey: &str, value_name: &str) -> Result<Option<String>, PlatformError> {
    let sub_wide = wide(subkey);
    let mut hkey: WinHkey = std::ptr::null_mut();
    let status =
        unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, sub_wide.as_ptr(), 0, KEY_READ, &mut hkey) };
    if status == ERROR_FILE_NOT_FOUND {
        return Ok(None);
    }
    if status != ERROR_SUCCESS {
        return Err(PlatformError::from_win32("RegOpenKeyExW", status));
    }
    let value_wide = wide(value_name);
    let mut ty: u32 = 0;
    let mut cb_data: u32 = 0;
    let status = unsafe {
        RegQueryValueExW(
            hkey,
            value_wide.as_ptr(),
            std::ptr::null_mut(),
            &mut ty,
            std::ptr::null_mut(),
            &mut cb_data,
        )
    };
    if status != ERROR_SUCCESS {
        unsafe {
            RegCloseKey(hkey);
        }
        if status == ERROR_FILE_NOT_FOUND {
            return Ok(None);
        }
        return Err(PlatformError::from_win32("RegQueryValueExW(size)", status));
    }
    if cb_data == 0 {
        unsafe {
            RegCloseKey(hkey);
        }
        return Ok(Some(String::new()));
    }
    let mut buffer = vec![0u16; (cb_data as usize + 1) / 2];
    let mut cb_read = cb_data;
    let status = unsafe {
        RegQueryValueExW(
            hkey,
            value_wide.as_ptr(),
            std::ptr::null_mut(),
            &mut ty,
            buffer.as_mut_ptr() as *mut u8,
            &mut cb_read,
        )
    };
    unsafe {
        RegCloseKey(hkey);
    }
    if status != ERROR_SUCCESS {
        return Err(PlatformError::from_win32("RegQueryValueExW(data)", status));
    }
    let units = (cb_read as usize / 2).min(buffer.len());
    let end = buffer[..units]
        .iter()
        .position(|&unit| unit == 0)
        .unwrap_or(units);
    Ok(Some(String::from_utf16_lossy(&buffer[..end])))
}

#[cfg(windows)]
fn reg_delete_value(subkey: &str, value_name: &str) -> Result<bool, PlatformError> {
    let sub_wide = wide(subkey);
    let mut hkey: WinHkey = std::ptr::null_mut();
    let status = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            sub_wide.as_ptr(),
            0,
            KEY_SET_VALUE,
            &mut hkey,
        )
    };
    if status == ERROR_FILE_NOT_FOUND {
        return Ok(false);
    }
    if status != ERROR_SUCCESS {
        return Err(PlatformError::from_win32("RegOpenKeyExW(delete)", status));
    }
    let value_wide = wide(value_name);
    let status = unsafe { RegDeleteValueW(hkey, value_wide.as_ptr()) };
    unsafe {
        RegCloseKey(hkey);
    }
    match status {
        ERROR_SUCCESS => Ok(true),
        ERROR_FILE_NOT_FOUND => Ok(false),
        other => Err(PlatformError::from_win32("RegDeleteValueW", other)),
    }
}

#[cfg(windows)]
fn reg_delete_tree(subkey: &str) -> Result<(), PlatformError> {
    let sub_wide = wide(subkey);
    let status = unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, sub_wide.as_ptr()) };
    match status {
        ERROR_SUCCESS | ERROR_FILE_NOT_FOUND => Ok(()),
        other => Err(PlatformError::from_win32("RegDeleteTreeW", other)),
    }
}

fn protocol_display_name(scheme: &str) -> &str {
    if scheme.eq_ignore_ascii_case(PROTOCOL_SCHEME)
        || scheme.eq_ignore_ascii_case(LEGACY_PROTOCOL_SCHEME)
    {
        "Aira"
    } else {
        scheme
    }
}

/// Register `<scheme>://` for the current user under `HKCU\Software\Classes\<scheme>`:
/// default `URL:Aira Protocol`, empty `URL Protocol`, `DefaultIcon = "<exe>",0`,
/// `shell\open\command = "<exe>" "%1"`.
pub fn register_protocol(scheme: &str, exe_path: &Path) -> Result<(), PlatformError> {
    check_protocol_scheme(scheme)?;
    let exe_string = exe_path.to_string_lossy();
    if exe_string.trim().is_empty() {
        return Err(PlatformError::new("protocol exe path", 0));
    }
    #[cfg(windows)]
    {
        let root = format!("{PROTOCOL_REGISTRY_ROOT}\\{scheme}");
        let description = format!("URL:{} Protocol", protocol_display_name(scheme));
        reg_set_string(&root, "", &description)?;
        reg_set_string(&root, "URL Protocol", "")?;
        reg_set_string(
            &format!("{root}\\DefaultIcon"),
            "",
            &protocol_icon_value(exe_path),
        )?;
        reg_set_string(
            &format!("{root}\\shell\\open\\command"),
            "",
            &protocol_open_command(exe_path),
        )?;
    }
    #[cfg(not(windows))]
    let _ = exe_path;
    Ok(())
}

/// Register `aira://` for the current executable (idempotent) and drop the legacy `wavora://`
/// handler, mirroring `WindowsProtocolRegistrar.register()`.
pub fn register_aira_protocol() -> Result<(), PlatformError> {
    #[cfg(windows)]
    {
        let exe = std::env::current_exe().map_err(|e| PlatformError::from_io("current_exe", &e))?;
        let already = query_protocol_command(PROTOCOL_SCHEME)
            .ok()
            .flatten()
            .map(|command| command_matches_exe(&command, &exe))
            .unwrap_or(false);
        if !already {
            register_protocol(PROTOCOL_SCHEME, &exe)?;
        }
        // Old builds cleaned up the legacy key even when the new registration already existed;
        // cleanup failures must not fail registration.
        let _ = unregister_protocol(LEGACY_PROTOCOL_SCHEME);
    }
    Ok(())
}

/// Remove a protocol handler tree for the current user.
pub fn unregister_protocol(scheme: &str) -> Result<(), PlatformError> {
    check_protocol_scheme(scheme)?;
    #[cfg(windows)]
    {
        reg_delete_tree(&format!("{PROTOCOL_REGISTRY_ROOT}\\{scheme}"))?;
    }
    Ok(())
}

/// Read the registered `shell\open\command` default value.
pub fn query_protocol_command(scheme: &str) -> Result<Option<String>, PlatformError> {
    check_protocol_scheme(scheme)?;
    #[cfg(windows)]
    {
        reg_get_string(
            &format!("{PROTOCOL_REGISTRY_ROOT}\\{scheme}\\shell\\open\\command"),
            "",
        )
    }
    #[cfg(not(windows))]
    {
        Ok(None)
    }
}

pub fn is_protocol_registered(scheme: &str) -> bool {
    matches!(query_protocol_command(scheme), Ok(Some(command)) if !command.trim().is_empty())
}

/// Enable autostart for `exe_path` in `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`
/// (`Aira = "<exe>" [--silent]`) and clear any stale Startup Apps disabled flag.
pub fn set_autostart_for_exe(exe_path: &Path, silent_startup: bool) -> Result<(), PlatformError> {
    let exe_string = exe_path.to_string_lossy();
    if exe_string.trim().is_empty() {
        return Err(PlatformError::new("autostart exe path", 0));
    }
    #[cfg(windows)]
    {
        let command = build_autostart_command(exe_path, silent_startup);
        reg_set_string(AUTOSTART_RUN_KEY, AUTOSTART_VALUE_NAME, &command)?;
        let _ = reg_delete_value(AUTOSTART_APPROVED_KEY, AUTOSTART_VALUE_NAME);
    }
    #[cfg(not(windows))]
    let _ = (exe_path, silent_startup);
    Ok(())
}

/// Enable autostart for the current executable.
pub fn set_autostart(silent_startup: bool) -> Result<(), PlatformError> {
    #[cfg(windows)]
    {
        let exe = std::env::current_exe().map_err(|e| PlatformError::from_io("current_exe", &e))?;
        set_autostart_for_exe(&exe, silent_startup)
    }
    #[cfg(not(windows))]
    {
        let _ = silent_startup;
        Ok(())
    }
}

/// Remove the `Run` value and the Startup Apps disabled flag (missing values are fine).
pub fn remove_autostart() -> Result<(), PlatformError> {
    #[cfg(windows)]
    {
        reg_delete_value(AUTOSTART_RUN_KEY, AUTOSTART_VALUE_NAME)?;
        let _ = reg_delete_value(AUTOSTART_APPROVED_KEY, AUTOSTART_VALUE_NAME);
    }
    Ok(())
}

/// Current `Run` command for Aira, if autostart is enabled.
pub fn query_autostart() -> Result<Option<String>, PlatformError> {
    #[cfg(windows)]
    {
        reg_get_string(AUTOSTART_RUN_KEY, AUTOSTART_VALUE_NAME)
    }
    #[cfg(not(windows))]
    {
        Ok(None)
    }
}

pub fn is_autostart_enabled() -> bool {
    matches!(query_autostart(), Ok(Some(command)) if !command.is_empty())
}

/// Old `syncAutoStart(launchAtStartup, silentStartup)`: enable/disable autostart and report
/// success (errors are swallowed into `false`, matching the old helper's boolean contract).
pub fn sync_autostart(launch_at_startup: bool, silent_startup: bool) -> bool {
    if launch_at_startup {
        set_autostart(silent_startup).is_ok()
    } else {
        remove_autostart().is_ok()
    }
}

#[cfg(windows)]
pub fn is_window_rect_visible_on_screen(x: i32, y: i32, width: u32, height: u32) -> bool {
    if width == 0 || height == 0 {
        return false;
    }
    let rect = Rect {
        left: x,
        top: y,
        right: x.saturating_add(width.min(i32::MAX as u32) as i32),
        bottom: y.saturating_add(height.min(i32::MAX as u32) as i32),
    };
    let monitor = unsafe { MonitorFromRect(&rect, MONITOR_DEFAULTTONULL) };
    !monitor.is_null()
}

// ---------------------------------------------------------------------------------------------
// Non-Windows no-op fallbacks (same public API so shared code compiles everywhere)
// ---------------------------------------------------------------------------------------------

#[cfg(not(windows))]
pub struct MessageWindow {
    _handler: Option<Box<dyn Fn(WindowEvent) + Send + Sync>>,
}

/// Non-Windows stub: native XBUTTON subclassing is Windows-only; Alt+Left/Right still works
/// through the Slint shortcut handler on every platform.
#[cfg(not(windows))]
pub fn install_mouse_navigation_hook<F>(_hwnd: Hwnd, _handler: F) -> bool
where
    F: Fn(WindowEvent) + Send + Sync + 'static,
{
    false
}

#[cfg(not(windows))]
impl MessageWindow {
    pub fn new<F>(handler: F) -> Result<Self, PlatformError>
    where
        F: Fn(WindowEvent) + Send + Sync + 'static,
    {
        Ok(Self {
            _handler: Some(Box::new(handler)),
        })
    }

    pub fn with_channel() -> Result<(Self, Receiver<WindowEvent>), PlatformError> {
        let (tx, rx) = mpsc::channel();
        let window = Self::new(move |event| {
            let _ = tx.send(event);
        })?;
        Ok((window, rx))
    }

    pub fn hwnd(&self) -> Hwnd {
        0
    }
}

#[cfg(not(windows))]
pub fn current_module_handle() -> Result<Hinstance, PlatformError> {
    Ok(0)
}

#[cfg(not(windows))]
pub fn load_default_app_icon() -> Result<Hicon, PlatformError> {
    Err(PlatformError::unsupported("load_default_app_icon"))
}

#[cfg(not(windows))]
pub fn load_icon_from_resource(
    _instance: Hinstance,
    _resource_id: u16,
) -> Result<Hicon, PlatformError> {
    Err(PlatformError::unsupported("load_icon_from_resource"))
}

#[cfg(not(windows))]
pub fn load_icon_from_file(_path: &Path, _size: i32) -> Result<Hicon, PlatformError> {
    Err(PlatformError::unsupported("load_icon_from_file"))
}

#[cfg(not(windows))]
pub fn destroy_icon(_icon: Hicon) {}

#[cfg(not(windows))]
pub fn cursor_position() -> Option<(i32, i32)> {
    None
}

#[cfg(not(windows))]
pub struct TrayIcon {
    owner: Hwnd,
    icon_id: u32,
    tooltip: String,
    added: bool,
    visible: bool,
}

#[cfg(not(windows))]
impl TrayIcon {
    pub fn new(owner: Hwnd, icon_id: u32, tooltip: &str) -> Result<Self, PlatformError> {
        Self::with_icon(owner, icon_id, tooltip, 0, false)
    }

    pub fn with_icon(
        owner: Hwnd,
        icon_id: u32,
        tooltip: &str,
        _icon: Hicon,
        _owns_icon: bool,
    ) -> Result<Self, PlatformError> {
        Ok(Self {
            owner,
            icon_id,
            tooltip: tooltip.to_string(),
            added: true,
            visible: true,
        })
    }

    pub fn owner(&self) -> Hwnd {
        self.owner
    }

    pub fn icon_id(&self) -> u32 {
        self.icon_id
    }

    pub fn is_added(&self) -> bool {
        self.added
    }

    pub fn is_version4(&self) -> bool {
        false
    }

    pub fn is_visible(&self) -> bool {
        self.visible
    }

    pub fn set_tooltip(&mut self, tooltip: &str) -> Result<(), PlatformError> {
        self.tooltip = tooltip.to_string();
        Ok(())
    }

    pub fn set_icon(&mut self, _icon: Hicon, _owns_icon: bool) -> Result<(), PlatformError> {
        Ok(())
    }

    pub fn set_visible(&mut self, visible: bool) -> Result<(), PlatformError> {
        self.visible = visible;
        Ok(())
    }

    pub fn show_balloon(
        &mut self,
        _title: &str,
        _body: &str,
        _flags: u32,
    ) -> Result<(), PlatformError> {
        Ok(())
    }

    pub fn remove(&mut self) -> Result<(), PlatformError> {
        self.added = false;
        Ok(())
    }

    pub fn show_menu(
        &self,
        _x: i32,
        _y: i32,
        _state: &TrayMenuState,
        _labels: &TrayMenuLabels,
    ) -> Option<TrayMenuAction> {
        None
    }
}

#[cfg(not(windows))]
pub fn register_hotkey(
    _hwnd: Hwnd,
    id: i32,
    _modifiers: HotkeyModifiers,
    _vk: u32,
) -> Result<(), PlatformError> {
    if !(1..=0xBFFF).contains(&id) {
        return Err(PlatformError::new("RegisterHotKey(id out of range)", 0));
    }
    Ok(())
}

#[cfg(not(windows))]
pub fn unregister_hotkey(_hwnd: Hwnd, _id: i32) -> Result<(), PlatformError> {
    Ok(())
}

#[cfg(not(windows))]
pub struct HotkeyManager {
    hwnd: Hwnd,
    registered: Vec<i32>,
}

#[cfg(not(windows))]
impl HotkeyManager {
    pub fn new(hwnd: Hwnd) -> Self {
        Self {
            hwnd,
            registered: Vec::new(),
        }
    }

    pub fn hwnd(&self) -> Hwnd {
        self.hwnd
    }

    pub fn registered_ids(&self) -> &[i32] {
        &self.registered
    }

    pub fn register(&mut self, binding: &HotkeyBinding) -> Result<(), PlatformError> {
        if !(1..=0xBFFF).contains(&binding.id) {
            return Err(PlatformError::new("RegisterHotKey(id out of range)", 0));
        }
        if !self.registered.contains(&binding.id) {
            self.registered.push(binding.id);
        }
        Ok(())
    }

    pub fn register_defaults(&mut self) -> Vec<(HotkeyAction, Result<(), PlatformError>)> {
        default_hotkey_bindings()
            .into_iter()
            .map(|binding| {
                let result = self.register(&binding);
                (binding.action, result)
            })
            .collect()
    }

    pub fn unregister(&mut self, id: i32) -> Result<(), PlatformError> {
        if let Some(pos) = self.registered.iter().position(|&item| item == id) {
            self.registered.remove(pos);
        }
        Ok(())
    }

    pub fn unregister_all(&mut self) {
        self.registered.clear();
    }

    pub fn is_registered(&self, action: HotkeyAction) -> bool {
        self.registered.contains(&action.id())
            || (action == HotkeyAction::Fullscreen
                && self.registered.contains(&FULLSCREEN_F11_HOTKEY_ID))
    }
}

#[cfg(not(windows))]
pub struct SingleInstanceGuard {
    name: String,
}

#[cfg(not(windows))]
impl SingleInstanceGuard {
    pub fn acquire_default() -> Result<Self, PlatformError> {
        Self::acquire(DEFAULT_SINGLE_INSTANCE_MUTEX)
    }

    pub fn acquire(name: &str) -> Result<Self, PlatformError> {
        Ok(Self {
            name: name.to_string(),
        })
    }

    pub fn is_first_instance(&self) -> bool {
        true
    }

    pub fn name(&self) -> &str {
        &self.name
    }
}

#[cfg(not(windows))]
pub fn find_message_window() -> Option<Hwnd> {
    None
}

#[cfg(not(windows))]
pub fn forward_payload_to_window(_hwnd: Hwnd, _payload: &str) -> bool {
    false
}

#[cfg(not(windows))]
pub fn forward_to_existing_instance(_payload: &str) -> bool {
    false
}

#[cfg(not(windows))]
pub fn is_window_rect_visible_on_screen(x: i32, y: i32, width: u32, height: u32) -> bool {
    width > 0
        && height > 0
        && x != -1
        && y != -1
        && x > -10_000
        && y > -10_000
        && x < 100_000
        && y < 100_000
}

// ---------------------------------------------------------------------------------------------
// Tests (pure logic; safe to run on any host, no registry/tray mutations)
// ---------------------------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    #[test]
    fn tray_popup_position_opens_rightward_and_clamps_to_work_area() {
        let work = (0, 0, 1920, 1040);
        // Cursor near the bottom tray with room to the right: popup's LEFT edge sits near the
        // cursor (16 px overlap) and the panel extends rightward, above the cursor.
        let (x, y) = super::tray_popup_position((1000, 1030), (248, 311), work);
        assert_eq!(x, 1000 - 16);
        assert!(
            x + 248 > 1000,
            "popup must extend to the right of the cursor"
        );
        assert_eq!(y, 1030 - 311 - 8);
        // Cursor at the bottom-right notification area: rightward placement would overflow, so
        // the x clamp pins the right edge 8 px inside the work area (never off-screen).
        let (x, y) = super::tray_popup_position((1910, 1030), (248, 311), work);
        assert_eq!(x, 1920 - 248 - 8);
        assert!(x + 248 <= 1920 - 8);
        assert_eq!(y, 1030 - 311 - 8);
        // Cursor near the left/top edge: clamped inside margins and opened below the cursor.
        let (x, y) = super::tray_popup_position((5, 30), (248, 311), work);
        assert_eq!(x, 8);
        assert_eq!(y, 46);
        // Very small work area: still anchored to the top-left margin, never inverted.
        let (x, y) = super::tray_popup_position((100, 100), (248, 311), (0, 0, 200, 200));
        assert_eq!((x, y), (8, 8));
        // Multi-monitor work area with a non-zero origin: rightward anchor with clamping.
        let work = (1920, 40, 3840, 1080);
        let (x, y) = super::tray_popup_position((2000, 1060), (248, 311), work);
        assert_eq!(x, 2000 - 16);
        assert!(x + 248 <= 3840 - 8);
        assert!(y >= 48 && y <= 1080 - 311 - 8);
        let (x, y) = super::tray_popup_position((3800, 1060), (248, 311), work);
        assert_eq!(x, 3840 - 248 - 8);
        assert!(y >= 48 && y <= 1080 - 311 - 8);
    }

    #[test]
    fn tray_popup_height_matches_slint_menu_height() {
        assert_eq!(super::tray_popup_logical_height(true, false), 311.0);
        assert_eq!(super::tray_popup_logical_height(false, false), 354.0);
        assert_eq!(super::tray_popup_logical_height(true, true), 378.0);
        assert_eq!(super::tray_popup_logical_height(false, true), 421.0);
    }

    use super::*;

    fn sample_temp_path(tag: &str) -> PathBuf {
        let mut path = std::env::temp_dir();
        path.push(format!(
            "aira_platform_win_test_{}_{}.json",
            std::process::id(),
            tag
        ));
        path
    }

    #[test]
    fn utf16_truncation_keeps_nul_terminator() {
        let mut buf = [0xFFFFu16; 8];
        copy_utf16_truncated(&mut buf, "Aira");
        assert_eq!(&buf[..5], &[65, 105, 114, 97, 0]);
        assert_eq!(&buf[5..], &[0, 0, 0]);

        let mut small = [0xFFFFu16; 5];
        copy_utf16_truncated(&mut small, "abcdefgh");
        assert_eq!(&small[..4], &[97, 98, 99, 100]);
        assert_eq!(small[4], 0);

        let mut embedded = [0u16; 8];
        copy_utf16_truncated(&mut embedded, "ab\0cd");
        assert_eq!(&embedded[..3], &[97, 98, 0]);
    }

    #[test]
    fn hotkey_ids_roundtrip_and_are_unique() {
        let mut seen = std::collections::HashSet::new();
        for action in HotkeyAction::ALL {
            let id = action.id();
            assert!((1..=0xBFFF).contains(&id));
            assert!(seen.insert(id), "duplicate id for {action:?}");
            assert_eq!(HotkeyAction::from_id(id), Some(action));
            assert_eq!(parse_wm_hotkey(id as usize), Some(action));
        }
        assert_eq!(HotkeyAction::from_id(0), None);
        assert_eq!(
            HotkeyAction::from_id(FULLSCREEN_F11_HOTKEY_ID),
            Some(HotkeyAction::Fullscreen)
        );
        assert_eq!(HotkeyAction::from_id(15), None);
        assert_eq!(parse_wm_hotkey(usize::MAX), None);
    }

    #[test]
    fn f11_fullscreen_binding_has_unique_id_and_maps_to_fullscreen() {
        let modifiers = HotkeyModifiers::NO_REPEAT;
        let fullscreen = HotkeyBinding::new(HotkeyAction::Fullscreen, modifiers, vk::F);
        let f11 = HotkeyBinding::new(HotkeyAction::Fullscreen, modifiers, vk::F11);
        assert_eq!(fullscreen.id, HotkeyAction::Fullscreen.id());
        assert_eq!(f11.id, FULLSCREEN_F11_HOTKEY_ID);
        assert_ne!(fullscreen.id, f11.id);
        assert_ne!(fullscreen.vk, f11.vk);
        assert_eq!(f11.action, HotkeyAction::Fullscreen);
        assert_eq!(
            parse_wm_hotkey(f11.id as usize),
            Some(HotkeyAction::Fullscreen)
        );
        assert_eq!(
            parse_wm_hotkey(fullscreen.id as usize),
            Some(HotkeyAction::Fullscreen)
        );
        // The default bindings never claim the F11 id, so the host's explicit F11
        // registration is not skipped as a duplicate.
        assert!(default_hotkey_bindings()
            .iter()
            .all(|binding| binding.id != f11.id));
        let mut manager = HotkeyManager::new(1);
        if cfg!(not(windows)) {
            for binding in default_hotkey_bindings() {
                manager.register(&binding).unwrap();
            }
            manager.register(&f11).unwrap();
            assert!(manager.is_registered(HotkeyAction::Fullscreen));
            assert!(manager.registered_ids().contains(&f11.id));
            assert_eq!(manager.registered_ids().len(), 14);
        } else {
            // On Windows do not touch real global hotkey registrations in tests; verify the
            // id arithmetic through the pure helper only.
            assert!(HotkeyBinding::new(HotkeyAction::Fullscreen, modifiers, vk::F11).id == 14);
            let _ = &mut manager;
        }
    }

    #[test]
    fn hotkey_modifiers_bits_match_win32() {
        assert_eq!(HotkeyModifiers::NONE.bits(), 0);
        assert_eq!(HotkeyModifiers::ALT.bits(), MOD_ALT);
        assert_eq!(HotkeyModifiers::CONTROL.bits(), MOD_CONTROL);
        assert_eq!(HotkeyModifiers::CTRL.bits(), MOD_CONTROL);
        assert_eq!(HotkeyModifiers::SHIFT.bits(), MOD_SHIFT);
        assert_eq!(HotkeyModifiers::WIN.bits(), MOD_WIN);
        assert_eq!(HotkeyModifiers::NO_REPEAT.bits(), MOD_NOREPEAT);
        let combo = HotkeyModifiers::CONTROL | HotkeyModifiers::ALT | HotkeyModifiers::NO_REPEAT;
        assert_eq!(combo.bits(), 0x4003);
        assert!(combo.contains(HotkeyModifiers::CTRL));
        assert!(!combo.contains(HotkeyModifiers::SHIFT));
    }

    #[test]
    fn default_bindings_are_unique_and_safe() {
        let bindings = default_hotkey_bindings();
        assert_eq!(bindings.len(), HotkeyAction::ALL.len());
        let mut ids = std::collections::HashSet::new();
        let mut chords = std::collections::HashSet::new();
        for binding in &bindings {
            assert_eq!(binding.id, binding.action.id());
            assert!(ids.insert(binding.id));
            assert!(chords.insert((binding.modifiers.bits(), binding.vk)));
            assert!(binding.modifiers.contains(HotkeyModifiers::CONTROL));
            assert!(binding.modifiers.contains(HotkeyModifiers::ALT));
            assert!(binding.modifiers.contains(HotkeyModifiers::NO_REPEAT));
            assert_ne!(binding.vk, 0);
            assert_ne!(binding.vk, vk::RETURN);
        }
        let find = |action: HotkeyAction| {
            bindings
                .iter()
                .find(|b| b.action == action)
                .copied()
                .unwrap()
        };
        assert_eq!(find(HotkeyAction::PlayPause).vk, vk::SPACE);
        assert_eq!(find(HotkeyAction::Next).vk, vk::N);
        assert_eq!(find(HotkeyAction::Previous).vk, vk::P);
        assert_eq!(find(HotkeyAction::VolumeUp).vk, vk::UP);
        assert_eq!(find(HotkeyAction::VolumeDown).vk, vk::DOWN);
        assert_eq!(find(HotkeyAction::Mute).vk, vk::M);
        assert_eq!(find(HotkeyAction::Like).vk, vk::L);
        assert_eq!(find(HotkeyAction::Search).vk, vk::K);
        assert_eq!(find(HotkeyAction::Fullscreen).vk, vk::F);
        assert_eq!(find(HotkeyAction::SeekBackward).vk, vk::LEFT);
        assert_eq!(find(HotkeyAction::SeekForward).vk, vk::RIGHT);
    }

    #[test]
    fn legacy_in_window_shortcuts_match_old_aira() {
        assert_eq!(
            HotkeyAction::from_legacy_key(vk::SPACE, false, false, false),
            Some(HotkeyAction::PlayPause)
        );
        assert_eq!(
            HotkeyAction::from_legacy_key(vk::LEFT, false, false, false),
            Some(HotkeyAction::SeekBackward)
        );
        assert_eq!(
            HotkeyAction::from_legacy_key(vk::RIGHT, false, false, false),
            Some(HotkeyAction::SeekForward)
        );
        assert_eq!(
            HotkeyAction::from_legacy_key(vk::N, false, false, false),
            Some(HotkeyAction::Next)
        );
        assert_eq!(
            HotkeyAction::from_legacy_key(vk::P, false, false, false),
            Some(HotkeyAction::Previous)
        );
        assert_eq!(
            HotkeyAction::from_legacy_key(vk::UP, false, false, false),
            Some(HotkeyAction::VolumeUp)
        );
        assert_eq!(
            HotkeyAction::from_legacy_key(vk::DOWN, false, false, false),
            Some(HotkeyAction::VolumeDown)
        );
        assert_eq!(
            HotkeyAction::from_legacy_key(vk::M, false, false, false),
            Some(HotkeyAction::Mute)
        );
        assert_eq!(
            HotkeyAction::from_legacy_key(vk::L, false, false, false),
            Some(HotkeyAction::Like)
        );
        // Ctrl+K and Ctrl+F open search even while typing (old AppShortcuts contract).
        assert_eq!(
            HotkeyAction::from_legacy_key(vk::K, true, false, false),
            Some(HotkeyAction::Search)
        );
        assert_eq!(
            HotkeyAction::from_legacy_key(vk::F, true, false, false),
            Some(HotkeyAction::Search)
        );
        // Shift was ignored by the old handler; Ctrl/Alt (other than Ctrl+K/F) are rejected.
        assert_eq!(
            HotkeyAction::from_legacy_key(vk::N, false, false, true),
            Some(HotkeyAction::Next)
        );
        assert_eq!(
            HotkeyAction::from_legacy_key(vk::N, true, false, false),
            None
        );
        assert_eq!(
            HotkeyAction::from_legacy_key(vk::N, false, true, false),
            None
        );
        assert_eq!(
            HotkeyAction::from_legacy_key(vk::F11, false, false, false),
            Some(HotkeyAction::Fullscreen)
        );
        assert_eq!(
            HotkeyAction::from_legacy_key(vk::F, false, false, false),
            None
        );
        assert_eq!(
            HotkeyAction::from_legacy_key(vk::SPACE, false, false, true),
            Some(HotkeyAction::PlayPause)
        );
    }

    #[test]
    fn tray_callback_v4_select_and_context_menu() {
        // wParam low word = x (signed), high word = y (signed); lParam low = NIN_SELECT, high = id.
        let x: i16 = -20;
        let y: i16 = 300;
        let wparam = ((y as u16 as usize) << 16) | (x as u16 as usize);
        let lparam = ((7u16 as usize) << 16) | (NIN_SELECT as usize);
        let cb = parse_tray_callback(wparam, lparam as isize, true).unwrap();
        assert_eq!(cb.event, TrayNotification::Select);
        assert_eq!(cb.icon_id, 7);
        assert_eq!(cb.x, -20);
        assert_eq!(cb.y, 300);

        let ctx_lparam = ((1u16 as usize) << 16) | (WM_CONTEXTMENU as usize);
        let cb = parse_tray_callback(wparam, ctx_lparam as isize, true).unwrap();
        assert_eq!(cb.event, TrayNotification::ContextMenu);
        assert_eq!(cb.icon_id, 1);
        assert!(tray_callback_is_v4(ctx_lparam as isize));

        let unknown = parse_tray_callback(0, 0x9999, true).unwrap();
        assert_eq!(unknown.event, TrayNotification::Unknown(0x9999));
    }

    #[test]
    fn tray_callback_v4_balloon_events() {
        let make = |code: u32| ((3usize) << 16) | code as usize;
        let cases = [
            (NIN_KEYSELECT, TrayNotification::KeySelect),
            (NIN_BALLOONSHOW, TrayNotification::BalloonShow),
            (NIN_BALLOONHIDE, TrayNotification::BalloonHide),
            (NIN_BALLOONTIMEOUT, TrayNotification::Timeout),
            (NIN_BALLOONUSERCLICK, TrayNotification::BalloonUserClick),
        ];
        for (code, expected) in cases {
            let wparam = 0usize;
            let lparam = make(code) as isize;
            let cb = parse_tray_callback(wparam, lparam, true).unwrap();
            assert_eq!(cb.event, expected);
            assert_eq!(cb.icon_id, 3);
        }
    }

    #[test]
    fn tray_callback_legacy_mouse_messages() {
        let cb = parse_tray_callback(TRAY_DEFAULT_ICON_ID as usize, WM_LBUTTONUP as isize, false)
            .unwrap();
        assert_eq!(cb.event, TrayNotification::Select);
        assert_eq!(cb.icon_id, TRAY_DEFAULT_ICON_ID as u16);
        assert_eq!((cb.x, cb.y), (0, 0));

        let cb = parse_tray_callback(1, WM_RBUTTONUP as isize, false).unwrap();
        assert_eq!(cb.event, TrayNotification::ContextMenu);

        let cb = parse_tray_callback(1, WM_LBUTTONDBLCLK as isize, false).unwrap();
        assert_eq!(cb.event, TrayNotification::DoubleClick);

        // Mouse move / button-down are ignored to avoid duplicate click events.
        assert!(parse_tray_callback(1, 0x0200, false).is_none());
        assert!(parse_tray_callback(1, 0x0201, false).is_none());
    }

    #[test]
    fn tray_menu_commands_roundtrip() {
        let all = [
            TrayMenuAction::OpenApp,
            TrayMenuAction::PlayPause,
            TrayMenuAction::Previous,
            TrayMenuAction::Next,
            TrayMenuAction::Like,
            TrayMenuAction::Shuffle,
            TrayMenuAction::Repeat,
            TrayMenuAction::ToggleMiniPlayer,
            TrayMenuAction::Quit,
        ];
        let mut ids = std::collections::HashSet::new();
        for action in all {
            assert!(ids.insert(action.command_id()));
            assert_eq!(
                TrayMenuAction::from_command_id(action.command_id()),
                Some(action)
            );
        }
        assert_eq!(TrayMenuAction::from_command_id(0), None);
        assert_eq!(TrayMenuAction::from_command_id(99), None);
    }

    #[test]
    fn deep_link_aira_routes_and_canonical_url() {
        let link = parse_deep_link("aira://watch?v=dQw4w9WgXcQ").unwrap();
        assert_eq!(
            link.route,
            DeepLinkRoute::Watch {
                video_id: "dQw4w9WgXcQ".into()
            }
        );
        assert_eq!(
            link.canonical_url,
            "https://aira.app/app/watch?v=dQw4w9WgXcQ"
        );
        assert_eq!(link.route.name(), "watch");

        let link = parse_deep_link("  aira://playlist?list=PL123_abc-9  ").unwrap();
        assert_eq!(
            link.route,
            DeepLinkRoute::Playlist {
                id: "PL123_abc-9".into()
            }
        );
        assert_eq!(
            link.canonical_url,
            "https://aira.app/app/playlist?list=PL123_abc-9"
        );
        assert_eq!(link.raw, "aira://playlist?list=PL123_abc-9");

        let link = parse_deep_link("aira://album?id=MPREb_xyz").unwrap();
        assert_eq!(
            link.route,
            DeepLinkRoute::Album {
                id: "MPREb_xyz".into()
            }
        );
        assert_eq!(
            link.canonical_url,
            "https://aira.app/app/album?id=MPREb_xyz"
        );

        let link = parse_deep_link("aira://channel/UCabc123").unwrap();
        assert_eq!(
            link.route,
            DeepLinkRoute::Channel {
                id: "UCabc123".into()
            }
        );
        assert_eq!(link.canonical_url, "https://aira.app/app/channel/UCabc123");

        let link = parse_deep_link("aira://track/track_42").unwrap();
        assert_eq!(
            link.route,
            DeepLinkRoute::Track {
                id: "track_42".into()
            }
        );
        assert_eq!(link.canonical_url, "https://aira.app/app/track/track_42");

        let link = parse_deep_link("aira://track?id=track-7").unwrap();
        assert_eq!(
            link.route,
            DeepLinkRoute::Track {
                id: "track-7".into()
            }
        );
        assert_eq!(link.canonical_url, "https://aira.app/app/track?id=track-7");

        let link = parse_deep_link("aira://search?q=hello%20world").unwrap();
        assert_eq!(
            link.route,
            DeepLinkRoute::Search {
                query: "hello world".into()
            }
        );
        assert_eq!(
            link.canonical_url,
            "https://aira.app/app/search?q=hello%20world"
        );

        let link = parse_deep_link("aira://search?q=hello+world").unwrap();
        assert_eq!(
            link.route,
            DeepLinkRoute::Search {
                query: "hello world".into()
            }
        );

        let link = parse_deep_link("aira://search/hello%20world").unwrap();
        assert_eq!(
            link.route,
            DeepLinkRoute::Search {
                query: "hello world".into()
            }
        );

        let link = parse_deep_link("aira://artist/ART1").unwrap();
        assert_eq!(link.route, DeepLinkRoute::Artist { id: "ART1".into() });

        let link = parse_deep_link("aira://channel?channel_id=UCquery").unwrap();
        assert_eq!(
            link.route,
            DeepLinkRoute::Channel {
                id: "UCquery".into()
            }
        );
        let link = parse_deep_link("aira://c/UCalias").unwrap();
        assert_eq!(
            link.route,
            DeepLinkRoute::Channel {
                id: "UCalias".into()
            }
        );
        let link = parse_deep_link("aira://watch?id=alt_id").unwrap();
        assert_eq!(
            link.route,
            DeepLinkRoute::Watch {
                video_id: "alt_id".into()
            }
        );
        let link = parse_deep_link("aira://album/MPREb_path").unwrap();
        assert_eq!(
            link.route,
            DeepLinkRoute::Album {
                id: "MPREb_path".into()
            }
        );
        let link = parse_deep_link("aira://playlist?id=PLid").unwrap();
        assert_eq!(link.route, DeepLinkRoute::Playlist { id: "PLid".into() });
        let link = parse_deep_link("aira://artist?id=ART2").unwrap();
        assert_eq!(link.route, DeepLinkRoute::Artist { id: "ART2".into() });
    }

    #[test]
    fn deep_link_legacy_wavora_and_unknown_routes() {
        let link = parse_deep_link("wavora://album?id=MPREb_1").unwrap();
        assert_eq!(
            link.route,
            DeepLinkRoute::Album {
                id: "MPREb_1".into()
            }
        );
        assert_eq!(link.canonical_url, "https://aira.app/app/album?id=MPREb_1");
        assert!(link.is_legacy_scheme());

        let link = parse_deep_link("aira://notification/notif-9").unwrap();
        assert_eq!(
            link.route,
            DeepLinkRoute::Notification {
                id: "notif-9".into()
            }
        );
        let link = parse_deep_link("aira://notification?id=notif-10").unwrap();
        assert_eq!(
            link.route,
            DeepLinkRoute::Notification {
                id: "notif-10".into()
            }
        );
        // Legacy handler accepted the bare notification route (open the notifications screen).
        let link = parse_deep_link("aira://notification").unwrap();
        assert_eq!(
            link.route,
            DeepLinkRoute::Notification { id: String::new() }
        );
        assert_eq!(link.canonical_url, "https://aira.app/app/notification");

        let link = parse_deep_link("aira://mood/chill?x=1").unwrap();
        assert_eq!(
            link.route,
            DeepLinkRoute::Unknown {
                host: "mood".into(),
                path: "/chill".into(),
                query: "x=1".into()
            }
        );
        assert_eq!(link.canonical_url, "https://aira.app/app/mood/chill?x=1");
    }

    #[test]
    fn deep_link_open_app_restore_and_unwrap() {
        let link = parse_deep_link("aira://open-app").unwrap();
        assert_eq!(link.route, DeepLinkRoute::Restore);
        assert_eq!(link.canonical_url, "");

        let link = parse_deep_link(
            "aira://open-app?url=https%3A%2F%2FAIRA.app%2Fapp%2Ftrack%2F1%3Ffoo%3Dbar",
        )
        .unwrap();
        assert_eq!(
            link.route,
            DeepLinkRoute::Open {
                url: "https://AIRA.app/app/track/1?foo=bar".into()
            }
        );
        assert_eq!(link.canonical_url, "https://AIRA.app/app/track/1?foo=bar");

        let link =
            parse_deep_link("aira://open-app?url=aira%3A%2F%2Falbum%3Fid%3DMPREb_2").unwrap();
        assert_eq!(
            link.route,
            DeepLinkRoute::Open {
                url: "aira://album?id=MPREb_2".into()
            }
        );

        assert_eq!(
            parse_deep_link("aira://open-app?url=ftp%3A%2F%2Fexample.com%2Fa"),
            Err(DeepLinkError::InvalidOpenTarget)
        );
        assert_eq!(
            parse_deep_link("aira://open-app?url="),
            Err(DeepLinkError::InvalidOpenTarget)
        );
    }

    #[test]
    fn deep_link_web_urls_aira_app_and_youtube() {
        let link = parse_deep_link("https://aira.app/app/watch?v=abc_123").unwrap();
        assert_eq!(
            link.route,
            DeepLinkRoute::Watch {
                video_id: "abc_123".into()
            }
        );
        assert_eq!(link.canonical_url, "https://aira.app/app/watch?v=abc_123");

        let link = parse_deep_link("https://aira.app/app/album?id=MPREb_9").unwrap();
        assert_eq!(
            link.route,
            DeepLinkRoute::Album {
                id: "MPREb_9".into()
            }
        );

        let link = parse_deep_link("https://www.aira.app/app/playlist/list_1").unwrap();
        assert_eq!(
            link.route,
            DeepLinkRoute::Playlist {
                id: "list_1".into()
            }
        );

        let link = parse_deep_link("https://www.youtube.com/watch?v=dQw4w9WgXcQ&t=42s").unwrap();
        assert_eq!(
            link.route,
            DeepLinkRoute::Watch {
                video_id: "dQw4w9WgXcQ".into()
            }
        );

        let link = parse_deep_link("https://youtu.be/dQw4w9WgXcQ").unwrap();
        assert_eq!(
            link.route,
            DeepLinkRoute::Watch {
                video_id: "dQw4w9WgXcQ".into()
            }
        );

        let link = parse_deep_link("https://music.youtube.com/playlist?list=OLAK5uy_abc").unwrap();
        assert_eq!(
            link.route,
            DeepLinkRoute::Playlist {
                id: "OLAK5uy_abc".into()
            }
        );

        let link = parse_deep_link("https://www.youtube.com/channel/UC12345").unwrap();
        assert_eq!(
            link.route,
            DeepLinkRoute::Channel {
                id: "UC12345".into()
            }
        );

        let link = parse_deep_link("https://example.com/some/path?x=1#frag").unwrap();
        assert_eq!(
            link.route,
            DeepLinkRoute::External {
                url: "https://example.com/some/path?x=1#frag".into()
            }
        );
        assert_eq!(link.canonical_url, "https://example.com/some/path?x=1#frag");

        let link = parse_deep_link("http://aira.app/not-app").unwrap();
        assert_eq!(
            link.route,
            DeepLinkRoute::External {
                url: "http://aira.app/not-app".into()
            }
        );
    }

    #[test]
    fn deep_link_validation_errors() {
        assert_eq!(parse_deep_link(""), Err(DeepLinkError::Empty));
        assert_eq!(parse_deep_link("   "), Err(DeepLinkError::Empty));
        assert_eq!(
            parse_deep_link("ftp://example.com/a"),
            Err(DeepLinkError::UnsupportedScheme("ftp".into()))
        );
        assert_eq!(
            parse_deep_link("not a link"),
            Err(DeepLinkError::InvalidCharacter)
        );
        assert_eq!(
            parse_deep_link("aira://watch?v=a\nbc"),
            Err(DeepLinkError::InvalidCharacter)
        );
        assert_eq!(
            parse_deep_link("aira://watch?v=a b"),
            Err(DeepLinkError::InvalidCharacter)
        );
        assert_eq!(parse_deep_link("aira://"), Err(DeepLinkError::MissingHost));
        assert_eq!(
            parse_deep_link("aira:///path"),
            Err(DeepLinkError::MissingHost)
        );
        assert_eq!(
            parse_deep_link("aira://u@watch?v=1"),
            Err(DeepLinkError::UserInfoNotAllowed)
        );
        assert_eq!(
            parse_deep_link("aira://watch:0?v=1"),
            Err(DeepLinkError::InvalidPort)
        );
        assert_eq!(
            parse_deep_link("aira://watch:70000?v=1"),
            Err(DeepLinkError::InvalidPort)
        );
        assert_eq!(
            parse_deep_link("aira://watch:abc?v=1"),
            Err(DeepLinkError::InvalidPort)
        );
        assert_eq!(
            parse_deep_link("aira://watch"),
            Err(DeepLinkError::MissingParameter("v"))
        );
        assert_eq!(
            parse_deep_link("aira://album"),
            Err(DeepLinkError::MissingParameter("id"))
        );
        assert_eq!(
            parse_deep_link("aira://playlist"),
            Err(DeepLinkError::MissingParameter("list"))
        );
        assert_eq!(
            parse_deep_link("aira://search"),
            Err(DeepLinkError::MissingParameter("q"))
        );
        assert_eq!(
            parse_deep_link("aira://search?q="),
            Err(DeepLinkError::InvalidParameter("q"))
        );
        assert_eq!(
            parse_deep_link("aira://track?id=bad%2Fid"),
            Err(DeepLinkError::InvalidParameter("id"))
        );
        assert_eq!(
            parse_deep_link("aira://track?id=bad%ZZ"),
            Err(DeepLinkError::InvalidPercentEncoding)
        );
        assert_eq!(
            parse_deep_link("aira://track?id=bad%FF"),
            Err(DeepLinkError::InvalidUtf8)
        );
        assert_eq!(
            parse_deep_link("aira://watch?x=%"),
            Err(DeepLinkError::InvalidPercentEncoding)
        );
        assert_eq!(
            parse_deep_link("aira://bad_host/watch?v=1"),
            Err(DeepLinkError::InvalidHost("bad_host".into()))
        );
        assert_eq!(
            parse_deep_link("aira://-bad/watch?v=1"),
            Err(DeepLinkError::InvalidHost("-bad".into()))
        );
        assert_eq!(
            parse_deep_link("aira://watch:65536?v=1"),
            Err(DeepLinkError::InvalidPort)
        );
        // Ports are validated for web URLs too and dropped from aira.app route parsing.
        assert_eq!(
            parse_deep_link("https://example.com:0/x"),
            Err(DeepLinkError::InvalidPort)
        );
        let too_long = format!("aira://watch?v={}", "a".repeat(5000));
        assert!(matches!(
            parse_deep_link(&too_long),
            Err(DeepLinkError::TooLong(_))
        ));
    }

    #[test]
    fn launch_arguments_helpers() {
        let args = vec![
            "aira-desktop.exe".to_string(),
            "--SILENT".to_string(),
            "aira://track/42".to_string(),
        ];
        assert!(has_silent_flag(&args));
        assert_eq!(find_deep_link_arg(&args), Some("aira://track/42"));
        assert!(has_silent_flag(&["--minimized", "--quiet"][..]));
        assert!(!has_silent_flag(&["--other"][..]));
        assert_eq!(
            find_deep_link_arg(&["x", "HTTPS://aira.app/app/watch?v=1"][..]),
            Some("HTTPS://aira.app/app/watch?v=1")
        );
        assert_eq!(
            find_deep_link_arg(&["wavora://album?id=1"][..]),
            Some("wavora://album?id=1")
        );
        assert_eq!(find_deep_link_arg(&["--silent"][..]), None);

        // Quoted / padded arguments (Windows shell or composite command line tails).
        assert!(has_silent_flag(&["\"--silent\""][..]));
        assert!(has_silent_flag(&["  '--QUIET'  "][..]));
        assert!(!has_silent_flag(&["\"--other\""][..]));
        assert_eq!(
            find_deep_link_arg(&["\"aira://watch?v=dQw4w9WgXcQ\""][..]),
            Some("aira://watch?v=dQw4w9WgXcQ")
        );
        assert_eq!(
            find_deep_link_arg(&["'WAVORA://album?id=MPREb_1'"][..]),
            Some("WAVORA://album?id=MPREb_1")
        );
        assert_eq!(
            find_deep_link_arg(&["--url=\"aira://track/9\"", "--silent"][..]),
            Some("aira://track/9")
        );
        assert_eq!(
            find_deep_link_arg(
                &[
                    "aira-desktop.exe",
                    "--silent",
                    "not a link",
                    "\"aira://album?id=MPREb_2\"",
                    "https://example.com/ignored"
                ][..]
            ),
            Some("aira://album?id=MPREb_2")
        );
        let parsed = parse_deep_link_from_args(&["--silent", "\"aira://track/77\""][..])
            .unwrap()
            .unwrap();
        assert_eq!(parsed.route, DeepLinkRoute::Track { id: "77".into() });
        assert_eq!(
            parse_deep_link("\"aira://playlist?list=PL1\"")
                .unwrap()
                .route,
            DeepLinkRoute::Playlist { id: "PL1".into() }
        );
        assert!(parse_deep_link_from_args(&["--silent"][..]).is_none());
    }

    #[test]
    fn path_quoting_and_protocol_values() {
        let exe = Path::new(r"C:\Program Files\Aira\Aira.exe");
        assert_eq!(quote_executable(exe), r#""C:\Program Files\Aira\Aira.exe""#);
        assert_eq!(
            protocol_open_command(exe),
            r#""C:\Program Files\Aira\Aira.exe" "%1""#
        );
        assert_eq!(
            protocol_icon_value(exe),
            r#""C:\Program Files\Aira\Aira.exe",0"#
        );
        assert_eq!(
            build_autostart_command(exe, false),
            r#""C:\Program Files\Aira\Aira.exe""#
        );
        assert_eq!(
            build_autostart_command(exe, true),
            r#""C:\Program Files\Aira\Aira.exe" --silent"#
        );
        // Embedded quotes/NULs are stripped so the command stays well-formed.
        assert_eq!(quote_executable_str("a\"b\0c"), "\"abc\"");

        assert!(command_matches_exe(
            r#""C:\Program Files\Aira\Aira.exe" "%1""#,
            exe
        ));
        assert!(command_matches_exe(
            r#""c:/program files/aira/aira.exe" "%1""#,
            exe
        ));
        assert!(!command_matches_exe(r#""C:\Other\App.exe" "%1""#, exe));
        assert!(!command_matches_exe("", exe));
    }

    #[test]
    fn protocol_scheme_validation_rejects_path_tricks() {
        assert!(protocol_scheme_valid("aira"));
        assert!(protocol_scheme_valid("wavora"));
        assert!(protocol_scheme_valid("a+b-c.d"));
        assert!(!protocol_scheme_valid(""));
        assert!(!protocol_scheme_valid("1aira"));
        assert!(!protocol_scheme_valid("aira\\..\\evil"));
        assert!(!protocol_scheme_valid("aira/sub"));
        assert!(!protocol_scheme_valid("aira://"));
        assert!(!protocol_scheme_valid(&"a".repeat(65)));
        assert!(register_protocol("../evil", Path::new(r"C:\Aira\Aira.exe")).is_err());
        assert!(query_protocol_command("../evil").is_err());
    }

    #[test]
    fn window_state_json_roundtrip_and_defaults() {
        let state = WindowState {
            x: -120,
            y: 45,
            width: 1600,
            height: 900,
            maximized: true,
        };
        let json = window_state_to_json(&state);
        assert!(json.contains("\"x\": -120"));
        assert!(json.contains("\"maximized\": true"));
        assert_eq!(window_state_from_json(&json).unwrap(), state);

        let defaults = window_state_from_json("{}").unwrap();
        assert_eq!(defaults, WindowState::default());
        assert_eq!(defaults.x, -1);
        assert_eq!(defaults.y, -1);
        assert_eq!(defaults.width, 1280);
        assert_eq!(defaults.height, 780);
        assert!(!defaults.maximized);

        let partial = window_state_from_json(
            r#"{ "width": 1024, "height": 700, "x": 10, "y": 20, "unknown": 5 }"#,
        )
        .unwrap();
        assert_eq!(
            partial,
            WindowState {
                x: 10,
                y: 20,
                width: 1024,
                height: 700,
                maximized: false
            }
        );
    }

    #[test]
    fn window_state_json_rejects_garbage() {
        assert!(window_state_from_json("").is_err());
        assert!(window_state_from_json("[]").is_err());
        assert!(window_state_from_json("{bad}").is_err());
        assert!(window_state_from_json("{\"x\": \"abc\"}").is_err());
        assert!(window_state_from_json("{\"width\": -5}").is_err());
        assert!(window_state_from_json("{\"maximized\": 1}").is_err());
        assert!(window_state_from_json("{\"x\": 1,}").is_ok());
    }

    #[test]
    fn window_state_position_validation_and_sanitizing() {
        let mut state = WindowState::default();
        assert!(!state.has_saved_position());

        state.x = 100;
        state.y = 200;
        assert!(state.has_saved_position());

        state.x = -32000;
        assert!(!state.has_saved_position());
        let cleaned = state.sanitized();
        assert_eq!((cleaned.x, cleaned.y), (-1, -1));

        let tiny = WindowState {
            x: 0,
            y: 0,
            width: 10,
            height: 5,
            maximized: false,
        }
        .sanitized();
        assert_eq!(
            (tiny.width, tiny.height),
            (MIN_WINDOW_WIDTH, MIN_WINDOW_HEIGHT)
        );
        assert_eq!((MIN_WINDOW_WIDTH, MIN_WINDOW_HEIGHT), (1191, 779));
        assert_eq!(WindowState::default().sanitized(), WindowState::default());
        assert!(WindowState::default().width >= MIN_WINDOW_WIDTH);
        assert!(WindowState::default().height >= MIN_WINDOW_HEIGHT);

        let huge = WindowState {
            width: 100_000,
            height: 100_000,
            ..WindowState::default()
        }
        .sanitized();
        assert_eq!(
            (huge.width, huge.height),
            (MAX_WINDOW_DIMENSION, MAX_WINDOW_DIMENSION)
        );
    }

    #[test]
    fn window_state_dpi_conversion_helpers() {
        // Slint saves physical pixels; LogicalSize restore must divide by the DPI scale.
        assert_eq!(physical_to_logical_px(1600, 1.25), 1280);
        assert_eq!(physical_to_logical_px(1920, 1.5), 1280);
        assert_eq!(physical_to_logical_px(1280, 1.0), 1280);
        assert_eq!(physical_to_logical_px(1280, 0.0), 1280);
        assert_eq!(physical_to_logical_px(1280, f32::NAN), 1280);
        assert_eq!(logical_to_physical_px(1280, 1.25), 1600);
        assert_eq!(logical_to_physical_px(1280, 1.5), 1920);
        assert_eq!(logical_to_physical_px(1280, -2.0), 1280);
        assert_eq!(logical_to_physical_px(0, 1.5), 0);

        let physical = WindowState {
            x: 120,
            y: 80,
            width: 1600,
            height: 975,
            maximized: false,
        };
        let logical = physical.physical_to_logical(1.25);
        assert_eq!((logical.width, logical.height), (1280, 780));
        assert_eq!((logical.x, logical.y), (120, 80));
        let back = logical.logical_to_physical(1.25);
        assert_eq!((back.width, back.height), (1600, 975));

        let fitted = WindowState {
            width: 2400,
            height: 1400,
            ..WindowState::default()
        }
        .fit_to_work_area(1920, 1080);
        assert_eq!((fitted.width, fitted.height), (1920, 1080));
    }

    #[test]
    fn window_state_file_roundtrip() {
        let path = sample_temp_path("roundtrip");
        let _ = std::fs::remove_file(&path);
        let state = WindowState {
            x: 16,
            y: 32,
            width: 1440,
            height: 810,
            maximized: true,
        };
        save_window_state_to(&path, &state).unwrap();
        let loaded = load_window_state_from(&path).unwrap();
        assert_eq!(loaded, Some(state));
        std::fs::remove_file(&path).ok();

        let missing = sample_temp_path("missing_dir_1");
        assert_eq!(load_window_state_from(&missing).unwrap(), None);

        let corrupt = sample_temp_path("corrupt");
        std::fs::write(&corrupt, b"not json").unwrap();
        assert_eq!(load_window_state_from(&corrupt).unwrap(), None);
        std::fs::remove_file(&corrupt).ok();
    }

    #[test]
    fn restore_state_moves_unusable_position_to_default() {
        let state = WindowState {
            x: -32000,
            y: -32000,
            width: 1280,
            height: 780,
            maximized: false,
        };
        let restored = restore_window_state_on_display(&state);
        assert_eq!(restored.x, -1);
        assert_eq!(restored.y, -1);
        assert_eq!(restored.width, 1280);
        assert_eq!(restored.maximized, false);

        let default = restore_window_state_on_display(&WindowState::default());
        assert_eq!(default, WindowState::default());
    }

    #[cfg(windows)]
    #[test]
    fn ensure_window_not_topmost_clears_topmost_style() {
        const GWL_EXSTYLE: i32 = -20;
        const WS_EX_TOPMOST: isize = 0x0000_0008;
        const WS_OVERLAPPEDWINDOW: u32 = 0x00CF_0000;
        const SWP_NOSIZE: u32 = 0x0001;
        const SWP_NOMOVE: u32 = 0x0002;
        const SWP_NOACTIVATE: u32 = 0x0010;
        let class = wide("STATIC");
        let title = wide("AiraTopmostTest");
        // Create it visible but far offscreen so the shell applies WS_EX_TOPMOST for real; the
        // window never appears on a monitor.
        let hwnd = unsafe {
            CreateWindowExW(
                0,
                class.as_ptr(),
                title.as_ptr(),
                WS_OVERLAPPEDWINDOW | 0x1000_0000, // WS_VISIBLE
                -32000,
                -32000,
                120,
                80,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        assert!(!hwnd.is_null(), "create offscreen test window");
        unsafe {
            let topmost = (-1isize) as WinHwnd;
            SetWindowPos(
                hwnd,
                topmost,
                0,
                0,
                0,
                0,
                SWP_NOSIZE | SWP_NOMOVE | SWP_NOACTIVATE,
            );
            let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
            if ex & WS_EX_TOPMOST == 0 {
                // Offscreen windows may defer the topmost flag on some shells; force the style
                // bit so the normalization helper is always exercised against a topmost window.
                SetWindowLongPtrW(hwnd, GWL_EXSTYLE, ex | WS_EX_TOPMOST);
            }
            assert_ne!(
                GetWindowLongPtrW(hwnd, GWL_EXSTYLE) & WS_EX_TOPMOST,
                0,
                "window should be topmost before the fix"
            );
        }
        super::ensure_window_not_topmost(hwnd as Hwnd);
        unsafe {
            assert_eq!(
                GetWindowLongPtrW(hwnd, GWL_EXSTYLE) & WS_EX_TOPMOST,
                0,
                "main-window normalization must clear WS_EX_TOPMOST"
            );
            DestroyWindow(hwnd);
        }
    }

    #[test]
    fn mouse_navigation_messages_decode_xbuttons_and_appcommands() {
        use super::{parse_appcommand_navigation, parse_xbutton_navigation, MouseNavDirection};
        assert_eq!(
            parse_xbutton_navigation(super::WM_XBUTTONDOWN, 0x0001_0000),
            Some(MouseNavDirection::Back)
        );
        assert_eq!(
            parse_xbutton_navigation(super::WM_XBUTTONUP, 0x0002_0000),
            Some(MouseNavDirection::Forward)
        );
        assert_eq!(
            parse_xbutton_navigation(super::WM_XBUTTONDOWN, 0x0003_0000),
            None
        );
        assert_eq!(
            parse_xbutton_navigation(super::WM_LBUTTONUP, 0x0001_0000),
            None
        );
        assert_eq!(
            parse_appcommand_navigation(1isize << 16),
            Some(MouseNavDirection::Back)
        );
        assert_eq!(
            parse_appcommand_navigation(2isize << 16),
            Some(MouseNavDirection::Forward)
        );
        // High flag nibble (FAPPCOMMAND_MASK) is ignored; command lives in the low 12 bits.
        assert_eq!(
            parse_appcommand_navigation((2isize | (0xF << 12)) << 16),
            Some(MouseNavDirection::Forward)
        );
        assert_eq!(parse_appcommand_navigation(3isize << 16), None);
        assert_eq!(parse_appcommand_navigation(0), None);
    }

    #[cfg(all(windows, target_pointer_width = "64"))]
    #[test]
    fn win32_struct_layout_matches_x64_headers() {
        assert_eq!(std::mem::size_of::<NotifyIconDataW>(), 976);
        assert_eq!(std::mem::size_of::<WndClassExW>(), 80);
        assert_eq!(std::mem::size_of::<CopyDataStruct>(), 24);
    }
}
