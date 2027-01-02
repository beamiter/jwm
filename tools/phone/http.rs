//! Bounded HTTP/1.1 requests on phone TLS connections. The authority is
//! supplied by the listener and is never inferred from client headers.
use std::io::{self, BufRead, Read, Write};

mod assets;
pub(super) use assets::{respond_desktop_asset, respond_terminal_asset};

const MAX_HEADERS: u64 = 8192;
pub(super) const MAX_BODY: usize = 1024;

// Do not derive Debug: the body can contain a pairing PIN.
pub(super) struct Request {
    pub(super) method: String,
    pub(super) path: String,
    pub(super) bearer: Option<String>,
    // Last JPEG actually decoded by this phone. Zero requests a full image.
    pub(super) frame_id: Option<u32>,
    // Last terminal directory applied by this browser. Zero requests a snapshot.
    pub(super) catalog: Option<u32>,
    pub(super) save_data: bool,
    pub(super) detail: bool,
    pub(super) reading: bool,
    pub(super) check_layout: bool,
    pub(super) body: Vec<u8>,
    pub(super) keep_alive: bool,
    pub(super) accept_gzip: bool,
}

#[derive(Debug)]
pub(super) struct Rejection {
    status: u16,
    is_get: bool,
}

impl Rejection {
    pub(super) fn respond(self, stream: &mut impl Write) -> io::Result<()> {
        // Safari renders an empty 4xx as a completely blank tab. Keep this
        // page independent of assets and never echo the request URL or headers.
        if self.is_get {
            let hint = match self.status {
                404 => "地址有误，请核对端口和路径，去掉链接末尾多余的字符。",
                403 => "请将电脑上显示的完整 HTTPS 地址直接粘贴到浏览器的地址栏中打开。",
                _ => "请在手机的系统浏览器中重新打开电脑上显示的完整 HTTPS 地址。",
            };
            let page = format!(
                r#"<!doctype html><html lang="zh-CN"><meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<meta name="color-scheme" content="light dark">
<title>JWM Remote · 无法打开</title>
<main><p>JWM Remote · HTTP {}</p><h1>无法打开手机遥控</h1>
<p>{hint}</p><p>请保持电脑上的手机共享窗口开启，并使用原来配对的浏览器。</p></main></html>"#,
                self.status
            );
            respond(
                stream,
                self.status,
                "text/html; charset=utf-8",
                page.as_bytes(),
                false,
                None,
            )?;
        } else {
            respond(stream, self.status, "text/plain", &[], false, None)?;
        }
        Ok(())
    }
}

// A valid terminal bookmark can be briefly unavailable during startup. The
// desktop's "wrong address" hint would prompt users to edit a correct URL.
// Never echo a link or QR fragment supplied by the browser.
pub(super) fn terminal_unavailable(stream: &mut impl Write, path: &str) -> io::Result<()> {
    let page = r#"<!doctype html><html lang="zh-CN"><meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<meta name="color-scheme" content="light dark">
<title>五终端 · 暂时无法连接</title>
<main><h1>五终端暂时无法连接</h1>
<p>电脑刚启动或网络正在恢复时，请稍等片刻。已配对的手机请用原来的浏览器打开书签。</p>
<p><a href="/terminal/connect">重新连接五终端</a></p>
<h2>首次配对</h2>
<ol>
<li>先断开手机正在查看的远程桌面。</li>
<li>在电脑上打开「五终端手机远控」，选择权限，确认后点「显示二维码」。</li>
<li>两分钟内扫码，用常用浏览器打开。手机桌面和终端分别配对。</li>
</ol>
<details><summary>之前能用，现在连不上</summary>
<p>确认电脑仍已登录、联网且未休眠。打开电脑上的「五终端手机远控」，查看连接信息。</p>
<p>如果已暂停，选择「按原权限恢复」。开启后可以运行 <code>jterm-phone check</code> 检查公网入口。</p>
</details></main></html>"#;
    if matches!(path, "/" | "/connect" | "/connect/") {
        respond(
            stream,
            404,
            "text/html; charset=utf-8",
            page.as_bytes(),
            false,
            None,
        )?;
    } else {
        respond(stream, 404, "text/plain", &[], false, None)?;
    }
    Ok(())
}

