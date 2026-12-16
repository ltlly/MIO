use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use anyhow::{Context, Result, ensure};
use rusqlite::{OptionalExtension, Transaction, params};

use super::archive::{ARCHIVE_SERVICE, active_ext_source, build_ext_history_row, table_exists};
use super::tree::{EntryFilters, SiteMapTree, SnapshotBuilder, parse_site_map_url};
use super::{
    MAX_PENDING_ENTRIES, MAX_SITE_MAP_SUMMARY_BYTES, SiteMapItem, SiteMapQuery, SiteMapSnapshot,
};

#[derive(Clone, Copy, PartialEq, Eq)]
struct SiteMapCacheKey {
    data_version: i64,
    schema_version: i64,
}

struct CachedSiteMapLiveFlow {
    summary: crate::FlowSummary,
    referer: Option<String>,
    redirect_target: Option<(Option<String>, String)>,
}

struct CachedSiteMapExtItem {
    item_id: crate::Uuid,
    method: String,
    target: String,
    origin: Option<String>,
    status: Option<u16>,
    raw_url: String,
}

pub(in crate::store) struct CachedSiteMapBase {
    key: SiteMapCacheKey,
    source_id: Option<crate::Uuid>,
    has_notes_table: bool,
    has_highlights_table: bool,
    explicit_rows: HashMap<crate::HistoryEntryId, (crate::Uuid, u64, crate::HistoryRow)>,
    explicit_entries: Vec<(crate::HistoryEntryId, crate::Uuid, u64)>,
    explicit_referers: HashMap<crate::HistoryEntryId, String>,
    explicit_redirect_sources: HashMap<String, String>,
    live_flows: BTreeMap<(Reverse<i64>, crate::FlowId), CachedSiteMapLiveFlow>,
    live_flow_started: HashMap<crate::FlowId, i64>,
    ext_items: Vec<CachedSiteMapExtItem>,
}

#[derive(serde::Deserialize)]
struct HeadHeadersOnly {
    #[serde(default)]
    headers: Vec<crate::Header>,
}

#[derive(serde::Deserialize)]
struct SiteMapDetailRequestHeadersOnly {
    url: String,
    #[serde(default)]
    headers: Vec<crate::Header>,
}

#[derive(serde::Deserialize)]
struct SiteMapDetailResponseHeadersOnly {
    status: u16,
    #[serde(default)]
    headers: Vec<crate::Header>,
}

#[derive(serde::Deserialize)]
struct SiteMapDetailRecordHeadersOnly {
    request: SiteMapDetailRequestHeadersOnly,
    #[serde(default)]
    response: Option<SiteMapDetailResponseHeadersOnly>,
}

#[derive(serde::Deserialize)]
struct SiteMapDetailHeadersOnly {
    row_id: crate::HistoryEntryId,
    record: SiteMapDetailRecordHeadersOnly,
}

fn bytes_may_contain_ascii_icase(haystack: &[u8], needle_lower: &[u8]) -> bool {
    // Only JSON unicode escapes (\uXXXX) can spell an ASCII header name like Referer/Location.
    if haystack.windows(2).any(|w| w == b"\\u" || w == b"\\U") {
        return true;
    }
    if needle_lower.is_empty() || needle_lower.len() > haystack.len() {
        return false;
    }
    let first = needle_lower[0];
    let last = haystack.len() - needle_lower.len();
    let mut i = 0;
    while i <= last {
        if haystack[i].to_ascii_lowercase() == first
            && haystack[i..i + needle_lower.len()]
                .iter()
                .zip(needle_lower.iter())
                .all(|(a, b)| a.to_ascii_lowercase() == *b)
        {
            return true;
        }
        i += 1;
    }
    false
}

fn bytes_may_contain_site_map_header_names(haystack: &[u8]) -> bool {
    let len = haystack.len();
    let mut i = 0;
    while i < len {
        match haystack[i] {
            b'\\' => {
                if i + 1 < len && matches!(haystack[i + 1], b'u' | b'U') {
                    return true;
                }
            }
            b'r' | b'R' => {
                if (i + 7 <= len && haystack[i..i + 7].eq_ignore_ascii_case(b"referer"))
                    || (i + 8 <= len && haystack[i..i + 8].eq_ignore_ascii_case(b"referrer"))
                {
                    return true;
                }
            }
            b'l' | b'L' => {
                if i + 8 <= len && haystack[i..i + 8].eq_ignore_ascii_case(b"location") {
                    return true;
                }
            }
            _ => {}
        }
        i += 1;
    }
    false
}

struct RawSiteMapFlow {
    flow_id: crate::FlowId,
    revision: u64,
    started_unix_ms: i64,
    url: String,
    method: String,
    col_status: Option<u16>,
    summary_bytes: Option<Vec<u8>>,
    has_req_head: bool,
    referer: Option<String>,
    location_headers: Option<Vec<crate::Header>>,
}

fn validate_pending(pending: &[crate::HttpHistoryPending]) -> Result<()> {
    ensure!(
        pending.len() <= MAX_PENDING_ENTRIES,
        "Site Map 待恢复摘要超过 512 条"
    );
    let mut ids = HashSet::new();
    for pending in pending {
        let summary = &pending.summary;
        ensure!(
            !summary.id.is_nil() && summary.revision > 0 && ids.insert(summary.id),
            "Site Map 待恢复摘要身份或 revision 无效"
        );
        ensure!(
            crate::http::token(summary.method.as_bytes())
                && !summary.url.is_empty()
                && summary.url.len() <= MAX_SITE_MAP_SUMMARY_BYTES,
            "Site Map 待恢复摘要方法或 URL 无效"
        );
        ensure!(
            summary
                .status
                .is_none_or(|status| (100..=999).contains(&status)),
            "Site Map 待恢复摘要状态码无效"
        );
    }
    Ok(())
}

