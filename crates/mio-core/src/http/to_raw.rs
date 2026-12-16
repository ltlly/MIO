use super::*;

fn write_headers_into(
    raw: &mut Vec<u8>,
    fields: &[Header],
    trailers: &[Header],
    frame_chunked_without_trailers: bool,
) -> bool {
    let chunked = !trailers.is_empty() || (frame_chunked_without_trailers && is_chunked(fields));
    for field in fields {
        if chunked
            && (field.name.eq_ignore_ascii_case("content-length")
                || field.name.eq_ignore_ascii_case("transfer-encoding"))
        {
            continue;
        }
        raw.extend_from_slice(field.name.as_bytes());
        raw.extend_from_slice(b": ");
        raw.extend_from_slice(&field.value);
        raw.extend_from_slice(b"\r\n");
    }
    if chunked {
        raw.extend_from_slice(b"Transfer-Encoding: chunked\r\n");
    }
    raw.extend_from_slice(b"\r\n");
    chunked
}

pub(crate) fn append_body_into(
    raw: &mut Vec<u8>,
    body: &[u8],
    trailers: &[Header],
    chunked: bool,
) {
    if chunked {
        if !body.is_empty() {
            use std::io::Write as _;
            let _ = write!(raw, "{:x}\r\n", body.len());
            raw.extend_from_slice(body);
            raw.extend_from_slice(b"\r\n");
        }
        raw.extend_from_slice(b"0\r\n");
        for field in trailers {
            raw.extend_from_slice(field.name.as_bytes());
            raw.extend_from_slice(b": ");
            raw.extend_from_slice(&field.value);
            raw.extend_from_slice(b"\r\n");
        }
        raw.extend_from_slice(b"\r\n");
    } else {
        raw.extend_from_slice(body);
    }
}

pub(crate) fn write_request_head_into(
    method: &str,
    url: &str,
    version: HttpVersion,
    headers: &[Header],
    trailers: &[Header],
    raw: &mut Vec<u8>,
) -> bool {
    raw.clear();
    let target = Url::parse(url)
        .ok()
        .and_then(|_| absolute_request_target(url));
    let target_str = target.as_deref().unwrap_or(url);
    raw.extend_from_slice(method.as_bytes());
    raw.push(b' ');
    raw.extend_from_slice(target_str.as_bytes());
    raw.push(b' ');
    raw.extend_from_slice(version.as_str().as_bytes());
    raw.extend_from_slice(b"\r\n");
    if version == HttpVersion::Http2
        && !headers
            .iter()
            .any(|field| field.name.eq_ignore_ascii_case("host"))
        && let Some(host) = host_header_for_http2(url)
    {
        raw.extend_from_slice(host.name.as_bytes());
        raw.extend_from_slice(b": ");
        raw.extend_from_slice(&host.value);
        raw.extend_from_slice(b"\r\n");
    }
    write_headers_into(raw, headers, trailers, true)
}

pub(crate) fn write_response_head_into(
    version: HttpVersion,
    status: u16,
    reason_phrase: Option<&[u8]>,
    headers: &[Header],
    trailers: &[Header],
    raw: &mut Vec<u8>,
) -> bool {
    use std::io::Write as _;
    raw.clear();
    let _ = write!(raw, "{} {}", version.as_str(), status);
    if let Some(reason) = reason_phrase.filter(|r| !r.is_empty()) {
        raw.push(b' ');
        raw.extend_from_slice(reason);
    }
    raw.extend_from_slice(b"\r\n");
    write_headers_into(raw, headers, trailers, false)
}

fn host_header_for_http2(url: &str) -> Option<Header> {
    let parsed = Url::parse(url).ok()?;
    if !matches!(parsed.scheme(), "http" | "https" | "ws" | "wss") {
        return None;
    }
    let host = parsed.host_str()?;
    let value = match parsed.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_owned(),
    };
    Some(Header {
        name: "Host".into(),
        value: value.into_bytes(),
    })
}

pub fn request_to_raw(request: &HttpRequest) -> Vec<u8> {
    let mut raw = Vec::with_capacity(request.body.len() + 256);
    let chunked = write_request_head_into(
        &request.method,
        &request.url,
        request.version,
        &request.headers,
        &request.trailers,
        &mut raw,
    );
    append_body_into(&mut raw, &request.body, &request.trailers, chunked);
    raw
}

pub fn response_to_raw(response: &HttpResponse) -> Vec<u8> {
    let mut raw = Vec::with_capacity(response.body.len() + 256);
    let chunked = write_response_head_into(
        response.version,
        response.status,
        response.reason_phrase.as_deref(),
        &response.headers,
        &response.trailers,
        &mut raw,
    );
    append_body_into(&mut raw, &response.body, &response.trailers, chunked);
    raw
}
