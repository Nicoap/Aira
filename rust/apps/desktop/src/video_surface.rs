//! Native child window embedded inside Aira's main Slint window that hosts libmpv's
//! video output. Mirrors Kotlin's inline video surface: mpv is attached with `wid=<host>`,
//! so the video renders inside Aira (Now Playing compact/maximized artwork area or Zen)
//! instead of a separate top-level "Aira Video" window.

/// Video region in the main window's client area, in physical pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VideoRect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl VideoRect {
    /// Convert Slint logical coordinates to a physical client-area rectangle.
    pub fn from_logical(
        x: f32,
        y: f32,
        width: f32,
        height: f32,
        scale_factor: f32,
    ) -> Option<Self> {
        if ![x, y, width, height, scale_factor]
            .iter()
            .all(|v| v.is_finite())
            || scale_factor <= 0.0
        {
            return None;
        }
        let x = (x * scale_factor).round();
        let y = (y * scale_factor).round();
        let width = (width * scale_factor).round();
        let height = (height * scale_factor).round();
        if width < 8.0 || height < 8.0 {
            return None;
        }
        Some(Self {
            x: x as i32,
            y: y as i32,
            width: width as i32,
            height: height as i32,
        })
    }

    /// Clip the rectangle to the parent client area so a child HWND never escapes the window.
    pub fn clamp_to(self, client_width: i32, client_height: i32) -> Option<Self> {
        if client_width < 8 || client_height < 8 {
            return None;
        }
        let x0 = self.x.max(0);
        let y0 = self.y.max(0);
        let x1 = self.x.saturating_add(self.width).min(client_width);
        let y1 = self.y.saturating_add(self.height).min(client_height);
        if x1 - x0 < 8 || y1 - y0 < 8 {
            return None;
        }
        Some(Self {
            x: x0,
            y: y0,
            width: x1 - x0,
            height: y1 - y0,
        })
    }
}

/// Fit a 16:9 rectangle centered inside `(box_w, box_h)` — same rule as Kotlin
/// `NowPlayingMaximizedScreen.PlayerBlock` for video mode. Pure helper used by tests and
/// mirrors the Slint layout formula.
#[cfg(test)]
pub fn fit_16_9(box_w: f32, box_h: f32) -> (f32, f32) {
    if !(box_w > 0.0 && box_h > 0.0) {
        return (0.0, 0.0);
    }
    let by_width = box_w * 9.0 / 16.0;
    if by_width <= box_h {
        (box_w, by_width)
    } else {
        (box_h * 16.0 / 9.0, box_h)
    }
}

#[cfg(windows)]
mod win {
    use super::VideoRect;
    use std::ffi::c_void;
    use std::sync::OnceLock;

    type Hwnd = *mut c_void;
    type Handle = *mut c_void;

    #[repr(C)]
    struct WndClassExW {
        cb_size: u32,
        style: u32,
        wnd_proc: Option<unsafe extern "system" fn(Hwnd, u32, usize, isize) -> isize>,
        cls_extra: i32,
        wnd_extra: i32,
        instance: Handle,
        icon: Handle,
        cursor: Handle,
        background: Handle,
        menu_name: *const u16,
        class_name: *const u16,
        icon_small: Handle,
    }

    #[repr(C)]
    struct Rect {
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetModuleHandleW(name: *const u16) -> Handle;
        fn GetLastError() -> u32;
    }

    #[link(name = "user32")]
    extern "system" {
        fn RegisterClassExW(class: *const WndClassExW) -> u16;
        fn CreateWindowExW(
            ex_style: u32,
            class_name: *const u16,
            window_name: *const u16,
            style: u32,
            x: i32,
            y: i32,
            width: i32,
            height: i32,
            parent: Hwnd,
            menu: Handle,
            instance: Handle,
            param: *mut c_void,
        ) -> Hwnd;
        fn DestroyWindow(hwnd: Hwnd) -> i32;
        fn DefWindowProcW(hwnd: Hwnd, msg: u32, wparam: usize, lparam: isize) -> isize;
        fn ShowWindow(hwnd: Hwnd, cmd: i32) -> i32;
        fn SetWindowPos(
            hwnd: Hwnd,
            insert_after: Hwnd,
            x: i32,
            y: i32,
            cx: i32,
            cy: i32,
            flags: u32,
        ) -> i32;
        fn GetClientRect(hwnd: Hwnd, rect: *mut Rect) -> i32;
        fn GetParent(hwnd: Hwnd) -> Hwnd;
        fn EnumChildWindows(
            parent: Hwnd,
            callback: Option<unsafe extern "system" fn(Hwnd, isize) -> i32>,
            lparam: isize,
        ) -> i32;
    }

