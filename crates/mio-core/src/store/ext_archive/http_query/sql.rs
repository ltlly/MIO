use anyhow::{Context, Result, ensure};
use rusqlite::{
    Connection,
    functions::FunctionFlags,
    params,
    types::{Value as SqlValue, ValueRef},
};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use std::collections::BTreeMap;

use super::*;
use crate::store::plugin_storage::LiveHttpAnnotation;

const TIME: &str = "$.record.mapping.value.time";

pub(super) struct QueryScalarGuard<'conn> {
    connection: &'conn Connection,
}

impl Drop for QueryScalarGuard<'_> {
    fn drop(&mut self) {
        let _ = self
            .connection
            .remove_function("http_history_live_has_notes", 1);
        let _ = self
            .connection
            .remove_function("http_history_live_highlighted", 1);
        let _ = self
            .connection
            .remove_function("http_history_live_note_sort", 1);
        let _ = self
            .connection
            .remove_function("http_history_archive_sort_meta", 1);
        let _ = self
            .connection
            .remove_function("http_history_ext_match", 1);
    }
}

fn matches_extension_set(
    request_path: &str,
    extensions: &HashSet<String>,
    has_dotted_ext: bool,
    min_ext_len: usize,
    max_ext_len: usize,
) -> bool {
    if extensions.is_empty() {
        return false;
    }
    let path = request_path.split('#').next().unwrap_or(request_path);
    let last_segment = path.rsplit('/').next().unwrap_or(path);
    let check_suffix = |suffix: &str| -> bool {
        let len = suffix.len();
        if len < min_ext_len || len > max_ext_len || !suffix.is_ascii() {
            return false;
        }
        if len <= 64 {
            let mut buf = [0u8; 64];
            for (dst, &src) in buf[..len].iter_mut().zip(suffix.as_bytes()) {
                *dst = src.to_ascii_lowercase();
            }
            // Safe because `suffix` is verified ASCII.
            let lowered = std::str::from_utf8(&buf[..len]).unwrap_or("");
            extensions.contains(lowered)
        } else {
            extensions.contains(&suffix.to_ascii_lowercase())
        }
    };
    if !has_dotted_ext {
        let Some((_, suffix)) = last_segment.rsplit_once('.') else {
            return false;
        };
        return check_suffix(suffix);
    }
    for (idx, &byte) in last_segment.as_bytes().iter().enumerate() {
        if byte == b'.' && check_suffix(&last_segment[idx + 1..]) {
            return true;
        }
    }
    false
}
const ANNOTATIONS: &str = "$.record.mapping.value.annotations";
const HIGHLIGHT: &str = "$.record.mapping.value.highlight.observation.value";
const SERVICE: &str = "$.record.mapping.value.request.parsed_request.observation.value.mapping.value.service.observation.value.mapping.value";

pub(crate) fn http_history_host_origin(raw: &str) -> String {
    if raw.is_empty()
        || raw.contains('\\')
        || raw.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return String::new();
    }
    let Ok(parsed) = url::Url::parse(raw) else {
        return String::new();
    };
    let scheme = parsed.scheme();
    if !matches!(scheme, "http" | "https") {
        return String::new();
    }
    let Some(host) = parsed.host_str() else {
        return String::new();
    };
    match parsed.port() {
        Some(port) => format!("{scheme}://{host}:{port}"),
        None => format!("{scheme}://{host}"),
    }
}

pub(crate) fn http_history_request_path(raw: &str) -> String {
    let path_and_query = crate::http_history_path_and_query(raw);
    path_and_query
        .split(['?', '#'])
        .next()
        .unwrap_or("")
        .to_owned()
}

pub(super) fn compute_live_response_length(
    head_raw: Option<&[u8]>,
    stored_length: Option<i64>,
    fallback_body_bytes: Option<i64>,
    has_response: bool,
) -> rusqlite::Result<Option<i64>> {
    if let Some(bytes) = head_raw {
        let head: crate::store::OwnedResponseHead = serde_json::from_slice(bytes)
            .map_err(|err| rusqlite::Error::UserFunctionError(Box::new(err)))?;
        let fallback = fallback_body_bytes
            .and_then(|v| u64::try_from(v).ok())
            .unwrap_or(0);
        let body_bytes = head.body_bytes.unwrap_or(fallback);
        let len = crate::http::intruder_response_len(
            head.version,
            head.status,
            head.reason_phrase.as_deref(),
            &head.headers,
            body_bytes,
        );
        let len_i64 =
            i64::try_from(len).map_err(|err| rusqlite::Error::UserFunctionError(Box::new(err)))?;
        return Ok(Some(len_i64));
    }
    if !has_response {
        return Ok(None);
    }
    if let Some(len) = stored_length.filter(|&v| v >= 0) {
        return Ok(Some(len));
    }
    Ok(fallback_body_bytes.filter(|&v| v >= 0))
}

pub(super) fn extract_path_extension_sql(raw_url: &str) -> Option<String> {
    let path_and_query = crate::http_history_path_and_query(raw_url);
    let path = path_and_query.split(['?', '#']).next().unwrap_or("");
    let segment = path.rsplit('/').next().filter(|s| !s.is_empty())?;
    let (_, ext) = segment.rsplit_once('.')?;
    if !ext.is_empty()
        && ext.len() <= 16
        && ext
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        Some(ext.to_owned())
    } else {
        None
    }
}

pub(super) fn normalize_note_sql(raw: Option<&str>) -> Option<String> {
    let text = raw?;
    let normalized = text
        .chars()
        .take(256)
        .collect::<String>()
        .replace("\r\n", " ")
        .replace(['\r', '\n', '\t'], " ");
    (!normalized.is_empty()).then_some(normalized)
}

fn optional_blob_or_text<'a>(ctx: &'a rusqlite::functions::Context<'_>, idx: usize) -> rusqlite::Result<Option<&'a [u8]>> {
    match ctx.get_raw(idx) {
        ValueRef::Blob(bytes) | ValueRef::Text(bytes) => Ok(Some(bytes)),
        ValueRef::Null => Ok(None),
        _ => Err(rusqlite::Error::UserFunctionError(
            "HTTP 历史标量函数二进制参数类型无效".into(),
        )),
    }
}

fn decode_stored_meta_sql(raw: Option<&[u8]>) -> Option<crate::HttpHistoryRowMetadata> {
    let bytes = raw.filter(|b| b.len() <= crate::store::messages::MAX_HTTP_HISTORY_META_BYTES)?;
    let stored: crate::store::messages::StoredHttpHistoryMetadata =
        serde_json::from_slice(bytes).ok()?;
    Some(stored.metadata)
}

fn decode_request_head_sql(raw: Option<&[u8]>) -> rusqlite::Result<Option<crate::store::OwnedRequestHead>> {
    let Some(bytes) = raw else {
        return Ok(None);
    };
    serde_json::from_slice(bytes)
        .map(Some)
        .map_err(|err| rusqlite::Error::UserFunctionError(Box::new(err)))
}

fn decode_response_head_sql(raw: Option<&[u8]>) -> rusqlite::Result<Option<crate::store::OwnedResponseHead>> {
    let Some(bytes) = raw else {
        return Ok(None);
    };
    serde_json::from_slice(bytes)
        .map(Some)
        .map_err(|err| rusqlite::Error::UserFunctionError(Box::new(err)))
}

