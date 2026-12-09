use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use anyhow::{Context, Result, bail, ensure};
use rusqlite::{OptionalExtension, Transaction, params, types::ValueRef};
use tokio_util::sync::CancellationToken;

use super::{
    HistoryEntryId, HistoryRow, HttpHistoryPending, HttpHistoryQuery, HttpHistoryResult,
    HttpHistorySortColumn, LiveMetadataLoader, MAX_HTTP_HISTORY_SUMMARY_BYTES,
    MAX_PAGE_SUMMARY_BYTES, MAX_SUMMARY_BYTES, TrafficSource, Uuid, analysis_text,
    extract_url_ip_literal, filters, history_cookies, search, sql, summary_bytes,
};
use crate::{
    FlowSummary, HttpHistoryRowMetadata,
    http::MAX_BODY,
    store::{
        body_codec::{BODY_CODEC_RAW, BODY_CODEC_ZSTD, ReusableBodyDecoder, zstd_frame_content_size},
        json_validate::{
            FlowSummaryClassification, classify_and_validate_flow_summary,
            validate_and_parse_request_head, validate_and_parse_response_head,
        },
        plugin_storage::LiveHttpAnnotation,
    },
};

const CANCEL_CHECK_STRIDE: usize = 1024;
const FLOW_PARALLEL_MIN_ROWS: usize = 512;
const MSG_BATCH_FLOWS: usize = 4096;
const MSG_BATCH_BYTES: usize = 8 * 1024 * 1024;
const MSG_PARALLEL_MIN_FLOWS: usize = 256;
const MSG_PARALLEL_MIN_BYTES: usize = 256 * 1024;

fn query_worker_threads() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get().clamp(1, 8))
        .unwrap_or(1)
}

#[derive(Clone)]
enum CachedMime {
    Unchecked,
    Ok(filters::HistoryMime),
    Err(String),
    NeedsBodyCheck {
        matched_ct: Option<filters::HistoryMime>,
        side: u8,
    },
}

struct LiveEntry {
    id: Uuid,
    id_str: String,
    started: i64,
    in_db_flows: bool,
    summary_invalid: bool,
    summary_response_bytes: u64,
    denorm_listener_port: Option<i64>,
    denorm_capture_number: Option<i64>,
    denorm_response_length: Option<i64>,
    pending_idx: Option<usize>,

    has_db_request: bool,
    has_db_response: bool,
    db_edited: bool,
    orig_method: String,
    orig_url: String,
    orig_status: Option<u16>,
    head_capture_number: Option<u64>,

    meta_capture_number: Option<u64>,
    meta_listener_port: Option<i64>,
    meta_response_length: Option<i64>,
    meta_edited: bool,
    meta_params_text: Option<String>,
    meta_mime: Option<String>,
    meta_title: Option<String>,
    meta_title_error: Option<String>,
    meta_cookies: Option<String>,
    meta_cookies_error: Option<String>,
    meta_remote_ip: Option<String>,
    meta_response_received_ms: Option<i64>,
    meta_time_known: Option<bool>,

    computed_resp_len: Option<i64>,
    mime_check: CachedMime,

    req_sort_head: Option<Box<crate::store::OwnedRequestHead>>,
    resp_sort_head: Option<Box<crate::store::OwnedResponseHead>>,

    capture_number: u64,
}

pub(crate) struct LiveHistoryIndex {
    entries: Vec<LiveEntry>,
    mime_checked: bool,
    all_have_port: bool,
    all_resp_have_len: bool,
}

fn cmp_ascii_nocase(a: &str, b: &str) -> Ordering {
    let mut ai = a.bytes().map(|c| c.to_ascii_lowercase());
    let mut bi = b.bytes().map(|c| c.to_ascii_lowercase());
    loop {
        match (ai.next(), bi.next()) {
            (Some(x), Some(y)) if x != y => return x.cmp(&y),
            (Some(_), Some(_)) => continue,
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
        }
    }
}

fn cmp_opt_str_nocase(a: Option<&str>, b: Option<&str>, ascending: bool) -> Ordering {
    match (a, b) {
        (None, None) => Ordering::Equal,
        (None, Some(_)) => Ordering::Greater,
        (Some(_), None) => Ordering::Less,
        (Some(x), Some(y)) => {
            let ord = cmp_ascii_nocase(x, y);
            if ascending { ord } else { ord.reverse() }
        }
    }
}

fn cmp_opt_i64(a: Option<i64>, b: Option<i64>, ascending: bool) -> Ordering {
    match (a, b) {
        (None, None) => Ordering::Equal,
        (None, Some(_)) => Ordering::Greater,
        (Some(_), None) => Ordering::Less,
        (Some(x), Some(y)) => {
            let ord = x.cmp(&y);
            if ascending { ord } else { ord.reverse() }
        }
    }
}

fn contains_ascii_ignore_case(haystack: &str, needle_lower: &str) -> bool {
    let h = haystack.as_bytes();
    let n = needle_lower.as_bytes();
    if n.is_empty() {
        return true;
    }
    if n.len() > h.len() {
        return false;
    }
    let first = n[0];
    let last_start = h.len() - n.len();
    let mut i = 0;
    while i <= last_start {
        if h[i].to_ascii_lowercase() == first
            && h[i..i + n.len()]
                .iter()
                .zip(n.iter())
                .all(|(a, b)| a.to_ascii_lowercase() == *b)
        {
            return true;
        }
        i += 1;
    }
    false
}

fn pending_response_length(pending: &HttpHistoryPending) -> Option<i64> {
    pending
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
        })
        .and_then(|v| i64::try_from(v).ok())
}

fn pending_edited(pending: &HttpHistoryPending) -> bool {
    let first_resp = pending.first_response.as_ref().or(pending.response.as_ref());
    pending
        .first_request
        .as_ref()
        .zip(pending.request.as_ref())
        .is_some_and(|(first, cur)| cur != first)
        || first_resp
            .zip(pending.response.as_ref())
            .is_some_and(|(first, cur)| cur != first)
}

fn effective_response_length(entry: &LiveEntry, pending: &[HttpHistoryPending]) -> Option<i64> {
    let p = entry.pending_idx.map(|i| &pending[i]);
    if entry.has_db_response {
        if p.is_none() && entry.denorm_response_length.is_some() {
            return entry.denorm_response_length;
        }
        entry.computed_resp_len
    } else if entry.orig_status.is_some() {
        p.and_then(pending_response_length)
            .or(entry.meta_response_length)
            .or_else(|| i64::try_from(entry.summary_response_bytes).ok())
    } else {
        None
    }
}

fn effective_listener_port(entry: &LiveEntry, pending: &[HttpHistoryPending]) -> i64 {
    let p = entry.pending_idx.map(|i| &pending[i]);
    p.and_then(|p| p.listener_port.map(i64::from))
        .or(entry.denorm_listener_port)
        .or(entry.meta_listener_port)
        .unwrap_or(-1)
}

struct RawFlowRow {
    id_str: String,
    started: i64,
    col_source_is_proxy: bool,
    summary_blob: Option<Vec<u8>>,
    denorm_listener_port: Option<i64>,
    denorm_capture_number: Option<i64>,
    denorm_response_length: Option<i64>,
}

enum ClassifiedFlow {
    NonProxy,
    Proxy {
        duplicate_key: bool,
        entry: Option<LiveEntry>,
    },
}

fn classify_raw_flow(raw: RawFlowRow) -> Result<ClassifiedFlow> {
    let classification = match raw.summary_blob.as_deref() {
        Some(bytes) => classify_and_validate_flow_summary(
            bytes,
            MAX_SUMMARY_BYTES,
            &raw.id_str,
            raw.started,
        ),
        None => FlowSummaryClassification::InvalidSource,
    };
    match classification {
        FlowSummaryClassification::InvalidSource => {
            bail!("HTTP 历史来源摘要损坏或未知；未省略无法分类的流量")
        }
        FlowSummaryClassification::NonProxy => Ok(ClassifiedFlow::NonProxy),
        FlowSummaryClassification::Proxy {
            duplicate_key,
            fields_valid,
            response_bytes,
        } => {
            let entry = if raw.col_source_is_proxy {
                let id = Uuid::parse_str(&raw.id_str)?;
                Some(LiveEntry {
                    id,
                    id_str: raw.id_str,
                    started: raw.started,
                    in_db_flows: true,
                    summary_invalid: !fields_valid,
                    summary_response_bytes: response_bytes,
                    denorm_listener_port: raw.denorm_listener_port,
                    denorm_capture_number: raw.denorm_capture_number,
                    denorm_response_length: raw.denorm_response_length,
                    pending_idx: None,
                    has_db_request: false,
                    has_db_response: false,
                    db_edited: false,
                    orig_method: String::new(),
                    orig_url: String::new(),
                    orig_status: None,
                    head_capture_number: None,
                    meta_capture_number: None,
                    meta_listener_port: None,
                    meta_response_length: None,
                    meta_edited: false,
                    meta_params_text: None,
                    meta_mime: None,
                    meta_title: None,
                    meta_title_error: None,
                    meta_cookies: None,
                    meta_cookies_error: None,
                    meta_remote_ip: None,
                    meta_response_received_ms: None,
                    meta_time_known: None,
                    computed_resp_len: None,
                    mime_check: CachedMime::Unchecked,
                    req_sort_head: None,
                    resp_sort_head: None,
                    capture_number: 0,
                })
            } else {
                None
            };
            Ok(ClassifiedFlow::Proxy {
                duplicate_key,
                entry,
            })
        }
    }
}

