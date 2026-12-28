fn main() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("android") {
        println!("cargo:rustc-link-lib=log");
        // NDK r28 static C++ pieces (Skia) reference libc++ symbols; link the shared runtime
        // that is bundled in the APK via runtime_libs.
        println!("cargo:rustc-link-arg=-lc++_shared");
    }
    let config = slint_build::CompilerConfiguration::new()
        .with_default_translation_context(slint_build::DefaultTranslationContext::None)
        .with_debug_info(true);
    slint_build::compile_with_config("src/mobile.slint", config).expect("compile mobile Slint UI");
}
