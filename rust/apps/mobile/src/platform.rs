#[cfg(target_os = "android")]
mod android {
    use std::ffi::c_void;
    use std::path::PathBuf;
    use std::sync::OnceLock;

    static DATA_DIR: OnceLock<PathBuf> = OnceLock::new();
    static VM: OnceLock<usize> = OnceLock::new();

    pub fn data_dir() -> PathBuf { DATA_DIR.get().cloned().unwrap_or_else(|| PathBuf::from(".")) }
    pub fn vm_ptr() -> usize { VM.get().copied().unwrap_or(0) }

    #[unsafe(no_mangle)]
    pub fn android_main(app: slint::android::AndroidApp) {
        if let Some(path) = app.internal_data_path() { let _ = DATA_DIR.set(path); }
        let _ = VM.set(app.vm_as_ptr() as usize);
        slint::android::init(app).expect("init Slint Android backend");
        crate::start_mobile();
    }
}
#[cfg(target_os = "android")]
pub use android::android_main;
#[cfg(target_os = "android")]
pub use android::{data_dir, vm_ptr};

#[cfg(not(target_os = "android"))]
pub fn data_dir() -> std::path::PathBuf {
    std::env::var_os("AIRA_MOBILE_DATA_DIR").map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::env::temp_dir().join("aira-mobile-dev"))
}
#[cfg(not(target_os = "android"))]
pub fn vm_ptr() -> usize { 0 }