fn live_order(started_unix_ms: i64, flow_id: crate::FlowId) -> (Reverse<i64>, crate::FlowId) {
    (Reverse(started_unix_ms), flow_id)
}

type ExplicitSiteMapData = (
    HashMap<crate::HistoryEntryId, (crate::Uuid, u64, crate::HistoryRow)>,
    Vec<(crate::HistoryEntryId, crate::Uuid, u64)>,
    HashMap<crate::HistoryEntryId, String>,
    HashMap<String, String>,
);

fn load_explicit_site_map_entries(
    transaction: &Transaction<'_>,
    has_notes_table: bool,
    has_highlights_table: bool,
) -> Result<ExplicitSiteMapData> {
    let mut explicit_rows =
        HashMap::<crate::HistoryEntryId, (crate::Uuid, u64, crate::HistoryRow)>::new();
    let mut explicit_referers = HashMap::<crate::HistoryEntryId, String>::new();
    let mut explicit_redirect_sources = HashMap::<String, String>::new();
    if table_exists(transaction, "site_map_entries")? {
        let mut stmt = transaction.prepare(
            "SELECT id,revision,CASE WHEN typeof(row)='blob' AND length(row)<=?1 THEN row END FROM main.site_map_entries ORDER BY id",
        )?;
        let mut rows = stmt.query([MAX_SITE_MAP_SUMMARY_BYTES as i64])?;
        while let Some(raw) = rows.next()? {
            let entry_id =
                crate::Uuid::parse_str(&raw.get::<_, String>(0)?).context("站点地图条目 ID 损坏")?;
            let revision =
                u64::try_from(raw.get::<_, i64>(1)?).context("站点地图条目 revision 损坏")?;
            let bytes: Vec<u8> = raw
                .get::<_, Option<Vec<u8>>>(2)?
                .context("站点地图条目摘要损坏或超限")?;
            let mut row: crate::HistoryRow =
                serde_json::from_slice(&bytes).context("站点地图条目摘要 JSON 损坏")?;
            match &mut row {
                crate::HistoryRow::ExtProxy(archive) => {
                    if let crate::HistoryRow::ExtProxy(fresh) = build_ext_history_row(
                        transaction,
                        archive.item.source_id,
                        archive.item.id,
                        has_notes_table,
                        has_highlights_table,
                    )? {
                        archive.notes_revision = fresh.notes_revision;
                        archive.notes_preview = fresh.notes_preview;
                        archive.notes_error = fresh.notes_error;
                        archive.highlight = fresh.highlight;
                        archive.highlight_error = fresh.highlight_error;
                    }
                }
                crate::HistoryRow::Live(summary) => {
                    ensure!(
                        !summary.id.is_nil()
                            && summary.revision > 0
                            && !summary.url.is_empty()
                            && crate::http::token(summary.method.as_bytes()),
                        "站点地图实时摘要损坏"
                    );
                }
            }
            ensure!(
                explicit_rows.insert(row.id(), (entry_id, revision, row)).is_none(),
                "站点地图显式条目重复"
            );
        }
        let mut d_stmt = transaction.prepare(
            "SELECT CASE WHEN typeof(detail)='blob' AND length(detail)<=?1 THEN detail END FROM main.site_map_entries ORDER BY id",
        )?;
        let mut d_rows = d_stmt.query([super::MAX_ENTRY_BYTES as i64])?;
        while let Some(d_raw) = d_rows.next()? {
            let rusqlite::types::ValueRef::Blob(d_bytes) = d_raw.get_ref(0)? else {
                continue;
            };
            if !bytes_may_contain_site_map_header_names(d_bytes) {
                continue;
            }
            if let Ok(detail) = serde_json::from_slice::<SiteMapDetailHeadersOnly>(d_bytes) {
                if let Some(ref_url) = SiteMapItem::extract_referer_from_headers(
                    &detail.record.request.url,
                    &detail.record.request.headers,
                ) {
                    explicit_referers.insert(detail.row_id, ref_url);
                }
                if let Some(resp) = &detail.record.response
                    && let Some(loc_url) = SiteMapItem::extract_redirect_location_from_headers(
                        &detail.record.request.url,
                        Some(resp.status),
                        &resp.headers,
                    )
                {
                    if let Some(parsed_loc) = parse_site_map_url(&loc_url) {
                        explicit_redirect_sources
                            .entry(parsed_loc.full_key)
                            .or_insert_with(|| detail.record.request.url.clone());
                    }
                    explicit_redirect_sources
                        .entry(loc_url)
                        .or_insert_with(|| detail.record.request.url.clone());
                }
            }
        }
    }
    let mut explicit_entries: Vec<(crate::HistoryEntryId, crate::Uuid, u64)> = explicit_rows
        .iter()
        .map(|(&id, &(entry_id, revision, _))| (id, entry_id, revision))
        .collect();
    explicit_entries.sort_by_key(|(_, entry_id, _)| *entry_id);
    Ok((
        explicit_rows,
        explicit_entries,
        explicit_referers,
        explicit_redirect_sources,
    ))
}

