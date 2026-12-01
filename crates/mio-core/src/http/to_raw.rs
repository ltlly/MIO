use super::*;

fn write_message(
    mut raw: Vec<u8>,
    fields: &[Header],
    body: &[u8],
    trailers: &[Header],
    frame_chunked_without_trailers: bool,
) -> Vec<u8> {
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
    if chunked {
        if !body.is_empty() {
            raw.extend_from_slice(format!("{:x}\r\n", body.len()).as_bytes());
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
    raw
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
    let target = Url::parse(&request.url)
        .ok()
        .and_then(|_| absolute_request_target(&request.url))
        .unwrap_or_else(|| request.url.clone());
    let mut start_line = format!(
        "{} {} {}\r\n",
        request.method,
        target,
        request.version.as_str()
    )
    .into_bytes();
    if request.version == HttpVersion::Http2
        && !request
            .headers
            .iter()
            .any(|field| field.name.eq_ignore_ascii_case("host"))
        && let Some(host) = host_header_for_http2(&request.url)
    {
        start_line.extend_from_slice(host.name.as_bytes());
        start_line.extend_from_slice(b": ");
        start_line.extend_from_slice(&host.value);
        start_line.extend_from_slice(b"\r\n");
    }
    write_message(
        start_line,
        &request.headers,
        &request.body,
        &request.trailers,
        true,
    )
}

pub fn response_to_raw(response: &HttpResponse) -> Vec<u8> {
    let mut start_line = format!("{} {}", response.version.as_str(), response.status).into_bytes();
    if let Some(reason) = response.reason_phrase.as_deref().filter(|r| !r.is_empty()) {
        start_line.push(b' ');
        start_line.extend_from_slice(reason);
    }
    start_line.extend_from_slice(b"\r\n");
    write_message(
        start_line,
        &response.headers,
        &response.body,
        &response.trailers,
        false,
    )
}