    struct ResizeCtx {
        host: Hwnd,
        width: i32,
        height: i32,
    }

    unsafe extern "system" fn resize_direct_child(child: Hwnd, lparam: isize) -> i32 {
        if lparam == 0 {
            return 1;
        }
        let ctx = &*(lparam as *const ResizeCtx);
        if GetParent(child) == ctx.host {
            // libmpv's video window is a child of our host and does not track host resizes by
            // itself, so keep it covering the full host client area (aspect handled by mpv's
            // letterboxing inside its own window).
            SetWindowPos(
                child,
                std::ptr::null_mut(),
                0,
                0,
                ctx.width,
                ctx.height,
                SWP_NOACTIVATE | SWP_NOZORDER,
            );
        }
        1
    }

    #[link(name = "gdi32")]
    extern "system" {
        fn GetStockObject(index: i32) -> Handle;
    }

    const WS_CHILD: u32 = 0x4000_0000;
    const WS_CLIPSIBLINGS: u32 = 0x0400_0000;
    const WS_CLIPCHILDREN: u32 = 0x0200_0000;
    const SWP_NOZORDER: u32 = 0x0004;
    const SWP_NOACTIVATE: u32 = 0x0010;
    const SWP_SHOWWINDOW: u32 = 0x0040;
    const SW_HIDE: i32 = 0;
    const ERROR_CLASS_ALREADY_EXISTS: u32 = 1410;
    const BLACK_BRUSH: i32 = 4;
    const HWND_TOP: Hwnd = std::ptr::null_mut();

    static CLASS_REGISTERED: OnceLock<bool> = OnceLock::new();

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    unsafe extern "system" fn host_wnd_proc(
        hwnd: Hwnd,
        msg: u32,
        wparam: usize,
        lparam: isize,
    ) -> isize {
        DefWindowProcW(hwnd, msg, wparam, lparam)
    }

    fn ensure_class() -> Result<(), String> {
        let ok = *CLASS_REGISTERED.get_or_init(|| {
            let class_name = wide("AiraVideoHost");
            let instance = unsafe { GetModuleHandleW(std::ptr::null()) };
            let wc = WndClassExW {
                cb_size: std::mem::size_of::<WndClassExW>() as u32,
                style: 0x0002 | 0x0001, // CS_HREDRAW | CS_VREDRAW
                wnd_proc: Some(host_wnd_proc),
                cls_extra: 0,
                wnd_extra: 0,
                instance,
                icon: std::ptr::null_mut(),
                cursor: std::ptr::null_mut(),
                background: unsafe { GetStockObject(BLACK_BRUSH) },
                menu_name: std::ptr::null(),
                class_name: class_name.as_ptr(),
                icon_small: std::ptr::null_mut(),
            };
            let atom = unsafe { RegisterClassExW(&wc) };
            atom != 0 || unsafe { GetLastError() } == ERROR_CLASS_ALREADY_EXISTS
        });
        if ok {
            Ok(())
        } else {
            Err(format!(
                "RegisterClassExW(AiraVideoHost) failed: {}",
                std::io::Error::last_os_error()
            ))
        }
    }

    pub struct Host {
        hwnd: Hwnd,
        parent: Hwnd,
        visible: bool,
        last_rect: Option<VideoRect>,
    }

    impl Host {
        pub fn create(parent: isize) -> Result<Self, String> {
            if parent == 0 {
                return Err("main window has no native handle".to_string());
            }
            ensure_class()?;
            let class_name = wide("AiraVideoHost");
            let window_name = wide("Aira Video Surface");
            let instance = unsafe { GetModuleHandleW(std::ptr::null()) };
            let hwnd = unsafe {
                CreateWindowExW(
                    0,
                    class_name.as_ptr(),
                    window_name.as_ptr(),
                    WS_CHILD | WS_CLIPSIBLINGS | WS_CLIPCHILDREN,
                    0,
                    0,
                    16,
                    16,
                    parent as Hwnd,
                    std::ptr::null_mut(),
                    instance,
                    std::ptr::null_mut(),
                )
            };
            if hwnd.is_null() {
                return Err(format!(
                    "CreateWindowExW(AiraVideoHost) failed: {}",
                    std::io::Error::last_os_error()
                ));
            }
            Ok(Self {
                hwnd,
                parent: parent as Hwnd,
                visible: false,
                last_rect: None,
            })
        }