fn apply_message_head_row(
    entry: &mut RawSiteMapFlow,
    side: i64,
    head_is_blob: bool,
    head_len: i64,
    head_value: rusqlite::types::ValueRef<'_>,
    max_head: i64,
) {
    if !head_is_blob || head_len > max_head {
        return;
    }
    match side {
        0 | 2 => {
            entry.has_req_head = true;
            if let rusqlite::types::ValueRef::Blob(bytes) = head_value {
                if bytes_may_contain_ascii_icase(bytes, b"referer")
                    || bytes_may_contain_ascii_icase(bytes, b"referrer")
                {
                    if let Ok(parsed) = serde_json::from_slice::<HeadHeadersOnly>(bytes) {
                        entry.referer =
                            SiteMapItem::extract_referer_from_headers(&entry.url, &parsed.headers);
                    }
                } else if side == 2
                    && entry.referer.is_some()
                    && serde_json::from_slice::<HeadHeadersOnly>(bytes).is_ok()
                {
                    entry.referer = None;
                }
            }
        }
        1 | 3 => {
            if entry.col_status.is_none_or(|code| (300..=399).contains(&code))
                && let rusqlite::types::ValueRef::Blob(bytes) = head_value
            {
                if bytes_may_contain_ascii_icase(bytes, b"location") {
                    if let Ok(parsed) = serde_json::from_slice::<HeadHeadersOnly>(bytes) {
                        entry.location_headers = Some(parsed.headers);
                    }
                } else if side == 3
                    && entry.location_headers.is_some()
                    && serde_json::from_slice::<HeadHeadersOnly>(bytes).is_ok()
                {
                    entry.location_headers = None;
                }
            }
        }
        _ => {}
    }
}

fn parse_raw_flow_summary(item: &RawSiteMapFlow) -> Result<crate::FlowSummary> {
    let bytes = item
        .summary_bytes
        .as_deref()
        .context("HTTP 流量摘要损坏或超过 1 MiB；未省略可筛选流量")?;
    let summary: crate::FlowSummary =
        serde_json::from_slice(bytes).context("HTTP 流量摘要 JSON 损坏")?;
    ensure!(
        summary.id == item.flow_id
            && summary.revision == item.revision
            && summary.started_unix_ms == item.started_unix_ms
            && summary.url == item.url
            && summary.method == item.method
            && !summary.url.is_empty()
            && crate::http::token(summary.method.as_bytes()),
        "HTTP 流量摘要与表列或归属不一致"
    );
    Ok(summary)
}

fn build_live_redirect_target(
    summary: &crate::FlowSummary,
    location_headers: Option<&[crate::Header]>,
) -> Option<(Option<String>, String)> {
    if summary.status.is_some_and(|code| (300..=399).contains(&code))
        && let Some(headers) = location_headers
        && let Some(loc) = SiteMapItem::extract_redirect_location_from_headers(
            &summary.url,
            summary.status,
            headers,
        )
    {
        let parsed_key = parse_site_map_url(&loc).map(|p| p.full_key);
        Some((parsed_key, loc))
    } else {
        None
    }
}

fn is_shadowed_by_explicit(
    explicit_rows: &HashMap<crate::HistoryEntryId, (crate::Uuid, u64, crate::HistoryRow)>,
    flow_id: crate::FlowId,
    started_unix_ms: i64,
) -> bool {
    matches!(
        explicit_rows.get(&crate::HistoryEntryId::Live(flow_id)),
        Some((_, _, crate::HistoryRow::Live(explicit)))
            if live_order(explicit.started_unix_ms, explicit.id)
                <= live_order(started_unix_ms, flow_id)
    )
}

fn apply_site_map_deltas(
    transaction: &Transaction<'_>,
    base: &mut CachedSiteMapBase,
    mut dirty_flows: HashSet<crate::FlowId>,
    explicit_dirty: bool,
) -> Result<()> {
    if explicit_dirty {
        let (new_rows, new_entries, new_referers, new_redirect_sources) =
            load_explicit_site_map_entries(
                transaction,
                base.has_notes_table,
                base.has_highlights_table,
            )?;
        for (entry_id, (_, _, old_row)) in &base.explicit_rows {
            if let crate::HistoryRow::Live(old_summary) = old_row {
                let unshadowed = match new_rows.get(entry_id) {
                    Some((_, _, crate::HistoryRow::Live(new_summary))) => {
                        live_order(new_summary.started_unix_ms, new_summary.id)
                            > live_order(old_summary.started_unix_ms, old_summary.id)
                    }
                    _ => true,
                };
                if unshadowed {
                    dirty_flows.insert(old_summary.id);
                }
            }
        }
        for (_, (_, _, new_row)) in &new_rows {
            if let crate::HistoryRow::Live(explicit) = new_row
                && let Some(&live_started) = base.live_flow_started.get(&explicit.id)
                && live_order(explicit.started_unix_ms, explicit.id)
                    <= live_order(live_started, explicit.id)
            {
                base.live_flow_started.remove(&explicit.id);
                base.live_flows
                    .remove(&live_order(live_started, explicit.id));
            }
        }
        base.explicit_rows = new_rows;
        base.explicit_entries = new_entries;
        base.explicit_referers = new_referers;
        base.explicit_redirect_sources = new_redirect_sources;
    }

    if !dirty_flows.is_empty() {
        let max_summary = MAX_SITE_MAP_SUMMARY_BYTES as i64;
        let max_head = crate::store::MAX_MESSAGE_HEAD_BYTES as i64;
        let mut flow_stmt = transaction.prepare(
            "SELECT revision,started,url,method,status,
                CASE WHEN typeof(summary)='blob' AND length(summary)<=?2 THEN summary END
             FROM flows WHERE id=?1",
        )?;
        let mut msg_stmt = transaction.prepare(
            "SELECT side, typeof(head), length(head),
                CASE WHEN typeof(head)='blob' AND length(head)<=?2 THEN head END
             FROM messages WHERE flow=?1 ORDER BY side",
        )?;
        for flow_id in dirty_flows {
            if let Some(old_started) = base.live_flow_started.remove(&flow_id) {
                base.live_flows.remove(&live_order(old_started, flow_id));
            }
            let flow_key = flow_id.to_string();
            let raw_flow = flow_stmt
                .query_row(params![&flow_key, max_summary], |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, Option<u16>>(4)?,
                        row.get::<_, Option<Vec<u8>>>(5)?,
                    ))
                })
                .optional()?;
            let Some((raw_rev, started_unix_ms, url, method, col_status, summary_bytes)) = raw_flow
            else {
                continue;
            };
            let revision = u64::try_from(raw_rev).context("流量 revision 溢出")?;
            if is_shadowed_by_explicit(&base.explicit_rows, flow_id, started_unix_ms) {
                continue;
            }
            let mut item = RawSiteMapFlow {
                flow_id,
                revision,
                started_unix_ms,
                url,
                method,
                col_status,
                summary_bytes,
                has_req_head: false,
                referer: None,
                location_headers: None,
            };
            {
                let mut msg_rows = msg_stmt.query(params![&flow_key, max_head])?;
                while let Some(row) = msg_rows.next()? {
                    let side: i64 = row.get(0)?;
                    let head_is_blob = row.get_ref(1)?.as_str().ok() == Some("blob");
                    let head_len: i64 = row.get(2).unwrap_or(i64::MAX);
                    apply_message_head_row(
                        &mut item,
                        side,
                        head_is_blob,
                        head_len,
                        row.get_ref(3)?,
                        max_head,
                    );
                }
            }
            if !item.has_req_head {
                continue;
            }
            let summary = parse_raw_flow_summary(&item)?;
            let redirect_target =
                build_live_redirect_target(&summary, item.location_headers.as_deref());
            let order_key = live_order(summary.started_unix_ms, summary.id);
            base.live_flow_started
                .insert(summary.id, summary.started_unix_ms);
            base.live_flows.insert(
                order_key,
                CachedSiteMapLiveFlow {
                    summary,
                    referer: item.referer,
                    redirect_target,
                },
            );
        }
    }
    Ok(())
}

