//! Embeds the Orrery icon, version information, and application manifest in the
//! Windows executable, so Explorer, the taskbar and Alt+Tab show the icon (gpui
//! gives its window class the icon group with ID 1), Properties › Details shows
//! name, version and publisher, and Windows applies PerMonitorV2 DPI awareness
//! (`gpui-kit` enables `gpui-fast/windows-manifest-provided-by-host`). See
//! `build/winres.rs`. Only for MSVC targets, whose linker takes `.res` files;
//! other Windows toolchains build without them.

use std::path::PathBuf;

#[path = "build/winres.rs"]
mod winres;

const ICO: &str = "assets/orrery.ico";

fn main() {
    println!("cargo:rerun-if-changed={ICO}");
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=build/winres.rs");
    let os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let env = std::env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    if os != "windows" {
        return;
    }
    if env != "msvc" {
        println!("cargo:warning=the icon and version info are embedded for MSVC targets only");
        return;
    }
    let var = |k: &str| std::env::var(k).unwrap_or_default();
    let part = |k: &str| var(k).parse::<u16>().unwrap_or(0);
    let version_text = var("CARGO_PKG_VERSION");
    // The first author, without an e-mail address (Cargo joins authors with ':').
    let authors = var("CARGO_PKG_AUTHORS");
    let first = authors.split(':').next().unwrap_or_default();
    let company = first
        .split('<')
        .next()
        .unwrap_or_default()
        .trim()
        .to_string();
    let copyright = format!("© {company}");
    let ico = std::fs::read(ICO).expect("read the icon");
    let res = winres::res(
        &ico,
        &winres::VersionInfo {
            version: [
                part("CARGO_PKG_VERSION_MAJOR"),
                part("CARGO_PKG_VERSION_MINOR"),
                part("CARGO_PKG_VERSION_PATCH"),
                0,
            ],
            version_text: &version_text,
            product: "Orrery",
            description: "Orrery",
            company: &company,
            copyright: &copyright,
            file_name: "orrery.exe",
        },
    )
    .expect("assets/orrery.ico is a valid icon file");
    let out = PathBuf::from(var("OUT_DIR")).join("orrery.res");
    std::fs::write(&out, res).expect("write orrery.res");
    println!("cargo:rustc-link-arg-bins={}", out.display());
}