        pub fn hwnd(&self) -> isize {
            self.hwnd as isize
        }

        pub fn apply(&mut self, visible: bool, rect: Option<VideoRect>) {
            let clamped = if visible {
                rect.and_then(|r| {
                    let mut client = Rect {
                        left: 0,
                        top: 0,
                        right: 0,
                        bottom: 0,
                    };
                    let ok = unsafe { GetClientRect(self.parent, &mut client) };
                    if ok == 0 {
                        None
                    } else {
                        r.clamp_to(client.right - client.left, client.bottom - client.top)
                    }
                })
            } else {
                None
            };
            let Some(rect) = clamped else {
                if self.visible {
                    unsafe {
                        ShowWindow(self.hwnd, SW_HIDE);
                    }
                    self.visible = false;
                    self.last_rect = None;
                }
                return;
            };
            if self.visible && self.last_rect == Some(rect) {
                return;
            }
            unsafe {
                // HWND_TOP keeps the video above Slint's own client surface within the same parent.
                SetWindowPos(
                    self.hwnd,
                    HWND_TOP,
                    rect.x,
                    rect.y,
                    rect.width,
                    rect.height,
                    SWP_NOACTIVATE | SWP_SHOWWINDOW,
                );
                if !self.visible {
                    ShowWindow(self.hwnd, 5); // SW_SHOW
                }
                // Keep libmpv's child video window filling the resized host on first show and on
                // every geometry change (win32 does not auto-resize child windows).
                let mut ctx = ResizeCtx {
                    host: self.hwnd,
                    width: rect.width,
                    height: rect.height,
                };
                let _ = EnumChildWindows(
                    self.hwnd,
                    Some(resize_direct_child),
                    &mut ctx as *mut ResizeCtx as isize,
                );
            }
            self.visible = true;
            self.last_rect = Some(rect);
        }
    }

    impl Drop for Host {
        fn drop(&mut self) {
            unsafe {
                DestroyWindow(self.hwnd);
            }
        }
    }
}

#[cfg(windows)]
pub struct VideoSurface {
    host: win::Host,
}

#[cfg(windows)]
impl VideoSurface {
    pub fn create(parent_hwnd: isize) -> Result<Self, String> {
        Ok(Self {
            host: win::Host::create(parent_hwnd)?,
        })
    }

    /// Native handle passed to libmpv as the `wid` option.
    pub fn hwnd(&self) -> isize {
        self.host.hwnd()
    }

    /// Position/show or hide the native video surface. Hides it when `visible` is false or the
    /// rectangle is unusable so no stale window remains over the UI.
    pub fn apply(&mut self, visible: bool, rect: Option<VideoRect>) {
        self.host.apply(visible, rect);
    }
}

#[cfg(not(windows))]
pub struct VideoSurface;

#[cfg(not(windows))]
impl VideoSurface {
    pub fn create(_parent_hwnd: isize) -> Result<Self, String> {
        Err("embedded video surface is only implemented on Windows".to_string())
    }

    pub fn hwnd(&self) -> isize {
        0
    }

    pub fn apply(&mut self, _visible: bool, _rect: Option<VideoRect>) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn logical_rect_scales_to_physical_pixels() {
        let rect = VideoRect::from_logical(10.0, 20.0, 640.0, 360.0, 1.5).unwrap();
        assert_eq!(
            rect,
            VideoRect {
                x: 15,
                y: 30,
                width: 960,
                height: 540
            }
        );
        assert!(VideoRect::from_logical(f32::NAN, 0.0, 100.0, 100.0, 1.0).is_none());
        assert!(VideoRect::from_logical(0.0, 0.0, 0.0, 100.0, 1.0).is_none());
        assert!(VideoRect::from_logical(0.0, 0.0, 100.0, 100.0, 0.0).is_none());
    }

    #[test]
    fn rect_is_clamped_to_the_parent_client_area() {
        let rect = VideoRect {
            x: -20,
            y: 10,
            width: 200,
            height: 100,
        };
        assert_eq!(
            rect.clamp_to(160, 90),
            Some(VideoRect {
                x: 0,
                y: 10,
                width: 160,
                height: 80
            })
        );
        let outside = VideoRect {
            x: 300,
            y: 10,
            width: 100,
            height: 100,
        };
        assert_eq!(outside.clamp_to(160, 90), None);
    }

