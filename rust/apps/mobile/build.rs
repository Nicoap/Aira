use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=android/EjsBridge.java");
    println!("cargo:rerun-if-changed=android/MediaBridge.java");
    println!("cargo:rerun-if-changed=android/PlaybackService.java");
    println!("cargo:rerun-if-changed=android/AiraActivity.java");
    println!("cargo:rerun-if-changed=android/LoginWebActivity.java");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("android") {
        println!("cargo:rustc-link-lib=log");
        // NDK r28 static C++ pieces (Skia) reference libc++ symbols; link the shared runtime
        // that is bundled in the APK via runtime_libs.
        println!("cargo:rustc-link-arg=-lc++_shared");
        build_ejs_dex();
    }
    let manifest_dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let out_dir = PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR"));
    let ui_po = manifest_dir.join("../../crates/ui/ui/translations/ru/LC_MESSAGES/aira-ui.po");
    println!("cargo:rerun-if-changed={}", ui_po.display());
    let tr_root = out_dir.join("mobile_translations");
    let ru_po_dir = tr_root.join("ru").join("LC_MESSAGES");
    let _ = std::fs::create_dir_all(&ru_po_dir);
    let mobile_po = manifest_dir.join("translations/ru.po");
    println!("cargo:rerun-if-changed={}", mobile_po.display());
    let combined = format!(
        "{}\n{}",
        std::fs::read_to_string(&ui_po).unwrap_or_default(),
        std::fs::read_to_string(&mobile_po).unwrap_or_default()
    );
    if !combined.trim().is_empty() {
        let _ = std::fs::write(ru_po_dir.join("aira-mobile.po"), combined);
    }
    let config = slint_build::CompilerConfiguration::new()
        .with_bundled_translations(tr_root)
        .with_default_translation_context(slint_build::DefaultTranslationContext::None)
        .with_debug_info(true);
    slint_build::compile_with_config("src/mobile.slint", config).expect("compile mobile Slint UI");
}

fn build_ejs_dex() {
    let out_dir = PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR"));
    let java_home = std::env::var_os("JAVA_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Program Files\Java\jdk-17"));
    let javac = java_home
        .join("bin")
        .join(if cfg!(windows) { "javac.exe" } else { "javac" });
    let jar = java_home
        .join("bin")
        .join(if cfg!(windows) { "jar.exe" } else { "jar" });
    let sdk = std::env::var_os("ANDROID_HOME")
        .or_else(|| std::env::var_os("ANDROID_SDK_ROOT"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Android\Sdk"));
    let android_jar = highest_subdir(&sdk.join("platforms"))
        .map(|p| p.join("android.jar"))
        .filter(|p| p.exists())
        .expect("Android platform android.jar not found (install platform 34)");
    let d8 = highest_subdir(&sdk.join("build-tools"))
        .map(|p| p.join(if cfg!(windows) { "d8.bat" } else { "d8" }))
        .filter(|p| p.exists())
        .expect("Android build-tools d8 not found");

    let classes = out_dir.join("ejs_classes");
    let _ = std::fs::remove_dir_all(&classes);
    std::fs::create_dir_all(&classes).expect("create ejs classes dir");
    let status = Command::new(&javac)
        .args([
            "-source",
            "8",
            "-target",
            "8",
            "-encoding",
            "UTF-8",
            "-classpath",
        ])
        .arg(&android_jar)
        .arg("-d")
        .arg(&classes)
        .arg("android/EjsBridge.java").arg("android/MediaBridge.java").arg("android/PlaybackService.java").arg("android/AiraActivity.java").arg("android/LoginWebActivity.java")
        .status()
        .expect("run javac for EjsBridge");
    assert!(status.success(), "EjsBridge.java compilation failed");

    let bridge_jar = out_dir.join("ejs_bridge.jar");
    let status = Command::new(&jar)
        .arg("cf")
        .arg(&bridge_jar)
        .arg("-C")
        .arg(&classes)
        .arg(".")
        .status()
        .expect("run jar for EjsBridge");
    assert!(status.success(), "packaging EjsBridge.jar failed");

    let dex_dir = out_dir.join("ejs_dex");
    let _ = std::fs::remove_dir_all(&dex_dir);
    std::fs::create_dir_all(&dex_dir).expect("create ejs dex dir");
    let mut command = if cfg!(windows) {
        let mut c = Command::new("cmd");
        c.arg("/C").arg(&d8);
        c
    } else {
        Command::new(&d8)
    };
    let status = command
        .arg("--min-api")
        .arg("26")
        .arg("--lib")
        .arg(&android_jar)
        .arg("--output")
        .arg(&dex_dir)
        .arg(&bridge_jar)
        .status()
        .expect("run d8 for EjsBridge");
    assert!(status.success(), "EjsBridge dex conversion failed");
    let dex = dex_dir.join("classes.dex");
    std::fs::copy(&dex, out_dir.join("ejs.dex")).expect("copy ejs.dex into OUT_DIR");
}

fn highest_subdir(root: &Path) -> Option<PathBuf> {
    let mut dirs: Vec<(String, PathBuf)> = std::fs::read_dir(root)
        .ok()?
        .filter_map(|e| e.ok())
        .filter(|e| e.path().is_dir())
        .map(|e| (e.file_name().to_string_lossy().to_string(), e.path()))
        .collect();
    dirs.sort_by(|a, b| b.0.cmp(&a.0));
    dirs.into_iter().map(|(_, p)| p).next()
}
