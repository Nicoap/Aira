#[cfg(target_os = "android")]
mod android {
    use std::ffi::{c_char, c_int, CString};
    use std::path::PathBuf;
    use std::sync::OnceLock;

    static DATA_DIR: OnceLock<PathBuf> = OnceLock::new();
    static VM: OnceLock<usize> = OnceLock::new();

    unsafe extern "C" { fn __android_log_write(prio: c_int, tag: *const c_char, text: *const c_char) -> c_int; }
    pub fn log(msg: &str) {
        let Ok(tag) = CString::new("AiraRust") else { return; };
        let text = CString::new(msg.replace('\0', " ")).unwrap_or_default();
        unsafe { __android_log_write(4, tag.as_ptr(), text.as_ptr()); }
    }

    pub fn data_dir() -> PathBuf { DATA_DIR.get().cloned().unwrap_or_else(|| PathBuf::from(".")) }
    pub fn vm_ptr() -> usize { VM.get().copied().unwrap_or(0) }

    #[unsafe(no_mangle)]
    pub fn android_main(app: slint::android::AndroidApp) {
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| { log(&format!("PANIC: {info}")); prev(info); }));
        log("android_main: entered");
        if let Some(path) = app.internal_data_path() { log(&format!("data_dir={}", path.display())); let _ = DATA_DIR.set(path); }
        else { log("internal_data_path is None"); }
        let vm_ptr = app.vm_as_ptr() as usize;
        let activity_ptr = app.activity_as_ptr() as usize;
        let _ = VM.set(vm_ptr);
        if let Err(e) = slint::android::init(app) { log(&format!("slint init failed: {e:?}")); return; }
        log("slint android backend initialized");
        crate::ejs_bridge::init(vm_ptr, activity_ptr);
        crate::start_mobile();
        log("android_main: finished");
    }
}
#[cfg(target_os = "android")]
pub use android::android_main;
#[cfg(target_os = "android")]
pub use android::{data_dir, log, vm_ptr};

#[cfg(not(target_os = "android"))]
pub fn data_dir() -> std::path::PathBuf {
    std::env::var_os("AIRA_MOBILE_DATA_DIR").map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::env::temp_dir().join("aira-mobile-dev"))
}
#[cfg(not(target_os = "android"))]
pub fn log(_msg: &str) {}
#[cfg(not(target_os = "android"))]
pub fn vm_ptr() -> usize { 0 }
