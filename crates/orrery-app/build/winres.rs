//! Writes a compiled Windows resource file (`.res`) holding the app icon and the
//! version information, as a resource compiler would (the output is byte-identical
//! to llvm-rc's for the equivalent `.rc`). The MSVC linker takes `.res` files as
//! input, so no resource compiler or extra crate is needed.
//!
//! Used by `build.rs`, and compiled into the app's tests to check the layout.

const RT_ICON: u16 = 3;
const RT_GROUP_ICON: u16 = 14;
const RT_VERSION: u16 = 16;
const RT_MANIFEST: u16 = 24;
/// Memory flags as resource compilers write them: MOVEABLE | DISCARDABLE for
/// the icon images, plus PURE for the group; MOVEABLE | PURE for the version
/// and manifest.
const ICON_FLAGS: u16 = 0x1010;
const GROUP_FLAGS: u16 = 0x1030;
const VERSION_FLAGS: u16 = 0x0030;
const MANIFEST_FLAGS: u16 = 0x0030;
const LANG_EN_US: u16 = 0x0409;
const CODEPAGE_UNICODE: u16 = 1200;

/// Application manifest matching GPUI's expectations (`gpui-kit` enables
/// `gpui-fast/windows-manifest-provided-by-host`, so Orrery embeds this
/// itself): PerMonitorV2 DPI awareness, Windows 10/11 compatibility, SegmentHeap,
/// and Common Controls v6.
const WINDOWS_MANIFEST: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <trustInfo xmlns="urn:schemas-microsoft-com:asm.v3">
    <security>
      <requestedPrivileges>
        <requestedExecutionLevel level="asInvoker" uiAccess="false"/>
      </requestedPrivileges>
    </security>
  </trustInfo>
  <compatibility xmlns="urn:schemas-microsoft-com:compatibility.v1">
    <application>
      <!-- Windows 10 and Windows 11 -->
      <supportedOS Id="{8e0f7a12-bfb3-4fe8-b9a5-48fd50a15a9a}"/>
    </application>
  </compatibility>
  <application xmlns="urn:schemas-microsoft-com:asm.v3">
    <windowsSettings>
      <dpiAware xmlns="http://schemas.microsoft.com/SMI/2005/WindowsSettings">true/pm</dpiAware>
      <dpiAwareness xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">PerMonitorV2</dpiAwareness>
      <heapType xmlns="http://schemas.microsoft.com/SMI/2020/WindowsSettings">SegmentHeap</heapType>
    </windowsSettings>
  </application>
  <dependency>
    <dependentAssembly>
      <assemblyIdentity
        type="win32"
        name="Microsoft.Windows.Common-Controls"
        version="6.0.0.0"
        processorArchitecture="*"
        publicKeyToken="6595b64144ccf1df"
      />
    </dependentAssembly>
  </dependency>
</assembly>
"#;

/// What Explorer shows under Properties › Details.
pub struct VersionInfo<'a> {
    /// Major, minor, patch, build.
    pub version: [u16; 4],
    pub version_text: &'a str,
    pub product: &'a str,
    pub description: &'a str,
    pub company: &'a str,
    pub copyright: &'a str,
    pub file_name: &'a str,
}

/// The `.res` file: the empty header that marks a 32-bit `.res`, one RT_ICON per
/// image of the `.ico` (IDs 1..), the RT_GROUP_ICON with ID 1 listing them (the
/// one gpui loads for its window class), and the version with ID 1.
/// `None` if `ico` is not an icon file.
pub fn res(ico: &[u8], version: &VersionInfo) -> Option<Vec<u8>> {
    let images = ico_images(ico)?;
    let mut res = Vec::new();
    resource(&mut res, 0, 0, 0, 0, &[]);
    for (i, (_, data)) in images.iter().enumerate() {
        resource(
            &mut res,
            RT_ICON,
            i as u16 + 1,
            ICON_FLAGS,
            LANG_EN_US,
            data,
        );
    }
    let mut group = Vec::new();
    group.extend_from_slice(&0u16.to_le_bytes());
    group.extend_from_slice(&1u16.to_le_bytes());
    group.extend_from_slice(&(images.len() as u16).to_le_bytes());
    for (i, (entry, _)) in images.iter().enumerate() {
        // Width, height, colours, reserved, planes, bit count, size (12 bytes as
        // in the .ico), then the RT_ICON ID instead of the file offset.
        group.extend_from_slice(entry);
        group.extend_from_slice(&(i as u16 + 1).to_le_bytes());
    }
    resource(&mut res, RT_GROUP_ICON, 1, GROUP_FLAGS, LANG_EN_US, &group);
    resource(
        &mut res,
        RT_VERSION,
        1,
        VERSION_FLAGS,
        LANG_EN_US,
        &version_info(version),
    );
    resource(
        &mut res,
        RT_MANIFEST,
        1,
        MANIFEST_FLAGS,
        LANG_EN_US,
        WINDOWS_MANIFEST.as_bytes(),
    );
    Some(res)
}