pub(super) fn register_scalar_functions(connection: &Connection) -> Result<()> {
    crate::store::json_validate::register_unique_json_function(connection)?;
    let flags = FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC;
    connection.create_scalar_function("http_history_path_and_query", 1, flags, |ctx| {
        let raw = ctx.get_raw(0).as_str().unwrap_or("");
        Ok(crate::http_history_path_and_query(raw))
    })?;
    connection.create_scalar_function("http_history_host_origin", 1, flags, |ctx| {
        let raw = ctx.get_raw(0).as_str().unwrap_or("");
        Ok(http_history_host_origin(raw))
    })?;
    connection.create_scalar_function("http_history_request_path", 1, flags, |ctx| {
        let raw = ctx.get_raw(0).as_str().unwrap_or("");
        Ok(http_history_request_path(raw))
    })?;
    connection.create_scalar_function("http_history_response_length", 4, flags, |ctx| {
        let head_raw = match ctx.get_raw(0) {
            ValueRef::Blob(bytes) => Some(bytes),
            ValueRef::Text(bytes) => Some(bytes),
            ValueRef::Null => None,
            _ => {
                return Err(rusqlite::Error::UserFunctionError(
                    "HTTP 历史原始响应头类型无效".into(),
                ));
            }
        };
        let stored_length = ctx.get::<Option<i64>>(1)?;
        let fallback_body_bytes = ctx.get::<Option<i64>>(2)?;
        let has_response = ctx.get::<Option<i64>>(3)?.unwrap_or(0) != 0;
        compute_live_response_length(head_raw, stored_length, fallback_body_bytes, has_response)
    })?;
    connection.create_scalar_function("http_history_extension", 1, flags, |ctx| {
        let raw = ctx.get_raw(0).as_str().unwrap_or("");
        Ok(extract_path_extension_sql(raw))
    })?;
    connection.create_scalar_function("http_history_ip_literal", 1, flags, |ctx| {
        let raw = ctx.get_raw(0).as_str().unwrap_or("");
        let ip = super::extract_url_ip_literal(raw);
        Ok((!ip.is_empty()).then_some(ip))
    })?;
    connection.create_scalar_function("http_history_normalize_note", 1, flags, |ctx| {
        let raw = ctx.get::<Option<String>>(0)?;
        Ok(normalize_note_sql(raw.as_deref()))
    })?;
    connection.create_scalar_function("http_history_live_params", 4, flags, |ctx| {
        let req = decode_request_head_sql(optional_blob_or_text(ctx, 0)?)?;
        let stored = decode_stored_meta_sql(optional_blob_or_text(ctx, 1)?);
        let pending_params = ctx.get::<Option<String>>(2)?;
        let fallback_url = ctx.get_raw(3).as_str().unwrap_or("");
        let req_url = req.as_ref().map_or(fallback_url, |r| r.url.as_str());
        let text = if let Some(req) = &req
            && (req.params_known.is_some() || req.has_params.is_some() || req.params_error.is_some())
        {
            let known = req.params_known.unwrap_or(req.has_params.is_some());
            if !(req.params_error.is_none() || !known) {
                return Err(rusqlite::Error::UserFunctionError(
                    "HTTP 参数分析状态与诊断冲突".into(),
                ));
            }
            if !(!known || req.has_params.is_some()) {
                return Err(rusqlite::Error::UserFunctionError(
                    "HTTP 参数分析缺少已知结果".into(),
                ));
            }
            if !known {
                "?"
            } else if req.has_params.unwrap_or(false) {
                "✓"
            } else {
                ""
            }
        } else if req.is_none()
            && let Some(p) = pending_params.as_deref()
        {
            p
        } else if let Some(stored) = &stored {
            stored.params_cell_text()
        } else {
            match url_has_parameters(req_url, &CancellationToken::new()) {
                Ok(true) => "✓",
                Ok(false) | Err(_) => "?",
            }
        };
        Ok((!text.is_empty()).then(|| text.to_owned()))
    })?;
    connection.create_scalar_function("http_history_live_edited", 3, flags, |ctx| {
        let db_edited = ctx.get::<Option<i64>>(0)?.unwrap_or(0) != 0;
        let stored = decode_stored_meta_sql(optional_blob_or_text(ctx, 1)?);
        let pending_edited = ctx.get::<Option<i64>>(2)?.unwrap_or(0) != 0;
        let edited = db_edited
            || pending_edited
            || stored.is_some_and(|m| m.edited || m.has_original_request || m.has_original_response);
        Ok(edited.then(|| "✓".to_owned()))
    })?;
    connection.create_scalar_function("http_history_live_mime", 3, flags, |ctx| {
        let resp = decode_response_head_sql(optional_blob_or_text(ctx, 0)?)?;
        let stored = decode_stored_meta_sql(optional_blob_or_text(ctx, 1)?);
        let pending_mime = ctx.get::<Option<String>>(2)?;
        let mime = if let Some(resp) = &resp {
            resp.mime_type
                .clone()
                .filter(|m| !m.is_empty())
                .or_else(|| stored.as_ref().map(|s| s.mime_type.clone()).filter(|m| !m.is_empty()))
                .unwrap_or_else(|| {
                    crate::http::infer_history_display_mime_type(&resp.headers, &[]).to_owned()
                })
        } else {
            stored
                .as_ref()
                .map(|s| s.mime_type.clone())
                .filter(|m| !m.is_empty())
                .or_else(|| pending_mime.filter(|m| !m.is_empty()))
                .unwrap_or_default()
        };
        Ok((!mime.is_empty()).then_some(mime))
    })?;
    connection.create_scalar_function("http_history_live_title", 3, flags, |ctx| {
        let resp = decode_response_head_sql(optional_blob_or_text(ctx, 0)?)?;
        let stored = decode_stored_meta_sql(optional_blob_or_text(ctx, 1)?);
        let pending_title = ctx.get::<Option<String>>(2)?;
        let (title, title_error) = if let Some(resp) = &resp {
            let mime = resp
                .mime_type
                .clone()
                .filter(|m| !m.is_empty())
                .or_else(|| stored.as_ref().map(|s| s.mime_type.clone()).filter(|m| !m.is_empty()))
                .unwrap_or_else(|| {
                    crate::http::infer_history_display_mime_type(&resp.headers, &[]).to_owned()
                });
            if resp.title_error.is_some() {
                if !resp.title.as_ref().is_none_or(String::is_empty) {
                    return Err(rusqlite::Error::UserFunctionError(
                        "HTTP 标题分析状态与诊断冲突".into(),
                    ));
                }
                (String::new(), resp.title_error.clone())
            } else if let Some(t) = &resp.title {
                (t.clone(), None)
            } else if let Some(stored) = &stored {
                (stored.title.clone(), stored.title_error.clone())
            } else {
                (String::new(), (mime == "html").then(|| "HTTP 原始响应未保存标题分析结果".into()))
            }
        } else if let Some(stored) = &stored {
            (stored.title.clone(), stored.title_error.clone())
        } else if let Some(p) = pending_title {
            (p, None)
        } else {
            (String::new(), None)
        };
        let cell = if !title.is_empty() || title_error.is_none() {
            title
        } else {
            "标题读取失败".into()
        };
        Ok((!cell.is_empty()).then_some(cell))
    })?;
    connection.create_scalar_function("http_history_live_cookies", 4, flags, |ctx| {
        let req = decode_request_head_sql(optional_blob_or_text(ctx, 0)?)?;
        let resp = decode_response_head_sql(optional_blob_or_text(ctx, 1)?)?;
        let stored = decode_stored_meta_sql(optional_blob_or_text(ctx, 2)?);
        let pending_cookies = ctx.get::<Option<String>>(3)?;
        if req.is_none() && resp.is_none() {
            if let Some(p) = pending_cookies.filter(|s| !s.is_empty()) {
                return Ok(Some(p));
            }
            if let Some(stored) = &stored {
                let cell = if !stored.cookies.is_empty() || stored.cookies_error.is_none() {
                    stored.cookies.clone()
                } else {
                    "Cookie 解析失败".into()
                };
                return Ok((!cell.is_empty()).then_some(cell));
            }
        }
        let (cookies, cookies_error) = super::analysis_text(super::history_cookies(
            req.as_ref().map(|r| r.headers.as_slice()),
            resp.as_ref().map(|r| r.headers.as_slice()),
        ));
        let cell = if !cookies.is_empty() || cookies_error.is_none() {
            cookies
        } else {
            "Cookie 解析失败".into()
        };
        Ok((!cell.is_empty()).then_some(cell))
    })?;
    connection.create_scalar_function("http_history_live_ip", 4, flags, |ctx| {
        let req = decode_request_head_sql(optional_blob_or_text(ctx, 0)?)?;
        let stored = decode_stored_meta_sql(optional_blob_or_text(ctx, 1)?);
        let pending_ip = ctx.get::<Option<String>>(2)?;
        let fallback_url = ctx.get_raw(3).as_str().unwrap_or("");
        let req_url = req.as_ref().map_or(fallback_url, |r| r.url.as_str());
        let ip = pending_ip
            .filter(|ip| !ip.is_empty())
            .or_else(|| req.as_ref().and_then(|r| r.remote_ip.clone()).filter(|ip| !ip.is_empty()))
            .or_else(|| stored.as_ref().map(|s| s.remote_ip.clone()).filter(|ip| !ip.is_empty()))
            .unwrap_or_else(|| super::extract_url_ip_literal(req_url));
        Ok((!ip.is_empty()).then_some(ip))
    })?;
    connection.create_scalar_function("http_history_live_response_timer", 3, flags, |ctx| {
        let resp = decode_response_head_sql(optional_blob_or_text(ctx, 0)?)?;
        let stored = decode_stored_meta_sql(optional_blob_or_text(ctx, 1)?);
        let pending_ms = ctx.get::<Option<i64>>(2)?;
        let timer = pending_ms
            .filter(|&v| v >= 0)
            .or_else(|| {
                resp.as_ref()
                    .and_then(|r| r.response_received_ms)
                    .and_then(|v| i64::try_from(v).ok())
            })
            .or_else(|| {
                stored
                    .as_ref()
                    .and_then(|s| s.response_received_ms)
                    .and_then(|v| i64::try_from(v).ok())
            });
        Ok(timer)
    })?;
    connection.create_scalar_function("http_history_live_time", 3, flags, |ctx| {
        let started = ctx.get::<Option<i64>>(0)?;
        let req = decode_request_head_sql(optional_blob_or_text(ctx, 1)?)?;
        let stored = decode_stored_meta_sql(optional_blob_or_text(ctx, 2)?);
        let time_known = req
            .as_ref()
            .and_then(|r| r.time_known)
            .or_else(|| stored.as_ref().map(|s| s.time_known))
            .unwrap_or(true);
        Ok(time_known.then_some(started).flatten())
    })?;
    Ok(())
}

