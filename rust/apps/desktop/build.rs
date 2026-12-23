//! Embed the Aira application icon into the Windows executable as an `RT_GROUP_ICON`
//! resource (id 1) so Explorer, shortcuts, the taskbar and the media flyout can read it
//! directly from the binary.
use std::path::{Path, PathBuf};
use std::process::Command;

fn find_rc() -> Option<PathBuf> {
    if let Ok(explicit) = std::env::var("RC") {
        let p = PathBuf::from(explicit);
        if p.is_file() {
            return Some(p);
        }
    }
    let target_arch = std::env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    let arch = match target_arch.as_str() {
        "aarch64" => "arm64",
        "x86" => "x86",
        _ => "x64",
    };
    let kits = [
        r"C:\Program Files (x86)\Windows Kits\10\bin",
        r"C:\Program Files\Windows Kits\10\bin",
    ];
    let mut candidates: Vec<PathBuf> = Vec::new();
    for root in kits {
        let Ok(entries) = std::fs::read_dir(root) else {
            continue;
        };
        for entry in entries.flatten() {
            let rc = entry.path().join(arch).join("rc.exe");
            if rc.is_file() {
                candidates.push(rc);
            }
        }
    }
    // Prefer the newest SDK version (directory names sort lexicographically well enough).
    candidates.sort();
    candidates.pop()
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=RC");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let manifest_dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let icon = manifest_dir.join("../../../composeApp/icon/circle_app_icon.ico");
    let icon = icon.canonicalize().unwrap_or(icon);
    println!("cargo:rerun-if-changed={}", icon.display());
    if !icon.is_file() {
        println!(
            "cargo:warning=Aira app icon not found at {}; exe icon not embedded",
            icon.display()
        );
        return;
    }
    let out_dir = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    let rc_path = out_dir.join("aira-desktop-icon.rc");
    let res_path = out_dir.join("aira-desktop-icon.res");
    let rc_source = format!(
        "1 ICON \"{}\"\n",
        icon.display().to_string().replace('\\', "\\\\")
    );
    if std::fs::write(&rc_path, rc_source).is_err() {
        println!("cargo:warning=could not write icon resource script");
        return;
    }
    let Some(rc_exe) = find_rc() else {
        println!("cargo:warning=Windows SDK rc.exe not found; exe icon not embedded");
        return;
    };
    match Command::new(&rc_exe)
        .args(["/nologo", "/fo"])
        .arg(&res_path)
        .arg(&rc_path)
        .output()
    {
        Ok(output) if output.status.success() && res_path.is_file() => {
            println!("cargo:rustc-link-arg={}", res_path.display());
        }
        Ok(output) => {
            println!(
                "cargo:warning=rc.exe failed ({}): {}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            );
        }
        Err(error) => {
            println!("cargo:warning=could not run rc.exe: {error}");
        }
    }
    // Keep the source path type used on non-Windows builds lint-clean.
    let _ = Path::new("");
}
