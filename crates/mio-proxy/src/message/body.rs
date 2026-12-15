use crate::ProxyError;
use mio_plugin_api::{Header, HttpRequest};
use rama::http::{Body, HeaderMap, HeaderName, HeaderValue, Request};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum TunnelTarget {
    Tls {
        authority: String,
        dial_ip: Option<std::net::IpAddr>,
    },
    PlainHttp(String),
}

impl TunnelTarget {
    pub(crate) fn tls(authority: String) -> Self {
        Self::Tls {
            authority,
            dial_ip: None,
        }
    }

    pub(crate) fn tls_with_dial_ip(authority: String, dial_ip: Option<std::net::IpAddr>) -> Self {
        Self::Tls { authority, dial_ip }
    }

    pub(crate) fn dial_ip(&self) -> Option<std::net::IpAddr> {
        match self {
            Self::Tls { dial_ip, .. } => *dial_ip,
            Self::PlainHttp(_) => None,
        }
    }
}

pub(crate) fn request_head_with_fallback(
    request: &Request,
    tunnel: Option<&TunnelTarget>,
    fallback_host: Option<&str>,
) -> Result<HttpRequest, ProxyError> {
    let uri = request.uri();
    let url = if let Some(TunnelTarget::Tls { authority, .. }) = tunnel {
        if request.version() == rama::http::Version::HTTP_2
            && uri
                .scheme_str()
                .is_some_and(|scheme| scheme.eq_ignore_ascii_case("https"))
            && uri.host_str().is_some()
        {
            uri.to_string()
        } else {
            let mut path_and_query = match uri.path() {
                Some(path) => path.to_string(),
                None => String::from("/"),
            };
            if path_and_query.is_empty() || path_and_query == "*" {
                path_and_query = String::from("/");
            } else if !path_and_query.starts_with('/') {
                path_and_query.insert(0, '/');
            }
            if let Some(query) = uri.query() {
                path_and_query.push('?');
                path_and_query.push_str(&query.to_string());
            }
            format!("https://{authority}{path_and_query}")
        }
    } else if uri.scheme().is_some() {
        uri.to_string()
    } else {
        let (scheme, tunnel_authority) = match tunnel {
            Some(TunnelTarget::Tls { authority, .. }) => ("https", Some(authority.as_str())),
            Some(TunnelTarget::PlainHttp(authority)) => ("http", Some(authority.as_str())),
            None => ("http", None),
        };
        let authority = tunnel_authority
            .map(str::to_owned)
            .or_else(|| {
                request
                    .headers()
                    .get("host")
                    .and_then(|host| host.to_str().ok())
                    .map(str::trim)
                    .filter(|host| !host.is_empty())
                    .map(str::to_owned)
            })
            .or_else(|| {
                fallback_host
                    .map(str::trim)
                    .filter(|host| !host.is_empty())
                    .map(crate::route::format_host_for_authority)
            })
            .ok_or_else(|| ProxyError::invalid("缺少请求目标 authority"))?;
        let raw_target = uri.to_string();
        if raw_target == "*" {
            format!("{scheme}://{authority}/")
        } else if raw_target.starts_with('/') || raw_target.is_empty() {
            format!("{scheme}://{authority}{raw_target}")
        } else {
            format!("{scheme}://{authority}/{raw_target}")
        }
    };
    Ok(build_request_head(request, url))
}

pub(crate) fn invalid_request_head(request: &Request) -> HttpRequest {
    let url = request.uri().to_string();
    build_request_head(request, url)
}

fn build_request_head(request: &Request, url: String) -> HttpRequest {
    let version = super::model_version(request.version());
    let mut headers = super::headers(request.headers());
    if version == mio_plugin_api::HttpVersion::Http2
        && !headers.iter().any(|h| h.name.eq_ignore_ascii_case("host"))
        && let Some(host_authority) = incoming_http2_host_value(request.uri(), &url)
    {
        headers.insert(
            0,
            Header {
                name: "Host".into(),
                value: host_authority.into_bytes(),
            },
        );
    }
    HttpRequest {
        method: request.method().to_string(),
        url,
        version,
        headers,
        body: Vec::new(),
        trailers: Vec::new(),
    }
}