fn unfiltered_live() -> String {
    "live AS (
        SELECT id, started, summary,
               listener_port AS denorm_listener_port,
               capture_number AS denorm_capture_number,
               response_length AS denorm_response_length,
               1 AS is_proxy
        FROM flows WHERE source='Proxy'
    )"
    .to_owned()
}

fn unique_object(value: &str, limit: usize) -> String {
    format!("mio_unique_json_object({value},{limit})")
}

pub(super) fn validate_unique_json(connection: &Connection, source: Option<Uuid>) -> Result<()> {
    let live = unique_object("summary", MAX_SUMMARY_BYTES);
    let invalid: bool = connection.query_row(
        &format!(
            "{LIVE_HISTORY} SELECT EXISTS(SELECT 1 FROM live WHERE is_proxy=1 AND NOT ({live}))"
        ),
        params!["", MAX_SUMMARY_BYTES as i64],
        |row| row.get(0),
    )?;
    ensure!(
        !invalid,
        "HTTP 历史摘要 JSON 损坏或包含重复字段；未按有歧义的值筛选"
    );
    if let Some(source) = source {
        let metadata = unique_object("i.metadata", super::super::MAX_METADATA_BYTES);
        let summary = unique_object("m.summary", MAX_SUMMARY_BYTES);
        let invalid: bool = connection.query_row(
            &format!("SELECT EXISTS(SELECT 1 FROM ext_items i
                WHERE i.source=?1 AND i.collection IN ('root.f1.f0','root.f1.f1') AND NOT ({metadata}))
                OR EXISTS(SELECT 1 FROM ext_messages m JOIN ext_items i ON i.id=m.item
                WHERE i.source=?1 AND i.collection IN ('root.f1.f0','root.f1.f1')
                    AND m.field_id IN (15,18) AND NOT ({summary}))"),
            [source.to_string()],
            |row| row.get(0),
        )?;
        ensure!(
            !invalid,
            "HTTP 归档摘要或注解 JSON 损坏或包含重复字段；未按有歧义的值筛选"
        );
    }
    Ok(())
}

pub(super) fn validate_archive_bindings(
    connection: &Connection,
    source: Uuid,
    cancel: &CancellationToken,
) -> Result<()> {
    let mut statement = connection.prepare(&format!(
        "{CANONICAL} SELECT c.id,m.id FROM canonical c JOIN ext_messages m ON m.item=c.id
            WHERE m.field_id IN (15,18) ORDER BY c.id,m.field_id"
    ))?;
    let mut rows = statement.query([source.to_string()])?;
    let mut owner: Option<(crate::ExtItem, Value)> = None;
    while let Some(row) = rows.next()? {
        ensure!(!cancel.is_cancelled(), "HTTP 历史查询已取消");
        let item_id = Uuid::parse_str(row.get_ref(0)?.as_str()?)?;
        if owner.as_ref().is_none_or(|(item, _)| item.id != item_id) {
            let item = read_item(connection, item_id)?;
            ensure!(item.source_id == source, "HTTP 归档原始消息来源不一致");
            let metadata = serde_json::from_slice(&item.metadata_json)?;
            owner = Some((item, metadata));
        }
        let message =
            read_message_summary(connection, Uuid::parse_str(row.get_ref(1)?.as_str()?)?)?;
        let (item, metadata) = owner.as_ref().expect("current message retains its item");
        if message.field_id == 15 {
            request_origin_from_metadata(item, metadata, &message)?;
        } else {
            validate_message_binding(item, metadata, &message)?;
        }
    }
    Ok(())
}

pub(super) fn validate_original_heads(
    connection: &Connection,
    pending: &[HttpHistoryPending],
    cancel: &CancellationToken,
) -> Result<()> {
    let mut proxy_ids: HashSet<String> = HashSet::new();
    {
        let mut stmt = connection.prepare("SELECT id FROM flows WHERE source='Proxy'")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            proxy_ids.insert(row.get(0)?);
        }
    }
    let pending_ids: HashSet<String> = pending
        .iter()
        .map(|entry| entry.summary.id.to_string())
        .collect();
    let mut seen_req: HashSet<String> = HashSet::with_capacity(proxy_ids.len());

    let mut cur_flow = String::new();
    let mut active = false;
    let mut has_req = false;
    let mut req_is_blob = false;
    let mut req_buf: Vec<u8> = Vec::new();
    let mut has_side_2 = false;
    let mut has_resp = false;
    let mut resp_is_blob = false;
    let mut resp_buf: Vec<u8> = Vec::new();
    let mut has_side_3 = false;

    let flush = |flow: &str,
                 has_req: bool,
                 req_is_blob: bool,
                 req_buf: &[u8],
                 has_resp: bool,
                 resp_is_blob: bool,
                 resp_buf: &[u8],
                 seen_req: &mut HashSet<String>| -> Result<()> {
        if has_req {
            ensure!(req_is_blob, "HTTP 历史原始消息头缺失、损坏或包含重复字段");
            crate::store::json_validate::validate_request_head_blob(
                req_buf,
                crate::store::MAX_MESSAGE_HEAD_BYTES,
            )?;
            seen_req.insert(flow.to_owned());
        }
        if has_resp {
            ensure!(resp_is_blob, "HTTP 历史原始消息头缺失、损坏或包含重复字段");
            crate::store::json_validate::validate_response_head_blob(
                resp_buf,
                crate::store::MAX_MESSAGE_HEAD_BYTES,
            )?;
        }
        Ok(())
    };

    let mut stmt =
        connection.prepare("SELECT flow, side, typeof(head), head FROM messages ORDER BY flow, side")?;
    let mut rows = stmt.query([])?;
    let mut scanned = 0usize;
    while let Some(row) = rows.next()? {
        if scanned.is_multiple_of(1024) {
            ensure!(!cancel.is_cancelled(), "HTTP 历史查询已取消");
        }
        scanned += 1;
        let flow = row.get_ref(0)?.as_str()?;
        if flow != cur_flow {
            if active {
                flush(
                    &cur_flow,
                    has_req,
                    req_is_blob,
                    &req_buf,
                    has_resp,
                    resp_is_blob,
                    &resp_buf,
                    &mut seen_req,
                )?;
            }
            cur_flow.clear();
            cur_flow.push_str(flow);
            active = proxy_ids.contains(flow) || pending_ids.contains(flow);
            has_req = false;
            req_is_blob = false;
            req_buf.clear();
            has_side_2 = false;
            has_resp = false;
            resp_is_blob = false;
            resp_buf.clear();
            has_side_3 = false;
        }
        if !active {
            continue;
        }
        let side: i64 = row.get(1)?;
        match side {
            0 | 2 => {
                if side == 2 || !has_side_2 {
                    has_req = true;
                    if side == 2 {
                        has_side_2 = true;
                    }
                    req_is_blob = row.get_ref(2)?.as_str().ok() == Some("blob");
                    req_buf.clear();
                    if req_is_blob
                        && let ValueRef::Blob(bytes) = row.get_ref(3)?
                    {
                        req_buf.extend_from_slice(bytes);
                    }
                }
            }
            1 | 3 if side == 3 || !has_side_3 => {
                has_resp = true;
                if side == 3 {
                    has_side_3 = true;
                }
                resp_is_blob = row.get_ref(2)?.as_str().ok() == Some("blob");
                resp_buf.clear();
                if resp_is_blob
                    && let ValueRef::Blob(bytes) = row.get_ref(3)?
                {
                    resp_buf.extend_from_slice(bytes);
                }
            }
            _ => {}
        }
    }
    if active {
        flush(
            &cur_flow,
            has_req,
            req_is_blob,
            &req_buf,
            has_resp,
            resp_is_blob,
            &resp_buf,
            &mut seen_req,
        )?;
    }
    for id in &proxy_ids {
        if !seen_req.contains(id) && !pending_ids.contains(id) {
            anyhow::bail!("HTTP 历史原始消息头缺失、损坏或包含重复字段");
        }
    }
    Ok(())
}

