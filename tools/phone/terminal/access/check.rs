//! An explicit, read-only trip to the HTTPS resources used by the bookmark.
//! Never send a credential, fetch a challenge, enumerate PTYs or refresh a
//! browser session. In particular, keep status and startup entirely local.
use super::{Overview, device, read, shared};
use crate::phone::{pinned, terminal};
use flate2::bufread::GzDecoder;
use jwm::remote::RemoteResult;
use std::io::{Read, Write};
use std::sync::mpsc;
use std::time::{Duration, Instant};

const LIMIT: Duration = Duration::from_secs(8);
const MAX_HEADER: usize = 16 * 1024;
const ASSETS: [&str; 3] = ["/connect", "/terminal.css", "/terminal.js"];

#[derive(Debug, Eq, PartialEq)]
enum Failure {
    Connection,
    Page,
    Outdated,
    Unavailable,
    Timeout,
}

impl Failure {
    fn message(self, zh: bool) -> &'static str {
        match (self, zh) {
            (Self::Connection, true) => {
                "无法建立已验证的 HTTPS 连接。请检查电脑联网、中继和系统时间。如果证书有变化，请在电脑上核对后再使用。"
            }
            (Self::Connection, false) => {
                "Cannot verify the HTTPS connection. Check the relay, network, system clock and saved certificate."
            }
            (Self::Page, true) => "未收到完整的五终端页面、样式或脚本。请检查网络后重试。",
            (Self::Page, false) => {
                "Did not receive the complete terminal page. Check your connection and try again."
            }
            (Self::Outdated, true) => {
                "公网入口与本机页面版本不同。等手机桌面空闲后，请检查手机服务是否已更新。"
            }
            (Self::Outdated, false) => {
                "The page differs from this build. When idle, check the desktop phone service version."
            }
            (Self::Unavailable, true) => {
                "中继可达，五终端入口尚未就绪。请检查终端服务和锁屏权限，稍后再试。"
            }
            (Self::Unavailable, false) => {
                "Relay reachable but terminal page unavailable. Check the service and lock permissions, then try again."
            }
            (Self::Timeout, true) => "公网检查超时。请检查电脑与中继的连接后重试。",
            (Self::Timeout, false) => {
                "Check timed out. Check the computer's relay connection and try again."
            }
        }
    }
}

// Bound both the HTTP body and the decompressed bytes by the size of the
// corresponding local asset. The service uses gzip only when it is smaller.
fn verify_asset(mut stream: impl Read, path: &str) -> Result<bool, Failure> {
    let (_, mime, page) = terminal::asset(path);
    let mut buffer = vec![0; MAX_HEADER + page.len()];
    let mut used = 0;
    let mut headers = [httparse::EMPTY_HEADER; 32];
    let (start, length, gzip, reuse) = loop {
        let n = stream
            .read(&mut buffer[used..MAX_HEADER])
            .map_err(|_| Failure::Page)?;
        if n == 0 {
            return Err(Failure::Page);
        }
        used += n;
        if !buffer[..used].windows(4).any(|b| b == b"\r\n\r\n") {
            continue;
        }
        let mut reply = httparse::Response::new(&mut headers);
        let httparse::Status::Complete(start) =
            reply.parse(&buffer[..used]).map_err(|_| Failure::Page)?
        else {
            return Err(Failure::Page);
        };
        if reply.code != Some(200) {
            return Err(Failure::Unavailable);
        }
        let header = |name| {
            let mut values = reply
                .headers
                .iter()
                .filter(|h| h.name.eq_ignore_ascii_case(name));
            let value = values.next().map(|h| h.value);
            if values.next().is_some() {
                Err(Failure::Page)
            } else {
                Ok(value)
            }
        };
        if header("Transfer-Encoding")?.is_some()
            || header("Content-Type")? != Some(mime.as_bytes())
        {
            return Err(Failure::Page);
        }
        let gzip = match header("Content-Encoding")? {
            Some(b"gzip") => true,
            None => false,
            _ => return Err(Failure::Page),
        };
        let length = header("Content-Length")?
            .and_then(|v| std::str::from_utf8(v).ok())
            .and_then(|n| n.parse::<usize>().ok())
            .ok_or(Failure::Page)?;
        if length > page.len() || (!gzip && length != page.len()) {
            return Err(Failure::Outdated);
        }
        let reuse = header("Connection")?.is_some_and(|s| s.eq_ignore_ascii_case(b"keep-alive"));
        break (start, length, gzip, reuse);
    };
    let end = start + length;
    if used > end {
        return Err(Failure::Page);
    }
    stream
        .read_exact(&mut buffer[used..end])
        .map_err(|_| Failure::Page)?;
    let mut decoded = Vec::new();
    let body = if gzip {
        let mut reader = GzDecoder::new(&buffer[start..end]);
        reader
            .by_ref()
            .take(page.len() as u64 + 1)
            .read_to_end(&mut decoded)
            .map_err(|_| Failure::Page)?;
        if !reader.get_ref().is_empty() {
            return Err(Failure::Page);
        }
        decoded.as_slice()
    } else {
        &buffer[start..end]
    };
    if body != page {
        return Err(Failure::Outdated);
    }
    Ok(reuse)
}