fn u16_at(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(at..at + 2)?.try_into().ok()?))
}

fn u32_at(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

/// Each image of an `.ico`: its directory entry without the file offset, and its bytes.
fn ico_images(ico: &[u8]) -> Option<Vec<([u8; 12], &[u8])>> {
    if u16_at(ico, 0)? != 0 || u16_at(ico, 2)? != 1 {
        return None;
    }
    let count = u16_at(ico, 4)? as usize;
    let mut images = Vec::with_capacity(count);
    for i in 0..count {
        let e = 6 + i * 16;
        let size = u32_at(ico, e + 8)? as usize;
        let offset = u32_at(ico, e + 12)? as usize;
        images.push((
            ico.get(e..e + 12)?.try_into().ok()?,
            ico.get(offset..offset.checked_add(size)?)?,
        ));
    }
    (!images.is_empty()).then_some(images)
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
    pad4(res);
}

fn pad4(b: &mut Vec<u8>) {
    while !b.len().is_multiple_of(4) {
        b.push(0);
    }
}

fn utf16z(s: &str) -> Vec<u8> {
    s.encode_utf16()
        .chain([0])
        .flat_map(u16::to_le_bytes)
        .collect()
}

enum Value<'a> {
    None,
    Binary(&'a [u8]),
    Text(&'a str),
}

/// A version block: length, value length, type, key, value, then the children,
/// each starting on a 4-byte boundary. Text values count their length in UTF-16
/// units including the terminator, binary ones in bytes.
fn block(key: &str, value: Value, children: &[Vec<u8>]) -> Vec<u8> {
    let (value_len, kind, bytes) = match value {
        Value::None => (0, 1, Vec::new()),
        Value::Binary(b) => (b.len(), 0, b.to_vec()),
        Value::Text(t) => (t.encode_utf16().count() + 1, 1, utf16z(t)),
    };
    let mut b = vec![0, 0];
    b.extend_from_slice(&(value_len as u16).to_le_bytes());
    b.extend_from_slice(&(kind as u16).to_le_bytes());
    b.extend_from_slice(&utf16z(key));
    pad4(&mut b);
    b.extend_from_slice(&bytes);
    for child in children {
        pad4(&mut b);
        b.extend_from_slice(child);
    }
    let len = b.len() as u16;
    b[..2].copy_from_slice(&len.to_le_bytes());
    b
}

fn version_info(v: &VersionInfo) -> Vec<u8> {
    let ms = |a: u16, b: u16| ((a as u32) << 16) | b as u32;
    let [major, minor, patch, build] = v.version;
    let mut fixed = Vec::new();
    for field in [
        0xFEEF_04BD,      // signature
        0x0001_0000,      // structure version
        ms(major, minor), // file version
        ms(patch, build), //
        ms(major, minor), // product version
        ms(patch, build), //
        0x3F,             // flags mask
        0,                // flags
        0x0004_0004,      // VOS_NT_WINDOWS32
        1,                // VFT_APP
        0,                // subtype
        0,                // date
        0,                //
    ] {
        fixed.extend_from_slice(&u32::to_le_bytes(field));
    }
    let strings = [
        ("CompanyName", v.company),
        ("FileDescription", v.description),
        ("FileVersion", v.version_text),
        ("InternalName", v.product),
        ("LegalCopyright", v.copyright),
        ("OriginalFilename", v.file_name),
        ("ProductName", v.product),
        ("ProductVersion", v.version_text),
    ]
    .map(|(k, s)| block(k, Value::Text(s), &[]));
    let table_key = format!("{LANG_EN_US:04x}{CODEPAGE_UNICODE:04x}");
    let translation = [LANG_EN_US, CODEPAGE_UNICODE]
        .map(u16::to_le_bytes)
        .concat();
    block(
        "VS_VERSION_INFO",
        Value::Binary(&fixed),
        &[
            block(
                "StringFileInfo",
                Value::None,
                &[block(&table_key, Value::None, &strings)],
            ),
            block(
                "VarFileInfo",
                Value::None,
                &[block("Translation", Value::Binary(&translation), &[])],
            ),
        ],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info() -> VersionInfo<'static> {
        VersionInfo {
            version: [1, 22, 333, 0],
            version_text: "1.22.333",
            product: "Orrery",
            description: "Orrery",
            company: "Stefan Opitz",
            copyright: "© Stefan Opitz",
            file_name: "orrery.exe",
        }
    }

    /// (type, name, data) of each entry, checking headers and alignment.
    fn entries(res: &[u8]) -> Vec<(u16, u16, &[u8])> {
        let mut out = Vec::new();
        let mut at = 0;
        while at < res.len() {
            assert_eq!(at % 4, 0, "entries start on 4-byte boundaries");
            let size = u32_at(res, at).unwrap() as usize;
            assert_eq!(u32_at(res, at + 4), Some(32));
            assert_eq!(u16_at(res, at + 8), Some(0xFFFF));
            assert_eq!(u16_at(res, at + 12), Some(0xFFFF));
            let (kind, name) = (u16_at(res, at + 10).unwrap(), u16_at(res, at + 14).unwrap());
            out.push((kind, name, &res[at + 32..at + 32 + size]));
            at += 32 + size;
            at = at.next_multiple_of(4);
        }
        assert_eq!(at, res.len());
        out
    }

    /// Key, value bytes and children of a version block, checking that each
    /// length covers exactly its block.
    fn parse_block(b: &[u8]) -> (String, &[u8], Vec<&[u8]>) {
        let len = u16_at(b, 0).unwrap() as usize;
        assert_eq!(len, b.len(), "a block's length covers exactly the block");
        let value_len = u16_at(b, 2).unwrap() as usize;
        let text = u16_at(b, 4).unwrap() == 1;
        let mut at = 6;
        let mut key = Vec::new();
        while let Some(u) = u16_at(b, at).filter(|&u| u != 0) {
            key.push(u);
            at += 2;
        }
        at = (at + 2).next_multiple_of(4);
        let value_bytes = if text { value_len * 2 } else { value_len };
        let value = &b[at..at + value_bytes];
        at = (at + value_bytes).next_multiple_of(4);
        let mut children = Vec::new();
        while at < len {
            let n = u16_at(b, at).unwrap() as usize;
            children.push(&b[at..at + n]);
            at = (at + n).next_multiple_of(4);
        }
        (String::from_utf16(&key).unwrap(), value, children)
    }

    fn text(v: &[u8]) -> String {
        let units: Vec<u16> = v
            .chunks(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        String::from_utf16(units.strip_suffix(&[0]).unwrap()).unwrap()
    }

    #[test]
    fn the_icon_and_version_are_laid_out_as_windows_reads_them() {
        let ico = std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/assets/orrery.ico")).unwrap();
        let images = ico_images(&ico).unwrap().len();
        let res = res(&ico, &info()).unwrap();
        let entries = entries(&res);
        let kinds: Vec<(u16, u16)> = entries.iter().map(|e| (e.0, e.1)).collect();
        let mut expected = vec![(0, 0)];
        expected.extend((1..=images as u16).map(|i| (RT_ICON, i)));
        expected.extend([(RT_GROUP_ICON, 1), (RT_VERSION, 1), (RT_MANIFEST, 1)]);
        assert_eq!(kinds, expected);

        // The group lists every image under its RT_ICON ID, with its size.
        let group = entries[images + 1].2;
        assert_eq!(u16_at(group, 4), Some(images as u16));
        for i in 0..images {
            let e = 6 + i * 14;
            assert_eq!(u32_at(group, e + 8), Some(entries[i + 1].2.len() as u32));
            assert_eq!(u16_at(group, e + 12), Some(i as u16 + 1));
        }

        let (key, fixed, children) = parse_block(entries[images + 2].2);
        assert_eq!(key, "VS_VERSION_INFO");
        assert_eq!(fixed.len(), 52);
        assert_eq!(u32_at(fixed, 0), Some(0xFEEF_04BD));
        assert_eq!(u32_at(fixed, 8), Some((1 << 16) | 22), "major and minor");
        assert_eq!(u32_at(fixed, 12), Some(333 << 16), "patch and build");
        let (key, _, tables) = parse_block(children[0]);
        assert_eq!(key, "StringFileInfo");
        let (key, _, strings) = parse_block(tables[0]);
        assert_eq!(key, "040904b0");
        let strings: Vec<(String, String)> = strings
            .iter()
            .map(|s| {
                let (k, v, _) = parse_block(s);
                (k, text(v))
            })
            .collect();
        assert!(strings.contains(&("CompanyName".into(), "Stefan Opitz".into())));
        assert!(strings.contains(&("ProductVersion".into(), "1.22.333".into())));
        assert!(strings.contains(&("LegalCopyright".into(), "© Stefan Opitz".into())));
        let (key, _, vars) = parse_block(children[1]);
        assert_eq!(key, "VarFileInfo");
        let (key, translation, _) = parse_block(vars[0]);
        assert_eq!(key, "Translation");
        assert_eq!(translation, [0x09, 0x04, 0xB0, 0x04]);

        let manifest = std::str::from_utf8(entries[images + 3].2).unwrap();
        assert!(manifest.contains("<assembly "));
        assert!(manifest.contains("</assembly>"));
        assert!(manifest.contains("asInvoker"));
        assert!(manifest.contains("PerMonitorV2"));
        assert!(manifest.contains("SegmentHeap"));
        assert!(manifest.contains("8e0f7a12-bfb3-4fe8-b9a5-48fd50a15a9a"));
        assert!(manifest.contains("Microsoft.Windows.Common-Controls"));
    }

    #[test]
    fn a_file_that_is_not_an_icon_is_refused() {
        assert!(res(b"\x89PNG\r\n\x1a\n", &info()).is_none());
        assert!(res(&[0, 0, 1, 0, 0, 0], &info()).is_none(), "no images");
        assert!(res(&[0, 0, 1, 0, 1, 0], &info()).is_none(), "truncated");
    }
}