fn load_site_map_base(
    transaction: &Transaction<'_>,
    key: SiteMapCacheKey,
    skip_pending_ids: Option<&HashSet<crate::FlowId>>,
) -> Result<CachedSiteMapBase> {
    let source_info = active_ext_source(transaction)?;
    let has_notes_table = table_exists(transaction, "ext_http_notes")?;
    let has_highlights_table = table_exists(transaction, "ext_http_highlights")?;
    let (explicit_rows, explicit_entries, explicit_referers, explicit_redirect_sources) =
        load_explicit_site_map_entries(transaction, has_notes_table, has_highlights_table)?;

    let mut raw_flows: Vec<RawSiteMapFlow> = Vec::new();
    let mut id_to_idx: HashMap<String, usize> = HashMap::new();
    {
        let mut statement = transaction.prepare(
            "SELECT id,revision,started,url,method,status,
                CASE WHEN typeof(summary)='blob' AND length(summary)<=?1 THEN summary END
             FROM flows
             ORDER BY started DESC, id ASC",
        )?;
        let mut rows = statement.query([MAX_SITE_MAP_SUMMARY_BYTES as i64])?;
        while let Some(row) = rows.next()? {
            let raw_id: String = row.get(0)?;
            let flow_id = crate::Uuid::parse_str(&raw_id).context("流量 ID 损坏")?;
            let revision = u64::try_from(row.get::<_, i64>(1)?).context("流量 revision 溢出")?;
            let started_unix_ms: i64 = row.get(2)?;
            let url: String = row.get(3)?;
            let method: String = row.get(4)?;
            let col_status: Option<u16> = row.get(5)?;
            let summary_bytes: Option<Vec<u8>> = row.get(6)?;
            let idx = raw_flows.len();
            id_to_idx.insert(raw_id, idx);
            raw_flows.push(RawSiteMapFlow {
                flow_id,
                revision,
                started_unix_ms,
                url,
                method,
                col_status,
                summary_bytes,
                has_req_head: false,
                referer: None,
                location_headers: None,
            });
        }
    }
    if !raw_flows.is_empty() {
        let max_head = crate::store::MAX_MESSAGE_HEAD_BYTES as i64;
        let mut msg_stmt = transaction.prepare(
            "SELECT flow, side, typeof(head), length(head),
                CASE WHEN typeof(head)='blob' AND length(head)<=?1 THEN head END
             FROM messages ORDER BY flow, side",
        )?;
        let mut msg_rows = msg_stmt.query([max_head])?;
        let mut cur_flow = String::new();
        let mut cur_idx: Option<usize> = None;
        while let Some(row) = msg_rows.next()? {
            let flow = row.get_ref(0)?.as_str()?;
            if flow != cur_flow {
                cur_flow.clear();
                cur_flow.push_str(flow);
                cur_idx = id_to_idx.get(flow).copied();
            }
            let Some(idx) = cur_idx else {
                continue;
            };
            let side: i64 = row.get(1)?;
            let head_is_blob = row.get_ref(2)?.as_str().ok() == Some("blob");
            let head_len: i64 = row.get(3).unwrap_or(i64::MAX);
            apply_message_head_row(
                &mut raw_flows[idx],
                side,
                head_is_blob,
                head_len,
                row.get_ref(4)?,
                max_head,
            );
        }
    }
    drop(id_to_idx);

    let mut valid_indices: Vec<usize> = Vec::with_capacity(raw_flows.len());
    for (idx, item) in raw_flows.iter().enumerate() {
        if !item.has_req_head {
            continue;
        }
        if skip_pending_ids.is_some_and(|ids| ids.contains(&item.flow_id)) {
            continue;
        }
        if is_shadowed_by_explicit(&explicit_rows, item.flow_id, item.started_unix_ms) {
            continue;
        }
        valid_indices.push(idx);
    }
    let workers = std::thread::available_parallelism()
        .map(|n| n.get().clamp(1, 8))
        .unwrap_or(1);
    let parsed_summaries: Vec<Result<crate::FlowSummary>> =
        if workers > 1 && valid_indices.len() >= 512 {
            let chunk_size = valid_indices.len().div_ceil(workers);
            let raw_ref = &raw_flows;
            std::thread::scope(|scope| {
                let handles: Vec<_> = valid_indices
                    .chunks(chunk_size)
                    .map(|chunk| {
                        scope.spawn(move || {
                            let mut out = Vec::with_capacity(chunk.len());
                            for &idx in chunk {
                                out.push(parse_raw_flow_summary(&raw_ref[idx]));
                            }
                            out
                        })
                    })
                    .collect();
                let mut merged = Vec::with_capacity(valid_indices.len());
                for handle in handles {
                    merged.extend(handle.join().expect("site map summary worker panicked"));
                }
                merged
            })
        } else {
            valid_indices
                .iter()
                .map(|&idx| parse_raw_flow_summary(&raw_flows[idx]))
                .collect()
        };
    let mut live_flows = BTreeMap::new();
    let mut live_flow_started = HashMap::with_capacity(valid_indices.len());
    for (&idx, summary_res) in valid_indices.iter().zip(parsed_summaries) {
        let item = &raw_flows[idx];
        let summary = summary_res?;
        let redirect_target =
            build_live_redirect_target(&summary, item.location_headers.as_deref());
        let order_key = live_order(summary.started_unix_ms, summary.id);
        live_flow_started.insert(summary.id, summary.started_unix_ms);
        live_flows.insert(
            order_key,
            CachedSiteMapLiveFlow {
                summary,
                referer: item.referer.clone(),
                redirect_target,
            },
        );
    }

    let mut ext_items = Vec::new();
    let source_id = source_info.as_ref().map(|(id, _)| *id);
    if let Some((source_id, expected_context)) = source_info {
        let sql = r#"WITH addresses AS (
                SELECT i.id,i.collection,i.item_index,
                    CASE WHEN i.state='mapped' AND typeof(i.metadata)='blob' AND length(i.metadata)<=?3
                        AND json_valid(CAST(i.metadata AS TEXT))
                        AND json_extract(CAST(i.metadata AS TEXT),'$.context')=?4
                        AND json_extract(CAST(i.metadata AS TEXT),'$.record.mapping.state')='value'
                        AND json_extract(CAST(i.metadata AS TEXT),'$.record.object.object_type')=1
                        AND json_extract(CAST(i.metadata AS TEXT),'$.record.object.subtype')=0
                        AND json_type(CAST(i.metadata AS TEXT),'$.record.object.address')='integer'
                        AND json_extract(CAST(i.metadata AS TEXT),'$.record.object.address')>=0
                    THEN json_extract(CAST(i.metadata AS TEXT),'$.record.object.address') END AS address,
                    CASE WHEN typeof(i.metadata)='blob' AND length(i.metadata)<=?3
                        AND json_valid(CAST(i.metadata AS TEXT))
                    THEN CAST(i.metadata AS TEXT) END AS metadata_text
                FROM ext_items i WHERE i.source=?1 AND i.collection IN ('root.f1.f0','root.f1.f1')
            ), ranked AS (
                SELECT id,collection,item_index,address,metadata_text,
                    row_number() OVER (PARTITION BY address,collection ORDER BY item_index,id) AS alias_rank
                FROM addresses WHERE address IS NOT NULL
            ), canonical AS (
                SELECT r.id,r.collection,r.item_index,r.metadata_text FROM ranked r
                WHERE r.collection='root.f1.f0' OR NOT EXISTS (
                    SELECT 1 FROM ranked first WHERE first.collection='root.f1.f0'
                        AND first.address=r.address AND first.alias_rank=r.alias_rank
                )
            )
            SELECT c.id,
                coalesce(json_extract(CAST(req.summary AS TEXT),'$.method'),''),
                coalesce(json_extract(CAST(req.summary AS TEXT),'$.request_target'),''),
                CASE WHEN json_extract(c.metadata_text,'{SERVICE}.host.observation.state')='value'
                    AND json_extract(c.metadata_text,'{SERVICE}.host.observation.value.mapping.state')='value'
                    AND json_extract(c.metadata_text,'{SERVICE}.port.observation.state')='value'
                    AND json_extract(c.metadata_text,'{SERVICE}.tls.observation.state')='value'
                THEN (CASE json_extract(c.metadata_text,'{SERVICE}.tls.observation.value') WHEN 1 THEN 'https://' ELSE 'http://' END)
                    || (CASE WHEN instr(json_extract(c.metadata_text,'{SERVICE}.host.observation.value.mapping.value'),':')>0
                        THEN '[' || json_extract(c.metadata_text,'{SERVICE}.host.observation.value.mapping.value') || ']'
                        ELSE json_extract(c.metadata_text,'{SERVICE}.host.observation.value.mapping.value') END)
                    || ':' || json_extract(c.metadata_text,'{SERVICE}.port.observation.value') END,
                CASE WHEN resp.id IS NOT NULL AND typeof(resp.summary)='blob' AND length(resp.summary)<=?2
                    AND json_valid(CAST(resp.summary AS TEXT))
                THEN json_extract(CAST(resp.summary AS TEXT),'$.status') END
            FROM canonical c
            JOIN ext_messages req ON req.item=c.id AND req.field_id=15
                AND typeof(req.summary)='blob' AND length(req.summary)<=?2
                AND json_valid(CAST(req.summary AS TEXT))
            LEFT JOIN ext_messages resp ON resp.item=c.id AND resp.field_id=18
            ORDER BY c.item_index DESC,c.collection ASC,c.id ASC"#
            .replace("{SERVICE}", ARCHIVE_SERVICE);
        let mut statement = transaction.prepare(&sql)?;
        let mut rows = statement.query(params![
            source_id.to_string(),
            MAX_SITE_MAP_SUMMARY_BYTES as i64,
            256 * 1024,
            expected_context,
        ])?;
        while let Some(row) = rows.next()? {
            let raw_item_id: String = row.get(0)?;
            let item_id =
                crate::Uuid::parse_str(&raw_item_id).context("外部归档 HTTP 条目 ID 损坏")?;
            let method: String = row.get(1)?;
            let target: String = row.get(2)?;
            let origin: Option<String> = row.get(3)?;
            let status: Option<u16> = row.get(4)?;
            let raw_url = if target.starts_with('/') {
                origin.as_ref().map(|origin| format!("{origin}{target}"))
            } else if target == "*" || (!target.contains("://") && !target.is_empty()) {
                origin.clone()
            } else if target
                .as_bytes()
                .get(..7)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"http://"))
                || target
                    .as_bytes()
                    .get(..8)
                    .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"https://"))
            {
                Some(target.clone())
            } else {
                None
            };
            let Some(raw_url) = raw_url else {
                continue;
            };
            ext_items.push(CachedSiteMapExtItem {
                item_id,
                method,
                target,
                origin,
                status,
                raw_url,
            });
        }
    }

    Ok(CachedSiteMapBase {
        key,
        source_id,
        has_notes_table,
        has_highlights_table,
        explicit_rows,
        explicit_entries,
        explicit_referers,
        explicit_redirect_sources,
        live_flows,
        live_flow_started,
        ext_items,
    })
}