fn request(stream: &mut (impl Read + Write), authority: &str, path: &str) -> Result<bool, Failure> {
    let connection = if path == "/connect" {
        "keep-alive"
    } else {
        "close"
    };
    write!(
        stream,
        "GET /terminal{path} HTTP/1.1\r\nHost: {authority}\r\nAccept-Encoding: gzip\r\nConnection: {connection}\r\n\r\n"
    )
    .and_then(|_| stream.flush())
    .map_err(|_| Failure::Connection)?;
    verify_asset(stream, path)
}

fn verify_bookmark<T: Read + Write>(
    authority: &str,
    mut open: impl FnMut() -> Result<T, Failure>,
) -> Result<(), Failure> {
    // The host can lend a single idle connection to the first subresource.
    // Only the static GET may be repeated if that short lease expires.
    let mut existing = None;
    for path in ASSETS {
        if let Some(mut stream) = existing.take() {
            match request(&mut stream, authority, path) {
                Ok(_) => continue,
                Err(Failure::Connection | Failure::Page) => {}
                Err(error) => return Err(error),
            }
        }
        let mut stream = open()?;
        if request(&mut stream, authority, path)? && path == "/connect" {
            existing = Some(stream);
        }
    }
    Ok(())
}

fn fetch(host: String, port: u16, certificate: Vec<u8>) -> Result<(), Failure> {
    let authority = crate::phone::authority(&host, port);
    let start = Instant::now();
    verify_bookmark(&authority, || {
        let left = LIMIT
            .checked_sub(start.elapsed())
            .filter(|d| !d.is_zero())
            .ok_or(Failure::Timeout)?;
        pinned::connect(host.clone(), port, &certificate, left).map_err(|_| Failure::Connection)
    })
}

