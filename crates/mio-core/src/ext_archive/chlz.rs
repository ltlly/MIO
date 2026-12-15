//! Streaming parser for `.chlz` ZIP session archives into MIO Proxy History (and Repeater-ready requests).

use std::path::Path;

use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::{
    ExtCollectionReport, ExtImportPhase, ExtImportReport, Header, HttpRequest, HttpResponse,
    HttpVersion,
    ext_archive::{
        chlz_zip::{ChlzZipReader, parse_meta_entry_index, validate_zip_entry_name},
        direct_import::{ImportedProxyFlow, StreamExtEvent},
        import::check_cancel,
    },
    http::{MAX_BODY, decompress_http_body_by_headers},
};

pub(crate) const CHLZ_SCHEMA_FLOOR: u16 = 0;
pub(crate) const CHLZ_SCHEMA_REVISION: u16 = 1;
pub(crate) const CHLZ_HTTP_HISTORY_PATH: &str = "chlz.http_history";

const MAX_CHLZ_META_BYTES: usize = 4 * 1024 * 1024;
const MAX_CHLZ_NOTE_BYTES: usize = 64 * 1024;
const MAX_HEADERS: usize = 1024;

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ChlzMeta {
    #[serde(default)]
    method: Option<String>,
    #[serde(default)]
    protocol_version: Option<String>,
    #[serde(default)]
    scheme: Option<String>,
    #[serde(default)]
    host: Option<String>,
    #[serde(default)]
    actual_port: Option<i64>,
    #[serde(default)]
    port: Option<i64>,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    query: Option<String>,
    #[serde(default)]
    tunnel: Option<bool>,
    #[serde(default)]
    remote_address: Option<String>,
    #[serde(default)]
    times: Option<ChlzTimes>,
    #[serde(default)]
    durations: Option<ChlzDurations>,
    #[serde(default)]
    notes: Option<String>,
    #[serde(default)]
    comment: Option<String>,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default)]
    request: Option<ChlzRequest>,
    #[serde(default)]
    response: Option<ChlzResponse>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ChlzTimes {
    #[serde(default)]
    start: Option<String>,
    #[serde(default)]
    request_begin: Option<String>,
    #[serde(default)]
    response_begin: Option<String>,
    #[serde(default)]
    end: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ChlzDurations {
    #[serde(default)]
    total: Option<i64>,
    #[serde(default)]
    latency: Option<i64>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ChlzSizes {
    #[serde(default)]
    body: Option<u64>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ChlzHeaderBlock {
    #[serde(default)]
    first_line: Option<String>,
    #[serde(default)]
    headers: Vec<ChlzHeaderEntry>,
}

#[derive(Debug, Default, Deserialize)]
struct ChlzHeaderEntry {
    #[serde(default)]
    name: String,
    #[serde(default)]
    value: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ChlzInlineBody {
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    encoded: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ChlzRequest {
    #[serde(default)]
    sizes: Option<ChlzSizes>,
    #[serde(default)]
    body_file: Option<String>,
    #[serde(default)]
    body: Option<ChlzInlineBody>,
    #[serde(default)]
    header: Option<ChlzHeaderBlock>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ChlzResponse {
    #[serde(default)]
    status: Option<u16>,
    #[serde(default)]
    sizes: Option<ChlzSizes>,
    #[serde(default)]
    body_file: Option<String>,
    #[serde(default)]
    body: Option<ChlzInlineBody>,
    #[serde(default)]
    header: Option<ChlzHeaderBlock>,
}

fn collect_sorted_meta_entries(reader: &ChlzZipReader) -> Vec<(String, u64, String)> {
    let mut items: Vec<(String, u64, String)> = reader
        .entry_names()
        .iter()
        .filter_map(|name| {
            let (prefix, index) = parse_meta_entry_index(name)?;
            Some((prefix, index, name.clone()))
        })
        .collect();
    items.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.2.cmp(&b.2)));
    items
}

pub(crate) fn inspect_chlz_report(
    path: &Path,
    cancel: &CancellationToken,
    progress: &mut dyn FnMut(ExtImportPhase, u64, Option<u64>),
) -> Result<ExtImportReport> {
    check_cancel(cancel)?;
    let reader = ChlzZipReader::open(path)?;
    let file_size = reader.file_size();
    progress(ExtImportPhase::Snapshot, 0, Some(file_size));
    let meta_entries = collect_sorted_meta_entries(&reader);
    ensure!(
        !meta_entries.is_empty(),
        "未在 .chlz 归档中发现可解析的会话元数据条目（*-meta.json）"
    );
    let logical = meta_entries.len() as u64;
    progress(ExtImportPhase::Snapshot, file_size, Some(file_size));
    Ok(ExtImportReport {
        schema_floor: CHLZ_SCHEMA_FLOOR,
        schema_revision: CHLZ_SCHEMA_REVISION,
        source_bytes: file_size,
        indexed_items: 0,
        indexed_messages: 0,
        collections: vec![ExtCollectionReport {
            path: CHLZ_HTTP_HISTORY_PATH.into(),
            logical_items: Some(logical),
            indexed_items: 0,
            message_count: 0,
            state: "available".into(),
        }],
        repeater_active_tab: None,
        gaps: Vec::new(),
        complete_archive: false,
    })
}

pub(crate) fn stream_chlz_file(
    path: &Path,
    cancel: &CancellationToken,
    progress: &mut dyn FnMut(ExtImportPhase, u64, Option<u64>),
    on_event: &mut dyn FnMut(StreamExtEvent) -> Result<()>,
) -> Result<(ExtImportReport, Option<usize>)> {
    check_cancel(cancel)?;
    let mut reader = ChlzZipReader::open(path)?;
    let file_size = reader.file_size();
    progress(ExtImportPhase::Archive, 0, Some(file_size));

    let meta_entries = collect_sorted_meta_entries(&reader);
    ensure!(
        !meta_entries.is_empty(),
        "未在 .chlz 归档中发现可解析的会话元数据条目（*-meta.json）"
    );
    let total_logical = meta_entries.len() as u64;
    let mut proxy_count = 0u64;
    let mut total_messages = 0u64;
    let mut skipped_tunnels = 0u64;
    let mut skipped_malformed = 0u64;

    for (slot_idx, (prefix, _orig_idx, meta_name)) in meta_entries.into_iter().enumerate() {
        if slot_idx % 32 == 0 {
            check_cancel(cancel)?;
            progress(ExtImportPhase::Index, proxy_count, Some(total_logical));
        }
        let (meta_bytes, _) = reader
            .read_entry_bounded(&meta_name, MAX_CHLZ_META_BYTES, false)
            .with_context(|| format!("读取 .chlz 会话元数据失败：{meta_name}"))?;
        let meta: ChlzMeta = match serde_json::from_slice(&meta_bytes) {
            Ok(parsed) => parsed,
            Err(_) => {
                skipped_malformed += 1;
                continue;
            }
        };
        match build_proxy_flow(&mut reader, &prefix, &meta, proxy_count)? {
            ParsedEntry::Flow(flow, msg_count) => {
                proxy_count += 1;
                total_messages += msg_count;
                on_event(StreamExtEvent::ProxyFlow(flow))?;
            }
            ParsedEntry::SkippedTunnel => {
                skipped_tunnels += 1;
            }
            ParsedEntry::SkippedMalformed => {
                skipped_malformed += 1;
            }
        }
    }

    let mut gaps = Vec::new();
    if skipped_tunnels > 0 {
        gaps.push(format!("已跳过 {skipped_tunnels} 条纯 CONNECT 隧道条目（无 HTTP 报文）。"));
    }
    if skipped_malformed > 0 {
        gaps.push(format!("已跳过 {skipped_malformed} 条不完整或无法解析的会话条目。"));
    }

    progress(ExtImportPhase::Archive, file_size, Some(file_size));
    progress(ExtImportPhase::Index, proxy_count, Some(total_logical));

    let report = ExtImportReport {
        schema_floor: CHLZ_SCHEMA_FLOOR,
        schema_revision: CHLZ_SCHEMA_REVISION,
        source_bytes: file_size,
        indexed_items: proxy_count,
        indexed_messages: total_messages,
        collections: vec![ExtCollectionReport {
            path: CHLZ_HTTP_HISTORY_PATH.into(),
            logical_items: Some(total_logical),
            indexed_items: proxy_count,
            message_count: total_messages,
            state: if proxy_count > 0 {
                "available".into()
            } else {
                "empty".into()
            },
        }],
        repeater_active_tab: None,
        gaps,
        complete_archive: true,
    };
    Ok((report, None))
}

enum ParsedEntry {
    Flow(Box<ImportedProxyFlow>, u64),
    SkippedTunnel,
    SkippedMalformed,
}

fn parse_http_version(version_hint: Option<&str>, first_line: Option<&str>) -> HttpVersion {
    let inspect = |s: &str| -> Option<HttpVersion> {
        let lower = s.trim().to_ascii_lowercase();
        if lower.contains("http/2") || lower == "h2" || lower == "h2c" || lower.contains("http/3") {
            Some(HttpVersion::Http2)
        } else if lower.contains("http/1.0") {
            Some(HttpVersion::Http10)
        } else if lower.contains("http/1.1") {
            Some(HttpVersion::Http11)
        } else {
            None
        }
    };
    first_line
        .and_then(|line| line.split_ascii_whitespace().last())
        .and_then(inspect)
        .or_else(|| version_hint.and_then(inspect))
        .unwrap_or(HttpVersion::Http11)
}

fn is_valid_token(bytes: &[u8]) -> bool {
    !bytes.is_empty()
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(b))
}

fn sanitize_header_value(raw: &str) -> Vec<u8> {
    let trimmed = raw.as_bytes().trim_ascii();
    trimmed
        .iter()
        .copied()
        .filter(|&b| (b >= 32 && b != 127) || b == b'\t')
        .collect()
}

fn resolve_body_entry_name(prefix: &str, body_file: &str) -> Option<String> {
    let validated = validate_zip_entry_name(body_file.trim()).ok()?;
    if prefix.is_empty() {
        Some(validated)
    } else {
        Some(format!("{prefix}{validated}"))
    }
}

fn load_chlz_body(
    reader: &mut ChlzZipReader,
    prefix: &str,
    body_file: Option<&str>,
    inline_body: Option<&ChlzInlineBody>,
) -> Result<Vec<u8>> {
    if let Some(rel_name) = body_file.map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(full_name) = resolve_body_entry_name(prefix, rel_name)
            && reader.contains(&full_name)
        {
            let (bytes, _) = reader.read_entry_bounded(&full_name, MAX_BODY, true)?;
            return Ok(bytes);
        }
        // Also try exact name in case bodyFile already includes the directory prefix.
        if let Ok(exact) = validate_zip_entry_name(rel_name)
            && reader.contains(&exact)
        {
            let (bytes, _) = reader.read_entry_bounded(&exact, MAX_BODY, true)?;
            return Ok(bytes);
        }
    }
    if let Some(inline) = inline_body {
        if let Some(encoded) = inline.encoded.as_deref().filter(|s| !s.is_empty())
            && let Ok(mut decoded) = crate::codec_util::base64_decode(encoded.as_bytes())
        {
            if decoded.len() > MAX_BODY {
                decoded.truncate(MAX_BODY);
            }
            return Ok(decoded);
        }
        if let Some(text) = inline.text.as_deref() {
            let bytes = text.as_bytes();
            return Ok(bytes[..bytes.len().min(MAX_BODY)].to_vec());
        }
    }
    Ok(Vec::new())
}

fn normalize_host_and_port(raw_host: &str) -> (String, Option<u16>) {
    let trimmed = raw_host.trim();
    if let Some(rest) = trimmed.strip_prefix('[')
        && let Some((ipv6, after)) = rest.split_once(']')
    {
        let port = after
            .strip_prefix(':')
            .and_then(|p| p.parse::<u16>().ok())
            .filter(|&p| p > 0);
        return (ipv6.to_owned(), port);
    }
    if trimmed.matches(':').count() == 1
        && let Some((host, port_str)) = trimmed.rsplit_once(':')
        && let Ok(port) = port_str.parse::<u16>()
        && port > 0
    {
        return (host.to_owned(), Some(port));
    }
    (trimmed.to_owned(), None)
}

fn format_authority(scheme: &str, host: &str, port: Option<u16>) -> String {
    let formatted_host = if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_owned()
    };
    let default_port = if scheme == "https" { 443 } else { 80 };
    match port.filter(|&p| p > 0 && p != default_port) {
        Some(p) => format!("{formatted_host}:{p}"),
        None => formatted_host,
    }
}

fn sanitize_path_and_query(path_raw: &str, query_raw: Option<&str>) -> String {
    let base = path_raw.trim();
    let without_fragment = base.split('#').next().unwrap_or("/");
    let extracted = if without_fragment.starts_with("http://")
        || without_fragment.starts_with("https://")
    {
        crate::http::absolute_request_target(without_fragment).unwrap_or_else(|| "/".into())
    } else if without_fragment.is_empty() {
        "/".into()
    } else if without_fragment.starts_with('/') {
        without_fragment.to_owned()
    } else {
        format!("/{without_fragment}")
    };
    let combined = match query_raw.map(str::trim).filter(|q| !q.is_empty()) {
        Some(q) if !extracted.contains('?') => format!("{extracted}?{q}"),
        _ => extracted,
    };
    let mut out = String::with_capacity(combined.len().max(1));
    for byte in combined.bytes() {
        match byte {
            0x21..=0x7e if byte != b'\\' && byte != b'#' => out.push(byte as char),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    if out.is_empty() || !out.starts_with('/') {
        format!("/{out}")
    } else {
        out
    }
}

fn set_or_update_content_length(headers: &mut Vec<Header>, len: usize, add_if_missing: bool) {
    let value = len.to_string().into_bytes();
    let mut updated = false;
    headers.retain_mut(|h| {
        if !h.name.eq_ignore_ascii_case("content-length") {
            return true;
        }
        if updated {
            return false;
        }
        h.value = value.clone();
        updated = true;
        true
    });
    if !updated && add_if_missing && len > 0 {
        headers.push(Header {
            name: "Content-Length".into(),
            value,
        });
    }
}

/// Normalizes imported `.chlz` body headers:
/// - `.chlz` body files are stored unchunked, so `Transfer-Encoding` is stripped.
/// - `.chlz` response (and sometimes request) body files are frequently already decompressed
///   even though the original wire `Content-Encoding` header remains in `*-meta.json`.
///   If the body fails decompression for its declared `Content-Encoding`, we strip
///   `Content-Encoding` and reconcile `Content-Length` so MIO renders and replays cleanly.
fn normalize_body_headers(
    headers: &mut Vec<Header>,
    body: &[u8],
    wire_body_size: Option<u64>,
    is_request: bool,
) {
    let had_transfer_encoding = headers
        .iter()
        .any(|h| h.name.eq_ignore_ascii_case("transfer-encoding"));
    if had_transfer_encoding {
        headers.retain(|h| !h.name.eq_ignore_ascii_case("transfer-encoding"));
    }

    let had_content_encoding = headers
        .iter()
        .any(|h| h.name.eq_ignore_ascii_case("content-encoding"));
    let mut stripped_content_encoding = false;
    if had_content_encoding && !body.is_empty() {
        let still_compressed =
            decompress_http_body_by_headers(headers, body, MAX_BODY, true).is_some();
        if !still_compressed {
            headers.retain(|h| !h.name.eq_ignore_ascii_case("content-encoding"));
            stripped_content_encoding = true;
        }
    } else if had_content_encoding
        && body.is_empty()
        && wire_body_size.is_some_and(|s| s > 0)
    {
        headers.retain(|h| !h.name.eq_ignore_ascii_case("content-encoding"));
        stripped_content_encoding = true;
    }

    if stripped_content_encoding || had_transfer_encoding {
        set_or_update_content_length(headers, body.len(), is_request);
    }
}

fn parse_rfc3339_millis(raw: Option<&str>) -> Option<i64> {
    let text = raw?.trim();
    if text.is_empty() {
        return None;
    }
    chrono::DateTime::parse_from_rfc3339(text)
        .ok()
        .map(|dt| dt.timestamp_millis())
}

fn parse_remote_ip(raw: Option<&str>) -> String {
    let Some(text) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return String::new();
    };
    let candidate = text.rsplit_once('/').map_or(text, |(_, ip)| ip).trim();
    candidate
        .chars()
        .filter(|c| !c.is_control())
        .take(128)
        .collect()
}

fn parse_notes(meta: &ChlzMeta) -> String {
    let mut parts = Vec::new();
    if let Some(note) = meta.notes.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        parts.push(note.to_owned());
    }
    if let Some(comment) = meta
        .comment
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        && !parts.iter().any(|p| p == comment)
    {
        parts.push(comment.to_owned());
    }
    if !meta.tags.is_empty() {
        let tags: Vec<&str> = meta
            .tags
            .iter()
            .map(String::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();
        if !tags.is_empty() {
            parts.push(format!("[{}]", tags.join(", ")));
        }
    }
    let joined = parts.join("\n");
    if joined.len() <= MAX_CHLZ_NOTE_BYTES {
        joined
    } else {
        let end = joined.floor_char_boundary(MAX_CHLZ_NOTE_BYTES);
        joined[..end].to_owned()
    }
}

fn build_proxy_flow(
    reader: &mut ChlzZipReader,
    prefix: &str,
    meta: &ChlzMeta,
    seq_idx: u64,
) -> Result<ParsedEntry> {
    let is_tunnel = meta.tunnel == Some(true)
        || meta
            .method
            .as_deref()
            .is_some_and(|m| m.eq_ignore_ascii_case("CONNECT"));
    let req_block = meta.request.as_ref();
    let req_header = req_block.and_then(|r| r.header.as_ref());
    if is_tunnel && req_header.is_none() {
        return Ok(ParsedEntry::SkippedTunnel);
    }

    let mut pseudo_method: Option<String> = None;
    let mut pseudo_scheme: Option<String> = None;
    let mut pseudo_authority: Option<String> = None;
    let mut pseudo_path: Option<String> = None;
    let mut host_header_val: Option<String> = None;
    let mut req_headers = Vec::new();

    if let Some(hdr_block) = req_header {
        for entry in &hdr_block.headers {
            if req_headers.len() >= MAX_HEADERS {
                break;
            }
            let name = entry.name.trim();
            if name.is_empty() {
                continue;
            }
            if name.starts_with(':') {
                let val = entry.value.trim().to_owned();
                match name.to_ascii_lowercase().as_str() {
                    ":method" if !val.is_empty() => pseudo_method = Some(val),
                    ":scheme" if !val.is_empty() => pseudo_scheme = Some(val),
                    ":authority" if !val.is_empty() => pseudo_authority = Some(val),
                    ":path" if !val.is_empty() => pseudo_path = Some(val),
                    _ => {}
                }
                continue;
            }
            if !is_valid_token(name.as_bytes()) {
                continue;
            }
            if name.eq_ignore_ascii_case("host") && host_header_val.is_none() {
                let trimmed = entry.value.trim();
                if !trimmed.is_empty() {
                    host_header_val = Some(trimmed.to_owned());
                }
            }
            req_headers.push(Header {
                name: name.to_owned(),
                value: sanitize_header_value(&entry.value),
            });
        }
    }

    let first_line = req_header.and_then(|h| h.first_line.as_deref());
    let first_line_parts: Vec<&str> = first_line
        .map(|line| line.split_ascii_whitespace().collect())
        .unwrap_or_default();

    let raw_method = meta
        .method
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or(pseudo_method.as_deref())
        .or_else(|| first_line_parts.first().copied())
        .unwrap_or("");
    if raw_method.is_empty() {
        return Ok(ParsedEntry::SkippedMalformed);
    }
    if is_tunnel && raw_method.eq_ignore_ascii_case("CONNECT") && meta.response.is_none() {
        return Ok(ParsedEntry::SkippedTunnel);
    }
    let method = if is_valid_token(raw_method.as_bytes()) {
        raw_method.to_owned()
    } else {
        let cleaned: String = raw_method
            .bytes()
            .filter(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(b))
            .map(|b| b as char)
            .collect();
        if cleaned.is_empty() {
            "GET".into()
        } else {
            cleaned
        }
    };

    let meta_port = meta
        .actual_port
        .or(meta.port)
        .and_then(|p| u16::try_from(p).ok())
        .filter(|&p| p > 0);
    let raw_host_source = meta
        .host
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or(pseudo_authority.as_deref())
        .or(host_header_val.as_deref());
    let Some(host_source) = raw_host_source else {
        return Ok(ParsedEntry::SkippedMalformed);
    };
    let (host, host_embedded_port) = normalize_host_and_port(host_source);
    if host.is_empty() {
        return Ok(ParsedEntry::SkippedMalformed);
    }
    let effective_port = meta_port.or(host_embedded_port);

    let scheme_raw = meta
        .scheme
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or(pseudo_scheme.as_deref())
        .unwrap_or(if effective_port == Some(443) {
            "https"
        } else {
            "http"
        });
    let scheme = match scheme_raw.to_ascii_lowercase().as_str() {
        "https" | "wss" => "https",
        _ => "http",
    };

    let authority = format_authority(scheme, &host, effective_port);
    let raw_path = meta
        .path
        .as_deref()
        .filter(|s| !s.is_empty())
        .or(pseudo_path.as_deref())
        .or_else(|| first_line_parts.get(1).copied())
        .unwrap_or("/");
    let path_and_query = sanitize_path_and_query(raw_path, meta.query.as_deref());
    let candidate_url = format!("{scheme}://{authority}{path_and_query}");
    let url = if Url::parse(&candidate_url).is_ok() && !candidate_url.chars().any(char::is_control) {
        candidate_url
    } else {
        let fallback = format!("{scheme}://{authority}/");
        if Url::parse(&fallback).is_ok() {
            fallback
        } else {
            return Ok(ParsedEntry::SkippedMalformed);
        }
    };

    let req_version = parse_http_version(meta.protocol_version.as_deref(), first_line);
    if !req_headers
        .iter()
        .any(|h| h.name.eq_ignore_ascii_case("host"))
    {
        req_headers.insert(
            0,
            Header {
                name: "Host".into(),
                value: authority.as_bytes().to_vec(),
            },
        );
    }

    let req_body = if let Some(req) = req_block {
        load_chlz_body(reader, prefix, req.body_file.as_deref(), req.body.as_ref())?
    } else {
        Vec::new()
    };
    normalize_body_headers(
        &mut req_headers,
        &req_body,
        req_block.and_then(|r| r.sizes.as_ref()).and_then(|s| s.body),
        true,
    );

    let original_request = HttpRequest {
        method,
        url,
        version: req_version,
        headers: req_headers,
        body: req_body,
        trailers: Vec::new(),
    };

    let original_response = if let Some(resp) = meta.response.as_ref() {
        build_response(reader, prefix, meta, resp)?
    } else {
        None
    };

    let start_ms = meta
        .times
        .as_ref()
        .and_then(|t| parse_rfc3339_millis(t.start.as_deref()).or_else(|| parse_rfc3339_millis(t.request_begin.as_deref())));
    let time_known = start_ms.is_some();
    let started_unix_ms = start_ms.unwrap_or(0);
    let end_ms = meta
        .times
        .as_ref()
        .and_then(|t| parse_rfc3339_millis(t.end.as_deref()));
    let resp_begin_ms = meta
        .times
        .as_ref()
        .and_then(|t| parse_rfc3339_millis(t.response_begin.as_deref()));

    let elapsed_ms = meta
        .durations
        .as_ref()
        .and_then(|d| d.total)
        .and_then(|v| u64::try_from(v).ok())
        .or_else(|| {
            start_ms
                .zip(end_ms)
                .and_then(|(s, e)| (e >= s).then(|| (e - s) as u64))
        })
        .unwrap_or(0)
        .min(86_400_000);

    let response_received_ms = meta
        .durations
        .as_ref()
        .and_then(|d| d.latency)
        .and_then(|v| u64::try_from(v).ok())
        .or_else(|| {
            start_ms
                .zip(resp_begin_ms)
                .and_then(|(s, r)| (r >= s).then(|| (r - s) as u64))
        })
        .or_else(|| original_response.as_ref().map(|_| elapsed_ms))
        .map(|v| v.min(86_400_000));

    let msg_count = if original_response.is_some() { 2 } else { 1 };
    Ok(ParsedEntry::Flow(
        Box::new(ImportedProxyFlow {
            index: seq_idx,
            started_unix_ms,
            time_known,
            elapsed_ms,
            response_received_ms,
            listener_port: None,
            remote_ip: parse_remote_ip(meta.remote_address.as_deref()),
            original_request,
            edited_request: None,
            original_response,
            edited_response: None,
            notes: parse_notes(meta),
            highlight: 0,
        }),
        msg_count,
    ))
}

fn build_response(
    reader: &mut ChlzZipReader,
    prefix: &str,
    meta: &ChlzMeta,
    resp: &ChlzResponse,
) -> Result<Option<(HttpResponse, Option<Vec<u8>>)>> {
    let hdr_block = resp.header.as_ref();
    let first_line = hdr_block.and_then(|h| h.first_line.as_deref());
    let mut pseudo_status: Option<u16> = None;
    let mut headers = Vec::new();
    if let Some(block) = hdr_block {
        for entry in &block.headers {
            if headers.len() >= MAX_HEADERS {
                break;
            }
            let name = entry.name.trim();
            if name.is_empty() {
                continue;
            }
            if name.starts_with(':') {
                if name.eq_ignore_ascii_case(":status") {
                    pseudo_status = entry.value.trim().parse::<u16>().ok();
                }
                continue;
            }
            if !is_valid_token(name.as_bytes()) {
                continue;
            }
            headers.push(Header {
                name: name.to_owned(),
                value: sanitize_header_value(&entry.value),
            });
        }
    }

    let (line_status, reason_phrase) = parse_response_first_line(first_line);
    let status = resp
        .status
        .or(line_status)
        .or(pseudo_status)
        .filter(|&c| (100..=999).contains(&c));
    let Some(status) = status else {
        return Ok(None);
    };
    let version = parse_http_version(
        meta.protocol_version.as_deref(),
        first_line.and_then(|l| l.split_ascii_whitespace().next()),
    );
    let body = load_chlz_body(reader, prefix, resp.body_file.as_deref(), resp.body.as_ref())?;
    normalize_body_headers(
        &mut headers,
        &body,
        resp.sizes.as_ref().and_then(|s| s.body),
        false,
    );
    let response = HttpResponse {
        status,
        version,
        reason_phrase: reason_phrase.clone(),
        headers,
        body,
        trailers: Vec::new(),
    };
    Ok(Some((response, reason_phrase)))
}

fn parse_response_first_line(first_line: Option<&str>) -> (Option<u16>, Option<Vec<u8>>) {
    let Some(line) = first_line.map(str::trim).filter(|s| !s.is_empty()) else {
        return (None, None);
    };
    let mut parts = line.splitn(3, ' ');
    let _ver = parts.next();
    let status = parts
        .next()
        .and_then(|s| s.trim().parse::<u16>().ok())
        .filter(|&c| (100..=999).contains(&c));
    let reason = parts
        .next()
        .map(str::trim)
        .filter(|r| !r.is_empty())
        .map(|r| r.as_bytes().to_vec());
    (status, reason)
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;

    use flate2::{Compression, write::DeflateEncoder};
    use flate2::write::GzEncoder;

    use super::*;
    use crate::{
        HistoryEntryId, HttpHistoryFilter, HttpHistoryQuery, HttpHistorySort,
        HttpHistorySortColumn, ProjectKey,
        ext_archive::{ExternalArchiveKind, detect_external_archive_kind, import},
        http::{parse_repeater_request, request_to_raw},
        is_external_archive_file,
        store::ProjectStore,
    };

    fn write_synthetic_zip(path: &Path, entries: &[(&str, &[u8], bool)]) {
        let mut out = Vec::new();
        let mut central = Vec::new();
        for (name, data, deflate) in entries {
            let local_offset = out.len() as u32;
            let crc = crc32fast::hash(data);
            let (method, compressed): (u16, Vec<u8>) = if *deflate {
                let mut enc = DeflateEncoder::new(Vec::new(), Compression::default());
                enc.write_all(data).unwrap();
                (8, enc.finish().unwrap())
            } else {
                (0, data.to_vec())
            };
            let name_bytes = name.as_bytes();
            // Local file header
            out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
            out.extend_from_slice(&20u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&method.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&crc.to_le_bytes());
            out.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
            out.extend_from_slice(&(data.len() as u32).to_le_bytes());
            out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(name_bytes);
            out.extend_from_slice(&compressed);

            // Central directory header
            central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
            central.extend_from_slice(&0x031eu16.to_le_bytes()); // Unix
            central.extend_from_slice(&20u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&method.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&crc.to_le_bytes());
            central.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
            central.extend_from_slice(&(data.len() as u32).to_le_bytes());
            central.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&(0o100644u32 << 16).to_le_bytes());
            central.extend_from_slice(&local_offset.to_le_bytes());
            central.extend_from_slice(name_bytes);
        }
        let cd_offset = out.len() as u32;
        let cd_size = central.len() as u32;
        out.extend_from_slice(&central);
        // End of central directory
        out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&cd_size.to_le_bytes());
        out.extend_from_slice(&cd_offset.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        std::fs::write(path, out).unwrap();
    }

    #[test]
    fn chlz_detect_inspect_convert_and_open_ext_proxy_history_and_repeater_ready() {
        let dir = tempfile::tempdir().unwrap();
        let chlz_path = dir.path().join("synthetic-session.chlz");
        let regular_zip = dir.path().join("ordinary.zip");
        write_synthetic_zip(&regular_zip, &[("readme.txt", b"hello", true)]);
        assert!(!is_external_archive_file(&regular_zip));

        let req0_body = b"alpha=1&beta=hello%20world";
        let res0_json = br#"{"ok":true,"items":[1,2,3]}"#;
        let meta0 = serde_json::json!({
            "status": "COMPLETE",
            "method": "POST",
            "protocolVersion": "HTTP/1.1",
            "scheme": "https",
            "host": "api.example.invalid",
            "actualPort": -1,
            "path": "/v1/submit",
            "query": "mode=test",
            "tunnel": false,
            "remoteAddress": "/127.0.0.1",
            "times": {
                "start": "2026-01-02T03:04:05.123+00:00",
                "responseBegin": "2026-01-02T03:04:05.223+00:00",
                "end": "2026-01-02T03:04:05.323+00:00"
            },
            "durations": { "total": 200, "latency": 100 },
            "notes": "synthetic note",
            "tags": ["lab"],
            "request": {
                "sizes": { "headers": 120, "body": req0_body.len() },
                "bodyFile": "0-req.dat",
                "header": {
                    "firstLine": "POST /v1/submit?mode=test HTTP/1.1",
                    "headers": [
                        { "name": "Host", "value": "api.example.invalid" },
                        { "name": "Content-Type", "value": "application/x-www-form-urlencoded" },
                        { "name": "Content-Length", "value": req0_body.len().to_string() }
                    ]
                }
            },
            "response": {
                "status": 200,
                "sizes": { "headers": 80, "body": 12 },
                "contentEncoding": "gzip",
                "bodyFile": "0-res.json",
                "header": {
                    "firstLine": "HTTP/1.1 200 OK",
                    "headers": [
                        { "name": "Content-Type", "value": "application/json; charset=UTF-8" },
                        { "name": "Transfer-Encoding", "value": "chunked" },
                        { "name": "Content-Encoding", "value": "gzip" }
                    ]
                }
            }
        })
        .to_string();

        // Entry 1: bare CONNECT tunnel should be skipped cleanly.
        let meta1 = serde_json::json!({
            "status": "COMPLETE",
            "method": "CONNECT",
            "scheme": "https",
            "host": "api.example.invalid",
            "actualPort": 443,
            "tunnel": true
        })
        .to_string();

        // Entry 10 (tests numeric ordering: 0 before 10, not lexicographic "10" before "2"):
        // HTTP/2 with pseudo-headers and genuinely gzip-compressed body kept intact.
        let mut gz = GzEncoder::new(Vec::new(), Compression::default());
        gz.write_all(b"compressed-response-body").unwrap();
        let gz_bytes = gz.finish().unwrap();
        let meta10 = serde_json::json!({
            "status": "COMPLETE",
            "method": "GET",
            "protocolVersion": "HTTP/2.0",
            "scheme": "https",
            "host": "lab.example.invalid",
            "actualPort": 8443,
            "path": "/h2/item",
            "query": null,
            "tunnel": false,
            "remoteAddress": "lab.example.invalid/127.0.0.1",
            "request": {
                "header": {
                    "headers": [
                        { "name": ":method", "value": "GET" },
                        { "name": ":scheme", "value": "https" },
                        { "name": ":authority", "value": "lab.example.invalid:8443" },
                        { "name": ":path", "value": "/h2/item" },
                        { "name": "x-trace", "value": "lab-10" }
                    ]
                }
            },
            "response": {
                "status": 200,
                "bodyFile": "10-res.bin",
                "header": {
                    "firstLine": "HTTP/2.0 200",
                    "headers": [
                        { "name": ":status", "value": "200" },
                        { "name": "content-type", "value": "text/plain" },
                        { "name": "content-encoding", "value": "gzip" }
                    ]
                }
            }
        })
        .to_string();

        // Deliberately write 10 before 0 in archive order to verify numeric sorting.
        write_synthetic_zip(
            &chlz_path,
            &[
                ("10-meta.json", meta10.as_bytes(), true),
                ("10-res.bin", &gz_bytes, false),
                ("1-meta.json", meta1.as_bytes(), true),
                ("0-meta.json", meta0.as_bytes(), true),
                ("0-req.dat", req0_body, true),
                ("0-res.json", res0_json, true),
            ],
        );

        assert!(is_external_archive_file(&chlz_path));
        assert_eq!(
            detect_external_archive_kind(&chlz_path),
            Some(ExternalArchiveKind::ChlzSession)
        );

        // 1. Inspect + Convert to .mio project.
        let cancel = CancellationToken::new();
        let inspected = import::inspect(chlz_path.clone(), &cancel, &mut |_, _, _| {}).unwrap();
        assert_eq!(inspected.info.report.collections.len(), 1);
        assert_eq!(inspected.info.report.collections[0].logical_items, Some(3));
        let coverage = import::category_coverage(&inspected.info.report);
        assert!(coverage.iter().any(|c| c.total_slots == Some(3)));

        let out_mio = dir.path().join("converted.mio");
        let (outcome, cleanup) =
            import::convert(inspected, out_mio.clone(), &cancel, &mut |_, _, _| {});
        assert!(cleanup.is_none());
        let crate::ExtJobOutcome::Imported { report, .. } = outcome else {
            panic!("expected Imported outcome, got {outcome:?}");
        };
        assert_eq!(report.indexed_items, 2);
        assert_eq!(report.indexed_messages, 4);

        // 2. Direct open_ext + Proxy History query + Repeater roundtrip.
        let store = ProjectStore::open_ext(&chlz_path, &cancel).unwrap();
        let query = HttpHistoryQuery {
            project: ProjectKey {
                id: store.id,
                generation: 1,
            },
            query_revision: 1,
            offset: 0,
            limit: 50,
            url_filter: String::new(),
            filter: HttpHistoryFilter::default(),
            sort: HttpHistorySort {
                column: HttpHistorySortColumn::Number,
                ascending: true,
            },
            selected_ids: Vec::new(),
        };
        let page = store.query_http_history(&query, &cancel).unwrap();
        assert_eq!(page.total, 2);
        let rows: Vec<_> = page.rows.iter().map(|r| r.live().unwrap()).collect();
        // Numeric order: 0 first, 10 second.
        assert_eq!(rows[0].method, "POST");
        assert_eq!(
            rows[0].url,
            "https://api.example.invalid/v1/submit?mode=test"
        );
        assert_eq!(rows[0].status, Some(200));
        assert_eq!(rows[0].response_bytes, res0_json.len() as u64);
        assert_eq!(rows[0].elapsed_ms, 200);
        let meta0_row = page
            .row_metadata_for(HistoryEntryId::Live(rows[0].id))
            .unwrap();
        assert_eq!(meta0_row.remote_ip, "127.0.0.1");
        assert_eq!(meta0_row.response_received_ms, Some(100));
        assert!(meta0_row.time_known);
        assert!(
            store
                .flows()
                .annotated_live_flow_ids()
                .unwrap()
                .contains(&rows[0].id),
            "imported .chlz notes/tags must be persisted as live flow annotations"
        );

        assert_eq!(rows[1].method, "GET");
        assert_eq!(rows[1].url, "https://lab.example.invalid:8443/h2/item");

        let detail0 = store.flows().read(rows[0].id).unwrap();
        assert_eq!(detail0.request.body, req0_body);
        let resp0 = detail0.response.as_ref().unwrap();
        assert_eq!(resp0.body, res0_json);
        assert!(
            !resp0
                .headers
                .iter()
                .any(|h| h.name.eq_ignore_ascii_case("content-encoding")
                    || h.name.eq_ignore_ascii_case("transfer-encoding")),
            "already-decoded .chlz response must strip stale Content-Encoding and Transfer-Encoding"
        );

        // Verify Repeater compatibility: raw serialization + parse_repeater_request roundtrips cleanly.
        let raw0 = request_to_raw(&detail0.request);
        let reparsed0 =
            parse_repeater_request(&raw0, &detail0.request.url, detail0.request.version, true)
                .unwrap();
        assert_eq!(reparsed0.method, "POST");
        assert_eq!(reparsed0.url, detail0.request.url);
        assert_eq!(reparsed0.body, req0_body);

        let detail1 = store.flows().read(rows[1].id).unwrap();
        assert_eq!(detail1.request.version, HttpVersion::Http2);
        assert!(
            !detail1
                .request
                .headers
                .iter()
                .any(|h| h.name.starts_with(':')),
            "HTTP/2 pseudo-headers must be stripped from request headers"
        );
        assert!(
            detail1
                .response
                .as_ref()
                .unwrap()
                .headers
                .iter()
                .any(|h| h.name.eq_ignore_ascii_case("content-encoding")),
            "genuinely gzip-compressed response body must retain Content-Encoding"
        );
        let raw1 = request_to_raw(&detail1.request);
        let reparsed1 =
            parse_repeater_request(&raw1, &detail1.request.url, detail1.request.version, true)
                .unwrap();
        assert_eq!(reparsed1.url, detail1.request.url);
    }

    #[test]
    fn chlz_rejects_path_traversal_entries() {
        let dir = tempfile::tempdir().unwrap();
        let bad = dir.path().join("traversal.chlz");
        write_synthetic_zip(
            &bad,
            &[
                ("../0-meta.json", b"{}", true),
                ("0-meta.json", b"{}", true),
            ],
        );
        assert!(!is_external_archive_file(&bad));
        let cancel = CancellationToken::new();
        assert!(inspect_chlz_report(&bad, &cancel, &mut |_, _, _| {}).is_err());
    }
}