struct RawMsgGroup {
    idx: usize,
    has_req: bool,
    req_head_is_blob: bool,
    req_head_buf: Vec<u8>,
    has_side_2: bool,
    has_resp: bool,
    resp_head_is_blob: bool,
    resp_head_buf: Vec<u8>,
    has_side_3: bool,
    resp_body_len: Option<i64>,
    resp_body_codec: u8,
    resp_zstd_prefix: Vec<u8>,
    need_compute_len: bool,
    summary_response_bytes: u64,
}

struct ParsedMsgGroup {
    idx: usize,
    db_edited: bool,
    has_req: bool,
    orig_method: String,
    orig_url: String,
    head_capture_number: Option<u64>,
    req_sort_head: Option<Box<crate::store::OwnedRequestHead>>,
    has_resp: bool,
    orig_status: Option<u16>,
    computed_resp_len: Option<i64>,
    resp_sort_head: Option<Box<crate::store::OwnedResponseHead>>,
    mime_check: CachedMime,
}

fn parse_msg_group(
    group: RawMsgGroup,
    mime_enabled: bool,
    need_req_sort_head: bool,
    need_resp_sort_head: bool,
) -> Result<ParsedMsgGroup> {
    let db_edited = group.has_side_2 || group.has_side_3;
    let mut orig_method = String::new();
    let mut orig_url = String::new();
    let mut head_capture_number = None;
    let mut req_sort_head = None;
    if group.has_req {
        ensure!(
            group.req_head_is_blob,
            "HTTP 历史原始消息头缺失、损坏或包含重复字段"
        );
        let parsed = validate_and_parse_request_head(
            &group.req_head_buf,
            crate::store::MAX_MESSAGE_HEAD_BYTES,
        )?;
        orig_method = parsed.method;
        orig_url = parsed.url;
        head_capture_number = parsed.capture_number;
        if need_req_sort_head {
            let owned: crate::store::OwnedRequestHead =
                serde_json::from_slice(&group.req_head_buf)?;
            req_sort_head = Some(Box::new(owned));
        }
    }
    let mut orig_status = None;
    let mut computed_resp_len = None;
    let mut resp_sort_head = None;
    let mut mime_check = CachedMime::Unchecked;
    if group.has_resp {
        ensure!(
            group.resp_head_is_blob,
            "HTTP 历史原始消息头缺失、损坏或包含重复字段"
        );
        let parsed = validate_and_parse_response_head(
            &group.resp_head_buf,
            crate::store::MAX_MESSAGE_HEAD_BYTES,
            mime_enabled,
        )?;
        orig_status = Some(parsed.status);
        if group.need_compute_len {
            let fallback = i64::try_from(group.summary_response_bytes).ok();
            computed_resp_len = sql::compute_live_response_length(
                Some(&group.resp_head_buf),
                None,
                fallback,
                true,
            )?;
        }
        if need_resp_sort_head {
            let owned: crate::store::OwnedResponseHead =
                serde_json::from_slice(&group.resp_head_buf)?;
            resp_sort_head = Some(Box::new(owned));
        }
        if mime_enabled {
            mime_check = classify_mime_fast(
                parsed.content_type.as_deref(),
                group.resp_body_len,
                group.resp_body_codec,
                &group.resp_zstd_prefix,
                if group.has_side_3 { 3 } else { 1 },
            );
        }
    }
    Ok(ParsedMsgGroup {
        idx: group.idx,
        db_edited,
        has_req: group.has_req,
        orig_method,
        orig_url,
        head_capture_number,
        req_sort_head,
        has_resp: group.has_resp,
        orig_status,
        computed_resp_len,
        resp_sort_head,
        mime_check,
    })
}

fn classify_mime_fast(
    content_type: Option<&[u8]>,
    body_len: Option<i64>,
    codec: u8,
    zstd_prefix: &[u8],
    side: u8,
) -> CachedMime {
    if body_len.is_some_and(|length| length > MAX_BODY as i64) {
        return CachedMime::Err("HTTP MIME 筛选响应正文超过 16 MiB；未返回部分结果".into());
    }
    let matched_ct = content_type.and_then(|ct_bytes| {
        let essence = String::from_utf8_lossy(ct_bytes)
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        filters::history_mime_from_content_type(&essence)
    });
    if let Some(mime) = matched_ct {
        if body_len.is_none_or(|length| length <= 0) || codec == BODY_CODEC_RAW {
            return CachedMime::Ok(mime);
        }
        if codec == BODY_CODEC_ZSTD
            && let Some(fcs) = zstd_frame_content_size(zstd_prefix)
        {
            if fcs > MAX_BODY as u64 {
                return CachedMime::Err("HTTP MIME 筛选响应正文超过 16 MiB；未返回部分结果".into());
            }
            return CachedMime::Ok(mime);
        }
        return CachedMime::NeedsBodyCheck {
            matched_ct: Some(mime),
            side,
        };
    }
    if body_len.is_none_or(|length| length <= 0) {
        return CachedMime::Ok(filters::HistoryMime::OtherBinary);
    }
    CachedMime::NeedsBodyCheck {
        matched_ct: None,
        side,
    }
}

