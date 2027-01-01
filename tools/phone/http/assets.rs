//! Compress only fixed, public terminal resources. API responses can carry
//! credentials or terminal contents and never enter a compression context.
use super::{AssetEncoding, write_reply};
use flate2::{Compression, write::GzEncoder};
use std::io::{self, Write};
use std::sync::OnceLock;

// HTTP qvalues have at most three decimal places. Compare in thousandths,
// without accepting exponents, NaNs, out-of-range values or extra parameters.
fn weight(param: &str) -> Option<u16> {
    let (name, value) = param.split_once('=')?;
    if !name.trim_ascii().eq_ignore_ascii_case("q") {
        return None;
    }
    let value = value.trim_ascii();
    let (whole, digits) = value.split_once('.').unwrap_or((value, ""));
    if digits.len() > 3 || !digits.bytes().all(|d| d.is_ascii_digit()) {
        return None;
    }
    let decimal = digits
        .bytes()
        .fold(0u16, |n, d| n * 10 + u16::from(d - b'0'));
    match whole {
        "0" => Some(decimal * 10u16.pow(3 - digits.len() as u32)),
        "1" if decimal == 0 => Some(1000),
        _ => None,
    }
}

// Older webviews may omit this header. Require an explicit gzip offer and
// keep the plain response on ambiguity or an explicit preference for identity.
pub(super) fn accepts_gzip(value: &[u8]) -> bool {
    let Ok(value) = std::str::from_utf8(value) else {
        return false;
    };
    let (mut gzip, mut identity) = (None, None);
    for item in value.split(',') {
        let (name, param) = item
            .split_once(';')
            .map_or((item, None), |(n, p)| (n, Some(p)));
        let name = name.trim_ascii();
        let slot = if name.eq_ignore_ascii_case("gzip") {
            &mut gzip
        } else if name.eq_ignore_ascii_case("identity") {
            &mut identity
        } else {
            continue;
        };
        let Some(q) = param.map_or(Some(1000), weight) else {
            return false;
        };
        if slot.replace(q).is_some() {
            return false;
        }
    }
    gzip.is_some_and(|q| q > 0 && q >= identity.unwrap_or(0))
}

type Asset = OnceLock<Option<Vec<u8>>>;
static PAGE: Asset = OnceLock::new();
static STYLE: Asset = OnceLock::new();
static SCRIPT: Asset = OnceLock::new();

fn compress(bytes: &[u8]) -> Option<Vec<u8>> {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::new(5));
    encoder.write_all(bytes).ok()?;
    encoder
        .finish()
        .ok()
        .filter(|data| data.len() < bytes.len())
}

pub(in crate::phone) fn respond_terminal_asset(
    stream: &mut impl Write,
    path: &str,
    accept_gzip: bool,
    reuse: bool,
) -> io::Result<bool> {
    let (status, mime, original) = crate::phone::terminal::asset(path);
    let cache = match path {
        "/" | "/connect" => Some(&PAGE),
        "/terminal.css" => Some(&STYLE),
        "/terminal.js" => Some(&SCRIPT),
        _ => None,
    };
    let (body, encoding) = if accept_gzip
        && let Some(cache) = cache
        && let Some(data) = cache.get_or_init(|| compress(original))
    {
        (data.as_slice(), Some(AssetEncoding::Gzip))
    } else {
        (original, cache.map(|_| AssetEncoding::Identity))
    };
    write_reply(stream, status, mime, body, reuse, None, encoding)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::phone::http::{read_shared_request, read_terminal_request};
    use flate2::read::GzDecoder;
    use std::io::Read;

    #[test]
    fn only_an_explicit_unambiguous_gzip_offer_enables_compression() {
        for value in [
            "gzip",
            "GZIP, deflate, br, zstd",
            "br, gzip ; Q = 0.001",
            "gzip;q=1.000",
            "identity;q=0.1,gzip;q=0.2",
            "gzip;q=1.",
            "*;q=0, gzip",
        ] {
            assert!(accepts_gzip(value.as_bytes()), "{value}");
        }
        for value in [
            "",
            "*",
            "br",
            "x-gzip",
            "gzip-other",
            "gzip;q=0",
            "gzip;q=0.",
            "GZip;Q=0.000",
            "*;q=1, gzip; q=0",
            "gzip;q=1, gzip;q=0",
            "gzip, gzip",
            "gzip;q=1.001",
            "identity;q=1, gzip;q=0.9",
            "gzip;q=1e0",
            "gzip;q=NaN",
            "gzip;q=-1",
            "gzip;q=.5",
            "gzip;q=1;q=0",
            "gzip;q=0.0001",
            "gzip;q=2",
            "gzip;z=1",
            "gzip;",
        ] {
            assert!(!accepts_gzip(value.as_bytes()), "{value}");
        }
        assert!(!accepts_gzip(b"gzip,\xff"));
    }

    #[test]
    fn only_terminal_gets_can_request_compression() {
        let request = |line: &str, extra: &str| {
            format!(
                "{line} HTTP/1.1\r\nHost: local\r\nOrigin: https://local\r\nContent-Type: application/json\r\n{extra}\r\n"
            )
        };
        let offer = "Accept-Encoding: br, gzip\r\n";
        for (line, extra, enabled) in [
            ("GET /terminal/connect", "", false),
            ("GET /terminal/connect", offer, true),
            (
                "GET /terminal/terminal.js",
                "Accept-Encoding: gzip;q=0\r\n",
                false,
            ),
            ("POST /terminal/challenge", offer, false),
            ("GET /connect", offer, false),
            ("POST /challenge", offer, false),
        ] {
            let raw = request(line, extra);
            let (request, _) = read_shared_request(&mut raw.as_bytes(), "local", true).unwrap();
            assert_eq!(request.accept_gzip, enabled, "{line}");
        }
        let direct = request("GET /connect", offer);
        assert!(
            read_terminal_request(&mut direct.as_bytes(), "local")
                .unwrap()
                .accept_gzip
        );
    }

    #[test]
    fn each_public_variant_has_its_exact_length_and_original_bytes() {
        for path in [
            "/connect",
            "/terminal.js",
            "/terminal.css",
            "/",
            "/icon.svg",
            "/app.webmanifest",
            "/pair",
        ] {
            let (_, mime, original) = crate::phone::terminal::asset(path);
            let eligible = matches!(path, "/" | "/connect" | "/terminal.js" | "/terminal.css");
            for offer in [true, false, true] {
                let mut reply = Vec::new();
                assert!(!respond_terminal_asset(&mut reply, path, offer, false).unwrap());
                let end = reply.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
                let (head, bytes) = reply.split_at(end);
                let head = std::str::from_utf8(head).unwrap();
                assert!(head.contains(&format!("Content-Length: {}\r\n", bytes.len())));
                assert!(head.contains(&format!("Content-Type: {mime}\r\n")));
                assert!(head.contains("Cache-Control: no-store\r\n"));
                assert!(head.contains("Content-Security-Policy:"));
                assert_eq!(head.contains("Vary: Accept-Encoding\r\n"), eligible);
                if eligible && offer {
                    assert!(head.contains("Content-Encoding: gzip\r\n"));
                    let mut decoded = Vec::new();
                    GzDecoder::new(bytes).read_to_end(&mut decoded).unwrap();
                    assert_eq!(decoded, original);
                    assert!(bytes.len() < original.len());
                } else {
                    assert!(!head.contains("Content-Encoding:"));
                    assert_eq!(bytes, original);
                }
            }
        }
    }
}
