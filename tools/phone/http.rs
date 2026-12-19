//! One bounded HTTP/1.1 exchange per phone TLS connection. The authority is
//! supplied by the listener and is never inferred from client headers.
use std::io::{self, BufRead, BufReader, Read, Write};

const MAX_HEADERS: u64 = 8192;
const MAX_BODY: usize = 1024;

// Do not derive Debug: the body can contain a pairing PIN.
pub(super) struct Request {
    pub(super) method: String,
    pub(super) path: String,
    pub(super) bearer: Option<String>,
    pub(super) body: Vec<u8>,
}

pub(super) fn read_request(stream: &mut impl Read, authority: &str) -> Result<Request, u16> {
    let mut stream = BufReader::new(stream);
    let mut head = Vec::new();
    let mut bounded = stream.by_ref().take(MAX_HEADERS);
    loop {
        let n = bounded.read_until(b'\n', &mut head).map_err(|_| 400u16)?;
        if n == 0 || !head.ends_with(b"\r\n") {
            return Err(if bounded.limit() == 0 { 431 } else { 400 });
        }
        if n == 2 {
            break;
        }
    }

    let mut fields = [httparse::EMPTY_HEADER; 48];
    let mut request = httparse::Request::new(&mut fields);
    match request.parse(&head) {
        Ok(httparse::Status::Complete(n)) if n == head.len() && request.version == Some(1) => {}
        Err(httparse::Error::TooManyHeaders) => return Err(431),
        _ => return Err(400),
    }
    let method = request.method.ok_or(400u16)?;
    let path = request.path.ok_or(400u16)?;
    let expected = match path {
        "/" | "/phone.js" | "/phone.css" => "GET",
        "/pair" | "/frame" | "/input" | "/disconnect" => "POST",
        _ => return Err(404),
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

    // Browsers may omit Origin on GET and Fetch Metadata on older phones.
    let origin = format!("https://{authority}");
    if header("Host") != Some(authority.as_bytes())
        || match header("Origin") {
            Some(value) => value != origin.as_bytes(),
            None => method == "POST",
        }
        || !matches!(
            header("Sec-Fetch-Site"),
            None | Some(b"same-origin" | b"none")
        )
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
    if length > MAX_BODY {
        return Err(413);
    }
    if (length > 0) != matches!(path, "/pair" | "/input") {
        return Err(400);
    }
    let mut body = vec![0; length];
    stream.read_exact(&mut body).map_err(|_| 400u16)?;
    Ok(Request {
        method: method.into(),
        path: path.into(),
        bearer,
        body,
    })
}

pub(super) fn respond(
    stream: &mut impl Write,
    status: u16,
    content_type: &str,
    body: &[u8],
) -> io::Result<()> {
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
    let content = if status == 204 {
        String::new()
    } else {
        format!(
            "Content-Type: {content_type}\r\nContent-Length: {}\r\n",
            body.len()
        )
    };
    let headers = format!(
        "HTTP/1.1 {status} {reason}\r\n\
         Connection: close\r\n\
         Cache-Control: no-store\r\n\
         Referrer-Policy: same-origin\r\n\
         X-Content-Type-Options: nosniff\r\n\
         X-Frame-Options: DENY\r\n\
         Cross-Origin-Resource-Policy: same-origin\r\n\
         Content-Security-Policy: default-src 'none'; style-src 'self'; script-src 'self'; \
         img-src 'self' blob:; connect-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'\r\n\
         {extra}{content}\r\n"
    );
    stream.write_all(headers.as_bytes())?;
    if status != 204 {
        stream.write_all(body)?;
    }
    stream.flush()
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
        read_request(&mut raw.as_bytes(), AUTHORITY)
    }

    #[test]
    fn routes_are_exact_and_get_needs_no_origin() {
        let get = |path| parse(&format!("GET {path} HTTP/1.1\r\nhOsT: {AUTHORITY}\r\n\r\n"));
        for path in ["/", "/phone.js", "/phone.css"] {
            let request = get(path).unwrap();
            assert_eq!(request.method, "GET");
            assert_eq!(request.path, path);
            assert!(request.body.is_empty());
            assert!(request.bearer.is_none());
        }
        assert_eq!(get("/frame").err(), Some(405));
        assert_eq!(get("/?pin=secret").err(), Some(404));
        assert_eq!(get("/../phone.js").err(), Some(404));
        assert_eq!(parse(&post("/", "", "")).err(), Some(405));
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
        let mut fragmented = Fragmented(raw.as_bytes());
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
    fn responses_deny_caching_embedding_and_extra_content() {
        let mut data = Vec::new();
        respond(&mut data, 200, "image/jpeg", b"jpg").unwrap();
        let output = String::from_utf8(data).unwrap();
        assert!(output.contains("Cache-Control: no-store\r\n"));
        assert!(output.contains("frame-ancestors 'none'"));
        assert!(output.ends_with("Content-Length: 3\r\n\r\njpg"));
        let mut empty = Vec::new();
        respond(&mut empty, 204, "application/json", b"ignored").unwrap();
        let output = String::from_utf8(empty).unwrap();
        assert!(!output.contains("Content-Length"));
        assert!(output.ends_with("\r\n\r\n"));
    }
}
