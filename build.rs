//! Build script: compile the Slint UI and embed the Windows application icon.
//!
//! The icon is compiled with the Windows Resource Compiler into a `.res` file
//! that the linker merges into the executable, so Explorer, the taskbar and
//! Alt-Tab show it without any runtime asset. When `rc.exe` cannot be found the
//! build continues without an icon rather than failing: the GUI itself is
//! unaffected, and a source-only checkout may legitimately lack the SDK.

use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    slint_build::compile("ui/main.slint").expect("Slint UI compilation failed");
    println!("cargo:rerun-if-changed=ui/main.slint");
    println!("cargo:rerun-if-changed=build.rs");

    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    println!("cargo:rerun-if-changed=assets/app.ico");
    println!("cargo:rerun-if-changed=assets/app.rc");
    if let Err(error) = embed_icon() {
        println!("cargo:warning=application icon was not embedded: {error}");
    }
}

fn embed_icon() -> Result<(), String> {
    let manifest_dir =
        PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").map_err(|error| error.to_string())?);
    let assets = manifest_dir.join("assets");
    let ico = assets.join("app.ico");
    let rc = assets.join("app.rc");
    if !ico.is_file() || !rc.is_file() {
        return Err(format!(
            "missing icon sources ({} or {})",
            ico.display(),
            rc.display()
        ));
    }
    let compiler = find_resource_compiler().ok_or_else(|| {
        "rc.exe was not found; install the Windows SDK to embed the EXE icon".to_string()
    })?;
    let out_dir = PathBuf::from(std::env::var("OUT_DIR").map_err(|error| error.to_string())?);
    let res = out_dir.join("app.res");
    // /nologo keeps CI logs clean; /fo names the output explicitly so the
    // script can live beside the icon instead of next to the crate root.
    let status = Command::new(&compiler)
        .arg("/nologo")
        .arg(format!("/fo{}", res.display()))
        .arg(&rc)
        .current_dir(&assets)
        .status()
        .map_err(|error| format!("failed to start {}: {error}", compiler.display()))?;
    if !status.success() {
        return Err(format!("rc.exe exited with {status}"));
    }
    println!("cargo:rustc-link-arg={}", res.display());
    Ok(())
}

/// Locate `rc.exe` from the Windows SDK.
///
/// The Visual Studio developer shell exports `WindowsSdkDir`; without it, the
/// newest SDK under the default install root is used, which is what the SDK
/// installer produces. Architecture is taken from the build target.
fn find_resource_compiler() -> Option<PathBuf> {
    if let Ok(sdk) = std::env::var("WindowsSdkDir") {
        let candidate = Path::new(&sdk).join("bin").join(host_arch()).join("rc.exe");
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    let kits = PathBuf::from(
        std::env::var("ProgramFiles(x86)")
            .unwrap_or_else(|_| r"C:\Program Files (x86)".to_string()),
    )
    .join("Windows Kits")
    .join("10")
    .join("bin");
    let mut versions: Vec<PathBuf> = std::fs::read_dir(&kits)
        .ok()?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.is_dir())
        .collect();
    // Highest SDK version first; the directory names sort lexicographically.
    versions.sort();
    versions.reverse();
    for version in versions {
        let candidate = version.join(host_arch()).join("rc.exe");
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn host_arch() -> &'static str {
    if cfg!(target_pointer_width = "64") {
        "x64"
    } else {
        "x86"
    }
}