fn flush_msg_batch(
    batch: &mut Vec<RawMsgGroup>,
    batch_bytes: &mut usize,
    entries: &mut [LiveEntry],
    mime_enabled: bool,
    need_req_sort_head: bool,
    need_resp_sort_head: bool,
    workers: usize,
    cancel: &CancellationToken,
) -> Result<()> {
    if batch.is_empty() {
        return Ok(());
    }
    ensure!(!cancel.is_cancelled(), "HTTP 历史查询已取消");
    let items = std::mem::take(batch);
    let total_bytes = std::mem::take(batch_bytes);
    let parsed_list: Vec<ParsedMsgGroup> = if workers > 1
        && items.len() >= MSG_PARALLEL_MIN_FLOWS
        && total_bytes >= MSG_PARALLEL_MIN_BYTES
    {
        let chunk_size = items.len().div_ceil(workers);
        let mut chunks: Vec<Vec<RawMsgGroup>> = Vec::with_capacity(workers);
        let mut iter = items.into_iter();
        loop {
            let chunk: Vec<RawMsgGroup> = iter.by_ref().take(chunk_size).collect();
            if chunk.is_empty() {
                break;
            }
            chunks.push(chunk);
        }
        let results: Vec<Result<Vec<ParsedMsgGroup>>> = std::thread::scope(|scope| {
            let handles: Vec<_> = chunks
                .into_iter()
                .map(|chunk| {
                    scope.spawn(move || {
                        let mut out = Vec::with_capacity(chunk.len());
                        for (i, group) in chunk.into_iter().enumerate() {
                            if i.is_multiple_of(128) && cancel.is_cancelled() {
                                bail!("HTTP 历史查询已取消");
                            }
                            out.push(parse_msg_group(
                                group,
                                mime_enabled,
                                need_req_sort_head,
                                need_resp_sort_head,
                            )?);
                        }
                        Ok(out)
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|h| h.join().expect("http_query message parser worker panicked"))
                .collect()
        });
        let mut merged = Vec::new();
        for res in results {
            merged.extend(res?);
        }
        merged
    } else {
        let mut out = Vec::with_capacity(items.len());
        for (i, group) in items.into_iter().enumerate() {
            if i.is_multiple_of(256) && cancel.is_cancelled() {
                bail!("HTTP 历史查询已取消");
            }
            out.push(parse_msg_group(
                group,
                mime_enabled,
                need_req_sort_head,
                need_resp_sort_head,
            )?);
        }
        out
    };
    for item in parsed_list {
        let entry = &mut entries[item.idx];
        entry.db_edited = item.db_edited;
        if item.has_req {
            entry.has_db_request = true;
            entry.orig_method = item.orig_method;
            entry.orig_url = item.orig_url;
            entry.head_capture_number = item.head_capture_number;
            entry.req_sort_head = item.req_sort_head;
        }
        if item.has_resp {
            entry.has_db_response = true;
            entry.orig_status = item.orig_status;
            entry.computed_resp_len = item.computed_resp_len;
            entry.resp_sort_head = item.resp_sort_head;
            entry.mime_check = item.mime_check;
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(super) fn query_live_only(
    transaction: &Transaction<'_>,
    query: &HttpHistoryQuery,
    pending: &[HttpHistoryPending],
    live_annotation_store: &BTreeMap<Uuid, LiveHttpAnnotation>,
    live_annotations: Vec<crate::LiveHttpAnnotationEntry>,
    cached_index: Option<&Arc<LiveHistoryIndex>>,
    cancel: &CancellationToken,
) -> Result<(HttpHistoryResult, Option<Arc<LiveHistoryIndex>>)> {
    ensure!(!cancel.is_cancelled(), "HTTP 历史查询已取消");

    let mime_enabled = query.filter.mime_types != [true; 8];
    let script_active = !query.filter.filter_script.trim().is_empty();
    let need_resp_length = query.sort.column == HttpHistorySortColumn::Length || script_active;
    let need_port = query.filter.listener_port.is_some()
        || query.sort.column == HttpHistorySortColumn::ListenerPort;
    let need_req_sort_head = matches!(
        query.sort.column,
        HttpHistorySortColumn::Params
            | HttpHistorySortColumn::Cookies
            | HttpHistorySortColumn::Ip
            | HttpHistorySortColumn::Time
    );
    let need_resp_sort_head = matches!(
        query.sort.column,
        HttpHistorySortColumn::MimeType
            | HttpHistorySortColumn::Title
            | HttpHistorySortColumn::Cookies
            | HttpHistorySortColumn::StartResponseTimer
    );
    let need_meta_for_sort = matches!(
        query.sort.column,
        HttpHistorySortColumn::Params
            | HttpHistorySortColumn::Edited
            | HttpHistorySortColumn::MimeType
            | HttpHistorySortColumn::Title
            | HttpHistorySortColumn::Cookies
            | HttpHistorySortColumn::Ip
            | HttpHistorySortColumn::Time
            | HttpHistorySortColumn::StartResponseTimer
    );

    let can_use_cache = pending.is_empty()
        && !need_req_sort_head
        && !need_resp_sort_head
        && !need_meta_for_sort
        && cached_index.is_some_and(|c| {
            (!mime_enabled || c.mime_checked)
                && (!need_port || c.all_have_port)
                && (!need_resp_length || c.all_resp_have_len)
        });

    if can_use_cache {
        let index = cached_index.expect("checked can_use_cache");
        let result = filter_sort_and_materialize(
            transaction,
            &index.entries,
            query,
            pending,
            live_annotation_store,
            live_annotations,
            mime_enabled,
            script_active,
            cancel,
        )?;
        return Ok((result, None));
    }

    let workers = query_worker_threads();

    // Pass 1: sequential scan of `flows` with parallel JSON validation/classification.
    let mut entries: Vec<LiveEntry> = Vec::new();
    let mut id_to_idx: HashMap<String, usize> = HashMap::new();
    let mut saw_proxy_dup_key = false;
    {
        let mut raw_rows: Vec<RawFlowRow> = Vec::new();
        {
            let mut stmt = transaction.prepare(
                "SELECT id, started, source, summary, listener_port, capture_number, response_length
                 FROM flows",
            )?;
            let mut rows = stmt.query([])?;
            let mut scanned = 0usize;
            while let Some(row) = rows.next()? {
                if scanned.is_multiple_of(CANCEL_CHECK_STRIDE) {
                    ensure!(!cancel.is_cancelled(), "HTTP 历史查询已取消");
                }
                scanned += 1;
                let id_str = row.get_ref(0)?.as_str()?.to_owned();
                let started: i64 = row.get(1)?;
                let col_source_is_proxy = match row.get_ref(2)? {
                    ValueRef::Text(bytes) => bytes == b"Proxy",
                    _ => false,
                };
                let summary_blob = match row.get_ref(3)? {
                    ValueRef::Blob(bytes) => Some(bytes.to_vec()),
                    _ => None,
                };
                raw_rows.push(RawFlowRow {
                    id_str,
                    started,
                    col_source_is_proxy,
                    summary_blob,
                    denorm_listener_port: row.get(4)?,
                    denorm_capture_number: row.get(5)?,
                    denorm_response_length: row.get(6)?,
                });
            }
        }
        let classified: Vec<ClassifiedFlow> =
            if workers > 1 && raw_rows.len() >= FLOW_PARALLEL_MIN_ROWS {
                let chunk_size = raw_rows.len().div_ceil(workers);
                let mut chunks: Vec<Vec<RawFlowRow>> = Vec::with_capacity(workers);
                let mut iter = raw_rows.into_iter();
                loop {
                    let chunk: Vec<RawFlowRow> = iter.by_ref().take(chunk_size).collect();
                    if chunk.is_empty() {
                        break;
                    }
                    chunks.push(chunk);
                }
                let results: Vec<Result<Vec<ClassifiedFlow>>> = std::thread::scope(|scope| {
                    let handles: Vec<_> = chunks
                        .into_iter()
                        .map(|chunk| {
                            scope.spawn(move || {
                                let mut out = Vec::with_capacity(chunk.len());
                                for (i, raw) in chunk.into_iter().enumerate() {
                                    if i.is_multiple_of(512) && cancel.is_cancelled() {
                                        bail!("HTTP 历史查询已取消");
                                    }
                                    out.push(classify_raw_flow(raw)?);
                                }
                                Ok(out)
                            })
                        })
                        .collect();
                    handles
                        .into_iter()
                        .map(|h| h.join().expect("http_query flow classifier worker panicked"))
                        .collect()
                });
                let mut merged = Vec::new();
                for res in results {
                    merged.extend(res?);
                }
                merged
            } else {
                let mut out = Vec::with_capacity(raw_rows.len());
                for (i, raw) in raw_rows.into_iter().enumerate() {
                    if i.is_multiple_of(CANCEL_CHECK_STRIDE) {
                        ensure!(!cancel.is_cancelled(), "HTTP 历史查询已取消");
                    }
                    out.push(classify_raw_flow(raw)?);
                }
                out
            };
        entries.reserve(classified.len());
        id_to_idx.reserve(classified.len());
        for item in classified {
            if let ClassifiedFlow::Proxy {
                duplicate_key,
                entry,
            } = item
            {
                if duplicate_key {
                    saw_proxy_dup_key = true;
                }
                if let Some(entry) = entry {
                    let idx = entries.len();
                    id_to_idx.insert(entry.id_str.clone(), idx);
                    entries.push(entry);
                }
            }
        }
    }
    ensure!(
        !saw_proxy_dup_key,
        "HTTP 历史摘要 JSON 损坏或包含重复字段；未按有歧义的值筛选"
    );

    for (p_idx, p) in pending.iter().enumerate() {
        let id_str = p.summary.id.to_string();
        if let Some(&idx) = id_to_idx.get(&id_str) {
            let entry = &mut entries[idx];
            entry.pending_idx = Some(p_idx);
            entry.started = p.summary.started_unix_ms;
            entry.summary_invalid = false;
            entry.summary_response_bytes = p.summary.response_bytes;
            entry.denorm_listener_port = None;
            entry.denorm_capture_number = None;
            entry.denorm_response_length = None;
        } else {
            let idx = entries.len();
            id_to_idx.insert(id_str.clone(), idx);
            entries.push(LiveEntry {
                id: p.summary.id,
                id_str,
                started: p.summary.started_unix_ms,
                in_db_flows: false,
                summary_invalid: false,
                summary_response_bytes: p.summary.response_bytes,
                denorm_listener_port: None,
                denorm_capture_number: None,
                denorm_response_length: None,
                pending_idx: Some(p_idx),
                has_db_request: false,
                has_db_response: false,
                db_edited: false,
                orig_method: String::new(),
                orig_url: String::new(),
                orig_status: None,
                head_capture_number: None,
                meta_capture_number: None,
                meta_listener_port: None,
                meta_response_length: None,
                meta_edited: false,
                meta_params_text: None,
                meta_mime: None,
                meta_title: None,
                meta_title_error: None,
                meta_cookies: None,
                meta_cookies_error: None,
                meta_remote_ip: None,
                meta_response_received_ms: None,
                meta_time_known: None,
                computed_resp_len: None,
                mime_check: CachedMime::Unchecked,
                req_sort_head: None,
                resp_sort_head: None,
                capture_number: 0,
            });
        }
    }

    // Pass 2: single sequential scan of `messages` in PK (flow, side) order, never loading full bodies,
    // with batched parallel head validation and O(1) Content-Type + zstd frame size MIME classification.
    {
        let mut cur_flow = String::new();
        let mut cur_idx: Option<usize> = None;
        let mut has_req = false;
        let mut req_head_is_blob = false;
        let mut req_head_buf: Vec<u8> = Vec::new();
        let mut has_side_2 = false;
        let mut has_resp = false;
        let mut resp_head_is_blob = false;
        let mut resp_head_buf: Vec<u8> = Vec::new();
        let mut has_side_3 = false;
        let mut resp_body_len: Option<i64> = None;
        let mut resp_body_codec: u8 = 0;
        let mut resp_zstd_prefix: Vec<u8> = Vec::new();

        let mut batch: Vec<RawMsgGroup> = Vec::with_capacity(MSG_BATCH_FLOWS.min(entries.len() + 1));
        let mut batch_bytes: usize = 0;

        let enqueue_group = |idx: usize,
                                 has_req: bool,
                                 req_head_is_blob: bool,
                                 req_head_buf: &mut Vec<u8>,
                                 has_side_2: bool,
                                 has_resp: bool,
                                 resp_head_is_blob: bool,
                                 resp_head_buf: &mut Vec<u8>,
                                 has_side_3: bool,
                                 resp_body_len: Option<i64>,
                                 resp_body_codec: u8,
                                 resp_zstd_prefix: &mut Vec<u8>,
                                 entries: &mut [LiveEntry],
                                 batch: &mut Vec<RawMsgGroup>,
                                 batch_bytes: &mut usize| -> Result<()> {
            let entry = &entries[idx];
            let need_compute_len = need_resp_length
                && (entry.pending_idx.is_some() || entry.denorm_response_length.is_none());
            let summary_response_bytes = entry.summary_response_bytes;
            let req_owned = std::mem::take(req_head_buf);
            let resp_owned = std::mem::take(resp_head_buf);
            let zstd_owned = std::mem::take(resp_zstd_prefix);
            *batch_bytes = batch_bytes
                .saturating_add(req_owned.len())
                .saturating_add(resp_owned.len());
            batch.push(RawMsgGroup {
                idx,
                has_req,
                req_head_is_blob,
                req_head_buf: req_owned,
                has_side_2,
                has_resp,
                resp_head_is_blob,
                resp_head_buf: resp_owned,
                has_side_3,
                resp_body_len,
                resp_body_codec,
                resp_zstd_prefix: zstd_owned,
                need_compute_len,
                summary_response_bytes,
            });
            if batch.len() >= MSG_BATCH_FLOWS || *batch_bytes >= MSG_BATCH_BYTES {
                flush_msg_batch(
                    batch,
                    batch_bytes,
                    entries,
                    mime_enabled,
                    need_req_sort_head,
                    need_resp_sort_head,
                    workers,
                    cancel,
                )?;
            }
            Ok(())
        };

        if !mime_enabled {
            let mut stmt =
                transaction.prepare("SELECT flow, side, typeof(head), head FROM messages")?;
            let mut rows = stmt.query([])?;
            let mut scanned = 0usize;
            while let Some(row) = rows.next()? {
                if scanned.is_multiple_of(CANCEL_CHECK_STRIDE) {
                    ensure!(!cancel.is_cancelled(), "HTTP 历史查询已取消");
                }
                scanned += 1;
                let flow = row.get_ref(0)?.as_str()?;
                if flow != cur_flow {
                    if let Some(idx) = cur_idx.take() {
                        enqueue_group(
                            idx,
                            has_req,
                            req_head_is_blob,
                            &mut req_head_buf,
                            has_side_2,
                            has_resp,
                            resp_head_is_blob,
                            &mut resp_head_buf,
                            has_side_3,
                            None,
                            0,
                            &mut resp_zstd_prefix,
                            &mut entries,
                            &mut batch,
                            &mut batch_bytes,
                        )?;
                    }
                    cur_flow.clear();
                    cur_flow.push_str(flow);
                    cur_idx = id_to_idx.get(flow).copied();
                    has_req = false;
                    req_head_is_blob = false;
                    req_head_buf.clear();
                    has_side_2 = false;
                    has_resp = false;
                    resp_head_is_blob = false;
                    resp_head_buf.clear();
                    has_side_3 = false;
                }
                if cur_idx.is_none() {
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
                            req_head_is_blob = row.get_ref(2)?.as_str().ok() == Some("blob");
                            req_head_buf.clear();
                            if req_head_is_blob
                                && let ValueRef::Blob(bytes) = row.get_ref(3)?
                            {
                                req_head_buf.extend_from_slice(bytes);
                            }
                        }
                    }
                    1 | 3 => {
                        if side == 3 || !has_side_3 {
                            has_resp = true;
                            if side == 3 {
                                has_side_3 = true;
                            }
                            resp_head_is_blob = row.get_ref(2)?.as_str().ok() == Some("blob");
                            resp_head_buf.clear();
                            if resp_head_is_blob
                                && let ValueRef::Blob(bytes) = row.get_ref(3)?
                            {
                                resp_head_buf.extend_from_slice(bytes);
                            }
                        }
                    }
                    _ => {}
                }
            }
            if let Some(idx) = cur_idx.take() {
                enqueue_group(
                    idx,
                    has_req,
                    req_head_is_blob,
                    &mut req_head_buf,
                    has_side_2,
                    has_resp,
                    resp_head_is_blob,
                    &mut resp_head_buf,
                    has_side_3,
                    None,
                    0,
                    &mut resp_zstd_prefix,
                    &mut entries,
                    &mut batch,
                    &mut batch_bytes,
                )?;
            }
        } else {
            let mut stmt = transaction.prepare(
                "SELECT flow, side, typeof(head), head,
                        CASE WHEN side IN (1, 3) AND typeof(body)='blob' THEN length(body) END,
                        CASE WHEN side IN (1, 3) THEN body_codec END,
                        CASE WHEN side IN (1, 3) AND typeof(body)='blob' AND body_codec=2 AND length(body)<=?1 THEN substr(body, 1, 18) END
                 FROM messages",
            )?;
            let mut rows = stmt.query([MAX_BODY as i64])?;
            let mut scanned = 0usize;
            while let Some(row) = rows.next()? {
                if scanned.is_multiple_of(CANCEL_CHECK_STRIDE) {
                    ensure!(!cancel.is_cancelled(), "HTTP 历史查询已取消");
                }
                scanned += 1;
                let flow = row.get_ref(0)?.as_str()?;
                if flow != cur_flow {
                    if let Some(idx) = cur_idx.take() {
                        enqueue_group(
                            idx,
                            has_req,
                            req_head_is_blob,
                            &mut req_head_buf,
                            has_side_2,
                            has_resp,
                            resp_head_is_blob,
                            &mut resp_head_buf,
                            has_side_3,
                            resp_body_len,
                            resp_body_codec,
                            &mut resp_zstd_prefix,
                            &mut entries,
                            &mut batch,
                            &mut batch_bytes,
                        )?;
                    }
                    cur_flow.clear();
                    cur_flow.push_str(flow);
                    cur_idx = id_to_idx.get(flow).copied();
                    has_req = false;
                    req_head_is_blob = false;
                    req_head_buf.clear();
                    has_side_2 = false;
                    has_resp = false;
                    resp_head_is_blob = false;
                    resp_head_buf.clear();
                    has_side_3 = false;
                    resp_body_len = None;
                    resp_body_codec = 0;
                    resp_zstd_prefix.clear();
                }
                if cur_idx.is_none() {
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
                            req_head_is_blob = row.get_ref(2)?.as_str().ok() == Some("blob");
                            req_head_buf.clear();
                            if req_head_is_blob
                                && let ValueRef::Blob(bytes) = row.get_ref(3)?
                            {
                                req_head_buf.extend_from_slice(bytes);
                            }
                        }
                    }
                    1 | 3 => {
                        if side == 3 || !has_side_3 {
                            has_resp = true;
                            if side == 3 {
                                has_side_3 = true;
                            }
                            resp_head_is_blob = row.get_ref(2)?.as_str().ok() == Some("blob");
                            resp_head_buf.clear();
                            if resp_head_is_blob
                                && let ValueRef::Blob(bytes) = row.get_ref(3)?
                            {
                                resp_head_buf.extend_from_slice(bytes);
                            }
                            resp_body_len = row.get(4)?;
                            resp_body_codec = row.get::<_, Option<u8>>(5)?.unwrap_or(0);
                            resp_zstd_prefix.clear();
                            if let ValueRef::Blob(bytes) = row.get_ref(6)? {
                                resp_zstd_prefix.extend_from_slice(bytes);
                            }
                        }
                    }
                    _ => {}
                }
            }
            if let Some(idx) = cur_idx.take() {
                enqueue_group(
                    idx,
                    has_req,
                    req_head_is_blob,
                    &mut req_head_buf,
                    has_side_2,
                    has_resp,
                    resp_head_is_blob,
                    &mut resp_head_buf,
                    has_side_3,
                    resp_body_len,
                    resp_body_codec,
                    &mut resp_zstd_prefix,
                    &mut entries,
                    &mut batch,
                    &mut batch_bytes,
                )?;
            }
        }
        flush_msg_batch(
            &mut batch,
            &mut batch_bytes,
            &mut entries,
            mime_enabled,
            need_req_sort_head,
            need_resp_sort_head,
            workers,
            cancel,
        )?;
    }

    for entry in &mut entries {
        if entry.in_db_flows && !entry.has_db_request && entry.pending_idx.is_none() {
            bail!("HTTP 历史原始消息头缺失、损坏或包含重复字段");
        }
        if let Some(p_idx) = entry.pending_idx {
            let p = &pending[p_idx];
            if !entry.has_db_request {
                entry.orig_method = p.first_request_method.clone();
                entry.orig_url = p.first_request_url.clone();
            }
            if !entry.has_db_response {
                entry.orig_status = p.first_response_status;
            }
        }
    }

    // Pass 3: sequential range scan of `http_history_meta:*` ONLY when actually needed.
    let need_meta_for_capture = entries
        .iter()
        .any(|e| e.denorm_capture_number.is_none() && e.head_capture_number.is_none());
    let need_meta_for_port = need_port
        && entries
            .iter()
            .any(|e| e.pending_idx.is_none() && e.denorm_listener_port.is_none());
    let need_meta_for_len = need_resp_length
        && entries.iter().any(|e| {
            !e.has_db_response && e.orig_status.is_some() && e.denorm_response_length.is_none()
        });
    if need_meta_for_capture || need_meta_for_port || need_meta_for_len || need_meta_for_sort {
        let mut stmt = transaction.prepare(
            "SELECT key, CASE WHEN typeof(value)='blob' AND length(value)<=262144 THEN value END
             FROM main.metadata
             WHERE key >= 'http_history_meta:' AND key < 'http_history_meta;'",
        )?;
        let mut rows = stmt.query([])?;
        let mut scanned = 0usize;
        while let Some(row) = rows.next()? {
            if scanned.is_multiple_of(CANCEL_CHECK_STRIDE) {
                ensure!(!cancel.is_cancelled(), "HTTP 历史查询已取消");
            }
            scanned += 1;
            let key = row.get_ref(0)?.as_str()?;
            let Some(flow_id) = key.strip_prefix(crate::store::messages::HTTP_HISTORY_META_PREFIX) else {
                continue;
            };
            let Some(&idx) = id_to_idx.get(flow_id) else {
                continue;
            };
            let ValueRef::Blob(bytes) = row.get_ref(1)? else {
                continue;
            };
            let Ok(stored) = serde_json::from_slice::<crate::store::messages::StoredHttpHistoryMetadata>(bytes) else {
                continue;
            };
            let m: HttpHistoryRowMetadata = stored.metadata;
            let entry = &mut entries[idx];
            entry.meta_capture_number = m.capture_number.filter(|&n| n > 0);
            entry.meta_listener_port = m.listener_port.filter(|&p| p > 0).map(i64::from);
            entry.meta_response_length = m.response_length.and_then(|l| i64::try_from(l).ok());
            if need_meta_for_sort {
                entry.meta_edited = m.edited || m.has_original_request || m.has_original_response;
                entry.meta_params_text = Some(m.params_cell_text().to_owned());
                if !m.mime_type.is_empty() {
                    entry.meta_mime = Some(m.mime_type);
                }
                entry.meta_title = Some(m.title);
                entry.meta_title_error = m.title_error;
                entry.meta_cookies = Some(m.cookies);
                entry.meta_cookies_error = m.cookies_error;
                if !m.remote_ip.is_empty() {
                    entry.meta_remote_ip = Some(m.remote_ip);
                }
                entry.meta_response_received_ms =
                    m.response_received_ms.and_then(|v| i64::try_from(v).ok());
                entry.meta_time_known = Some(m.time_known);
            }
        }
    }
    drop(id_to_idx);

    // Pass 4: assign capture_number identically to `numbered_live` in sql.rs.
    let mut max_capture_number: u64 = 0;
    let mut unnumbered: Vec<usize> = Vec::new();
    for (idx, entry) in entries.iter_mut().enumerate() {
        let stored = entry
            .denorm_capture_number
            .filter(|&n| n > 0)
            .map(|n| n as u64)
            .or(entry.meta_capture_number)
            .or(entry.head_capture_number.filter(|&n| n > 0));
        if let Some(num) = stored {
            entry.capture_number = num;
            if num > max_capture_number {
                max_capture_number = num;
            }
        } else {
            unnumbered.push(idx);
        }
    }
    if !unnumbered.is_empty() {
        unnumbered.sort_unstable_by(|&a, &b| {
            entries[a]
                .started
                .cmp(&entries[b].started)
                .then_with(|| entries[b].id_str.cmp(&entries[a].id_str))
        });
        for (rank, idx) in unnumbered.into_iter().enumerate() {
            entries[idx].capture_number = max_capture_number + (rank as u64) + 1;
        }
    }

    let result = filter_sort_and_materialize(
        transaction,
        &entries,
        query,
        pending,
        live_annotation_store,
        live_annotations,
        mime_enabled,
        script_active,
        cancel,
    )?;

    let should_cache = pending.is_empty()
        && cached_index.is_none_or(|c| {
            (mime_enabled && !c.mime_checked)
                || (need_port && !c.all_have_port)
                || (need_resp_length && !c.all_resp_have_len)
        });
    let new_index = if should_cache {
        for entry in &mut entries {
            entry.req_sort_head = None;
            entry.resp_sort_head = None;
            entry.meta_params_text = None;
            entry.meta_mime = None;
            entry.meta_title = None;
            entry.meta_title_error = None;
            entry.meta_cookies = None;
            entry.meta_cookies_error = None;
            entry.meta_remote_ip = None;
            entry.meta_response_received_ms = None;
            entry.meta_time_known = None;
        }
        let all_have_port = entries
            .iter()
            .all(|e| e.denorm_listener_port.is_some() || e.meta_listener_port.is_some())
            || need_meta_for_port;
        let all_resp_have_len = entries
            .iter()
            .all(|e| !e.has_db_response || e.denorm_response_length.is_some() || e.computed_resp_len.is_some());
        Some(Arc::new(LiveHistoryIndex {
            entries,
            mime_checked: mime_enabled,
            all_have_port,
            all_resp_have_len,
        }))
    } else {
        None
    };

    Ok((result, new_index))
}

#[allow(clippy::too_many_arguments)]
fn filter_sort_and_materialize(
    transaction: &Transaction<'_>,
    entries: &[LiveEntry],
    query: &HttpHistoryQuery,
    pending: &[HttpHistoryPending],
    live_annotation_store: &BTreeMap<Uuid, LiveHttpAnnotation>,
    live_annotations: Vec<crate::LiveHttpAnnotationEntry>,
    mime_enabled: bool,
    script_active: bool,
    cancel: &CancellationToken,
) -> Result<HttpHistoryResult> {
    // Pass 5: url_filter + summary_invalid check + cheap filters.
    let url_needle = query.url_filter.to_ascii_lowercase();
    let (extension_mode, extensions) = filters::extension_values(&query.filter.extensions)?;
    let dot_extensions: Vec<String> = extensions.iter().map(|ext| format!(".{ext}")).collect();
    let status_mask = query
        .filter
        .status_classes
        .iter()
        .enumerate()
        .fold(0_i64, |mask, (index, enabled)| {
            mask | (i64::from(*enabled) << index)
        });

    let mut filtered: Vec<usize> = Vec::with_capacity(entries.len());
    for (idx, entry) in entries.iter().enumerate() {
        if idx.is_multiple_of(CANCEL_CHECK_STRIDE) {
            ensure!(!cancel.is_cancelled(), "HTTP 历史查询已取消");
        }
        if !url_needle.is_empty()
            && !contains_ascii_ignore_case(&entry.orig_method, &url_needle)
            && !contains_ascii_ignore_case(&entry.orig_url, &url_needle)
        {
            continue;
        }
        ensure!(
            !entry.summary_invalid,
            "HTTP 历史摘要字段损坏；未省略无法筛选的记录"
        );
        let has_response = entry.orig_status.is_some();
        if query.filter.hide_without_response && !has_response {
            continue;
        }
        if query.filter.hide_connect && entry.orig_method.eq_ignore_ascii_case("CONNECT") {
            continue;
        }
        if has_response && status_mask != 15 {
            let ok = match entry.orig_status {
                Some(s) if (200..=599).contains(&s) => {
                    (status_mask & (1_i64 << (i64::from(s) / 100 - 2))) != 0
                }
                _ => false,
            };
            if !ok {
                continue;
            }
        }
        if query.filter.only_with_notes
            && !live_annotation_store
                .get(&entry.id)
                .is_some_and(|a| !a.notes.is_empty())
        {
            continue;
        }
        if query.filter.only_highlighted
            && !live_annotation_store
                .get(&entry.id)
                .is_some_and(|a| a.highlight > 0)
        {
            continue;
        }
        if extension_mode != 0 {
            let req_path = sql::http_history_request_path(&entry.orig_url);
            let path_before_hash = req_path.split('#').next().unwrap_or(&req_path);
            let path_lower = path_before_hash.to_ascii_lowercase();
            let matched_ext = dot_extensions.iter().any(|ext| path_lower.ends_with(ext));
            if matched_ext != (extension_mode == 1) {
                continue;
            }
        }
        if let Some(port) = query.filter.listener_port
            && effective_listener_port(entry, pending) != i64::from(port)
        {
            continue;
        }
        filtered.push(idx);
    }

    // Pass 6: sort `filtered` identically to `order_sql(query.sort.column, query.sort.ascending)`.
    sort_filtered(
        &mut filtered,
        entries,
        pending,
        live_annotation_store,
        query.sort.column,
        query.sort.ascending,
    )?;

    // Pass 7: post-SQL filters (`in_scope_only`, `parameterized_only`, `search_term`, `mime_enabled`, `filter_script`).
    let matcher = filters::search_matcher(&query.filter)?;
    let script = script_active.then_some(query.filter.filter_script.as_str());
    if let Some(script) = script {
        crate::http::validate_filter_script(script)?;
    }
    let scope = if query.filter.in_scope_only || script.is_some() {
        Some(crate::store::metadata::workspace(transaction)?.scope)
    } else {
        None
    };
    let need_utf8_distinction = query.filter.mime_types[filters::HistoryMime::OtherText.index()]
        != query.filter.mime_types[filters::HistoryMime::OtherBinary.index()];
    let needs_post_filter = matcher.is_some()
        || script.is_some()
        || query.filter.in_scope_only
        || query.filter.parameterized_only
        || mime_enabled;

    let page_end = query
        .offset
        .checked_add(query.limit)
        .context("HTTP 历史分页范围溢出")?;
    let selected_set: HashSet<HistoryEntryId> = query.selected_ids.iter().copied().collect();

    let matched_indices: Vec<usize> = if !needs_post_filter {
        filtered
    } else {
        let mut body_decoder: Option<ReusableBodyDecoder> = None;
        let mut mime_scratch: Vec<u8> = Vec::new();
        let mut mime_body_stmt: Option<rusqlite::Statement<'_>> = None;
        let mut live_message_stmt = (matcher.is_some() || script.is_some())
            .then(|| {
                transaction.prepare(
                    "SELECT side,
                        CASE WHEN typeof(head)='blob' AND length(head)<=?2 THEN head END,
                        CASE WHEN typeof(body)='blob' AND length(body)<=?3 THEN body END,
                        body_codec
                     FROM messages
                     WHERE flow=?1 AND side IN (0, 1, 2, 3)
                     ORDER BY side",
                )
            })
            .transpose()?;
        let mut out = Vec::with_capacity(filtered.len());
        for (i, idx) in filtered.into_iter().enumerate() {
            if i.is_multiple_of(CANCEL_CHECK_STRIDE) {
                ensure!(!cancel.is_cancelled(), "HTTP 历史查询已取消");
            }
            let entry = &entries[idx];
            let p = entry.pending_idx.map(|pi| &pending[pi]);
            if query.filter.in_scope_only
                && let Some(scope) = &scope
                && !scope.is_url_in_scope(&entry.orig_url)
            {
                continue;
            }
            if query.filter.parameterized_only {
                let is_param = if filters::url_has_parameters(&entry.orig_url, cancel)? {
                    true
                } else {
                    let dec = body_decoder.get_or_insert_with(ReusableBodyDecoder::new);
                    filters::parameterized_live_request(transaction, entry.id, p, dec, cancel)?
                };
                if !is_param {
                    continue;
                }
            }
            if let Some(matcher) = &matcher {
                let dec = body_decoder.get_or_insert_with(ReusableBodyDecoder::new);
                let raw_match = search::match_live_row(
                    live_message_stmt
                        .as_mut()
                        .expect("live message statement prepared when matcher is active"),
                    entry.id,
                    p,
                    matcher,
                    dec,
                    cancel,
                )?;
                if raw_match == query.filter.negative_search {
                    continue;
                }
            }
            if mime_enabled {
                let mime = if entry.has_db_response {
                    match &entry.mime_check {
                        CachedMime::Ok(mime) => *mime,
                        CachedMime::Err(msg) => bail!("{msg}"),
                        CachedMime::Unchecked => filters::HistoryMime::OtherBinary,
                        CachedMime::NeedsBodyCheck { matched_ct, side } => {
                            let stmt = match mime_body_stmt.as_mut() {
                                Some(stmt) => stmt,
                                None => {
                                    let prepared = transaction.prepare(
                                        "SELECT CASE WHEN typeof(body)='blob' THEN length(body) END,
                                                CASE WHEN typeof(body)='blob' AND length(body)<=?2 THEN body END,
                                                body_codec
                                         FROM messages WHERE flow=?1 AND side=?3",
                                    )?;
                                    mime_body_stmt.insert(prepared)
                                }
                            };
                            let row: Option<(Option<i64>, Option<Vec<u8>>, u8)> = stmt
                                .query_row(params![&entry.id_str, MAX_BODY as i64, *side], |row| {
                                    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                                })
                                .optional()?;
                            let Some((body_len, stored_body, codec)) = row else {
                                bail!("HTTP 历史响应正文缺失");
                            };
                            let dec = body_decoder.get_or_insert_with(ReusableBodyDecoder::new);
                            if let Some(known_mime) = *matched_ct {
                                if body_len.is_some_and(|l| l > MAX_BODY as i64) {
                                    bail!("HTTP MIME 筛选响应正文超过 16 MiB；未返回部分结果");
                                }
                                if body_len.is_some_and(|l| l > 0) {
                                    let stored = stored_body.context("HTTP 历史响应正文缺失")?;
                                    dec.check_decoded_len(codec, &stored, MAX_BODY).map_err(|err| {
                                        if err.downcast_ref::<crate::store::body_codec::BodyTooLarge>().is_some() {
                                            anyhow::anyhow!("HTTP MIME 筛选响应正文超过 16 MiB；未返回部分结果")
                                        } else {
                                            err
                                        }
                                    })?;
                                }
                                known_mime
                            } else {
                                filters::classify_live_mime_with_decoder(
                                    None,
                                    body_len,
                                    stored_body.as_deref(),
                                    codec,
                                    need_utf8_distinction,
                                    dec,
                                    &mut mime_scratch,
                                )?
                            }
                        }
                    }
                } else if let Some(response) = p.and_then(|p| {
                    p.first_response.as_ref().or(p.response.as_ref())
                }) {
                    filters::infer_history_mime(&response.headers, &response.body)
                } else {
                    filters::HistoryMime::OtherBinary
                };
                if !query.filter.mime_types[mime.index()] {
                    continue;
                }
            }
            if let Some(script) = script {
                let dec = body_decoder.get_or_insert_with(ReusableBodyDecoder::new);
                let (req_raw, resp_raw) = search::load_live_raw_messages(
                    live_message_stmt
                        .as_mut()
                        .expect("live message statement prepared when script is active"),
                    entry.id,
                    p,
                    dec,
                    cancel,
                )?;
                let (notes, highlight_color) = live_annotation_store
                    .get(&entry.id)
                    .map_or(("", 0), |a| (a.notes.as_str(), a.highlight));
                let length = u64::try_from(
                    effective_response_length(entry, pending).unwrap_or(0).max(0),
                )?;
                let port = u16::try_from(effective_listener_port(entry, pending))
                    .ok()
                    .filter(|&port| port > 0);
                let in_scope = scope
                    .as_ref()
                    .is_some_and(|s| s.is_url_in_scope(&entry.orig_url));
                let matched = crate::http::eval_http_filter_script_with_highlight_color_and_cancel(
                    script,
                    &entry.orig_method,
                    &entry.orig_url,
                    entry.orig_status,
                    length,
                    req_raw.as_deref(),
                    resp_raw.as_deref(),
                    notes,
                    highlight_color,
                    port,
                    in_scope,
                    cancel,
                )?;
                if !matched {
                    continue;
                }
            }
            out.push(idx);
        }
        out
    };

    let total = matched_indices.len();
    let pending_by_id: HashMap<Uuid, &HttpHistoryPending> = pending
        .iter()
        .map(|p| (p.summary.id, p))
        .collect();
    let mut summary_stmt = transaction.prepare("SELECT summary FROM flows WHERE id=?1")?;
    let mut meta_loader = LiveMetadataLoader::new(transaction)?;

    let mut bytes = 0usize;
    let mut live_numbers = Vec::new();
    let mut live_number_ids = HashSet::new();
    let mut row_metadata = Vec::new();
    let mut metadata_ids = HashSet::new();
    let mut selected_ranks: Vec<(HistoryEntryId, usize)> = Vec::with_capacity(selected_set.len());
    let mut selected_rows: Vec<HistoryRow> = Vec::with_capacity(selected_set.len());

    if !selected_set.is_empty() {
        for (rank, &idx) in matched_indices.iter().enumerate() {
            let entry = &entries[idx];
            let entry_id = HistoryEntryId::Live(entry.id);
            if !selected_set.contains(&entry_id) {
                continue;
            }
            selected_ranks.push((entry_id, rank));
            let value = load_live_history_row(&mut summary_stmt, entry, pending)?;
            let row_bytes = summary_bytes(&value)?;
            bytes = bytes
                .checked_add(row_bytes)
                .context("HTTP 所选摘要大小溢出")?;
            ensure!(
                bytes <= MAX_PAGE_SUMMARY_BYTES,
                "HTTP 所选记录摘要超过 4 MiB；未省略所选记录"
            );
            if live_number_ids.insert(entry.id) {
                live_numbers.push((entry.id, entry.capture_number));
            }
            if metadata_ids.insert(entry_id) {
                let HistoryRow::Live(summary) = &value else {
                    unreachable!()
                };
                let known_port = (entry.in_db_flows && entry.pending_idx.is_none())
                    .then(|| entry.denorm_listener_port.and_then(|p| u16::try_from(p).ok()));
                let meta = meta_loader.load_live(
                    summary,
                    known_port,
                    pending_by_id.get(&summary.id).copied(),
                )?;
                row_metadata.push((entry_id, meta));
            }
            selected_rows.push(value);
        }
    }

    let mut selected_matches: Vec<(HistoryEntryId, bool)> = selected_ranks
        .iter()
        .map(|(id, _)| (*id, true))
        .collect();
    for id in &query.selected_ids {
        if !selected_ranks.iter().any(|(matched, _)| matched == id) {
            selected_matches.push((*id, false));
        }
    }

    let slice_start = query.offset.min(total);
    let slice_end = page_end.min(total);
    let mut page = Vec::with_capacity(slice_end.saturating_sub(slice_start).min(1024));
    for &idx in &matched_indices[slice_start..slice_end] {
        ensure!(!cancel.is_cancelled(), "HTTP 历史查询已取消");
        let entry = &entries[idx];
        let entry_id = HistoryEntryId::Live(entry.id);
        let selected_index = selected_rows
            .iter()
            .position(|selected| selected.id() == entry_id);
        let (value, next_bytes) = if let Some(index) = selected_index {
            (selected_rows.remove(index), 0)
        } else {
            let value = load_live_history_row(&mut summary_stmt, entry, pending)?;
            let row_bytes = summary_bytes(&value)?;
            (value, row_bytes)
        };
        if bytes
            .checked_add(next_bytes)
            .is_none_or(|next| next > MAX_HTTP_HISTORY_SUMMARY_BYTES)
        {
            break;
        }
        bytes += next_bytes;
        if live_number_ids.insert(entry.id) {
            live_numbers.push((entry.id, entry.capture_number));
        }
        if metadata_ids.insert(entry_id) {
            let HistoryRow::Live(summary) = &value else {
                unreachable!()
            };
            let known_port = (entry.in_db_flows && entry.pending_idx.is_none())
                .then(|| entry.denorm_listener_port.and_then(|p| u16::try_from(p).ok()));
            let meta = meta_loader.load_live(
                summary,
                known_port,
                pending_by_id.get(&summary.id).copied(),
            )?;
            row_metadata.push((entry_id, meta));
        }
        page.push(value);
    }

    let _ = matched_indices.len();
    ensure!(
        !page.is_empty() || query.offset >= total,
        "HTTP 历史分页未取得完整摘要；未省略后续记录"
    );
    ensure!(!cancel.is_cancelled(), "HTTP 历史查询已取消");
    drop(meta_loader);
    drop(summary_stmt);
    Ok(HttpHistoryResult {
        total,
        rows: page,
        selected_rows,
        selected_matches,
        selected_ranks,
        live_annotations,
        live_numbers,
        row_metadata,
    })
}

fn load_live_history_row(
    summary_stmt: &mut rusqlite::Statement<'_>,
    entry: &LiveEntry,
    pending: &[HttpHistoryPending],
) -> Result<HistoryRow> {
    let mut summary = if let Some(p_idx) = entry.pending_idx {
        pending[p_idx].summary.clone()
    } else {
        let bytes: Vec<u8> = summary_stmt.query_row([&entry.id_str], |row| row.get(0))?;
        serde_json::from_slice::<FlowSummary>(&bytes)?
    };
    ensure!(
        summary.id == entry.id && summary.source == TrafficSource::Proxy,
        "HTTP 历史摘要身份不一致"
    );
    summary.method = entry.orig_method.clone();
    summary.url = entry.orig_url.clone();
    summary.status = entry.orig_status;
    Ok(HistoryRow::Live(summary))
}

fn sort_filtered(
    filtered: &mut [usize],
    entries: &[LiveEntry],
    pending: &[HttpHistoryPending],
    live_annotation_store: &BTreeMap<Uuid, LiveHttpAnnotation>,
    column: HttpHistorySortColumn,
    ascending: bool,
) -> Result<()> {
    if filtered.len() <= 1 {
        if filtered.len() == 1 {
            validate_single_sort_entry(&entries[filtered[0]], column)?;
        }
        return Ok(());
    }
    match column {
        HttpHistorySortColumn::Number => {
            filtered.sort_unstable_by(|&a, &b| {
                let ord = entries[a].capture_number.cmp(&entries[b].capture_number);
                let ord = if ascending { ord } else { ord.reverse() };
                ord.then_with(|| entries[a].id_str.cmp(&entries[b].id_str))
            });
        }
        HttpHistorySortColumn::Status => {
            filtered.sort_unstable_by(|&a, &b| {
                cmp_opt_i64(
                    entries[a].orig_status.map(i64::from),
                    entries[b].orig_status.map(i64::from),
                    ascending,
                )
                .then_with(|| entries[a].id_str.cmp(&entries[b].id_str))
            });
        }
        HttpHistorySortColumn::Length => {
            let keys: Vec<Option<i64>> = filtered
                .iter()
                .map(|&idx| effective_response_length(&entries[idx], pending))
                .collect();
            sort_by_i64_keys(filtered, &keys, entries, ascending);
        }
        HttpHistorySortColumn::ListenerPort => {
            let keys: Vec<Option<i64>> = filtered
                .iter()
                .map(|&idx| {
                    let port = effective_listener_port(&entries[idx], pending);
                    (port > 0).then_some(port)
                })
                .collect();
            sort_by_i64_keys(filtered, &keys, entries, ascending);
        }
        HttpHistorySortColumn::Method => {
            filtered.sort_unstable_by(|&a, &b| {
                let ka = (!entries[a].orig_method.is_empty()).then_some(entries[a].orig_method.as_str());
                let kb = (!entries[b].orig_method.is_empty()).then_some(entries[b].orig_method.as_str());
                cmp_opt_str_nocase(ka, kb, ascending)
                    .then_with(|| entries[a].id_str.cmp(&entries[b].id_str))
            });
        }
        HttpHistorySortColumn::Tls => {
            let key = |e: &LiveEntry| {
                e.orig_url
                    .get(..8)
                    .is_some_and(|p| p.eq_ignore_ascii_case("https://"))
                    .then_some("✓")
            };
            filtered.sort_unstable_by(|&a, &b| {
                cmp_opt_str_nocase(key(&entries[a]), key(&entries[b]), ascending)
                    .then_with(|| entries[a].id_str.cmp(&entries[b].id_str))
            });
        }
        HttpHistorySortColumn::Edited => {
            let key = |e: &LiveEntry| {
                let p_edited = e.pending_idx.is_some_and(|i| pending_edited(&pending[i]));
                (e.db_edited || p_edited || e.meta_edited).then_some("✓")
            };
            filtered.sort_unstable_by(|&a, &b| {
                cmp_opt_str_nocase(key(&entries[a]), key(&entries[b]), ascending)
                    .then_with(|| entries[a].id_str.cmp(&entries[b].id_str))
            });
        }
        HttpHistorySortColumn::Host => {
            let keys: Vec<Option<String>> = filtered
                .iter()
                .map(|&idx| {
                    let h = sql::http_history_host_origin(&entries[idx].orig_url);
                    (!h.is_empty()).then_some(h)
                })
                .collect();
            sort_by_str_keys(filtered, &keys, entries, ascending);
        }
        HttpHistorySortColumn::Url => {
            let keys: Vec<Option<String>> = filtered
                .iter()
                .map(|&idx| {
                    let u = crate::http_history_path_and_query(&entries[idx].orig_url);
                    (!u.is_empty()).then_some(u)
                })
                .collect();
            sort_by_str_keys(filtered, &keys, entries, ascending);
        }
        HttpHistorySortColumn::Extension => {
            let keys: Vec<Option<String>> = filtered
                .iter()
                .map(|&idx| sql::extract_path_extension_sql(&entries[idx].orig_url))
                .collect();
            sort_by_str_keys(filtered, &keys, entries, ascending);
        }
        HttpHistorySortColumn::Notes => {
            let keys: Vec<Option<String>> = filtered
                .iter()
                .map(|&idx| {
                    live_annotation_store
                        .get(&entries[idx].id)
                        .and_then(|a| sql::normalize_note_sql(Some(&a.notes)))
                })
                .collect();
            sort_by_str_keys(filtered, &keys, entries, ascending);
        }
        HttpHistorySortColumn::Time => {
            let keys: Vec<Option<i64>> = filtered
                .iter()
                .map(|&idx| {
                    let e = &entries[idx];
                    let known = e
                        .req_sort_head
                        .as_ref()
                        .and_then(|r| r.time_known)
                        .or(e.meta_time_known)
                        .unwrap_or(true);
                    known.then_some(e.started)
                })
                .collect();
            sort_by_i64_keys(filtered, &keys, entries, ascending);
        }
        HttpHistorySortColumn::StartResponseTimer => {
            let keys: Vec<Option<i64>> = filtered
                .iter()
                .map(|&idx| {
                    let e = &entries[idx];
                    e.pending_idx
                        .and_then(|i| pending[i].capture_metrics.response_received_ms)
                        .and_then(|v| i64::try_from(v).ok())
                        .filter(|&v| v >= 0)
                        .or_else(|| {
                            e.resp_sort_head
                                .as_ref()
                                .and_then(|r| r.response_received_ms)
                                .and_then(|v| i64::try_from(v).ok())
                        })
                        .or(e.meta_response_received_ms)
                })
                .collect();
            sort_by_i64_keys(filtered, &keys, entries, ascending);
        }
        HttpHistorySortColumn::Ip => {
            let keys: Vec<Option<String>> = filtered
                .iter()
                .map(|&idx| {
                    let e = &entries[idx];
                    let ip = e
                        .pending_idx
                        .and_then(|i| pending[i].capture_metrics.remote_ip.map(|ip| ip.to_string()))
                        .filter(|ip| !ip.is_empty())
                        .or_else(|| {
                            e.req_sort_head
                                .as_ref()
                                .and_then(|r| r.remote_ip.clone())
                                .filter(|ip| !ip.is_empty())
                        })
                        .or_else(|| e.meta_remote_ip.clone().filter(|ip| !ip.is_empty()))
                        .unwrap_or_else(|| extract_url_ip_literal(&e.orig_url));
                    (!ip.is_empty()).then_some(ip)
                })
                .collect();
            sort_by_str_keys(filtered, &keys, entries, ascending);
        }
        HttpHistorySortColumn::Params => {
            let mut keys: Vec<Option<String>> = Vec::with_capacity(filtered.len());
            for &idx in filtered.iter() {
                let e = &entries[idx];
                let text = compute_params_sort_key(e, pending)?;
                keys.push((!text.is_empty()).then_some(text));
            }
            sort_by_str_keys(filtered, &keys, entries, ascending);
        }
        HttpHistorySortColumn::MimeType => {
            let keys: Vec<Option<String>> = filtered
                .iter()
                .map(|&idx| compute_mime_sort_key(&entries[idx], pending))
                .collect();
            sort_by_str_keys(filtered, &keys, entries, ascending);
        }
        HttpHistorySortColumn::Title => {
            let mut keys: Vec<Option<String>> = Vec::with_capacity(filtered.len());
            for &idx in filtered.iter() {
                keys.push(compute_title_sort_key(&entries[idx], pending)?);
            }
            sort_by_str_keys(filtered, &keys, entries, ascending);
        }
        HttpHistorySortColumn::Cookies => {
            let keys: Vec<Option<String>> = filtered
                .iter()
                .map(|&idx| compute_cookies_sort_key(&entries[idx], pending))
                .collect();
            sort_by_str_keys(filtered, &keys, entries, ascending);
        }
    }
    Ok(())
}

fn validate_single_sort_entry(entry: &LiveEntry, column: HttpHistorySortColumn) -> Result<()> {
    match column {
        HttpHistorySortColumn::Params => {
            let _ = compute_params_sort_key(entry, &[])?;
        }
        HttpHistorySortColumn::Title => {
            let _ = compute_title_sort_key(entry, &[])?;
        }
        _ => {}
    }
    Ok(())
}

fn sort_by_i64_keys(
    filtered: &mut [usize],
    keys: &[Option<i64>],
    entries: &[LiveEntry],
    ascending: bool,
) {
    let mut order: Vec<usize> = (0..filtered.len()).collect();
    order.sort_unstable_by(|&ia, &ib| {
        cmp_opt_i64(keys[ia], keys[ib], ascending)
            .then_with(|| entries[filtered[ia]].id_str.cmp(&entries[filtered[ib]].id_str))
    });
    let sorted: Vec<usize> = order.into_iter().map(|i| filtered[i]).collect();
    filtered.copy_from_slice(&sorted);
}

fn sort_by_str_keys(
    filtered: &mut [usize],
    keys: &[Option<String>],
    entries: &[LiveEntry],
    ascending: bool,
) {
    let mut order: Vec<usize> = (0..filtered.len()).collect();
    order.sort_unstable_by(|&ia, &ib| {
        cmp_opt_str_nocase(keys[ia].as_deref(), keys[ib].as_deref(), ascending)
            .then_with(|| entries[filtered[ia]].id_str.cmp(&entries[filtered[ib]].id_str))
    });
    let sorted: Vec<usize> = order.into_iter().map(|i| filtered[i]).collect();
    filtered.copy_from_slice(&sorted);
}

fn compute_params_sort_key(
    e: &LiveEntry,
    pending: &[HttpHistoryPending],
) -> Result<String> {
    if let Some(req) = &e.req_sort_head
        && (req.params_known.is_some() || req.has_params.is_some() || req.params_error.is_some())
    {
        let known = req.params_known.unwrap_or(req.has_params.is_some());
        ensure!(req.params_error.is_none() || !known, "HTTP 参数分析状态与诊断冲突");
        ensure!(!known || req.has_params.is_some(), "HTTP 参数分析缺少已知结果");
        return Ok(if !known {
            "?".into()
        } else if req.has_params.unwrap_or(false) {
            "✓".into()
        } else {
            String::new()
        });
    }
    if e.req_sort_head.is_none()
        && let Some(p_idx) = e.pending_idx
        && let Some(first_req) = &pending[p_idx].first_request
    {
        return Ok(match crate::store::messages::history_has_parameters(first_req) {
            Ok(true) => "✓".into(),
            Ok(false) => String::new(),
            Err(_) => "?".into(),
        });
    }
    if let Some(text) = &e.meta_params_text {
        return Ok(text.clone());
    }
    Ok(match filters::url_has_parameters(&e.orig_url, &CancellationToken::new()) {
        Ok(true) => "✓".into(),
        Ok(false) | Err(_) => "?".into(),
    })
}

fn compute_mime_sort_key(e: &LiveEntry, pending: &[HttpHistoryPending]) -> Option<String> {
    let mime = if let Some(resp) = &e.resp_sort_head {
        resp.mime_type
            .clone()
            .filter(|m| !m.is_empty())
            .or_else(|| e.meta_mime.clone())
            .unwrap_or_else(|| {
                crate::http::infer_history_display_mime_type(&resp.headers, &[]).to_owned()
            })
    } else if let Some(m) = &e.meta_mime {
        m.clone()
    } else if let Some(p_idx) = e.pending_idx
        && let Some(resp) = pending[p_idx]
            .first_response
            .as_ref()
            .or(pending[p_idx].response.as_ref())
    {
        crate::store::messages::response_history_values(resp, &pending[p_idx].first_request_method).0
    } else {
        String::new()
    };
    (!mime.is_empty()).then_some(mime)
}

fn compute_title_sort_key(
    e: &LiveEntry,
    pending: &[HttpHistoryPending],
) -> Result<Option<String>> {
    let (title, title_error) = if let Some(resp) = &e.resp_sort_head {
        let mime = resp
            .mime_type
            .clone()
            .filter(|m| !m.is_empty())
            .or_else(|| e.meta_mime.clone())
            .unwrap_or_else(|| {
                crate::http::infer_history_display_mime_type(&resp.headers, &[]).to_owned()
            });
        if resp.title_error.is_some() {
            ensure!(
                resp.title.as_ref().is_none_or(String::is_empty),
                "HTTP 标题分析状态与诊断冲突"
            );
            (String::new(), resp.title_error.clone())
        } else if let Some(t) = &resp.title {
            (t.clone(), None)
        } else if let Some(t) = &e.meta_title {
            (t.clone(), e.meta_title_error.clone())
        } else {
            (
                String::new(),
                (mime == "html").then(|| "HTTP 原始响应未保存标题分析结果".into()),
            )
        }
    } else if let Some(t) = &e.meta_title {
        (t.clone(), e.meta_title_error.clone())
    } else if let Some(p_idx) = e.pending_idx
        && let Some(resp) = pending[p_idx]
            .first_response
            .as_ref()
            .or(pending[p_idx].response.as_ref())
    {
        let (_, title_res) =
            crate::store::messages::response_history_values(resp, &pending[p_idx].first_request_method);
        analysis_text(title_res)
    } else {
        (String::new(), None)
    };
    let cell = if !title.is_empty() || title_error.is_none() {
        title
    } else {
        "标题读取失败".into()
    };
    Ok((!cell.is_empty()).then_some(cell))
}

fn compute_cookies_sort_key(e: &LiveEntry, pending: &[HttpHistoryPending]) -> Option<String> {
    if e.req_sort_head.is_none() && e.resp_sort_head.is_none() {
        if let Some(p_idx) = e.pending_idx
            && let Some(first_req) = &pending[p_idx].first_request
        {
            let first_resp = pending[p_idx]
                .first_response
                .as_ref()
                .or(pending[p_idx].response.as_ref());
            let (cookies, err) = analysis_text(history_cookies(
                Some(&first_req.headers),
                first_resp.map(|r| r.headers.as_slice()),
            ));
            let cell = if !cookies.is_empty() || err.is_none() {
                cookies
            } else {
                "Cookie 解析失败".into()
            };
            if !cell.is_empty() {
                return Some(cell);
            }
        }
        if let Some(cookies) = &e.meta_cookies {
            let cell = if !cookies.is_empty() || e.meta_cookies_error.is_none() {
                cookies.clone()
            } else {
                "Cookie 解析失败".into()
            };
            return (!cell.is_empty()).then_some(cell);
        }
    }
    let (cookies, err) = analysis_text(history_cookies(
        e.req_sort_head.as_ref().map(|r| r.headers.as_slice()),
        e.resp_sort_head.as_ref().map(|r| r.headers.as_slice()),
    ));
    let cell = if !cookies.is_empty() || err.is_none() {
        cookies
    } else {
        "Cookie 解析失败".into()
    };
    (!cell.is_empty()).then_some(cell)
}