// The caller owns a single buffered reader for the connection. A new one for
// each request could discard the start of the next request after read-ahead.
pub(super) fn read_request(
    stream: &mut impl BufRead,
    authority: &str,
) -> Result<Request, Rejection> {
    read_for(stream, authority, Surface::Desktop).map(|(request, _)| request)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Surface {
    Desktop,
    Terminal,
    Shared { desktop: bool },
}

pub(super) fn read_terminal_request(
    stream: &mut impl BufRead,
    authority: &str,
) -> Result<Request, Rejection> {
    read_for(stream, authority, Surface::Terminal).map(|(request, _)| request)
}

/// The desktop owner can opt in to a second application below /terminal/.
/// Every HTTP request is routed separately, including keep-alive requests.
/// A terminal-only lock-screen worker must not serve desktop documents.
pub(super) fn read_shared_request(
    stream: &mut impl BufRead,
    authority: &str,
    desktop: bool,
) -> Result<(Request, bool), Rejection> {
    read_for(stream, authority, Surface::Shared { desktop })
}

fn read_for(
    stream: &mut impl BufRead,
    authority: &str,
    surface: Surface,
) -> Result<(Request, bool), Rejection> {
    let mut head = Vec::new();
    parse_request(stream, authority, &mut head, surface).map_err(|status| Rejection {
        status,
        is_get: head.starts_with(b"GET "),
    })
}

fn parse_request(
    stream: &mut impl BufRead,
    authority: &str,
    head: &mut Vec<u8>,
    surface: Surface,
) -> Result<(Request, bool), u16> {
    let mut bounded = stream.by_ref().take(MAX_HEADERS);
    loop {
        let n = bounded.read_until(b'\n', head).map_err(|_| 400u16)?;
        if n == 0 || !head.ends_with(b"\r\n") {
            return Err(if bounded.limit() == 0 { 431 } else { 400 });
        }
        if n == 2 {
            break;
        }
    }

    let mut fields = [httparse::EMPTY_HEADER; 48];
    let mut request = httparse::Request::new(&mut fields);
    match request.parse(head) {
        Ok(httparse::Status::Complete(n)) if n == head.len() && request.version == Some(1) => {}
        Err(httparse::Error::TooManyHeaders) => return Err(431),
        _ => return Err(400),
    }
    let method = request.method.ok_or(400u16)?;
    let path = request.path.ok_or(400u16)?;
    let (path, terminal) = match surface {
        Surface::Desktop => (path, false),
        Surface::Terminal => (path, true),
        Surface::Shared { desktop } => match path.strip_prefix("/terminal") {
            Some(child) if child.starts_with('/') => (child, true),
            _ if desktop => (path, false),
            _ => return Err(404),
        },
    };
    let path = match path {
        "/connect/" if !terminal => "/connect",
        path => path,
    };
    let expected = if terminal {
        match path {
            "/" | "/connect" | "/connect/" | "/terminal.js" | "/terminal.css" | "/icon.svg"
            | "/app.webmanifest" => "GET",
            "/challenge" | "/pair" | "/list" | "/frame" | "/history" | "/input" | "/open"
            | "/disconnect" => "POST",
            _ => return Err(404),
        }
    } else {
        match path {
            "/" | "/connect" | "/phone.js" | "/media.js" | "/direct.js" | "/phone.css"
            | "/app.webmanifest" | "/offline.js" | "/icon.svg" | "/icon-192.png"
            | "/icon-512.png" | "/transfer.js" => "GET",
            "/challenge" | "/pair" | "/lock-keys" | "/frame" | "/stream" | "/feedback"
            | "/input" | "/disconnect" | "/clipboard" | "/files" | "/audio" | "/wake" | "/join"
            | "/direct" => "POST",
            _ => return Err(404),
        }
    };
    if method != expected {
        return Err(405);
    }

    for (i, field) in request.headers.iter().enumerate() {
        if request.headers[..i]
            .iter()
            .any(|previous| field.name.eq_ignore_ascii_case(previous.name))
        {
            return Err(400);
        }
    }
    let header = |name: &str| {
        request
            .headers
            .iter()
            .find(|h| h.name.eq_ignore_ascii_case(name))
            .map(|h| h.value)
    };
    if [
        "Transfer-Encoding",
        "Content-Encoding",
        "Expect",
        "Trailer",
        "Upgrade",
    ]
    .iter()
    .any(|name| header(name).is_some())
    {
        return Err(400);
    }

    // A link opened from a different site can navigate to the public HTML
    // document. Do not extend that exception to frames, assets or API calls.
    let site_allowed = match header("Sec-Fetch-Site") {
        None | Some(b"same-origin" | b"none") => true,
        Some(b"cross-site" | b"same-site") => {
            method == "GET"
                && matches!(path, "/" | "/connect" | "/connect/")
                && header("Sec-Fetch-Mode") == Some(b"navigate")
                && header("Sec-Fetch-Dest") == Some(b"document")
                && header("Authorization").is_none()
        }
        _ => false,
    };
    // Browsers may omit Origin on GET and Fetch Metadata on older phones.
    let origin = format!("https://{authority}");
    if header("Host") != Some(authority.as_bytes())
        || match header("Origin") {
            Some(value) => value != origin.as_bytes(),
            None => method == "POST",
        }
        || !site_allowed
    {
        return Err(403);
    }
    if method == "POST"
        && !header("Content-Type").is_some_and(|v| v.eq_ignore_ascii_case(b"application/json"))
    {
        return Err(400);
    }
    let bearer = if let Some(value) = header("Authorization") {
        let (scheme, token) = std::str::from_utf8(value)
            .ok()
            .and_then(|v| v.split_once(' '))
            .ok_or(401u16)?;
        if !scheme.eq_ignore_ascii_case("Bearer")
            || token.is_empty()
            || token.len() > 256
            || !token
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-._~+/=".contains(&b))
        {
            return Err(401);
        }
        Some(token.to_owned())
    } else {
        None
    };

    let length = match header("Content-Length") {
        None => 0,
        Some(bytes) if !bytes.is_empty() && bytes.iter().all(u8::is_ascii_digit) => {
            std::str::from_utf8(bytes)
                .ok()
                .and_then(|s| s.parse::<usize>().ok())
                .ok_or(413u16)?
        }
        _ => return Err(400),
    };
    let catalog = match header("X-JTerm-Catalog") {
        None => None,
        Some(bytes)
            if terminal
                && path == "/list"
                && (1..=10).contains(&bytes.len())
                && bytes.iter().all(u8::is_ascii_digit) =>
        {
            Some(
                std::str::from_utf8(bytes)
                    .ok()
                    .and_then(|v| v.parse().ok())
                    .ok_or(400u16)?,
            )
        }
        _ => return Err(400),
    };
    let frame_id = match header("X-JWM-Frame") {
        None => None,
        Some(bytes)
            if path == "/frame"
                && (1..=10).contains(&bytes.len())
                && bytes.iter().all(u8::is_ascii_digit) =>
        {
            Some(
                std::str::from_utf8(bytes)
                    .ok()
                    .and_then(|s| s.parse().ok())
                    .ok_or(400u16)?,
            )
        }
        _ => return Err(400),
    };
    let save_data = match header("X-JWM-Data-Saver") {
        None => false,
        Some(b"1") if path == "/frame" || (path == "/stream" && !terminal) => true,
        _ => return Err(400),
    };
    let detail = match header("X-JWM-Detail") {
        None => false,
        Some(b"1") if path == "/frame" && !save_data => true,
        _ => return Err(400),
    };
    let reading = match header("X-JWM-Reading") {
        None => false,
        Some(b"1") if path == "/frame" && !terminal => true,
        _ => return Err(400),
    };
    let check_layout = match header("X-JWM-Layout") {
        None => false,
        Some(b"1") if matches!(path, "/frame" | "/stream" | "/input" | "/direct") => true,
        _ => return Err(400),
    };
    if terminal && (frame_id.is_some() || save_data || detail || check_layout) {
        return Err(400);
    }
    let limit = match path {
        "/input" if terminal => 16 * 1024,
        "/open" if terminal => 1024,
        "/pair" if terminal => 4096,
        "/direct" => 16 * 1024,
        "/files" | "/clipboard" => 200 * 1024, // one 128 KiB Base64 block or escaped 32 KiB text
        _ => MAX_BODY,
    };
    if length > limit {
        return Err(413);
    }
    let body_required = matches!(
        path,
        "/pair"
            | "/lock-keys"
            | "/input"
            | "/feedback"
            | "/clipboard"
            | "/files"
            | "/wake"
            | "/direct"
    ) || (terminal && matches!(path, "/frame" | "/history" | "/open"));
    let body_optional = !terminal && path == "/stream";
    if body_required {
        if length == 0 {
            return Err(400);
        }
    } else if !body_optional && length > 0 {
        return Err(400);
    }
    let mut body = vec![0; length];
    stream.read_exact(&mut body).map_err(|_| 400u16)?;
    let request = Request {
        method: method.into(),
        path: path.into(),
        bearer,
        frame_id,
        catalog,
        save_data,
        detail,
        reading,
        check_layout,
        body,
        accept_gzip: method == "GET" && header("Accept-Encoding").is_some_and(assets::accepts_gzip),
        // Release static GETs promptly. Landing documents (and follow-up
        // desktop sub-assets on a warm document connection) may opt in with
        // an explicit keep-alive header; transport bounds total reuse.
        keep_alive: if method == "GET" {
            header("Connection").is_some_and(|v| v.eq_ignore_ascii_case(b"keep-alive"))
                && if terminal {
                    matches!(path, "/" | "/connect")
                } else {
                    matches!(
                        path,
                        "/" | "/connect"
                            | "/phone.css"
                            | "/phone.js"
                            | "/media.js"
                            | "/direct.js"
                            | "/transfer.js"
                            | "/offline.js"
                            | "/app.webmanifest"
                            | "/icon.svg"
                            | "/icon-192.png"
                            | "/icon-512.png"
                    )
                }
        } else {
            !matches!(
                path,
                "/disconnect" | "/lock-keys" | "/stream" | "/audio" | "/join" | "/direct"
            ) && header("Connection").is_none_or(|v| v.eq_ignore_ascii_case(b"keep-alive"))
        },
    };
    Ok((request, terminal))
}

// Relative CSS, JS and manifest paths must resolve next to the canonical
// document. Never derive the Location header from a client-supplied string.
pub(super) fn redirect_terminal(stream: &mut impl Write, shared: bool) -> io::Result<()> {
    let location = if shared {
        "/terminal/connect"
    } else {
        "/connect"
    };
    write!(
        stream,
        "HTTP/1.1 308 Permanent Redirect\r\nLocation: {location}\r\n\
         Cache-Control: no-store\r\nReferrer-Policy: no-referrer\r\n\
         Content-Security-Policy: default-src 'none'; frame-ancestors 'none'\r\n\
         Content-Length: 0\r\nConnection: close\r\n\r\n"
    )?;
    stream.flush()
}

/// A stream occupies this TLS connection until the subscriber cancels or
/// its grant expires. Each HTTP chunk may be split again by the browser.
pub(super) fn start_stream(stream: &mut impl Write) -> io::Result<()> {
    stream.write_all(
        b"HTTP/1.1 200 OK\r\nConnection: close\r\nTransfer-Encoding: chunked\r\n\
          Content-Type: application/octet-stream\r\nCache-Control: no-store, no-transform\r\n\
          X-Content-Type-Options: nosniff\r\nCross-Origin-Resource-Policy: same-origin\r\n\
          Content-Security-Policy: default-src 'none'; frame-ancestors 'none'\r\n\r\n",
    )?;
    stream.flush()
}

pub(super) enum ResponseHint {
    DesktopFrame(u32),
    TerminalIdle(std::time::Duration),
}

/// Returns whether another request can be served on this connection.
pub(super) fn respond(
    stream: &mut impl Write,
    status: u16,
    content_type: &str,
    body: &[u8],
    allow_reuse: bool,
    hint: Option<ResponseHint>,
) -> io::Result<bool> {
    write_reply(stream, status, content_type, body, allow_reuse, hint, None)
}

enum AssetEncoding {
    Identity,
    Gzip,
}

fn write_reply(
    stream: &mut impl Write,
    status: u16,
    content_type: &str,
    body: &[u8],
    allow_reuse: bool,
    hint: Option<ResponseHint>,
    encoding: Option<AssetEncoding>,
) -> io::Result<bool> {
    let reuse = allow_reuse && matches!(status, 200 | 204);
    let connection = if reuse { "keep-alive" } else { "close" };
    let reason = match status {
        200 => "OK",
        204 => "No Content",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        413 => "Content Too Large",
        422 => "Unprocessable Content",
        423 => "Locked",
        429 => "Too Many Requests",
        431 => "Request Header Fields Too Large",
        500 => "Internal Server Error",
        503 => "Service Unavailable",
        _ => "Error",
    };
    let extra = match status {
        401 => "WWW-Authenticate: Bearer\r\n",
        405 => "Allow: GET, POST\r\n",
        _ => "",
    };
    let coding = match encoding {
        None => "",
        Some(AssetEncoding::Identity) => "Vary: Accept-Encoding\r\n",
        Some(AssetEncoding::Gzip) => "Vary: Accept-Encoding\r\nContent-Encoding: gzip\r\n",
    };
    let details = match hint {
        Some(ResponseHint::DesktopFrame(id)) if status != 204 => format!("X-JWM-Frame: {id}\r\n"),
        Some(ResponseHint::TerminalIdle(idle)) if reuse => {
            format!("X-JTerm-Idle: {}\r\n", idle.as_millis())
        }
        _ => String::new(),
    };
    let content = if status == 204 {
        details
    } else {
        format!(
            "Content-Type: {content_type}\r\n{details}Content-Length: {}\r\n",
            body.len()
        )
    };
    let headers = format!(
        "HTTP/1.1 {status} {reason}\r\n\
         Connection: {connection}\r\n\
         Cache-Control: no-store\r\n\
         Referrer-Policy: same-origin\r\n\
         X-Content-Type-Options: nosniff\r\n\
         X-Frame-Options: DENY\r\n\
         Cross-Origin-Opener-Policy: same-origin\r\n\
         Cross-Origin-Resource-Policy: same-origin\r\n\
         Content-Security-Policy: default-src 'none'; style-src 'self'; script-src 'self'; \
         img-src 'self' blob:; connect-src 'self'; manifest-src 'self'; worker-src 'self'; \
         frame-ancestors 'none'; base-uri 'none'; form-action 'none'\r\n\
         {extra}{coding}{content}\r\n"
    );
    stream.write_all(headers.as_bytes())?;
    if status != 204 {
        stream.write_all(body)?;
    }
    stream.flush()?;
    Ok(reuse)
}

#[cfg(test)]
mod tests {
    use super::*;

    const AUTHORITY: &str = "192.168.1.2:48222";

    fn post(path: &str, extra: &str, body: &str) -> String {
        format!(
            "POST {path} HTTP/1.1\r\nHost: {AUTHORITY}\r\nOrigin: https://{AUTHORITY}\r\n\
             Content-Type: application/json\r\n{extra}\r\n{body}"
        )
    }

    fn parse(raw: &str) -> Result<Request, u16> {
        read_request(&mut raw.as_bytes(), AUTHORITY).map_err(|err| err.status)
    }

    fn shared(raw: &str, desktop: bool) -> Result<(Request, bool), u16> {
        read_shared_request(&mut raw.as_bytes(), AUTHORITY, desktop).map_err(|err| err.status)
    }

    #[test]
    fn history_uses_only_the_terminal_post_contract() {
        let body = r#"{"machine":"pc","pane":"a","view":1,"generation":1,"cursor":"a"}"#;
        let header = format!("Content-Length: {}\r\n", body.len());
        let read = |raw: &str| {
            read_terminal_request(&mut raw.as_bytes(), AUTHORITY).map_err(|err| err.status)
        };
        let raw = post("/history", &header, body);
        assert_eq!(parse(&raw).err(), Some(404));
        assert_eq!(read(&raw).unwrap().body, body.as_bytes());
        assert_eq!(read(&post("/history", "", "")).err(), Some(400));
        assert_eq!(
            read(&post("/history", "Content-Length: 1025\r\n", "")).err(),
            Some(413)
        );
        assert_eq!(read(&raw.replace("POST", "GET")).err(), Some(405));
        for field in ["X-JWM-Frame", "X-JTerm-Catalog", "X-JWM-Layout"] {
            let extra = format!("{field}: 1\r\n{header}");
            assert_eq!(read(&post("/history", &extra, body)).err(), Some(400));
        }
    }

    #[test]
    fn unavailable_terminal_has_a_credential_free_retry_link_only_on_documents() {
        for path in [
            "/",
            "/connect",
            "/connect/",
            "/terminal.js",
            "/app.webmanifest",
        ] {
            let mut out = Vec::new();
            terminal_unavailable(&mut out, path).unwrap();
            let response = String::from_utf8(out).unwrap();
            let (headers, page) = response.split_once("\r\n\r\n").unwrap();
            assert!(headers.starts_with("HTTP/1.1 404"));
            assert!(headers.contains("Cache-Control: no-store"));
            if matches!(path, "/" | "/connect" | "/connect/") {
                assert!(page.contains(r#"href="/terminal/connect""#));
                assert_eq!(page.matches("href=").count(), 1);
                assert!(page.contains("首次配对") && page.contains("按原权限恢复"));
                assert!(page.contains("jterm-phone check"));
                assert!(
                    !page.contains("#pair") && !page.contains("<script") && !page.contains("src=")
                );
            } else {
                assert!(page.is_empty());
            }
        }
    }

    #[test]
    fn terminal_subroute_is_explicit_and_never_grants_desktop_apis() {
        let get = |path| format!("GET {path} HTTP/1.1\r\nHost: {AUTHORITY}\r\n\r\n");
        for path in [
            "/terminal/",
            "/terminal/connect",
            "/terminal/connect/",
            "/terminal/icon.svg",
        ] {
            let raw = get(path);
            assert_eq!(parse(&raw).err(), Some(404));
            for desktop in [false, true] {
                let (request, terminal) = shared(&raw, desktop).unwrap();
                assert!(terminal);
                assert_eq!(request.path, &path["/terminal".len()..]);
            }
        }
        for path in [
            "/terminal",
            "/terminals/",
            "/terminal//",
            "/terminal/../phone.js",
            "/terminal/phone.js",
            "/terminal/connect?bad=1",
            "/terminal%2fconnect",
        ] {
            assert_eq!(shared(&get(path), true).err(), Some(404));
        }
        for path in [
            "/terminal/join",
            "/terminal/lock-keys",
            "/terminal/clipboard",
            "/terminal/files",
            "/terminal/audio",
            "/terminal/direct",
            "/terminal/stream",
        ] {
            assert_eq!(shared(&post(path, "", ""), true).err(), Some(404));
        }
        for raw in [
            get("/connect"),
            get("/phone.js"),
            post("/challenge", "", ""),
        ] {
            assert!(!shared(&raw, true).unwrap().1);
            assert_eq!(shared(&raw, false).err(), Some(404));
        }
        let history = post("/terminal/history", "Content-Length: 2\r\n", "{}");
        assert_eq!(shared(&history, true).unwrap().0.path, "/history");
        assert_eq!(
            shared(&history.replace("https://", "http://"), true).err(),
            Some(403)
        );
        assert_eq!(
            shared(&history.replace("Origin:", "Other:"), true).err(),
            Some(403)
        );
        assert_eq!(
            shared(&history.replace("Host: ", "Host: other."), true).err(),
            Some(403)
        );
    }

    #[test]
    fn static_connection_reuse_requires_explicit_keep_alive_and_bounded_paths() {
        let get = |path, extra| {
            let raw = format!("GET {path} HTTP/1.1\r\nHost: {AUTHORITY}\r\n{extra}\r\n");
            shared(&raw, true).unwrap().0.keep_alive
        };
        let explicit = "Connection: Keep-Alive\r\n";
        for path in [
            "/terminal/",
            "/terminal/connect",
            "/",
            "/connect",
            "/phone.css",
            "/phone.js",
            "/media.js",
            "/icon.svg",
        ] {
            assert!(get(path, explicit), "{path}");
            assert!(!get(path, ""), "{path}");
            assert!(!get(path, "Connection: close\r\n"), "{path}");
        }
        for path in [
            "/terminal/connect/",
            "/terminal/terminal.js",
            "/terminal/terminal.css",
            "/terminal/icon.svg",
        ] {
            assert!(!get(path, explicit), "{path}");
        }
    }

    #[test]
    fn keep_alive_rechecks_the_application_and_origin_for_every_request() {
        let mut wire = post(
            "/terminal/list",
            "X-JTerm-Catalog: 1\r\nAuthorization: Bearer abc\r\n",
            "",
        );
        wire += &post("/frame", "", "");
        wire += &post("/terminal/frame", "Content-Length: 2\r\n", "{}");
        wire += &post("/terminal/disconnect", "Sec-Fetch-Site: cross-site\r\n", "");
        let mut input = io::BufReader::new(wire.as_bytes());
        let mut next = || read_shared_request(&mut input, AUTHORITY, true);
        let (first, terminal) = next().unwrap();
        assert!(terminal);
        assert_eq!(first.catalog, Some(1));
        let (second, terminal) = next().unwrap();
        assert!(!terminal);
        assert!(second.bearer.is_none() && second.body.is_empty());
        let (third, terminal) = next().unwrap();
        assert!(terminal);
        assert_eq!(third.body, b"{}");
        assert_eq!(next().err().unwrap().status, 403);
    }

    #[test]
    fn canonical_terminal_redirect_never_includes_browser_credentials() {
        for (combined, target) in [(true, "/terminal/connect"), (false, "/connect")] {
            let mut wire = Vec::new();
            redirect_terminal(&mut wire, combined).unwrap();
            let response = String::from_utf8(wire).unwrap();
            assert!(response.starts_with(&format!(
                "HTTP/1.1 308 Permanent Redirect\r\nLocation: {target}\r\n"
            )));
            assert!(response.contains("Cache-Control: no-store"));
        }
    }

    #[test]
    fn frame_confirmation_is_bounded_and_specific_to_the_image_request() {
        for invalid in ["", "+2", "-1", "4294967296", "00000000000", "1,2"] {
            let header = format!("X-JWM-Frame: {invalid}\r\n");
            assert_eq!(parse(&post("/frame", &header, "")).err(), Some(400));
        }
        let header = "X-JWM-Frame: 17\r\n";
        assert_eq!(
            parse(&post("/frame", header, "")).unwrap().frame_id,
            Some(17)
        );
        assert_eq!(parse(&post("/frame", "", "")).unwrap().frame_id, None);
        assert_eq!(parse(&post("/disconnect", header, "")).err(), Some(400));
    }

    #[test]
    fn detail_is_bounded_to_frames_and_excludes_data_saving() {
        let header = "X-JWM-Detail: 1\r\n";
        assert!(parse(&post("/frame", header, "")).unwrap().detail);
        assert!(!parse(&post("/frame", "", "")).unwrap().detail);
        assert_eq!(parse(&post("/input", header, "{}")).err(), Some(400));
        for value in ["0", "2", "1\r\nX-JWM-Data-Saver: 1", "1\r\nX-JWM-Detail: 1"] {
            let header = format!("X-JWM-Detail: {value}\r\n");
            assert_eq!(parse(&post("/frame", &header, "")).err(), Some(400));
        }
    }

    #[test]
    fn reading_is_opt_in_for_desktop_frames_only() {
        let header = "X-JWM-Reading: 1\r\n";
        assert!(parse(&post("/frame", header, "")).unwrap().reading);
        assert!(!parse(&post("/frame", "", "")).unwrap().reading);
        assert_eq!(parse(&post("/input", header, "{}")).err(), Some(400));
        assert_eq!(
            parse(&post("/frame", "X-JWM-Reading: 2\r\n", "")).err(),
            Some(400)
        );
        let wire = post("/frame", header, "");
        assert_eq!(
            read_terminal_request(&mut wire.as_bytes(), AUTHORITY)
                .err()
                .unwrap()
                .status,
            400
        );
    }

    #[test]
    fn data_saver_is_optional_and_only_meaningful_for_frames() {
        let header = "X-JWM-Data-Saver: 1\r\n";
        assert!(parse(&post("/frame", header, "")).unwrap().save_data);
        assert!(!parse(&post("/frame", "", "")).unwrap().save_data);
        assert_eq!(parse(&post("/disconnect", header, "")).err(), Some(400));
        for invalid in ["", "0", "2", "true", "1, 1"] {
            let header = format!("X-JWM-Data-Saver: {invalid}\r\n");
            assert_eq!(parse(&post("/frame", &header, "")).err(), Some(400));
        }
    }

    #[test]
    fn a_phone_can_check_the_shared_layout_but_not_select_a_source() {
        let header = "X-JWM-Layout: 1\r\n";
        assert!(parse(&post("/frame", header, "")).unwrap().check_layout);
        assert!(!parse(&post("/frame", "", "")).unwrap().check_layout);
        assert_eq!(parse(&post("/disconnect", header, "")).err(), Some(400));
        for invalid in ["", "0", "2", "HDMI-1", "1, 1"] {
            let header = format!("X-JWM-Layout: {invalid}\r\n");
            assert_eq!(parse(&post("/frame", &header, "")).err(), Some(400));
        }
    }

    #[test]
    fn routes_are_exact_and_get_needs_no_origin() {
        let get = |path| parse(&format!("GET {path} HTTP/1.1\r\nhOsT: {AUTHORITY}\r\n\r\n"));
        for path in ["/", "/connect", "/phone.js", "/phone.css"] {
            let request = get(path).unwrap();
            assert_eq!(request.method, "GET");
            assert_eq!(request.path, path);
            assert!(request.body.is_empty());
            assert!(request.bearer.is_none());
            assert!(!request.keep_alive, "idle {path} would hold a relay slot");
        }
        assert_eq!(get("/frame").err(), Some(405));
        assert_eq!(get("/?pin=secret").err(), Some(404));
        assert_eq!(get("/../phone.js").err(), Some(404));
        assert_eq!(parse(&post("/", "", "")).err(), Some(405));
    }

    #[test]
    fn external_links_only_open_top_level_phone_documents() {
        let nav = "Sec-Fetch-Site: cross-site\r\nSec-Fetch-Mode: navigate\r\nSec-Fetch-Dest: document\r\n";
        let get = |path: &str, headers: &str| {
            parse(&format!(
                "GET {path} HTTP/1.1\r\nHost: {AUTHORITY}\r\n{headers}\r\n"
            ))
        };
        for site in ["cross-site", "same-site"] {
            let headers = nav.replace("cross-site", site);
            assert_eq!(get("/", &headers).unwrap().path, "/");
            for path in ["/connect", "/connect/"] {
                assert_eq!(get(path, &headers).unwrap().path, "/connect");
            }
        }
        for path in ["/phone.js", "/phone.css"] {
            assert_eq!(get(path, nav).err(), Some(403));
        }
        for headers in [
            "Sec-Fetch-Site: cross-site\r\n".to_owned(),
            nav.replace("navigate", "cors"),
            nav.replace("document", "iframe"),
            nav.replace("cross-site", "unknown"),
            format!("{nav}Origin: https://other.invalid\r\n"),
            format!("{nav}Authorization: Bearer test\r\n"),
        ] {
            assert_eq!(get("/connect", &headers).err(), Some(403));
        }
        for path in ["/challenge", "/pair", "/frame", "/input", "/disconnect"] {
            assert_eq!(parse(&post(path, nav, "")).err(), Some(403));
        }
    }

    #[test]
    fn rejected_pages_give_safe_instructions_but_api_errors_stay_empty() {
        let reject = |raw: &str| {
            let rejection = read_request(&mut raw.as_bytes(), AUTHORITY).err().unwrap();
            let mut wire = vec![];
            rejection.respond(&mut wire).unwrap();
            String::from_utf8(wire).unwrap()
        };
        for (path, status) in [("/connect?pin=secret", 404), ("/connect", 403)] {
            let page = reject(&format!(
                "GET {path} HTTP/1.1\r\nHost: {AUTHORITY}\r\nOrigin: null\r\n\r\n"
            ));
            assert!(page.starts_with(&format!("HTTP/1.1 {status} ")));
            assert!(page.contains("Content-Type: text/html; charset=utf-8"));
            assert!(page.contains("Cache-Control: no-store"));
            assert!(page.contains("frame-ancestors 'none'"));
            assert!(page.contains("无法打开手机遥控"));
            assert!(!page.contains("secret"));
        }
        let api = reject(&post("/challenge", "Sec-Fetch-Site: cross-site\r\n", ""));
        assert!(api.ends_with("Content-Length: 0\r\n\r\n"));
    }

    #[test]
    fn reads_only_the_declared_body_even_with_buffered_bytes() {
        let request = parse(&post(
            "/input",
            "Authorization: Bearer x_98-a\r\nContent-Length: 2\r\n",
            "{}suffix",
        ))
        .unwrap();
        assert_eq!(request.bearer.as_deref(), Some("x_98-a"));
        assert_eq!(request.body, b"{}");
        assert_eq!(
            parse(&post("/pair", "Content-Length: 2\r\n", "{")).err(),
            Some(400)
        );
        for path in ["/frame", "/disconnect"] {
            assert!(parse(&post(path, "", "")).is_ok());
            assert!(parse(&post(path, "Content-Length: 0\r\n", "")).is_ok());
            assert_eq!(
                parse(&post(path, "Content-Length: 2\r\n", "{}")).err(),
                Some(400)
            );
        }
    }

    #[test]
    fn accepts_partitioned_headers_and_full_sized_body() {
        struct Fragmented<'a>(&'a [u8]);

        impl Read for Fragmented<'_> {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                let len = buf.len().min(3);
                self.0.read(&mut buf[..len])
            }
        }

        let body = "x".repeat(MAX_BODY);
        let raw = post(
            "/input",
            "Content-Length: 1024\r\nSec-Fetch-Site: same-origin\r\n",
            &body,
        );
        let mut fragmented = io::BufReader::new(Fragmented(raw.as_bytes()));
        let request = read_request(&mut fragmented, AUTHORITY).unwrap();
        assert_eq!(request.body, body.as_bytes());
    }

    #[test]
    fn rejects_foreign_sites_and_missing_post_headers() {
        let raw = post("/frame", "", "");
        for invalid in [
            raw.replacen(AUTHORITY, "another.host", 1),
            raw.replace("https://", "http://"),
            raw.replace("Origin:", "X-Other:"),
            post("/frame", "Sec-Fetch-Site: cross-site\r\n", ""),
            format!("GET / HTTP/1.1\r\nHost: {AUTHORITY}\r\nOrigin: null\r\n\r\n"),
        ] {
            assert_eq!(parse(&invalid).err(), Some(403));
        }
        assert_eq!(
            parse(&raw.replace("application/json", "text/plain")).err(),
            Some(400)
        );
    }

    #[test]
    fn rejects_ambiguous_or_oversized_requests() {
        for extra in [
            "host: other\r\n",
            "Origin: null\r\n",
            "Content-Length: 0\r\nCONTENT-LENGTH: 0\r\n",
            "Content-Length: +0\r\n",
            "Transfer-Encoding: chunked\r\n",
            "Authorization: Bearer a\r\nauthorization: Bearer b\r\n",
        ] {
            assert_eq!(parse(&post("/frame", extra, "")).err(), Some(400));
        }
        assert_eq!(
            parse(&post("/input", "Content-Length: 1025\r\n", "")).err(),
            Some(413)
        );
        assert_eq!(
            parse(&post("/frame", &"x".repeat(8192), "")).err(),
            Some(431)
        );
        assert_eq!(
            parse(&post("/frame", "Authorization: Basic a\r\n", "")).err(),
            Some(401)
        );
    }

    #[test]
    fn buffered_requests_remain_framed_and_never_inherit_auth_or_origin() {
        let mut wire = post(
            "/input",
            "Connection: Keep-Alive\r\nAuthorization: Bearer session\r\nContent-Length: 2\r\n",
            "{}",
        );
        wire += &post("/frame", "", "");
        wire += &post("/frame", "", "").replace("Origin:", "X-Other:");
        let mut reader = io::BufReader::new(wire.as_bytes());
        let first = read_request(&mut reader, AUTHORITY).unwrap();
        assert!(first.keep_alive);
        assert_eq!(first.body, b"{}");
        assert_eq!(first.bearer.as_deref(), Some("session"));
        let second = read_request(&mut reader, AUTHORITY).unwrap();
        assert!(second.keep_alive);
        assert_eq!(second.path, "/frame");
        assert!(second.bearer.is_none());
        assert_eq!(
            read_request(&mut reader, AUTHORITY).err().unwrap().status,
            403
        );
    }

    #[test]
    fn client_close_disconnect_and_errors_end_reuse() {
        for value in ["close", "CLOSE", "keep-alive, close", "close, keep-alive"] {
            let header = format!("Connection: {value}\r\n");
            assert!(!parse(&post("/frame", &header, "")).unwrap().keep_alive);
        }
        assert!(!parse(&post("/disconnect", "", "")).unwrap().keep_alive);
        for status in [400, 401, 403, 422, 429, 500] {
            let mut data = Vec::new();
            assert!(!respond(&mut data, status, "text/plain", &[], true, None).unwrap());
            assert!(
                String::from_utf8(data)
                    .unwrap()
                    .contains("Connection: close\r\n")
            );
        }
    }

    #[test]
    fn terminal_idle_hints_require_reuse_and_success() {
        let idle = std::time::Duration::from_millis(1500);
        for keep in [true, false] {
            for status in [200, 204, 400, 401, 403, 404, 409, 429, 503] {
                let mut data = Vec::new();
                let hint = Some(ResponseHint::TerminalIdle(idle));
                let reused =
                    respond(&mut data, status, "application/json", b"{}", keep, hint).unwrap();
                let reply = String::from_utf8(data).unwrap();
                assert_eq!(reused, keep && matches!(status, 200 | 204));
                assert_eq!(reply.contains("\r\nX-JTerm-Idle: 1500\r\n"), reused);
                assert!(!reply.contains("X-JWM-Frame"));
                if status == 204 {
                    assert!(!reply.contains("Content-Length"));
                    assert!(reply.ends_with("\r\n\r\n"));
                }
            }
        }
    }

    #[test]
    fn responses_deny_caching_embedding_and_extra_content() {
        let mut data = Vec::new();
        let hint = ResponseHint::DesktopFrame(17);
        assert!(!respond(&mut data, 200, "image/jpeg", b"jpg", false, Some(hint)).unwrap());
        assert!(
            std::str::from_utf8(&data)
                .unwrap()
                .contains("\r\nX-JWM-Frame: 17\r\n")
        );
        let output = String::from_utf8(data).unwrap();
        assert!(output.contains("Connection: close\r\n"));
        assert!(output.contains("Cache-Control: no-store\r\n"));
        assert!(output.contains("Cross-Origin-Opener-Policy: same-origin\r\n"));
        assert!(output.contains("frame-ancestors 'none'"));
        assert!(output.ends_with("Content-Length: 3\r\n\r\njpg"));
        let mut empty = Vec::new();
        assert!(respond(&mut empty, 204, "application/json", b"ignored", true, None).unwrap());
        let output = String::from_utf8(empty).unwrap();
        assert!(output.contains("Connection: keep-alive\r\n"));
        assert!(!output.contains("X-JTerm-Idle"));
        assert!(!output.contains("Content-Length"));
        assert!(output.ends_with("\r\n\r\n"));
    }

    #[test]
    fn stream_accepts_optional_bounded_json_body_and_data_saver_header() {
        let empty = parse(&post("/stream", "", "")).unwrap();
        assert!(empty.body.is_empty());
        assert!(!empty.save_data);

        let body = r#"{"monitor":1,"rtt_ms":220}"#;
        let headers = format!(
            "X-JWM-Layout: 1\r\nX-JWM-Data-Saver: 1\r\nContent-Length: {}\r\n",
            body.len()
        );
        let with_opts = parse(&post("/stream", &headers, body)).unwrap();
        assert_eq!(with_opts.body, body.as_bytes());
        assert!(with_opts.check_layout);
        assert!(with_opts.save_data);

        assert_eq!(
            parse(&post("/stream", "Content-Length: 1025\r\n", "")).err(),
            Some(413)
        );
    }
}
