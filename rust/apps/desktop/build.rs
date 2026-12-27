//! Embed the Aira application icon into the Windows executable as an `RT_GROUP_ICON`
//! resource (id 1) so Explorer, shortcuts, the taskbar and the media flyout can read it
//! directly from the binary.
use std::hash::{BuildHasher, RandomState};
use std::path::PathBuf;
use std::process::Command;

fn dotenv_property(text: &str, name: &str) -> Option<String> {
    text.trim_start_matches('\u{feff}')
        .lines()
        .rev()
        .find_map(|line| {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                return None;
            }
            let line = line
                .strip_prefix("export ")
                .map(str::trim_start)
                .unwrap_or(line);
            let (key, value) = line.split_once('=')?;
            if key.trim() != name {
                return None;
            }
            let mut value = value.trim();
            if value.len() >= 2 {
                let bytes = value.as_bytes();
                let quoted = (bytes[0] == b'"' && bytes[value.len() - 1] == b'"')
                    || (bytes[0] == b'\'' && bytes[value.len() - 1] == b'\'');
                if quoted {
                    value = &value[1..value.len() - 1];
                }
            }
            (!value.is_empty()).then(|| value.to_owned())
        })
}

fn embed_lastfm() {
    let manifest_dir = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap());
    let dotenv_path = manifest_dir.join("../../.env");
    println!("cargo:rerun-if-env-changed=LASTFM_API_KEY");
    println!("cargo:rerun-if-env-changed=LASTFM_API_SECRET");
    println!("cargo:rerun-if-changed={}", dotenv_path.display());

    let dotenv = std::fs::read_to_string(&dotenv_path).unwrap_or_default();
    let get = |name: &str| {
        std::env::var(name)
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
            .or_else(|| dotenv_property(&dotenv, name))
    };

    // Both halves ship together. This only prevents casual plaintext searches.
    let mut blob = Vec::new();
    if let (Some(key), Some(secret)) = (get("LASTFM_API_KEY"), get("LASTFM_API_SECRET")) {
        let masks = RandomState::new();
        for (i, byte) in key.bytes().chain([0]).chain(secret.bytes()).enumerate() {
            let mask = masks.hash_one(i) as u8;
            blob.extend([mask, byte ^ mask]);
        }
    } else {
        println!("cargo:warning=Building without bundled Last.fm credentials");
    }
    let out = PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    std::fs::write(out.join("lastfm.bin"), blob).expect("write Last.fm resource");
}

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
    embed_lastfm();
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=RC");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let manifest_dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let icon = manifest_dir.join("assets/aira.ico");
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
}