fn refresh_explicit_ext_row_annotations(
    transaction: &Transaction<'_>,
    explicit: &crate::ExtHistoryRow,
    has_notes_table: bool,
    has_highlights_table: bool,
) -> Result<crate::HistoryRow> {
    let mut updated = explicit.clone();
    if (has_notes_table || has_highlights_table)
        && let crate::HistoryRow::ExtProxy(fresh) = build_ext_history_row(
            transaction,
            updated.item.source_id,
            updated.item.id,
            has_notes_table,
            has_highlights_table,
        )?
    {
        updated.notes_revision = fresh.notes_revision;
        updated.notes_preview = fresh.notes_preview;
        updated.notes_error = fresh.notes_error;
        updated.highlight = fresh.highlight;
        updated.highlight_error = fresh.highlight_error;
    }
    Ok(crate::HistoryRow::ExtProxy(Box::new(updated)))
}

fn build_snapshot_from_base<'a>(
    transaction: &Transaction<'_>,
    base: &'a CachedSiteMapBase,
    scope: &crate::TargetScope,
    query: &SiteMapQuery,
    pending: &'a [crate::HttpHistoryPending],
) -> Result<SiteMapSnapshot> {
    let filters = EntryFilters::new(scope, &query.filter);
    let selected_key = query.selected_raw().map(|key| {
        parse_site_map_url(key).map_or_else(|| key.to_owned(), |parsed| parsed.full_key)
    });
    let page_end = query
        .offset
        .checked_add(query.limit)
        .context("Site Map 分页范围溢出")?;
    let mut builder = SnapshotBuilder {
        filters,
        selected_key: selected_key.as_deref(),
        offset: query.offset,
        page_end,
        tree: SiteMapTree::default(),
        total_items: 0,
        page_rows: Vec::with_capacity(query.limit),
    };
    let mut pending_rows: Vec<&'a crate::FlowSummary> = pending.iter().map(|p| &p.summary).collect();
    pending_rows.sort_by_key(|summary| live_order(summary.started_unix_ms, summary.id));
    let pending_ids: HashSet<crate::FlowId> =
        pending_rows.iter().map(|summary| summary.id).collect();
    let mut emitted = HashSet::<crate::HistoryEntryId>::with_capacity(
        base.live_flows.len() + pending_rows.len() + base.explicit_rows.len(),
    );
    let mut explicit_live: Vec<&'a crate::FlowSummary> = base
        .explicit_rows
        .values()
        .filter_map(|(_, _, row)| match row {
            crate::HistoryRow::Live(summary) if !pending_ids.contains(&summary.id) => Some(summary),
            _ => None,
        })
        .collect();
    explicit_live.sort_by_key(|l| live_order(l.started_unix_ms, l.id));
    let mut explicit_index = 0usize;
    let mut pending_index = 0usize;
    let mut live_referers: HashMap<crate::HistoryEntryId, &'a str> = HashMap::new();
    let mut live_redirect_sources: HashMap<&'a str, &'a str> = HashMap::new();
    let mut ordered_urls: Vec<(crate::HistoryEntryId, &'a str)> = Vec::with_capacity(
        base.live_flows.len() + pending_rows.len() + explicit_live.len(),
    );
    let mut flush_pending =
        |builder: &mut SnapshotBuilder<'_>,
         emitted: &mut HashSet<crate::HistoryEntryId>,
         ordered_urls: &mut Vec<(crate::HistoryEntryId, &'a str)>,
         order: (Reverse<i64>, crate::FlowId)| {
            while pending_index < pending_rows.len() {
                let pending_summary = pending_rows[pending_index];
                let summary = base
                    .explicit_rows
                    .get(&crate::HistoryEntryId::Live(pending_summary.id))
                    .and_then(|(_, _, row)| row.live())
                    .unwrap_or(pending_summary);
                if live_order(summary.started_unix_ms, summary.id) > order {
                    break;
                }
                emitted.insert(crate::HistoryEntryId::Live(summary.id));
                ordered_urls.push((crate::HistoryEntryId::Live(summary.id), summary.url.as_str()));
                builder.push_live(summary);
                pending_index += 1;
            }
            while explicit_index < explicit_live.len() {
                let summary = explicit_live[explicit_index];
                if live_order(summary.started_unix_ms, summary.id) > order {
                    break;
                }
                explicit_index += 1;
                if emitted.insert(crate::HistoryEntryId::Live(summary.id)) {
                    ordered_urls.push((
                        crate::HistoryEntryId::Live(summary.id),
                        summary.url.as_str(),
                    ));
                    builder.push_live(summary);
                }
            }
        };

    for flow in base.live_flows.values() {
        let summary = &flow.summary;
        flush_pending(
            &mut builder,
            &mut emitted,
            &mut ordered_urls,
            live_order(summary.started_unix_ms, summary.id),
        );
        let live_id = crate::HistoryEntryId::Live(summary.id);
        if pending_ids.contains(&summary.id) || !emitted.insert(live_id) {
            continue;
        }
        builder.push_live(summary);
        if let Some(r) = flow.referer.as_deref()
            && !base.explicit_referers.contains_key(&live_id)
        {
            live_referers.entry(live_id).or_insert(r);
        }
        if let Some((parsed_loc_key, loc)) = &flow.redirect_target {
            if let Some(full_key) = parsed_loc_key.as_deref()
                && !base.explicit_redirect_sources.contains_key(full_key)
            {
                live_redirect_sources
                    .entry(full_key)
                    .or_insert(summary.url.as_str());
            }
            if !base.explicit_redirect_sources.contains_key(loc.as_str()) {
                live_redirect_sources
                    .entry(loc.as_str())
                    .or_insert(summary.url.as_str());
            }
        }
        ordered_urls.push((live_id, summary.url.as_str()));
    }
    for &pending_summary in &pending_rows[pending_index..] {
        let summary = base
            .explicit_rows
            .get(&crate::HistoryEntryId::Live(pending_summary.id))
            .and_then(|(_, _, row)| row.live())
            .unwrap_or(pending_summary);
        if emitted.insert(crate::HistoryEntryId::Live(summary.id)) {
            ordered_urls.push((crate::HistoryEntryId::Live(summary.id), summary.url.as_str()));
            builder.push_live(summary);
        }
    }
    for &summary in &explicit_live[explicit_index..] {
        if emitted.insert(crate::HistoryEntryId::Live(summary.id)) {
            ordered_urls.push((crate::HistoryEntryId::Live(summary.id), summary.url.as_str()));
            builder.push_live(summary);
        }
    }

    if let Some(source_id) = base.source_id {
        for item in &base.ext_items {
            let entry_id = crate::HistoryEntryId::External {
                source_id,
                item_id: item.item_id,
            };
            emitted.insert(entry_id);
            if let Some((_, _, crate::HistoryRow::ExtProxy(explicit))) =
                base.explicit_rows.get(&entry_id)
            {
                let req = explicit.edited_request.as_ref().or(explicit.request.as_ref());
                let resp = explicit
                    .edited_response
                    .as_ref()
                    .or(explicit.response.as_ref());
                let method = req.and_then(|r| r.method.as_deref()).unwrap_or(&item.method);
                let target = req
                    .and_then(|r| r.request_target.as_deref())
                    .unwrap_or(&item.target);
                let url = if target.starts_with('/') {
                    explicit
                        .origin
                        .as_ref()
                        .or(item.origin.as_ref())
                        .map(|o| format!("{o}{target}"))
                        .unwrap_or_else(|| item.raw_url.clone())
                } else {
                    target.to_owned()
                };
                builder.push_candidate(
                    &url,
                    method,
                    resp.and_then(|r| r.status).or(item.status),
                    || {
                        refresh_explicit_ext_row_annotations(
                            transaction,
                            explicit,
                            base.has_notes_table,
                            base.has_highlights_table,
                        )
                    },
                )?;
                continue;
            }
            builder.push_candidate(&item.raw_url, &item.method, item.status, || {
                build_ext_history_row(
                    transaction,
                    source_id,
                    item.item_id,
                    base.has_notes_table,
                    base.has_highlights_table,
                )
            })?;
        }
    }
    for (id, (_, _, row)) in &base.explicit_rows {
        if emitted.contains(id) {
            continue;
        }
        if let crate::HistoryRow::ExtProxy(archive) = row {
            let req = archive.edited_request.as_ref().or(archive.request.as_ref());
            let resp = archive
                .edited_response
                .as_ref()
                .or(archive.response.as_ref());
            let method = req.and_then(|r| r.method.as_deref()).unwrap_or_default();
            let target = req
                .and_then(|r| r.request_target.as_deref())
                .unwrap_or_default();
            let url = if target.starts_with('/') {
                archive
                    .origin
                    .as_ref()
                    .map(|o| format!("{o}{target}"))
                    .unwrap_or_default()
            } else {
                target.to_owned()
            };
            builder.push_candidate(&url, method, resp.and_then(|r| r.status), || {
                refresh_explicit_ext_row_annotations(
                    transaction,
                    archive,
                    base.has_notes_table,
                    base.has_highlights_table,
                )
            })?;
        }
    }

    let (nodes, truncated_nodes) = builder.tree.into_nodes(scope);
    let resolve_referer = |entry_id: crate::HistoryEntryId, url: &str| -> Option<&str> {
        base.explicit_referers
            .get(&entry_id)
            .map(String::as_str)
            .or_else(|| live_referers.get(&entry_id).copied())
            .or_else(|| {
                base.explicit_redirect_sources
                    .get(url)
                    .map(String::as_str)
                    .or_else(|| live_redirect_sources.get(url).copied())
            })
            .or_else(|| {
                parse_site_map_url(url).and_then(|parsed| {
                    base.explicit_redirect_sources
                        .get(&parsed.full_key)
                        .map(String::as_str)
                        .or_else(|| live_redirect_sources.get(parsed.full_key.as_str()).copied())
                })
            })
    };
    let site_map_items: Vec<SiteMapItem> = builder
        .page_rows
        .iter()
        .map(|row| {
            let full_ext_url;
            let url = match row {
                crate::HistoryRow::Live(s) => s.url.as_str(),
                crate::HistoryRow::ExtProxy(b) => {
                    let target = b
                        .edited_request
                        .as_ref()
                        .or(b.request.as_ref())
                        .and_then(|r| r.request_target.as_deref())
                        .unwrap_or("");
                    if target.starts_with('/')
                        && let Some(origin) = b.origin.as_deref()
                    {
                        full_ext_url = format!("{origin}{target}");
                        full_ext_url.as_str()
                    } else {
                        target
                    }
                }
            };
            let referer_url = resolve_referer(row.id(), url).map(str::to_owned);
            SiteMapItem {
                row: row.clone(),
                referer_url,
            }
        })
        .collect();
    let mut seen_edges = HashSet::<(Option<&str>, &str)>::with_capacity(ordered_urls.len());
    let mut crawl_edges = Vec::with_capacity(ordered_urls.len());
    for (entry_id, url) in ordered_urls {
        let referer_url = resolve_referer(entry_id, url);
        if seen_edges.insert((referer_url, url)) {
            crawl_edges.push((referer_url.map(str::to_owned), url.to_owned()));
        }
    }
    Ok(SiteMapSnapshot {
        nodes,
        truncated_nodes,
        items: builder.page_rows,
        site_map_items,
        crawl_edges,
        total_items: builder.total_items,
        offset: query.offset,
        explicit_entries: base.explicit_entries.clone(),
    })
}

enum CacheResolution {
    Hit(Arc<CachedSiteMapBase>),
    Incremental {
        base: Arc<CachedSiteMapBase>,
        dirty_flows: HashSet<crate::FlowId>,
        explicit_dirty: bool,
    },
    Miss,
}

impl<S: std::ops::Deref<Target = crate::store::ProjectStore>> crate::store::SiteMapRepo<S> {
    pub fn snapshot(
        &self,
        scope: &crate::TargetScope,
        query: &SiteMapQuery,
        pending: &[crate::HttpHistoryPending],
    ) -> Result<SiteMapSnapshot> {
        query.validate()?;
        validate_pending(pending)?;
        let transaction = self.0.connection.unchecked_transaction()?;
        let schema: i32 = transaction.pragma_query_value(None, "user_version", |row| row.get(0))?;
        ensure!(schema == crate::store::SCHEMA, "Site Map 项目版本已变化");
        crate::store::ensure_schema_validated_in_tx(&self.0.cache, &transaction)?;
        ensure!(
            crate::store::metadata::project_id(&transaction)? == self.0.id,
            "Site Map 项目 ID 已变化"
        );
        let dv: i64 = transaction.pragma_query_value(None, "data_version", |row| row.get(0))?;
        let sv: i64 = transaction.pragma_query_value(None, "schema_version", |row| row.get(0))?;
        let tc = crate::store::query_total_changes(&transaction)?;
        let cache_key = SiteMapCacheKey {
            data_version: dv,
            schema_version: sv,
        };
        let resolution = self.0.cache.lock().ok().map_or(CacheResolution::Miss, |mut g| {
            let key_matches = g.site_map_base.as_ref().is_some_and(|b| b.key == cache_key);
            if key_matches
                && g.site_map_deltas.accounted_tc == Some(tc)
                && !g.site_map_deltas.force_full_rebuild
            {
                if g.site_map_deltas.dirty_flows.is_empty() && !g.site_map_deltas.explicit_dirty {
                    CacheResolution::Hit(Arc::clone(g.site_map_base.as_ref().expect("checked")))
                } else {
                    let base = g.site_map_base.take().expect("checked");
                    let dirty_flows = std::mem::take(&mut g.site_map_deltas.dirty_flows);
                    let explicit_dirty =
                        std::mem::replace(&mut g.site_map_deltas.explicit_dirty, false);
                    g.site_map_deltas.accounted_tc = None;
                    CacheResolution::Incremental {
                        base,
                        dirty_flows,
                        explicit_dirty,
                    }
                }
            } else {
                CacheResolution::Miss
            }
        });
        let base = match resolution {
            CacheResolution::Hit(base) => base,
            CacheResolution::Incremental {
                base: base_arc,
                dirty_flows,
                explicit_dirty,
            } => match Arc::try_unwrap(base_arc) {
                Ok(mut owned) => {
                    apply_site_map_deltas(&transaction, &mut owned, dirty_flows, explicit_dirty)?;
                    let updated = Arc::new(owned);
                    if let Ok(mut g) = self.0.cache.lock() {
                        g.site_map_base = Some(Arc::clone(&updated));
                        g.site_map_deltas.accounted_tc = Some(tc);
                        g.site_map_deltas.dirty_flows.clear();
                        g.site_map_deltas.explicit_dirty = false;
                        g.site_map_deltas.force_full_rebuild = false;
                    }
                    updated
                }
                Err(_) => {
                    let loaded = Arc::new(load_site_map_base(&transaction, cache_key, None)?);
                    if let Ok(mut g) = self.0.cache.lock() {
                        g.site_map_base = Some(Arc::clone(&loaded));
                        g.site_map_deltas.accounted_tc = Some(tc);
                        g.site_map_deltas.dirty_flows.clear();
                        g.site_map_deltas.explicit_dirty = false;
                        g.site_map_deltas.force_full_rebuild = false;
                    }
                    loaded
                }
            },
            CacheResolution::Miss => {
                if pending.is_empty() {
                    let loaded = Arc::new(load_site_map_base(&transaction, cache_key, None)?);
                    if let Ok(mut g) = self.0.cache.lock() {
                        g.site_map_base = Some(Arc::clone(&loaded));
                        g.site_map_deltas.accounted_tc = Some(tc);
                        g.site_map_deltas.dirty_flows.clear();
                        g.site_map_deltas.explicit_dirty = false;
                        g.site_map_deltas.force_full_rebuild = false;
                    }
                    loaded
                } else {
                    let skip_ids: HashSet<crate::FlowId> =
                        pending.iter().map(|p| p.summary.id).collect();
                    Arc::new(load_site_map_base(&transaction, cache_key, Some(&skip_ids))?)
                }
            }
        };
        let snapshot = build_snapshot_from_base(&transaction, &base, scope, query, pending)?;
        transaction.commit()?;
        Ok(snapshot)
    }
}