pub(super) fn run(zh: bool) -> RemoteResult<String> {
    let config = if zh {
        "请检查 JWM 手机桌面的自动连接和终端配对。运行 jterm-phone status 查看详情。"
    } else {
        "Review automatic phone access and terminal pairing. Run jterm-phone status for details."
    };
    let Some(grant) = read()? else {
        let state = Overview::collect()?;
        if state.issue.is_some() {
            return Err(config.into());
        }
        return Err(match (state.paused_profile.is_some(), zh) {
            (true, true) => "远控已暂停。需要时运行 jterm-phone resume 恢复，再自检。",
            (true, false) => "Paused. Resume with jterm-phone resume before checking.",
            (false, true) => "请先打开「五终端手机远控」，用手机完成扫码配对。",
            (false, false) => "Complete terminal pairing first with jterm-phone manage.",
        }
        .into());
    };
    let (route, phone) = shared::Route::current_with_phone().map_err(|_| config)?;
    let certificate = device::certificate(&phone).map_err(|_| config)?;
    if !grant.matches(&grant.profile.device(&route)?)
        || route.fingerprint != device::digest(&certificate)
        || !route.probe()?
    {
        return Err(config.into());
    }
    // Bound the caller's wait including DNS, connect, handshake and reads.
    // The thread gets the public identity only, never the saved pairing.
    let start = Instant::now();
    let (sender, receiver) = mpsc::channel();
    std::thread::Builder::new()
        .name("terminal-check".into())
        .spawn(move || {
            let _ = sender.send(fetch(phone.host, phone.port, certificate));
        })?;
    receiver
        .recv_timeout(LIMIT)
        .unwrap_or(Err(Failure::Timeout))
        .map_err(|err| err.message(zh))?;
    let ms = start.elapsed().as_millis();
    // The network check can take several seconds. Sample the service and
    // tab count after it completes, and re-check that the same grant owns it.
    let state = Overview::collect()?;
    if state.issue.is_some()
        || state.certificate_sha256.as_ref() != Some(&route.fingerprint)
        || state.profile.as_ref() != Some(&grant.profile)
        || read()?.as_ref() != Some(&grant)
    {
        return Err(config.into());
    }
    if !matches!(state.service.as_str(), super::WAITING | super::CONNECTED) {
        return Err(if zh {
            "中继可达，尚未确认终端服务正在运行。请用 jterm-phone status 查看状态，稍后再试。"
        } else {
            "Relay reachable but the terminal service is not ready. Run jterm-phone status and try again."
        }
        .into());
    }
    let profile = grant.profile;
    let bookmark = super::bookmark(&route.authority);
    Ok(if zh {
        let hint = state
            .tab_hint()
            .map(|line| format!("{line}\n"))
            .unwrap_or_default();
        format!(
            "证书一致，入口页、样式和脚本均通过中继核验。\n用时 {ms} 毫秒。\n{}\n{}\n{hint}\n{bookmark}\n请用手机移动数据打开书签，确认能看到目标窗口。",
            profile.local_permissions(),
            profile.app_names()
        )
    } else {
        let hint = match state.tab_count {
            Some(0) => {
                "No terminal tabs found. Open a terminal on this computer and check again.\n".into()
            }
            Some(n) => format!("Registered terminal tabs: {n}\n"),
            None => String::new(),
        };
        format!(
            "Verified the terminal page, styles, script and certificate via the relay in {ms} ms.\n{}\n{hint}{bookmark}\nCheck the bookmark on your phone over mobile data.",
            profile.description()
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{self, Cursor};

    #[derive(Default)]
    struct Probe {
        request: Vec<u8>,
        response: Cursor<Vec<u8>>,
        keep: bool,
        expire: bool,
    }

    impl Write for Probe {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            self.request.extend_from_slice(data);
            Ok(data.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            let request = std::str::from_utf8(&self.request).unwrap();
            let path = request
                .strip_prefix("GET /terminal")
                .unwrap()
                .split_ascii_whitespace()
                .next()
                .unwrap();
            assert!(ASSETS.contains(&path));
            let mode = if path == "/connect" {
                "keep-alive"
            } else {
                "close"
            };
            assert_eq!(
                request,
                format!(
                    "GET /terminal{path} HTTP/1.1\r\nHost: local\r\nAccept-Encoding: gzip\r\nConnection: {mode}\r\n\r\n"
                )
            );
            if self.expire && self.response.position() > 0 {
                return Err(io::ErrorKind::BrokenPipe.into());
            }
            let mut data = vec![];
            crate::phone::http::respond_terminal_asset(
                &mut data,
                path,
                true,
                self.keep && path == "/connect",
            )?;
            self.response = Cursor::new(data);
            self.request.clear();
            Ok(())
        }
    }

    impl Read for Probe {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.response.read(buf)
        }
    }

    #[test]
    fn check_reuses_an_idle_document_connection_and_handles_an_expired_offer() {
        for (keep, expire, expected) in [(true, false, 2), (false, false, 3), (true, true, 3)] {
            let mut count = 0;
            verify_bookmark("local", || {
                count += 1;
                Ok(Probe {
                    keep,
                    expire,
                    ..Probe::default()
                })
            })
            .unwrap();
            assert_eq!(count, expected);
        }
    }

    fn verify_page(stream: impl Read) -> Result<(), Failure> {
        verify_asset(stream, "/connect").map(|_| ())
    }

    #[test]
    fn bookmark_needs_working_style_and_script_too() {
        for path in ASSETS {
            for gzip in [true, false] {
                let mut reply = vec![];
                crate::phone::http::respond_terminal_asset(&mut reply, path, gzip, false).unwrap();
                assert_eq!(verify_asset(&reply[..], path), Ok(false));
                let n = reply.len();
                assert_eq!(verify_asset(&reply[..n - 1], path), Err(Failure::Page));
                reply[n - 1] ^= 1;
                assert!(verify_asset(&reply[..], path).is_err());
            }
        }
    }

    #[test]
    fn only_a_complete_matching_bookmark_is_ready() {
        let (_, _, page) = terminal::asset("/connect");
        let header = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nContent-Type: text/html; charset=utf-8\r\n\r\n",
            page.len()
        );
        let ok = [header.as_bytes(), page].concat();
        assert_eq!(verify_page(&ok[..]), Ok(()));
        assert_eq!(verify_page(&ok[..9]), Err(Failure::Page));
        assert_eq!(verify_page(&ok[..ok.len() - 1]), Err(Failure::Page));
        assert_eq!(verify_page((&ok[..8]).chain(&ok[8..])), Ok(()));
        assert_eq!(
            verify_page(vec![b'x'; MAX_HEADER + 1].as_slice()),
            Err(Failure::Page)
        );
        let mut changed = ok;
        *changed.last_mut().unwrap() ^= 1;
        assert_eq!(verify_page(&changed[..]), Err(Failure::Outdated));
        for code in [301, 404, 503] {
            let reply = format!("HTTP/1.1 {code} Unavailable\r\nContent-Length: 0\r\n\r\n");
            assert_eq!(verify_page(reply.as_bytes()), Err(Failure::Unavailable));
        }
    }
}