pub(super) fn history_sql<'conn>(
    connection: &'conn Connection,
    query: &HttpHistoryQuery,
    source: Option<Uuid>,
    pending: &[HttpHistoryPending],
    live_annotation_store: &BTreeMap<Uuid, LiveHttpAnnotation>,
    cancel: &CancellationToken,
) -> Result<(String, Vec<SqlValue>, QueryScalarGuard<'conn>)> {
    let canonical = CANONICAL.trim_start_matches("WITH ").replace("?1", "?3");
    let live = unfiltered_live();
    let host = format!("json_extract(metadata,'{SERVICE}.host.observation.value.mapping.value')");
    let port = format!("json_extract(metadata,'{SERVICE}.port.observation.value')");
    let tls = format!("json_extract(metadata,'{SERVICE}.tls.observation.value')");
    let (extension_mode, extensions) = extension_values(&query.filter.extensions)?;
    let status_mask = query
        .filter
        .status_classes
        .iter()
        .enumerate()
        .fold(0_i64, |mask, (index, enabled)| {
            mask | (i64::from(*enabled) << index)
        });
    let pending_by_id: HashMap<Uuid, &HttpHistoryPending> = pending
        .iter()
        .map(|pending| (pending.summary.id, pending))
        .collect();
    let active_sort = query.sort.column;
    let deep_archive_sort = source.is_some()
        && matches!(
            active_sort,
            HttpHistorySortColumn::Params
                | HttpHistorySortColumn::MimeType
                | HttpHistorySortColumn::Title
                | HttpHistorySortColumn::Notes
                | HttpHistorySortColumn::Cookies
        );
    let mut archive_sort_metadata: HashMap<String, String> = HashMap::new();
    if deep_archive_sort {
        let source_id = source.context("HTTP 归档来源缺失")?;
        let mut chunk_cache = search::ChunkCache::default();
        let mut statement = connection.prepare(&format!(
            "{CANONICAL} SELECT c.id FROM canonical c ORDER BY c.item_index,c.id"
        ))?;
        let mut rows = statement.query([source_id.to_string()])?;
        while let Some(row) = rows.next()? {
            ensure!(!cancel.is_cancelled(), "HTTP 历史查询已取消");
            let id = Uuid::parse_str(row.get_ref(0)?.as_str()?)?;
            let history = proxy_row(connection, source_id, id)?;
            if active_sort == HttpHistorySortColumn::Notes {
                let HistoryRow::ExtProxy(archive) = &history else {
                    unreachable!()
                };
                let cell = if archive.notes_error.is_some() {
                    "备注读取失败".to_owned()
                } else {
                    normalize_note_sql(Some(&archive.notes_preview)).unwrap_or_default()
                };
                if !cell.is_empty() {
                    archive_sort_metadata.insert(id.to_string(), cell);
                }
                continue;
            }
            let metadata = row_metadata_for_entry_cached(
                connection,
                &history,
                &pending_by_id,
                &mut chunk_cache,
            )?;
            let value = match active_sort {
                HttpHistorySortColumn::Params => metadata.params_cell_text().to_owned(),
                HttpHistorySortColumn::MimeType => metadata.mime_type.clone(),
                HttpHistorySortColumn::Title => {
                    if !metadata.title.is_empty() || metadata.title_error.is_none() {
                        metadata.title.clone()
                    } else {
                        "标题读取失败".to_owned()
                    }
                }
                HttpHistorySortColumn::Cookies => {
                    if !metadata.cookies.is_empty() || metadata.cookies_error.is_none() {
                        metadata.cookies.clone()
                    } else {
                        "Cookie 解析失败".to_owned()
                    }
                }
                _ => unreachable!("deep archive sort is restricted to metadata columns"),
            };
            if !value.is_empty() {
                archive_sort_metadata.insert(id.to_string(), value);
            }
        }
    }
    let guard = QueryScalarGuard { connection };
    let scalar_flags = FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC;
    if query.filter.only_with_notes {
        let live_has_notes: HashSet<String> = live_annotation_store
            .iter()
            .filter(|(_, entry)| !entry.notes.is_empty())
            .map(|(id, _)| id.to_string())
            .collect();
        connection.create_scalar_function("http_history_live_has_notes", 1, scalar_flags, move |ctx| {
            let id = ctx.get_raw(0).as_str().unwrap_or("");
            Ok(i64::from(live_has_notes.contains(id)))
        })?;
    }
    if query.filter.only_highlighted {
        let live_highlighted: HashSet<String> = live_annotation_store
            .iter()
            .filter(|(_, entry)| entry.highlight > 0)
            .map(|(id, _)| id.to_string())
            .collect();
        connection.create_scalar_function(
            "http_history_live_highlighted",
            1,
            scalar_flags,
            move |ctx| {
                let id = ctx.get_raw(0).as_str().unwrap_or("");
                Ok(i64::from(live_highlighted.contains(id)))
            },
        )?;
    }
    if active_sort == HttpHistorySortColumn::Notes {
        let live_note_sort: HashMap<String, String> = live_annotation_store
            .iter()
            .filter_map(|(id, entry)| {
                normalize_note_sql(Some(&entry.notes)).map(|norm| (id.to_string(), norm))
            })
            .collect();
        connection.create_scalar_function(
            "http_history_live_note_sort",
            1,
            scalar_flags,
            move |ctx| {
                let id = ctx.get_raw(0).as_str().unwrap_or("");
                Ok(live_note_sort.get(id).cloned())
            },
        )?;
    }
    if deep_archive_sort {
        connection.create_scalar_function(
            "http_history_archive_sort_meta",
            1,
            scalar_flags,
            move |ctx| {
                let id = ctx.get_raw(0).as_str().unwrap_or("");
                Ok(archive_sort_metadata.get(id).cloned())
            },
        )?;
    }
    if extension_mode != 0 {
        let has_dotted_ext = extensions.iter().any(|ext| ext.contains('.'));
        let min_ext_len = extensions.iter().map(String::len).min().unwrap_or(0);
        let max_ext_len = extensions.iter().map(String::len).max().unwrap_or(0);
        let ext_set: HashSet<String> = extensions.into_iter().collect();
        connection.create_scalar_function("http_history_ext_match", 1, scalar_flags, move |ctx| {
            let request_path = ctx.get_raw(0).as_str().unwrap_or("");
            Ok(i64::from(matches_extension_set(
                request_path,
                &ext_set,
                has_dotted_ext,
                min_ext_len,
                max_ext_len,
            )))
        })?;
    }
    let request_flags = i64::from(query.filter.hide_without_response)
        | (i64::from(query.filter.hide_connect) << 1);
    let values: Vec<SqlValue> = vec![
        query.url_filter.clone().into(),
        (MAX_SUMMARY_BYTES as i64).into(),
        source.map(|id| id.to_string()).into(),
        serde_json::to_string(
            &pending
                .iter()
                .map(|pending| {
                    let pending_response_length = pending
                        .first_response
                        .as_ref()
                        .or(pending.response.as_ref())
                        .map(|resp| {
                            crate::http::intruder_response_len(
                                resp.version,
                                pending.first_response_status.unwrap_or(resp.status),
                                pending.capture_metrics.reason_phrase.as_deref(),
                                &resp.headers,
                                resp.body.len() as u64,
                            )
                        })
                        .or_else(|| {
                            pending
                                .first_response_status
                                .map(|_| pending.summary.response_bytes)
                        });
                    let first_resp = pending.first_response.as_ref().or(pending.response.as_ref());
                    let pending_params = pending.first_request.as_ref().map(|first_req| {
                        match crate::store::messages::history_has_parameters(first_req) {
                            Ok(true) => "✓",
                            Ok(false) => "",
                            Err(_) => "?",
                        }
                    });
                    let pending_edited = i64::from(
                        pending
                            .first_request
                            .as_ref()
                            .zip(pending.request.as_ref())
                            .is_some_and(|(first, cur)| cur != first)
                            || first_resp
                                .zip(pending.response.as_ref())
                                .is_some_and(|(first, cur)| cur != first),
                    );
                    let (pending_mime, pending_title) = first_resp
                        .map(|resp| {
                            let (mime, title_res) = crate::store::messages::response_history_values(
                                resp,
                                &pending.first_request_method,
                            );
                            let (title, title_err) = super::analysis_text(title_res);
                            let title_cell = if !title.is_empty() || title_err.is_none() {
                                title
                            } else {
                                "标题读取失败".into()
                            };
                            (
                                (!mime.is_empty()).then_some(mime),
                                (!title_cell.is_empty()).then_some(title_cell),
                            )
                        })
                        .unwrap_or((None, None));
                    let pending_cookies = pending.first_request.as_ref().and_then(|first_req| {
                        let (cookies, cookies_err) = super::analysis_text(super::history_cookies(
                            Some(&first_req.headers),
                            first_resp.map(|r| r.headers.as_slice()),
                        ));
                        let cell = if !cookies.is_empty() || cookies_err.is_none() {
                            cookies
                        } else {
                            "Cookie 解析失败".into()
                        };
                        (!cell.is_empty()).then_some(cell)
                    });
                    let pending_remote_ip = pending.capture_metrics.remote_ip.map(|ip| ip.to_string());
                    let pending_response_received_ms = pending
                        .capture_metrics
                        .response_received_ms
                        .and_then(|v| i64::try_from(v).ok());
                    serde_json::json!({
                        "summary": pending.summary,
                        "first_request_method": pending.first_request_method,
                        "first_request_url": pending.first_request_url,
                        "first_response_status": pending.first_response_status,
                        "listener_port": pending.listener_port,
                        "response_length": pending_response_length,
                        "params": pending_params,
                        "edited": pending_edited,
                        "mime": pending_mime,
                        "title": pending_title,
                        "cookies": pending_cookies,
                        "remote_ip": pending_remote_ip,
                        "response_received_ms": pending_response_received_ms,
                    })
                })
                .collect::<Vec<_>>(),
        )?
        .into(),
        request_flags.into(),
        status_mask.into(),
        i64::from(query.filter.only_with_notes).into(),
        i64::from(query.filter.only_highlighted).into(),
        extension_mode.into(),
        query
            .filter
            .listener_port
            .map_or(SqlValue::Null, |port| (port as i64).into()),
    ];
    let live_notes_sql = if active_sort == HttpHistorySortColumn::Notes {
        "http_history_live_note_sort(live_headers.id)"
    } else {
        "NULL"
    };
    let live_params_sql = if active_sort == HttpHistorySortColumn::Params {
        "http_history_live_params(request_head,stored_meta_blob,pending_params,CASE WHEN request_present THEN json_extract(CAST(request_head AS TEXT),'$.url') ELSE first_url END)"
    } else {
        "NULL"
    };
    let live_edited_sql = if active_sort == HttpHistorySortColumn::Edited {
        "http_history_live_edited(db_edited,stored_meta_blob,pending_edited)"
    } else {
        "NULL"
    };
    let live_mime_sql = if active_sort == HttpHistorySortColumn::MimeType {
        "http_history_live_mime(response_head,stored_meta_blob,pending_mime)"
    } else {
        "NULL"
    };
    let live_title_sql = if active_sort == HttpHistorySortColumn::Title {
        "http_history_live_title(response_head,stored_meta_blob,pending_title)"
    } else {
        "NULL"
    };
    let live_cookies_sql = if active_sort == HttpHistorySortColumn::Cookies {
        "http_history_live_cookies(request_head,response_head,stored_meta_blob,pending_cookies)"
    } else {
        "NULL"
    };
    let live_ip_sql = if active_sort == HttpHistorySortColumn::Ip {
        "http_history_live_ip(request_head,stored_meta_blob,pending_remote_ip,CASE WHEN request_present THEN json_extract(CAST(request_head AS TEXT),'$.url') ELSE first_url END)"
    } else {
        "NULL"
    };
    let live_response_timer_sql = if active_sort == HttpHistorySortColumn::StartResponseTimer {
        "http_history_live_response_timer(response_head,stored_meta_blob,pending_response_received_ms)"
    } else {
        "NULL"
    };
    let live_time_sql = if active_sort == HttpHistorySortColumn::Time {
        "http_history_live_time(started,request_head,stored_meta_blob)"
    } else {
        "NULL"
    };
    let live_has_notes_sql = if query.filter.only_with_notes {
        "http_history_live_has_notes(live_headers.id)"
    } else {
        "0"
    };
    let live_highlighted_sql = if query.filter.only_highlighted {
        "http_history_live_highlighted(live_headers.id)"
    } else {
        "0"
    };
    let live_extension_sql = if active_sort == HttpHistorySortColumn::Extension {
        "http_history_extension(original_url)"
    } else {
        "NULL"
    };
    let live_tls_sql = if active_sort == HttpHistorySortColumn::Tls {
        "CASE WHEN lower(substr(original_url,1,8))='https://' THEN '✓' END"
    } else {
        "NULL"
    };
    let archive_params_sql = if active_sort == HttpHistorySortColumn::Params && deep_archive_sort {
        "http_history_archive_sort_meta(id)"
    } else {
        "NULL"
    };
    let archive_mime_sql = if active_sort == HttpHistorySortColumn::MimeType && deep_archive_sort {
        "http_history_archive_sort_meta(id)"
    } else {
        "NULL"
    };
    let archive_title_sql = if active_sort == HttpHistorySortColumn::Title && deep_archive_sort {
        "http_history_archive_sort_meta(id)"
    } else {
        "NULL"
    };
    let archive_notes_sql = if active_sort == HttpHistorySortColumn::Notes && deep_archive_sort {
        "coalesce(http_history_archive_sort_meta(id),archive_notes_sort)"
    } else {
        "NULL"
    };
    let archive_cookies_sql = if active_sort == HttpHistorySortColumn::Cookies && deep_archive_sort {
        "http_history_archive_sort_meta(id)"
    } else {
        "NULL"
    };
    let archive_notes_sort_sql = if active_sort == HttpHistorySortColumn::Notes {
        format!(
            "http_history_normalize_note(CASE WHEN notes_item IS NOT NULL THEN note \
             WHEN json_extract(metadata,'{ANNOTATIONS}.observation.state')='null' THEN NULL \
             WHEN json_extract(metadata,'{ANNOTATIONS}.observation.value.mapping.value.note.observation.state')='null' THEN NULL \
             ELSE json_extract(metadata,'{ANNOTATIONS}.observation.value.mapping.value.note.observation.value.mapping.value.text.value') END)"
        )
    } else {
        "NULL".to_owned()
    };
    let archive_extension_sql = if active_sort == HttpHistorySortColumn::Extension {
        "http_history_extension(CASE WHEN substr(target,1,1)='/' THEN coalesce(origin,'')||target ELSE target END)"
    } else {
        "NULL"
    };
    let archive_tls_sql = if active_sort == HttpHistorySortColumn::Tls {
        "CASE WHEN lower(substr(CASE WHEN substr(target,1,1)='/' THEN coalesce(origin,'')||target ELSE target END,1,8))='https://' THEN '✓' END"
    } else {
        "NULL"
    };
    let request_path_sql = if extension_mode != 0 {
        "http_history_request_path(url)"
    } else {
        "''"
    };
    let ext_filter_sql = if extension_mode == 0 {
        "(?9=0)"
    } else {
        "http_history_ext_match(request_path) = (?9=1)"
    };
    let sql = format!("WITH {live}, {canonical}, archive_base AS (
        SELECT coalesce(max(item_index) + 1, 0) AS base FROM canonical
    ), pending AS (
        SELECT CAST(json_extract(value,'$.summary.id') AS TEXT) AS id,CAST(json_extract(value,'$.summary') AS BLOB) AS summary,json_extract(value,'$.summary.started_unix_ms') AS started,
          json_extract(value,'$.first_request_method') AS first_method,json_extract(value,'$.first_request_url') AS first_url,json_extract(value,'$.first_response_status') AS first_status,
          json_extract(value,'$.listener_port') AS pending_listener_port,
          json_extract(value,'$.response_length') AS pending_response_length,
          json_extract(value,'$.params') AS pending_params,
          json_extract(value,'$.edited') AS pending_edited,
          json_extract(value,'$.mime') AS pending_mime,
          json_extract(value,'$.title') AS pending_title,
          json_extract(value,'$.cookies') AS pending_cookies,
          json_extract(value,'$.remote_ip') AS pending_remote_ip,
          json_extract(value,'$.response_received_ms') AS pending_response_received_ms,
          NULL AS denorm_listener_port,
          NULL AS denorm_capture_number,
          NULL AS denorm_response_length
        FROM json_each(?4)
    ), live_rows AS (
        SELECT id,started,summary,NULL AS first_method,NULL AS first_url,NULL AS first_status,NULL AS pending_listener_port,NULL AS pending_response_length,NULL AS pending_params,0 AS pending_edited,NULL AS pending_mime,NULL AS pending_title,NULL AS pending_cookies,NULL AS pending_remote_ip,NULL AS pending_response_received_ms,denorm_listener_port,denorm_capture_number,denorm_response_length FROM live WHERE is_proxy=1 AND id NOT IN (SELECT id FROM pending)
        UNION ALL SELECT id,started,summary,first_method,first_url,first_status,pending_listener_port,pending_response_length,pending_params,coalesce(pending_edited,0),pending_mime,pending_title,pending_cookies,pending_remote_ip,pending_response_received_ms,denorm_listener_port,denorm_capture_number,denorm_response_length FROM pending
    ), live_with_stored_numbers AS (
        SELECT l.*,
          CASE WHEN ro.flow IS NOT NULL THEN ro.head ELSE rc.head END AS request_head,
          CASE WHEN so.flow IS NOT NULL THEN so.head ELSE sc.head END AS response_head,
          ro.flow IS NOT NULL OR rc.flow IS NOT NULL AS request_present,
          so.flow IS NOT NULL OR sc.flow IS NOT NULL AS response_present,
          ro.flow IS NOT NULL OR so.flow IS NOT NULL AS db_edited,
          hm.value AS stored_meta_blob,
          COALESCE(
            l.denorm_response_length,
            CASE WHEN hm.value IS NOT NULL AND typeof(hm.value)='blob' AND length(hm.value)<=262144 AND json_valid(CAST(hm.value AS TEXT)) AND json_type(CAST(hm.value AS TEXT))='object'
              AND json_type(CAST(hm.value AS TEXT),'$.metadata.response_length')='integer'
              AND json_extract(CAST(hm.value AS TEXT),'$.metadata.response_length')>=0
            THEN json_extract(CAST(hm.value AS TEXT),'$.metadata.response_length') END
          ) AS stored_response_length,
          COALESCE(
            l.denorm_listener_port,
            CASE WHEN hm.value IS NOT NULL AND typeof(hm.value)='blob' AND length(hm.value)<=262144 AND json_valid(CAST(hm.value AS TEXT)) AND json_type(CAST(hm.value AS TEXT))='object'
              AND json_type(CAST(hm.value AS TEXT),'$.metadata.listener_port')='integer'
              AND json_extract(CAST(hm.value AS TEXT),'$.metadata.listener_port')>0
            THEN json_extract(CAST(hm.value AS TEXT),'$.metadata.listener_port') END
          ) AS stored_listener_port,
          COALESCE(
            l.denorm_capture_number,
            CASE WHEN hm.value IS NOT NULL AND typeof(hm.value)='blob' AND length(hm.value)<=262144 AND json_valid(CAST(hm.value AS TEXT)) AND json_type(CAST(hm.value AS TEXT))='object'
              AND json_type(CAST(hm.value AS TEXT),'$.metadata.capture_number')='integer'
              AND json_extract(CAST(hm.value AS TEXT),'$.metadata.capture_number')>0
            THEN json_extract(CAST(hm.value AS TEXT),'$.metadata.capture_number') END,
            CASE WHEN (ro.flow IS NOT NULL OR rc.flow IS NOT NULL)
              AND typeof(CASE WHEN ro.flow IS NOT NULL THEN ro.head ELSE rc.head END)='blob'
              AND length(CASE WHEN ro.flow IS NOT NULL THEN ro.head ELSE rc.head END)<=4194304
              AND json_valid(CAST(CASE WHEN ro.flow IS NOT NULL THEN ro.head ELSE rc.head END AS TEXT))
              AND json_type(CAST(CASE WHEN ro.flow IS NOT NULL THEN ro.head ELSE rc.head END AS TEXT))='object'
              AND json_type(CAST(CASE WHEN ro.flow IS NOT NULL THEN ro.head ELSE rc.head END AS TEXT),'$.capture_number')='integer'
              AND json_extract(CAST(CASE WHEN ro.flow IS NOT NULL THEN ro.head ELSE rc.head END AS TEXT),'$.capture_number')>0
            THEN json_extract(CAST(CASE WHEN ro.flow IS NOT NULL THEN ro.head ELSE rc.head END AS TEXT),'$.capture_number') END
          ) AS stored_capture_number
        FROM live_rows l
        LEFT JOIN messages ro ON ro.flow=l.id AND ro.side=2
        LEFT JOIN messages rc ON rc.flow=l.id AND rc.side=0
        LEFT JOIN messages so ON so.flow=l.id AND so.side=3
        LEFT JOIN messages sc ON sc.flow=l.id AND sc.side=1
        LEFT JOIN main.metadata hm ON hm.key=('http_history_meta:'||l.id) COLLATE BINARY
    ), live_number_base AS (
        SELECT max((SELECT base FROM archive_base), coalesce(max(stored_capture_number), 0)) AS base FROM live_with_stored_numbers
    ), numbered_live AS (
        SELECT *,
          COALESCE(
            stored_capture_number,
            (SELECT base FROM live_number_base) + row_number() OVER (PARTITION BY stored_capture_number IS NULL ORDER BY started ASC, id DESC)
          ) AS capture_number
        FROM live_with_stored_numbers
    ), live_headers AS (
        SELECT * FROM numbered_live
    ), live_values AS (
        SELECT *,CASE WHEN request_present THEN json_extract(CAST(request_head AS TEXT),'$.method') ELSE first_method END AS original_method,
          CASE WHEN request_present THEN json_extract(CAST(request_head AS TEXT),'$.url') ELSE first_url END AS original_url,
          CASE WHEN response_present THEN json_extract(CAST(response_head AS TEXT),'$.status') ELSE first_status END AS original_status,
          CASE WHEN response_present THEN
              CASE WHEN pending_response_length IS NULL AND denorm_response_length IS NOT NULL
                THEN denorm_response_length
              ELSE http_history_response_length(
                  response_head,
                  coalesce(pending_response_length, stored_response_length),
                  CASE WHEN json_type(CAST(summary AS TEXT),'$.response_bytes')='integer' AND json_extract(CAST(summary AS TEXT),'$.response_bytes')>=0
                    THEN json_extract(CAST(summary AS TEXT),'$.response_bytes') END,
                  1
              ) END
            WHEN first_status IS NOT NULL THEN coalesce(
              pending_response_length,
              stored_response_length,
              CASE WHEN json_type(CAST(summary AS TEXT),'$.response_bytes')='integer' AND json_extract(CAST(summary AS TEXT),'$.response_bytes')>=0
                THEN json_extract(CAST(summary AS TEXT),'$.response_bytes') END
            )
          END AS original_length,
          {live_has_notes_sql} AS live_has_notes,
          {live_highlighted_sql} AS live_highlighted,
          {live_notes_sql} AS live_notes_sort,
          {live_params_sql} AS live_params_sort,
          {live_edited_sql} AS live_edited_sort,
          {live_mime_sql} AS live_mime_sort,
          {live_title_sql} AS live_title_sort,
          {live_cookies_sql} AS live_cookies_sort,
          {live_ip_sql} AS live_ip_sort,
          {live_response_timer_sql} AS live_response_timer_sort,
          {live_time_sql} AS live_time_sort
        FROM live_headers
    ), archive_input AS (
        SELECT c.id,c.collection,c.item_index,
          CASE WHEN typeof(i.metadata)='blob' AND length(i.metadata)<=262144 AND json_valid(CAST(i.metadata AS TEXT)) THEN CAST(i.metadata AS TEXT) END AS metadata,
          CASE WHEN typeof(r.summary)='blob' AND length(r.summary)<=?2 AND json_valid(CAST(r.summary AS TEXT)) THEN CAST(r.summary AS TEXT) END AS request,
          CASE WHEN typeof(s.summary)='blob' AND length(s.summary)<=?2 AND json_valid(CAST(s.summary AS TEXT)) THEN CAST(s.summary AS TEXT) END AS response,
          r.id AS request_id,s.id AS response_id,n.item AS notes_item,n.revision AS notes_revision,n.text AS note,h.item AS highlight_item,h.revision AS highlight_revision,h.color AS color,
          EXISTS(SELECT 1 FROM ext_messages em WHERE em.item=c.id AND em.field_id IN (17,20)) AS archive_edited
        FROM canonical c JOIN ext_items i ON i.id=c.id
        LEFT JOIN ext_messages r ON r.item=c.id AND r.field_id=15
        LEFT JOIN ext_messages s ON s.item=c.id AND s.field_id=18
        LEFT JOIN ext_http_notes n ON n.item=c.id LEFT JOIN ext_http_highlights h ON h.item=c.id
    ), archive_values AS (
        SELECT *,
          coalesce(json_extract(request,'$.method'),'') AS method,
          coalesce(json_extract(request,'$.request_target'),'') AS target,
          CASE WHEN json_extract(metadata,'$.record.mapping.value.request.parsed_request.observation.state')='value'
            AND json_extract(metadata,'$.record.mapping.value.request.parsed_request.observation.value.mapping.state')='value'
            AND json_extract(metadata,'$.record.mapping.value.request.parsed_request.observation.value.mapping.value.service.observation.state')='value'
            AND json_extract(metadata,'$.record.mapping.value.request.parsed_request.observation.value.mapping.value.service.observation.value.mapping.state')='value'
            AND json_extract(metadata,'{SERVICE}.host.observation.state')='value'
            AND json_extract(metadata,'{SERVICE}.host.observation.value.mapping.state')='value'
            AND json_extract(metadata,'{SERVICE}.port.observation.state')='value'
            AND json_extract(metadata,'{SERVICE}.tls.observation.state')='value'
          THEN (CASE {tls} WHEN 1 THEN 'https://' ELSE 'http://' END)||
               (CASE WHEN instr({host},':')>0 THEN '['||{host}||']' ELSE {host} END)||':'||{port} END AS origin,
          json_extract(response,'$.status') AS status,
          CASE WHEN json_extract(metadata,'{TIME}.id')=11 AND json_extract(metadata,'{TIME}.binding.source_id')=?3
              AND json_extract(metadata,'{TIME}.binding.item_id')=id AND json_extract(metadata,'{TIME}.observation.state')='value'
              AND json_type(metadata,'{TIME}.observation.value')='integer' AND typeof(json_extract(metadata,'{TIME}.observation.value'))='integer'
          THEN json_extract(metadata,'{TIME}.observation.value') END AS time,
          CASE WHEN notes_item IS NOT NULL THEN length(CAST(note AS BLOB))>0
               WHEN json_extract(metadata,'{ANNOTATIONS}.observation.state')='null' THEN 0
               WHEN json_extract(metadata,'{ANNOTATIONS}.observation.value.mapping.value.note.observation.state')='null' THEN 0
               ELSE length(CAST(json_extract(metadata,'{ANNOTATIONS}.observation.value.mapping.value.note.observation.value.mapping.value.text.value') AS BLOB))>0 END AS has_notes,
          CASE WHEN highlight_item IS NOT NULL THEN color>0 ELSE json_extract(metadata,'{HIGHLIGHT}')>0 END AS highlighted,
          {archive_notes_sort_sql} AS archive_notes_sort
        FROM archive_input
    ), candidates AS (
        SELECT 1 AS kind,id,'1:'||id AS identity,summary,original_method AS method,
          original_url AS url,original_status AS status,original_length AS length,live_time_sort AS time,capture_number AS number,
          live_has_notes AS has_notes,live_highlighted AS highlighted,original_status IS NOT NULL AS has_response,
          COALESCE(pending_listener_port, denorm_listener_port, stored_listener_port, -1) AS listener_port,
          live_params_sort AS params_sort,
          live_edited_sort AS edited_sort,
          live_mime_sort AS mime_sort,
          {live_extension_sql} AS extension_sort,
          live_title_sort AS title_sort,
          live_notes_sort AS notes_sort,
          {live_tls_sql} AS tls_sort,
          live_ip_sort AS ip_sort,
          live_cookies_sort AS cookies_sort,
          live_response_timer_sort AS start_response_timer_sort,
          coalesce(json_type(CAST(summary AS TEXT),'$.id')!='text' OR json_extract(CAST(summary AS TEXT),'$.id')!=id
          OR json_type(CAST(summary AS TEXT),'$.method')!='text' OR json_type(CAST(summary AS TEXT),'$.url')!='text'
          OR json_type(CAST(summary AS TEXT),'$.started_unix_ms')!='integer' OR json_extract(CAST(summary AS TEXT),'$.started_unix_ms')!=started
          OR (json_type(CAST(summary AS TEXT),'$.status') NOT IN ('null','integer'))
          OR (json_type(CAST(summary AS TEXT),'$.status')='integer' AND json_extract(CAST(summary AS TEXT),'$.status') NOT BETWEEN 100 AND 999)
          OR json_type(CAST(summary AS TEXT),'$.response_bytes')!='integer' OR json_extract(CAST(summary AS TEXT),'$.response_bytes')<0,1) AS invalid
        FROM live_values WHERE ?1='' OR instr(lower(original_method),lower(?1))>0 OR instr(lower(original_url),lower(?1))>0
        UNION ALL
        SELECT 0,id,'0:'||?3||':'||id,NULL,method,
          CASE WHEN substr(target,1,1)='/' THEN coalesce(origin,'')||target ELSE target END,status,json_extract(response,'$.raw_bytes') AS length,time,(item_index + 1) AS number,has_notes,highlighted,response_id IS NOT NULL,
          -1,
          {archive_params_sql},
          CASE WHEN archive_edited THEN '✓' END,
          {archive_mime_sql},
          {archive_extension_sql},
          {archive_title_sql},
          {archive_notes_sql},
          {archive_tls_sql},
          http_history_ip_literal(coalesce(origin,CASE WHEN substr(target,1,1)='/' THEN coalesce(origin,'')||target ELSE target END)),
          {archive_cookies_sql},
          NULL,
          metadata IS NULL OR coalesce((request_id IS NOT NULL AND (request IS NULL OR json_type(request,'$.method') NOT IN ('null','text') OR json_type(request,'$.request_target') NOT IN ('null','text')))
          OR (response_id IS NOT NULL AND (response IS NULL OR json_type(response,'$.status') NOT IN ('null','integer') OR (status IS NOT NULL AND status NOT BETWEEN 100 AND 999)
              OR json_type(response,'$.raw_bytes')!='integer' OR json_extract(response,'$.raw_bytes')<0)),1)
        FROM archive_values WHERE ?1='' OR instr(lower(method),lower(?1))>0 OR instr(lower(target),lower(?1))>0 OR instr(lower(coalesce(origin,'')||target),lower(?1))>0
    ), urls AS (
        SELECT *,CASE WHEN instr(url,'?')>0 THEN substr(url,1,instr(url,'?')-1) ELSE url END AS without_query FROM candidates
    ), paths AS (
        SELECT *,{request_path_sql} AS request_path FROM urls
    ), filtered AS (
        SELECT * FROM paths WHERE ((?5 & 1)=0 OR has_response)
        AND ((?5 & 2)=0 OR coalesce(upper(method),'')!='CONNECT')
        AND (NOT has_response OR ?6=15 OR CASE WHEN status BETWEEN 200 AND 599 THEN (?6 & (1 << (status/100-2)))!=0 ELSE 0 END)
        AND (?7=0 OR has_notes) AND (?8=0 OR highlighted)
        AND {ext_filter_sql}
        AND (?10 IS NULL OR listener_port = ?10)
    )");
    Ok((sql, values, guard))
}

