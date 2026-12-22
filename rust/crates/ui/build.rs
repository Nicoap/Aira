fn main() {
    // Bundle gettext .po catalogs from ui/translations/<lang>/LC_MESSAGES/aira-ui.po so the host
    // can switch UI language at runtime with slint::select_bundled_translation(lang).
    // Keep element debug info in generated code so Slint's accessibility tree (and headless
    // ElementQuery tests for labels/row geometry) works regardless of build profile.
    let config = slint_build::CompilerConfiguration::new()
        .with_bundled_translations("ui/translations")
        .with_default_translation_context(slint_build::DefaultTranslationContext::None)
        .with_debug_info(true);
    slint_build::compile_with_config("ui/app.slint", config).expect("compile Slint UI");
}
