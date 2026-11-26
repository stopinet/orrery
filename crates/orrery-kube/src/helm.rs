//! Helm release payloads.
//!
//! Helm 3 stores each release revision in a Secret whose `release` key holds
//! `base64(gzip(json))` (Kubernetes base64-encodes the Secret data once more, which
//! k8s-openapi already undoes). Orrery reads only the chart metadata out of it; the
//! rest (manifests, values, which may contain credentials) is dropped right away.

use std::io::Read;

use serde::Deserialize;

/// What the Helm table shows about a release's chart.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct ChartMeta {
    pub name: String,
    pub version: String,
    pub app_version: Option<String>,
}

impl ChartMeta {
    /// `name-version`, as `helm list` prints it.
    pub fn label(&self) -> String {
        format!("{}-{}", self.name, self.version)
    }
}

#[derive(Deserialize)]
struct Release {
    chart: Option<Chart>,
}

#[derive(Deserialize)]
struct Chart {
    metadata: Option<Metadata>,
}

#[derive(Deserialize)]
struct Metadata {
    name: Option<String>,
    version: Option<String>,
    #[serde(rename = "appVersion")]
    app_version: Option<String>,
}

/// Standard base64 (with or without padding); whitespace is ignored.
fn base64_decode(input: &[u8]) -> Option<Vec<u8>> {
    let value = |c: u8| -> Option<u32> {
        Some(match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        } as u32)
    };
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let mut acc = 0u32;
    let mut bits = 0;
    for &c in input {
        if c == b'=' {
            break;
        }
        if c.is_ascii_whitespace() {
            continue;
        }
        acc = (acc << 6) | value(c)?;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    Some(out)
}

/// Decodes the `release` value of a Helm release Secret into its chart metadata.
pub fn decode_release(data: &[u8]) -> Option<ChartMeta> {
    let raw = base64_decode(data)?;
    // Helm gzips payloads; very old releases may be plain JSON.
    let json = if raw.starts_with(&[0x1f, 0x8b]) {
        let mut buf = Vec::new();
        flate2::read::GzDecoder::new(raw.as_slice())
            // A release is at most a few MB; stop runaway inputs.
            .take(64 << 20)
            .read_to_end(&mut buf)
            .ok()?;
        buf
    } else {
        raw
    };
    let release: Release = serde_json::from_slice(&json).ok()?;
    let m = release.chart?.metadata?;
    Some(ChartMeta {
        name: m.name?,
        version: m.version.unwrap_or_default(),
        app_version: m.app_version.filter(|v| !v.is_empty()),
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::io::Write;

    pub fn base64_encode(bytes: &[u8]) -> String {
        const T: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::new();
        for chunk in bytes.chunks(3) {
            let b = [
                chunk[0],
                *chunk.get(1).unwrap_or(&0),
                *chunk.get(2).unwrap_or(&0),
            ];
            let n = (b[0] as u32) << 16 | (b[1] as u32) << 8 | b[2] as u32;
            for i in 0..4 {
                if i <= chunk.len() {
                    out.push(T[(n >> (18 - 6 * i) & 63) as usize] as char);
                } else {
                    out.push('=');
                }
            }
        }
        out
    }

    /// A payload as Helm writes it.
    pub fn payload(json: &str) -> Vec<u8> {
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gz.write_all(json.as_bytes()).unwrap();
        base64_encode(&gz.finish().unwrap()).into_bytes()
    }

    #[test]
    fn base64_round_trip() {
        for s in ["", "a", "ab", "abc", "abcd", "hello, helm"] {
            assert_eq!(
                base64_decode(base64_encode(s.as_bytes()).as_bytes()).unwrap(),
                s.as_bytes()
            );
        }
        assert!(base64_decode(b"not*base64").is_none());
    }

    #[test]
    fn decodes_gzipped_release() {
        let p = payload(
            r#"{"name":"web","config":{"password":"x"},"chart":{"metadata":{"name":"nginx","version":"18.2.4","appVersion":"1.27.3"}},"manifest":"..."}"#,
        );
        assert_eq!(
            decode_release(&p),
            Some(ChartMeta {
                name: "nginx".into(),
                version: "18.2.4".into(),
                app_version: Some("1.27.3".into()),
            })
        );
        assert_eq!(decode_release(&p).unwrap().label(), "nginx-18.2.4");
    }

    #[test]
    fn plain_json_and_garbage() {
        let plain = base64_encode(br#"{"chart":{"metadata":{"name":"redis","version":"1.0.0"}}}"#);
        assert_eq!(decode_release(plain.as_bytes()).unwrap().name, "redis");
        // The dev cluster's old stand-ins hold `{}`.
        assert_eq!(decode_release(b"e30="), None);
        assert_eq!(decode_release(b"!!!"), None);
    }
}