pub(super) fn order_sql(column: HttpHistorySortColumn, ascending: bool) -> String {
    let direction = if ascending { "ASC" } else { "DESC" };
    let key = match column {
        HttpHistorySortColumn::Number => {
            return format!("number {direction},kind {direction},identity ASC");
        }
        HttpHistorySortColumn::Host => {
            "nullif(http_history_host_origin(url),'') COLLATE NOCASE"
        }
        HttpHistorySortColumn::Method => "nullif(method,'') COLLATE NOCASE",
        HttpHistorySortColumn::Url => "nullif(http_history_path_and_query(url),'') COLLATE NOCASE",
        HttpHistorySortColumn::Params => "params_sort COLLATE NOCASE",
        HttpHistorySortColumn::Edited => "edited_sort COLLATE NOCASE",
        HttpHistorySortColumn::Status => "status",
        HttpHistorySortColumn::Length => "length",
        HttpHistorySortColumn::MimeType => "mime_sort COLLATE NOCASE",
        HttpHistorySortColumn::Extension => "extension_sort COLLATE NOCASE",
        HttpHistorySortColumn::Title => "title_sort COLLATE NOCASE",
        HttpHistorySortColumn::Notes => "notes_sort COLLATE NOCASE",
        HttpHistorySortColumn::Tls => "tls_sort COLLATE NOCASE",
        HttpHistorySortColumn::Ip => "ip_sort COLLATE NOCASE",
        HttpHistorySortColumn::Cookies => "cookies_sort COLLATE NOCASE",
        HttpHistorySortColumn::Time => "time",
        HttpHistorySortColumn::ListenerPort => {
            "CASE WHEN listener_port > 0 THEN listener_port END"
        }
        HttpHistorySortColumn::StartResponseTimer => "start_response_timer_sort",
    };
    format!("({key}) IS NULL ASC,{key} {direction},identity ASC")
}