fn incoming_http2_host_value(request_uri: &rama::net::uri::Uri, fallback_url: &str) -> Option<String> {
    if request_uri.host().is_some() {
        let mut buf = rama::bytes::BytesMut::new();
        if request_uri.write_h2_authority(&mut buf).is_ok()
            && let Ok(text) = std::str::from_utf8(&buf)
            && !text.is_empty()
        {
            return Some(text.to_owned());
        }
    }
    let uri: rama::net::uri::Uri = fallback_url.parse().ok()?;
    default_host_for_uri(&uri)
}

pub(super) fn default_host_for_uri(uri: &rama::net::uri::Uri) -> Option<String> {
    let host_str = uri.host_str()?;
    let formatted = crate::route::format_host_for_authority(&host_str);
    let default_port = match uri.scheme_str() {
        Some(s) if s.eq_ignore_ascii_case("https") || s.eq_ignore_ascii_case("wss") => Some(443),
        Some(s) if s.eq_ignore_ascii_case("http") || s.eq_ignore_ascii_case("ws") => Some(80),
        _ => None,
    };
    match uri.port_u16() {
        Some(port) if default_port != Some(port) => Some(format!("{formatted}:{port}")),
        _ => Some(formatted),
    }
}

pub(crate) fn validate_h2_host_authority(
    headers: &HeaderMap,
) -> Result<Option<rama::net::address::Authority>, ProxyError> {
    let mut values = headers.get_all("host").iter();
    let Some(first) = values.next() else {
        return Ok(None);
    };
    if values.next().is_some() {
        return Err(ProxyError::invalid("HTTP/2 请求不能包含多个 Host 头"));
    }
    let text = first
        .to_str()
        .map_err(|_| ProxyError::invalid("HTTP/2 Host 头必须为有效 ASCII authority"))?
        .trim();
    if text.is_empty() {
        return Err(ProxyError::invalid("HTTP/2 Host 头不能为空"));
    }
    let authority = rama::net::address::Authority::try_from(text)
        .map_err(|_| ProxyError::invalid(format!("HTTP/2 Host 头不是有效的 :authority：{text}")))?;
    if authority.user_info.is_some() {
        return Err(ProxyError::invalid("HTTP/2 Host 头不能包含用户信息"));
    }
    Ok(Some(authority))
}

pub(super) struct HeaderNormOptions {
    pub update_content_length: bool,
    pub strip_proxy_headers: bool,
    pub strip_100_continue: bool,
    pub preserve_websocket_upgrade: bool,
    pub strip_ws_extensions: bool,
}

pub(crate) fn has_header_token(headers: &HeaderMap, name: &str, token: &str) -> bool {
    headers
        .get_all(name)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .any(|value| {
            value
                .split(',')
                .any(|part| part.trim().eq_ignore_ascii_case(token))
        })
}

pub(crate) fn strip_header_token_str(text: &str, token: &str) -> (bool, Option<String>) {
    let mut removed = false;
    let remaining: Vec<&str> = text
        .split(',')
        .map(str::trim)
        .filter(|part| {
            if part.is_empty() {
                return false;
            }
            if part.eq_ignore_ascii_case(token) {
                removed = true;
                false
            } else {
                true
            }
        })
        .collect();
    let replacement = if remaining.is_empty() {
        None
    } else {
        Some(remaining.join(", "))
    };
    (removed, replacement)
}

pub(crate) fn normalize_headers(
    headers: &mut HeaderMap,
    length: usize,
    has_trailers: bool,
    request: bool,
) {
    normalize_headers_with_options(
        headers,
        length,
        has_trailers,
        request,
        HeaderNormOptions {
            update_content_length: true,
            strip_proxy_headers: true,
            strip_100_continue: false,
            preserve_websocket_upgrade: false,
            strip_ws_extensions: false,
        },
    );
}