    #[test]
    fn fit_16_9_matches_kotlin_player_block() {
        assert_eq!(fit_16_9(640.0, 500.0), (640.0, 360.0));
        assert_eq!(fit_16_9(1000.0, 270.0), (480.0, 270.0));
        assert_eq!(fit_16_9(0.0, 100.0), (0.0, 0.0));
    }

    #[cfg(windows)]
    #[test]
    #[allow(clashing_extern_declarations)]
    fn host_is_a_child_window_of_the_parent_and_hides() {
        #[link(name = "user32")]
        extern "system" {
            fn CreateWindowExW(
                ex_style: u32,
                class_name: *const u16,
                window_name: *const u16,
                style: u32,
                x: i32,
                y: i32,
                width: i32,
                height: i32,
                parent: *mut std::ffi::c_void,
                menu: *mut std::ffi::c_void,
                instance: *mut std::ffi::c_void,
                param: *mut std::ffi::c_void,
            ) -> *mut std::ffi::c_void;
            fn DestroyWindow(hwnd: *mut std::ffi::c_void) -> i32;
            fn GetParent(hwnd: *mut std::ffi::c_void) -> *mut std::ffi::c_void;
            fn GetWindowLongPtrW(hwnd: *mut std::ffi::c_void, index: i32) -> isize;
            fn IsWindowVisible(hwnd: *mut std::ffi::c_void) -> i32;
            fn GetWindowRect(hwnd: *mut std::ffi::c_void, rect: *mut [i32; 4]) -> i32;
            fn MoveWindow(
                hwnd: *mut std::ffi::c_void,
                x: i32,
                y: i32,
                width: i32,
                height: i32,
                repaint: i32,
            ) -> i32;
        }
        let wide = |s: &str| -> Vec<u16> { s.encode_utf16().chain(std::iter::once(0)).collect() };
        let class = wide("STATIC");
        let title = wide("AiraVideoHostTestParent");
        let parent = unsafe {
            CreateWindowExW(
                0,
                class.as_ptr(),
                title.as_ptr(),
                0x00CF_0000, // WS_OVERLAPPEDWINDOW, not visible
                0,
                0,
                320,
                240,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        assert!(!parent.is_null());
        unsafe {
            MoveWindow(parent, 0, 0, 320, 240, 0);
        }
        let mut surface = VideoSurface::create(parent as isize).expect("create host child");
        let has_visible_style = |hwnd: *mut std::ffi::c_void| -> bool {
            (unsafe { GetWindowLongPtrW(hwnd, -16) } & 0x1000_0000) != 0
        };
        unsafe {
            assert_eq!(GetParent(surface.hwnd() as *mut _), parent);
            let style = GetWindowLongPtrW(surface.hwnd() as *mut _, -16);
            assert_ne!(style & 0x4000_0000, 0, "host must be a WS_CHILD window");
            assert!(!has_visible_style(surface.hwnd() as *mut _));
            // The parent itself is hidden, so IsWindowVisible would be false regardless of the
            // child's own WS_VISIBLE bit; inspect the host style bit instead.
            assert_eq!(IsWindowVisible(surface.hwnd() as *mut _), 0);
        }
        surface.apply(
            true,
            Some(VideoRect {
                x: 16,
                y: 24,
                width: 160,
                height: 90,
            }),
        );
        unsafe {
            assert!(has_visible_style(surface.hwnd() as *mut _));
            // Simulate libmpv's child video window and ensure host resizes keep it filling the host.
            let child = CreateWindowExW(
                0,
                class.as_ptr(),
                wide("mpvChild").as_ptr(),
                0x4000_0000 | 0x1000_0000, // WS_CHILD | WS_VISIBLE
                0,
                0,
                10,
                10,
                surface.hwnd() as *mut _,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            );
            assert!(!child.is_null());
            assert_eq!(GetParent(child), surface.hwnd() as *mut _);
            surface.apply(
                true,
                Some(VideoRect {
                    x: 10,
                    y: 10,
                    width: 200,
                    height: 120,
                }),
            );
            let mut rc = [0i32; 4];
            assert_ne!(GetWindowRect(child, &mut rc), 0);
            assert_eq!((rc[2] - rc[0], rc[3] - rc[1]), (200, 120));
        }
        surface.apply(false, None);
        unsafe {
            assert!(!has_visible_style(surface.hwnd() as *mut _));
            drop(surface);
            DestroyWindow(parent);
        }
    }
}