pub(super) fn identity_id(identity: &str) -> Result<HistoryEntryId> {
    if let Some(id) = identity.strip_prefix("1:") {
        Ok(HistoryEntryId::Live(Uuid::parse_str(id)?))
    } else {
        let (source, item) = identity
            .strip_prefix("0:")
            .and_then(|value| value.split_once(':'))
            .context("HTTP 历史选择身份损坏")?;
        Ok(HistoryEntryId::External {
            source_id: Uuid::parse_str(source)?,
            item_id: Uuid::parse_str(item)?,
        })
    }
}

#[cfg(test)]
mod sql_perf_tests {
    use super::*;
    use crate::{
        ExtHttpHighlightChange, FlowRecord, FlowState, Header, HttpHistorySort, HttpResponse,
        HttpVersion, ProjectKey,
    };
    use serde_json::json;

    fn make_live(url: &str, started: i64, title: Option<&str>, cookie: Option<&str>) -> FlowRecord {
        let mut row = crate::store::tests::record();
        row.summary.id = Uuid::new_v4();
        row.summary.source = TrafficSource::Proxy;
        row.summary.started_unix_ms = started;
        row.summary.url = url.into();
        row.request.url = url.into();
        row.summary.method = "GET".into();
        row.request.method = "GET".into();
        row.summary.status = Some(200);
        row.summary.state = FlowState::Complete;
        if let Some(cookie) = cookie {
            row.request.headers.push(Header {
                name: "Cookie".into(),
                value: cookie.as_bytes().to_vec(),
            });
        }
        let body = match title {
            Some(t) => format!("<html><head><title>{t}</title></head><body>ok</body></html>")
                .into_bytes(),
            None => b"plain-body".to_vec(),
        };
        row.response = Some(HttpResponse {
            status: 200,
            version: HttpVersion::Http11,
            reason_phrase: None,
            headers: vec![Header {
                name: "Content-Type".into(),
                value: if title.is_some() {
                    b"text/html".to_vec()
                } else {
                    b"text/plain".to_vec()
                },
            }],
            trailers: Vec::new(),
            body,
        });
        row.summary.response_bytes = row.response.as_ref().unwrap().body.len() as u64;
        row
    }