pub(super) fn normalize_headers_with_options(
    headers: &mut HeaderMap,
    length: usize,
    has_trailers: bool,
    request: bool,
    opts: HeaderNormOptions,
) {
    let nominated: Vec<String> = headers
        .get_all("connection")
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(',').map(|name| name.trim().to_owned()))
        .collect();
    for name in nominated {
        let keep_upgrade = opts.preserve_websocket_upgrade && name.eq_ignore_ascii_case("upgrade");
        let keep_cl = !opts.update_content_length && name.eq_ignore_ascii_case("content-length");
        if !keep_upgrade && !keep_cl {
            headers.remove(name);
        }
    }
    let hop_by_hop: &[&str] = if opts.preserve_websocket_upgrade {
        &["keep-alive", "transfer-encoding"]
    } else {
        &["connection", "keep-alive", "transfer-encoding", "upgrade"]
    };
    for name in hop_by_hop {
        headers.remove(*name);
    }
    if opts.strip_proxy_headers {
        headers.remove("proxy-connection");
        if request {
            let proxy_names: Vec<HeaderName> = headers
                .keys()
                .filter(|name| {
                    name.as_str()
                        .get(..6)
                        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("proxy-"))
                })
                .cloned()
                .collect();
            for name in proxy_names {
                headers.remove(name);
            }
        }
    }
    if opts.strip_100_continue && request {
        strip_expect_100_continue_map(headers);
    }
    if opts.preserve_websocket_upgrade {
        headers.insert("connection", HeaderValue::from_static("Upgrade"));
        headers.insert("upgrade", HeaderValue::from_static("websocket"));
        headers.remove("content-length");
        headers.remove("trailer");
        if opts.strip_ws_extensions {
            headers.remove("sec-websocket-extensions");
        }
        return;
    }
    if has_trailers {
        headers.remove("content-length");
    } else {
        headers.remove("trailer");
        if opts.update_content_length {
            headers.remove("content-length");
            headers.insert("content-length", HeaderValue::from(length));
        }
    }
}

fn strip_expect_100_continue_map(headers: &mut HeaderMap) {
    if !headers.contains_key("expect") {
        return;
    }
    let kept: Vec<HeaderValue> = headers
        .get_all("expect")
        .iter()
        .filter_map(|value| {
            let Ok(text) = value.to_str() else {
                return Some(value.clone());
            };
            let (removed, remaining) = strip_header_token_str(text, "100-continue");
            if !removed {
                return Some(value.clone());
            }
            remaining.and_then(|rem| HeaderValue::from_str(&rem).ok())
        })
        .collect();
    headers.remove("expect");
    for value in kept {
        headers.append("expect", value);
    }
}

pub(crate) fn strip_header_token_vec(headers: &mut Vec<Header>, header_name: &str, token: &str) {
    headers.retain_mut(|header| {
        if !header.name.eq_ignore_ascii_case(header_name) {
            return true;
        }
        let Ok(text) = std::str::from_utf8(&header.value) else {
            return true;
        };
        let (removed, remaining) = strip_header_token_str(text, token);
        if !removed {
            return true;
        }
        match remaining {
            None => false,
            Some(remaining) => {
                header.value = remaining.into_bytes();
                true
            }
        }
    });
}

pub(crate) fn strip_expect_100_continue_vec(headers: &mut Vec<Header>) {
    strip_header_token_vec(headers, "expect", "100-continue");
}

pub(crate) fn outgoing_body(bytes: Vec<u8>, trailers: &[Header]) -> Result<Body, ProxyError> {
    if trailers.is_empty() {
        return Ok(Body::from(bytes));
    }
    // Unknown size keeps HTTP/1 chunked; an exact-size body would suppress trailers.
    let body = Body::from_stream(rama::futures::stream::iter([Ok::<_, std::io::Error>(
        bytes,
    )]));
    Ok(body.with_trailer_headers(super::header_map(trailers)?))
}
