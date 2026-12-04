//! Embeds the Orrery icon in the Windows executable, so Explorer, the taskbar and
//! Alt+Tab show it: gpui gives its window class the icon group with ID 1.
//!
//! The compiled resource file (`.res`) is written here from `assets/orrery.ico`
//! and handed to the MSVC linker, which takes `.res` files directly; no resource
//! compiler or extra crate needed. Other Windows toolchains build without the icon.

use std::path::PathBuf;

const ICO: &str = "assets/orrery.ico";

fn main() {
    println!("cargo:rerun-if-changed={ICO}");
    println!("cargo:rerun-if-changed=build.rs");
    let os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let env = std::env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    if os != "windows" {
        return;
    }
    if env != "msvc" {
        println!("cargo:warning=the window icon is embedded for MSVC targets only");
        return;
    }
    let ico = std::fs::read(ICO).expect("read the icon");
    let res = res_from_ico(&ico).expect("assets/orrery.ico is a valid icon file");
    let out = PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR")).join("orrery.res");
    std::fs::write(&out, res).expect("write orrery.res");
    println!("cargo:rustc-link-arg-bins={}", out.display());
}

const RT_ICON: u16 = 3;
const RT_GROUP_ICON: u16 = 14;
/// Memory flags as resource compilers write them: MOVEABLE | DISCARDABLE for
/// the images, plus PURE for the group.
const ICON_FLAGS: u16 = 0x1010;
const GROUP_FLAGS: u16 = 0x1030;
const LANG_EN_US: u16 = 0x0409;

/// One image of the .ico: its directory entry (without the file offset) and bytes.
struct Image<'a> {
    entry: [u8; 12],
    data: &'a [u8],
}

fn u16_at(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(at..at + 2)?.try_into().ok()?))
}

fn u32_at(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

/// The .res file: an empty header (which marks a 32-bit .res), one RT_ICON per
/// image (IDs 1..), and the RT_GROUP_ICON with ID 1 that lists them.
fn res_from_ico(ico: &[u8]) -> Option<Vec<u8>> {
    if u16_at(ico, 0)? != 0 || u16_at(ico, 2)? != 1 {
        return None;
    }
    let count = u16_at(ico, 4)? as usize;
    let mut images = Vec::with_capacity(count);
    for i in 0..count {
        let e = 6 + i * 16;
        let size = u32_at(ico, e + 8)? as usize;
        let offset = u32_at(ico, e + 12)? as usize;
        images.push(Image {
            entry: ico.get(e..e + 12)?.try_into().ok()?,
            data: ico.get(offset..offset.checked_add(size)?)?,
        });
    }
    if images.is_empty() {
        return None;
    }

    let mut res = Vec::new();
    resource(&mut res, 0, 0, 0, 0, &[]);
    for (i, image) in images.iter().enumerate() {
        resource(
            &mut res,
            RT_ICON,
            i as u16 + 1,
            ICON_FLAGS,
            LANG_EN_US,
            image.data,
        );
    }
    let mut group = Vec::new();
    group.extend_from_slice(&0u16.to_le_bytes());
    group.extend_from_slice(&1u16.to_le_bytes());
    group.extend_from_slice(&(images.len() as u16).to_le_bytes());
    for (i, image) in images.iter().enumerate() {
        // Width, height, colours, reserved, planes, bit count, size (12 bytes as
        // in the .ico), then the RT_ICON ID instead of the file offset.
        group.extend_from_slice(&image.entry);
        group.extend_from_slice(&(i as u16 + 1).to_le_bytes());
    }
    resource(&mut res, RT_GROUP_ICON, 1, GROUP_FLAGS, LANG_EN_US, &group);
    Some(res)
}

/// One resource entry with numeric type and name, padded to 4 bytes.
fn resource(res: &mut Vec<u8>, kind: u16, name: u16, flags: u16, lang: u16, data: &[u8]) {
    res.extend_from_slice(&(data.len() as u32).to_le_bytes());
    res.extend_from_slice(&32u32.to_le_bytes()); // header size
    res.extend_from_slice(&0xFFFFu16.to_le_bytes());
    res.extend_from_slice(&kind.to_le_bytes());
    res.extend_from_slice(&0xFFFFu16.to_le_bytes());
    res.extend_from_slice(&name.to_le_bytes());
    res.extend_from_slice(&0u32.to_le_bytes()); // data version
    res.extend_from_slice(&flags.to_le_bytes());
    res.extend_from_slice(&lang.to_le_bytes());
    res.extend_from_slice(&0u32.to_le_bytes()); // version
    res.extend_from_slice(&0u32.to_le_bytes()); // characteristics
    res.extend_from_slice(data);
    while !res.len().is_multiple_of(4) {
        res.push(0);
    }
}