    fn base_query(store: &ProjectStore) -> HttpHistoryQuery {
        HttpHistoryQuery {
            project: ProjectKey {
                id: store.id,
                generation: 1,
            },
            query_revision: 1,
            offset: 0,
            limit: 200,
            url_filter: String::new(),
            filter: HttpHistoryFilter::default(),
            sort: HttpHistorySort {
                column: HttpHistorySortColumn::Number,
                ascending: true,
            },
            selected_ids: Vec::new(),
        }
    }

    #[test]
    fn mixed_archive_deep_sort_annotation_filters_and_extensions_use_scalar_functions_and_clean_up()
    {
        let (mut store, source, items) =
            crate::store::ext_archive::proxy_history::tests::fixture(1, true, false);
        let owner = ProjectKey {
            id: store.id,
            generation: 1,
        };
        let cancel = CancellationToken::new();

        // Ensure archive items have valid mapped annotations & highlight metadata so annotation filters work.
        let canonical_archive_items: Vec<&crate::ExtItem> = items
            .iter()
            .filter(|item| {
                item.state == "mapped"
                    && matches!(item.collection.as_str(), "root.f1.f0" | "root.f1.f1")
            })
            .collect();
        for item in &canonical_archive_items {
            let mut metadata: Value = serde_json::from_slice(&item.metadata_json).unwrap();
            metadata["record"]["mapping"]["value"]["annotations"] = json!({
                "id": 27,
                "binding": {"source_id": source, "item_id": item.id},
                "observation": {"state": "null"}
            });
            metadata["record"]["mapping"]["value"]["highlight"] = json!({
                "id": 13,
                "binding": {"source_id": source, "item_id": item.id},
                "observation": {"state": "value", "value": 0}
            });
            store
                .connection
                .execute(
                    "UPDATE ext_items SET metadata=?2 WHERE id=?1",
                    params![item.id.to_string(), serde_json::to_vec(&metadata).unwrap()],
                )
                .unwrap();
        }

        // Annotate one canonical archive item with note + highlight.
        let archive_annotated = items[0].id;
        store
            .set_ext_http_notes(owner, source, archive_annotated, 0, "beta archive note", &cancel)
            .unwrap();
        store
            .set_ext_http_highlights(
                owner,
                &[ExtHttpHighlightChange {
                    source_id: source,
                    item_id: archive_annotated,
                    expected_highlight_revision: 0,
                    color: 2,
                }],
                &cancel,
            )
            .unwrap();

        // Add live flows covering multi-dot extensions, case sensitivity, notes, highlights, titles, cookies, params.
        let live_html = make_live(
            "https://127.0.0.1/page.HTML?k=1",
            1_000,
            Some("Alpha Live Title"),
            Some("a_sess=1"),
        );
        let live_targz = make_live(
            "https://127.0.0.1/bundle.TAR.GZ",
            2_000,
            None,
            Some("z_sess=2"),
        );
        let live_plain = make_live("https://127.0.0.1/plain.txt", 3_000, None, None);
        store.put(&live_html).unwrap();
        store.put(&live_targz).unwrap();
        store.put(&live_plain).unwrap();

        store
            .set_ext_http_notes(
                owner,
                Uuid::nil(),
                live_html.summary.id,
                0,
                "alpha\nlive note",
                &cancel,
            )
            .unwrap();
        store
            .set_ext_http_highlights(
                owner,
                &[ExtHttpHighlightChange {
                    source_id: Uuid::nil(),
                    item_id: live_html.summary.id,
                    expected_highlight_revision: 0,
                    color: 4,
                }],
                &cancel,
            )
            .unwrap();
        store
            .set_ext_http_notes(
                owner,
                Uuid::nil(),
                live_targz.summary.id,
                0,
                "gamma archive.tar.gz note",
                &cancel,
            )
            .unwrap();

        let live_html_id = HistoryEntryId::Live(live_html.summary.id);
        let live_targz_id = HistoryEntryId::Live(live_targz.summary.id);
        let live_plain_id = HistoryEntryId::Live(live_plain.summary.id);
        let archive_annotated_id = HistoryEntryId::External {
            source_id: source,
            item_id: archive_annotated,
        };

        // 1. only_with_notes + Notes sort (tests both live_http_annotations table and archive overlay).
        let mut q = base_query(&store);
        q.url_filter = "127.0.0.1".into();
        q.filter.only_with_notes = true;
        q.sort = HttpHistorySort {
            column: HttpHistorySortColumn::Notes,
            ascending: true,
        };
        let res = store.query_http_history(&q, &cancel).unwrap();
        let ids: Vec<HistoryEntryId> = res.rows.iter().map(HistoryRow::id).collect();
        assert_eq!(ids, vec![live_html_id, archive_annotated_id, live_targz_id]);

        // 2. only_with_notes + only_highlighted combined.
        q.filter.only_highlighted = true;
        q.sort.ascending = false;
        let res_both = store.query_http_history(&q, &cancel).unwrap();
        let ids_both: Vec<HistoryEntryId> = res_both.rows.iter().map(HistoryRow::id).collect();
        assert_eq!(ids_both, vec![archive_annotated_id, live_html_id]);

        // 3. Extension filter: Only single-dot & multi-dot extensions (case-insensitive) + Hide + empty filter.
        let mut q_ext = base_query(&store);
        q_ext.filter.extensions = HttpExtensionFilter::Only(".html, tar.gz".into());
        let res_ext = store.query_http_history(&q_ext, &cancel).unwrap();
        let ext_ids: HashSet<HistoryEntryId> = res_ext.rows.iter().map(HistoryRow::id).collect();
        assert_eq!(ext_ids, HashSet::from([live_html_id, live_targz_id]));

        q_ext.filter.extensions = HttpExtensionFilter::Hide("HTML, tar.gz".into());
        let res_hide = store.query_http_history(&q_ext, &cancel).unwrap();
        let hide_ids: HashSet<HistoryEntryId> = res_hide.rows.iter().map(HistoryRow::id).collect();
        assert!(!hide_ids.contains(&live_html_id));
        assert!(!hide_ids.contains(&live_targz_id));
        assert!(hide_ids.contains(&live_plain_id));
        assert!(hide_ids.contains(&archive_annotated_id));

        q_ext.filter.extensions = HttpExtensionFilter::Only("   ".into());
        assert_eq!(store.query_http_history(&q_ext, &cancel).unwrap().total, 0);

        q_ext.filter.extensions = HttpExtensionFilter::Hide("".into());
        assert!(store.query_http_history(&q_ext, &cancel).unwrap().total >= 4);

        // 4. All 5 deep_archive_sort columns on mixed store (asc & desc, preserving NULLS LAST).
        for column in [
            HttpHistorySortColumn::Params,
            HttpHistorySortColumn::MimeType,
            HttpHistorySortColumn::Title,
            HttpHistorySortColumn::Notes,
            HttpHistorySortColumn::Cookies,
        ] {
            for ascending in [true, false] {
                let mut q_sort = base_query(&store);
                q_sort.sort = HttpHistorySort { column, ascending };
                let sorted = store.query_http_history(&q_sort, &cancel).unwrap();
                assert!(sorted.total >= 4);
                assert!(sorted.rows.iter().any(|r| r.id() == live_html_id));
                assert!(sorted.rows.iter().any(|r| r.id() == archive_annotated_id));
                // live_plain has no note, no title, no cookie -> NULLS LAST when sorting those columns!
                if matches!(
                    column,
                    HttpHistorySortColumn::Title
                        | HttpHistorySortColumn::Notes
                        | HttpHistorySortColumn::Cookies
                ) {
                    assert_ne!(
                        sorted.rows[0].id(),
                        live_plain_id,
                        "NULL rows must sort last for column={column:?} ascending={ascending}"
                    );
                }
            }
        }

        // 5. Verify QueryScalarGuard cleaned up all 5 query-scoped scalar functions from the connection.
        for fn_name in [
            "http_history_live_has_notes",
            "http_history_live_highlighted",
            "http_history_live_note_sort",
            "http_history_archive_sort_meta",
            "http_history_ext_match",
        ] {
            let err = store
                .connection
                .query_row(&format!("SELECT {fn_name}('x')"), [], |row| {
                    row.get::<_, Option<String>>(0)
                })
                .unwrap_err();
            assert!(
                err.to_string().contains("no such function"),
                "expected {fn_name} to be removed after query, got: {err}"
            );
        }
        store.close().unwrap();
    }
}
