use std::{
    borrow::Cow,
    fmt,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use rusqlite::{OptionalExtension, Row, params, types::ValueRef};
use serde::{
    Deserialize, Deserializer,
    de::{self, MapAccess, Visitor},
};
use tokio_util::sync::CancellationToken;

use super::*;

const MAX_LOGGER_PAGE_LIMIT: usize = 200;
const MAX_LOGGER_PAGE_SUMMARY_BYTES: usize = 1024 * 1024;
const LOGGER_QUERY_BUDGET: Duration = Duration::from_secs(5);

impl<S: std::ops::Deref<Target = ProjectStore>> crate::store::FlowsRepo<S> {
    pub fn logger_history_page(
        &self,
        offset: usize,
        limit: usize,
        filter: &str,
        source: Option<&TrafficSource>,
        cancel: &CancellationToken,
    ) -> Result<(usize, Vec<FlowSummary>)> {
        ensure!(
            (1..=MAX_LOGGER_PAGE_LIMIT).contains(&limit),
            "Logger 分页大小必须为 1–200"
        );
        ensure!(filter.len() <= 4096, "Logger 筛选文本过长");
        if let Some(TrafficSource::Plugin(name)) = source {
            ensure!(name.len() <= 4096, "Logger 插件来源筛选过长");
        }
        let database_offset = i64::try_from(offset).context("Logger 分页偏移溢出")?;
        database_offset
            .checked_add(limit as i64)
            .context("Logger 分页范围溢出")?;
        check_logger_cancel(cancel, Instant::now() + LOGGER_QUERY_BUDGET)?;
        let deadline = Instant::now() + LOGGER_QUERY_BUDGET;
        let interrupt = cancel.clone();
        struct LoggerProgressGuard<'a>(&'a rusqlite::Connection);
        impl Drop for LoggerProgressGuard<'_> {
            fn drop(&mut self) {
                self.0.progress_handler(0, None::<fn() -> bool>);
            }
        }
        self.0.connection.progress_handler(
            1000,
            Some(move || interrupt.is_cancelled() || Instant::now() >= deadline),
        );
        let _progress_guard = LoggerProgressGuard(&self.0.connection);
        let result = (|| -> Result<(usize, Vec<FlowSummary>)> {
            let transaction = self.0.connection.unchecked_transaction()?;
            let dv: i64 =
                transaction.pragma_query_value(None, "data_version", |row| row.get(0))?;
            let sv: i64 =
                transaction.pragma_query_value(None, "schema_version", |row| row.get(0))?;
            let tc = crate::store::query_total_changes(&transaction)?;
            let validation_key = (dv, sv, tc);
            let already_validated = self
                .0
                .cache
                .lock()
                .ok()
                .is_some_and(|g| g.validated_logger_flows == Some(validation_key));
            let needle = filter.to_lowercase();
            let needle_is_ascii = needle.is_ascii();
            let mut query = if let Some(src) = source {
                let code = crate::store::messages::source_code(src);
                if !already_validated {
                    let mut other_stmt = transaction.prepare(
                        "SELECT id,revision,started,url,method,state,summary FROM flows WHERE source IS NOT ?1",
                    )?;
                    other_stmt.raw_bind_parameter(1, code)?;
                    let mut other_rows = other_stmt.raw_query();
                    while let Some(row) = other_rows.next()? {
                        check_logger_cancel(cancel, deadline)?;
                        let _ = read_logger_flow(row)?;
                    }
                }
                let mut stmt = transaction.prepare(
                    "SELECT id,revision,started,url,method,state,summary FROM flows WHERE source=?1 ORDER BY started DESC,id",
                )?;
                stmt.raw_bind_parameter(1, code)?;
                stmt
            } else {
                transaction.prepare(
                    "SELECT id,revision,started,url,method,state,summary FROM flows ORDER BY started DESC,id",
                )?
            };
            let mut rows = query.raw_query();
            let mut total = 0usize;
            let mut page = Vec::with_capacity(limit);
            let mut page_bytes = 0usize;
            let mut full = false;
            while let Some(row) = rows.next()? {
                check_logger_cancel(cancel, deadline)?;
                let (summary, bytes_len) = read_logger_flow(row)?;
                if !matches_logger_source(&summary.source, source)
                    || !matches_logger_filter(&summary, &needle, needle_is_ascii)
                {
                    continue;
                }
                let index = total;
                total = total.checked_add(1).context("Logger 条目计数溢出")?;
                if index >= offset && !full && page.len() < limit {
                    let entry_bytes = bytes_len.saturating_add(32);
                    if page_bytes.saturating_add(entry_bytes) > MAX_LOGGER_PAGE_SUMMARY_BYTES {
                        full = true;
                    } else {
                        page_bytes += entry_bytes;
                        page.push(summary);
                    }
                }
            }
            if !already_validated
                && let Ok(mut g) = self.0.cache.lock()
            {
                g.validated_logger_flows = Some(validation_key);
            }
            ensure!(
                !page.is_empty() || offset >= total,
                "Logger 分页未取得完整摘要；未省略后续条目"
            );
            check_logger_cancel(cancel, deadline)?;
            drop(rows);
            drop(query);
            transaction.commit()?;
            Ok((total, page))
        })();
        match result {
            Err(error)
                if cancel.is_cancelled()
                    || Instant::now() >= deadline
                    || matches!(
                        error.downcast_ref::<rusqlite::Error>(),
                        Some(rusqlite::Error::SqliteFailure(code, _))
                            if code.code == rusqlite::ErrorCode::OperationInterrupted
                    ) =>
            {
                check_logger_cancel(cancel, deadline)?;
                anyhow::bail!("Logger 历史查询已中断")
            }
            other => other,
        }
    }
}

impl crate::store::FlowsRepo<&mut ProjectStore> {
    pub fn delete_live_proxy_flows_with_audit_changed(
        &mut self,
        flow_ids: &[FlowId],
    ) -> Result<(Vec<FlowId>, bool)> {
        ensure!(
            !flow_ids.is_empty() && flow_ids.len() <= 500,
            "单次删除 HTTP 历史记录数量须在 1..=500 之间"
        );
        let mut unique_ids = Vec::with_capacity(flow_ids.len());
        let mut seen = std::collections::HashSet::with_capacity(flow_ids.len());
        for &flow_id in flow_ids {
            ensure!(!flow_id.is_nil(), "HTTP 历史记录 ID 不能为空");
            self.0.intruder().reject_session_flow_write(flow_id)?;
            if seen.insert(flow_id) {
                unique_ids.push(flow_id);
            }
        }
        let before_tc = crate::store::query_total_changes(&self.0.connection)?;
        let tx = self
            .0
            .connection
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        crate::store::schema_guard::validate(&tx)?;
        let workspace = crate::store::metadata::workspace(&tx)?;
        let pinned_flows: std::collections::HashSet<FlowId> = workspace
            .tabs
            .iter()
            .chain(&workspace.closed)
            .filter_map(|tab| tab.last_flow)
            .collect();
        {
            let mut check = tx.prepare(
                "SELECT
                    CASE WHEN typeof(f.summary) = 'blob' AND length(f.summary) <= ?2 THEN f.summary END,
                    f.state NOT IN ('pending', 'intercepted'),
                    EXISTS(SELECT 1 FROM main.intruder_results WHERE flow = ?1),
                    EXISTS(SELECT 1 FROM main.repeater_history WHERE flow = ?1),
                    EXISTS(SELECT 1 FROM main.websocket_messages WHERE flow = ?1)
                 FROM main.flows f
                 WHERE f.id = ?1",
            )?;
            for &flow_id in &unique_ids {
                let (
                    summary_blob,
                    is_terminal,
                    in_intruder,
                    in_repeater_history,
                    in_websocket,
                ): (Option<Vec<u8>>, bool, bool, bool, bool) = check
                    .query_row(
                        params![flow_id.to_string(), MAX_SUMMARY_BYTES as i64],
                        |row| {
                            Ok((
                                row.get(0)?,
                                row.get(1)?,
                                row.get(2)?,
                                row.get(3)?,
                                row.get(4)?,
                            ))
                        },
                    )
                    .optional()?
                    .with_context(|| format!("HTTP 历史记录 {flow_id} 不存在或属于只读归档"))?;
                let summary_bytes = summary_blob
                    .with_context(|| format!("HTTP 历史记录 {flow_id} 摘要损坏或超过 1 MiB"))?;
                let summary: FlowSummary =
                    serde_json::from_slice::<StrictFlowSummary>(&summary_bytes)
                        .with_context(|| format!("HTTP 历史记录 {flow_id} 摘要 JSON 损坏"))?
                        .into();
                ensure!(
                    summary.id == flow_id && summary.source == TrafficSource::Proxy,
                    "记录 {flow_id} 不是可删除的 Proxy 实时记录"
                );
                ensure!(
                    is_terminal
                        && !matches!(summary.state, FlowState::Pending | FlowState::Intercepted),
                    "HTTP 历史记录 {flow_id} 仍在传输或拦截中，不能删除"
                );
                let in_repeater = pinned_flows.contains(&flow_id) || in_repeater_history;
                if in_repeater || in_intruder || in_websocket {
                    let mut holders = Vec::with_capacity(3);
                    if in_repeater {
                        holders.push("Repeater");
                    }
                    if in_intruder {
                        holders.push("Intruder");
                    }
                    if in_websocket {
                        holders.push("WebSocket");
                    }
                    anyhow::bail!(
                        "HTTP 历史记录 {flow_id} 仍被 {} 引用，不能删除",
                        holders.join("、")
                    );
                }
            }
        }
        {
            let mut delete_messages = tx.prepare("DELETE FROM main.messages WHERE flow = ?1")?;
            let mut delete_ws_conn =
                tx.prepare("DELETE FROM main.websocket_connections WHERE flow = ?1")?;
            let mut delete_flow = tx.prepare("DELETE FROM main.flows WHERE id = ?1")?;
            for &flow_id in &unique_ids {
                let key = flow_id.to_string();
                delete_messages.execute([&key])?;
                delete_ws_conn.execute([&key])?;
                let deleted = delete_flow.execute([&key])?;
                ensure!(deleted == 1, "删除 HTTP 历史记录 {flow_id} 数量异常");
            }
        }
        let unpinned_annotations = filter_flows_without_site_map_entry(&tx, &unique_ids)?;
        crate::store::plugin_storage::remove_live_http_annotations(&tx, &unpinned_annotations)?;
        crate::store::provenance::remove_flow_provenance(&tx, &unique_ids)?;
        let audit_changed = unlink_deleted_audit_flows(&tx, &unique_ids)?;
        {
            let mut delete_meta =
                tx.prepare("DELETE FROM main.metadata WHERE key = ?1 COLLATE BINARY")?;
            for &flow_id in &unique_ids {
                delete_meta.execute([format!(
                    "{}{flow_id}",
                    crate::store::messages::HTTP_HISTORY_META_PREFIX
                )])?;
            }
        }
        tx.commit()?;
        self.0
            .advance_unrelated_caches(before_tc, true, !audit_changed, true)?;
        self.0
            .record_proxy_history_flow_changes(before_tc, &unique_ids)?;
        Ok((unique_ids, audit_changed))
    }

    #[cfg(test)]
    pub fn delete_live_proxy_flows(&mut self, flow_ids: &[FlowId]) -> Result<Vec<FlowId>> {
        self.delete_live_proxy_flows_with_audit_changed(flow_ids)
            .map(|(deleted, _)| deleted)
    }

    pub fn clear_live_proxy_history_with_audit_changed(&mut self) -> Result<(Vec<FlowId>, bool)> {
        let before_tc = crate::store::query_total_changes(&self.0.connection)?;
        let tx = rusqlite::Transaction::new_unchecked(
            &self.0.connection,
            rusqlite::TransactionBehavior::Immediate,
        )?;
        crate::store::schema_guard::validate(&tx)?;
        let workspace = crate::store::metadata::workspace(&tx)?;
        let pinned_flows: std::collections::HashSet<FlowId> = workspace
            .tabs
            .iter()
            .chain(&workspace.closed)
            .filter_map(|tab| tab.last_flow)
            .collect();
        let mut deleted_ids = Vec::new();
        {
            let mut query = tx.prepare(
                "SELECT f.id, f.summary
                 FROM main.flows f
                 WHERE f.source = 'Proxy'
                   AND typeof(f.id) = 'text'
                   AND length(CAST(f.id AS BLOB)) = 36
                   AND typeof(f.summary) = 'blob'
                   AND length(f.summary) <= ?1
                   AND json_valid(CAST(f.summary AS TEXT))
                   AND json_extract(CAST(f.summary AS TEXT), '$.source') = 'Proxy'
                   AND f.state NOT IN ('pending', 'intercepted')
                   AND NOT EXISTS(SELECT 1 FROM main.intruder_results WHERE flow = f.id)
                   AND NOT EXISTS(SELECT 1 FROM main.repeater_history WHERE flow = f.id)
                   AND NOT EXISTS(SELECT 1 FROM main.websocket_messages WHERE flow = f.id)
                 ORDER BY f.started DESC, f.id",
            )?;
            let mut rows = query.query([MAX_SUMMARY_BYTES as i64])?;
            while let Some(row) = rows.next()? {
                let raw_id: String = row.get(0)?;
                let summary_bytes: Vec<u8> = row.get(1)?;
                let flow_id = Uuid::parse_str(&raw_id).context("HTTP 历史记录 ID 损坏")?;
                let summary: FlowSummary =
                    serde_json::from_slice::<StrictFlowSummary>(&summary_bytes)
                        .with_context(|| format!("HTTP 历史记录 {flow_id} 摘要 JSON 损坏"))?
                        .into();
                ensure!(
                    summary.id == flow_id
                        && summary.source == TrafficSource::Proxy
                        && !matches!(summary.state, FlowState::Pending | FlowState::Intercepted),
                    "HTTP 历史记录 {flow_id} 摘要状态或归属不一致"
                );
                if !pinned_flows.contains(&flow_id) {
                    self.0.intruder().reject_session_flow_write(flow_id)?;
                    deleted_ids.push(flow_id);
                }
            }
        }
        {
            let mut delete_messages = tx.prepare("DELETE FROM main.messages WHERE flow = ?1")?;
            let mut delete_ws_conn =
                tx.prepare("DELETE FROM main.websocket_connections WHERE flow = ?1")?;
            let mut delete_flow = tx.prepare("DELETE FROM main.flows WHERE id = ?1")?;
            for &flow_id in &deleted_ids {
                let key = flow_id.to_string();
                delete_messages.execute([&key])?;
                delete_ws_conn.execute([&key])?;
                let deleted = delete_flow.execute([&key])?;
                ensure!(deleted == 1, "清空 HTTP 历史记录 {flow_id} 数量异常");
            }
        }
        let unpinned_annotations = filter_flows_without_site_map_entry(&tx, &deleted_ids)?;
        crate::store::plugin_storage::remove_live_http_annotations(&tx, &unpinned_annotations)?;
        crate::store::provenance::remove_flow_provenance(&tx, &deleted_ids)?;
        let audit_changed = unlink_deleted_audit_flows(&tx, &deleted_ids)?;
        {
            let mut delete_meta =
                tx.prepare("DELETE FROM main.metadata WHERE key = ?1 COLLATE BINARY")?;
            for &flow_id in &deleted_ids {
                delete_meta.execute([format!(
                    "{}{flow_id}",
                    crate::store::messages::HTTP_HISTORY_META_PREFIX
                )])?;
            }
        }
        tx.commit()?;
        self.0
            .advance_unrelated_caches(before_tc, true, !audit_changed, true)?;
        self.0
            .record_proxy_history_flow_changes(before_tc, &deleted_ids)?;
        Ok((deleted_ids, audit_changed))
    }

    #[cfg(test)]
    pub fn clear_live_proxy_history(&mut self) -> Result<Vec<FlowId>> {
        self.clear_live_proxy_history_with_audit_changed()
            .map(|(deleted, _)| deleted)
    }
}

fn filter_flows_without_site_map_entry(
    tx: &rusqlite::Transaction<'_>,
    flow_ids: &[FlowId],
) -> Result<Vec<FlowId>> {
    if flow_ids.is_empty() {
        return Ok(Vec::new());
    }
    let has_site_map: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM main.sqlite_master WHERE type='table' AND name='site_map_entries')",
        [],
        |row| row.get(0),
    )?;
    if !has_site_map {
        return Ok(flow_ids.to_vec());
    }
    let mut check = tx.prepare(
        "SELECT EXISTS(SELECT 1 FROM main.site_map_entries WHERE id = ?1 OR owner = ('live:' || ?1))",
    )?;
    let mut out = Vec::with_capacity(flow_ids.len());
    for &flow_id in flow_ids {
        let in_site_map: bool = check.query_row([flow_id.to_string()], |row| row.get(0))?;
        if !in_site_map {
            out.push(flow_id);
        }
    }
    Ok(out)
}

fn unlink_deleted_audit_flows(tx: &rusqlite::Transaction<'_>, deleted: &[FlowId]) -> Result<bool> {
    if deleted.is_empty() {
        return Ok(false);
    }
    let deleted_set: std::collections::HashSet<FlowId> = deleted.iter().copied().collect();
    let mut state = crate::store::plugin_storage::read_audit_state(tx)?;
    let mut changed = false;
    for finding in &mut state.findings {
        if finding.flow_id.is_some_and(|id| deleted_set.contains(&id)) {
            finding.flow_id = None;
            changed = true;
        }
    }
    if changed {
        state.revision = state.revision.saturating_add(1);
        let encoded = serde_json::to_vec(&state)?;
        ensure!(
            encoded.len() <= crate::MAX_AUDIT_STATE_BYTES,
            "审计状态超过编码限额"
        );
        tx.execute(
            "INSERT OR REPLACE INTO main.metadata(key, value) VALUES('audit_state', ?1)",
            [encoded],
        )?;
    }
    Ok(changed)
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct StrictFlowSummary {
    id: crate::FlowId,
    revision: u64,
    source: TrafficSource,
    method: String,
    url: String,
    status: Option<u16>,
    state: FlowState,
    request_bytes: u64,
    response_bytes: u64,
    started_unix_ms: i64,
    elapsed_ms: u64,
}

impl From<StrictFlowSummary> for FlowSummary {
    fn from(value: StrictFlowSummary) -> Self {
        Self {
            id: value.id,
            revision: value.revision,
            source: value.source,
            method: value.method,
            url: value.url,
            status: value.status,
            state: value.state,
            request_bytes: value.request_bytes,
            response_bytes: value.response_bytes,
            started_unix_ms: value.started_unix_ms,
            elapsed_ms: value.elapsed_ms,
        }
    }
}

fn check_logger_cancel(cancel: &CancellationToken, deadline: Instant) -> Result<()> {
    ensure!(!cancel.is_cancelled(), "Logger 历史查询已取消");
    ensure!(Instant::now() < deadline, "Logger 历史查询超过 1s 预算");
    Ok(())
}

fn read_logger_flow(row: &Row<'_>) -> Result<(FlowSummary, usize)> {
    let ValueRef::Text(id) = row.get_ref(0)? else {
        anyhow::bail!("Logger 流量 ID 列类型损坏");
    };
    let id = std::str::from_utf8(id).context("Logger 流量 ID 编码损坏")?;
    ensure!(id.len() == 36, "Logger 流量 ID 长度损坏");
    let id = Uuid::parse_str(id).context("Logger 流量 ID 无效")?;
    let ValueRef::Integer(revision) = row.get_ref(1)? else {
        anyhow::bail!("Logger 流量 revision 列类型损坏");
    };
    let revision = u64::try_from(revision).context("Logger 流量 revision 范围无效")?;
    let ValueRef::Integer(started) = row.get_ref(2)? else {
        anyhow::bail!("Logger 流量 started 列类型损坏");
    };
    let ValueRef::Text(url) = row.get_ref(3)? else {
        anyhow::bail!("Logger 流量 url 列类型损坏");
    };
    let url = std::str::from_utf8(url).context("Logger 流量 url 编码损坏")?;
    let ValueRef::Text(method) = row.get_ref(4)? else {
        anyhow::bail!("Logger 流量 method 列类型损坏");
    };
    let method = std::str::from_utf8(method).context("Logger 流量 method 编码损坏")?;
    let ValueRef::Text(state) = row.get_ref(5)? else {
        anyhow::bail!("Logger 流量 state 列类型损坏");
    };
    let state = std::str::from_utf8(state).context("Logger 流量 state 编码损坏")?;
    let ValueRef::Blob(bytes) = row.get_ref(6)? else {
        anyhow::bail!("Logger 流量摘要列类型损坏");
    };
    ensure!(
        bytes.len() <= MAX_SUMMARY_BYTES,
        "Logger 流量摘要超过 1 MiB"
    );
    let summary = parse_strict_unique_logger_summary(bytes)?;
    ensure!(
        !summary.id.is_nil()
            && summary.id == id
            && summary.revision > 0
            && summary.revision == revision
            && summary.started_unix_ms == started
            && summary.url == url
            && !summary.url.is_empty()
            && summary.method == method
            && crate::http::token(summary.method.as_bytes())
            && logger_state_code(&summary.state) == state
            && summary
                .status
                .is_none_or(|status| (100..=999).contains(&status))
            && (summary.state != FlowState::Pending
                || (summary.status.is_none() && summary.response_bytes == 0)),
        "Logger 流量摘要与表列或归属不一致"
    );
    if let TrafficSource::Plugin(name) = &summary.source {
        ensure!(
            !name.trim().is_empty() && name.len() <= 4096,
            "Logger 插件流量来源名称为空或无效"
        );
    }
    Ok((summary, bytes.len()))
}

struct BorrowedOrOwnedKey<'de>(Cow<'de, str>);

impl<'de: 'a, 'a> Deserialize<'de> for BorrowedOrOwnedKey<'a> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        struct KeyVisitor;
        impl<'de> Visitor<'de> for KeyVisitor {
            type Value = BorrowedOrOwnedKey<'de>;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a JSON object key string")
            }
            fn visit_borrowed_str<E>(self, v: &'de str) -> std::result::Result<Self::Value, E> {
                Ok(BorrowedOrOwnedKey(Cow::Borrowed(v)))
            }
            fn visit_str<E>(self, v: &str) -> std::result::Result<Self::Value, E> {
                Ok(BorrowedOrOwnedKey(Cow::Owned(v.to_owned())))
            }
            fn visit_string<E>(self, v: String) -> std::result::Result<Self::Value, E> {
                Ok(BorrowedOrOwnedKey(Cow::Owned(v)))
            }
        }
        deserializer.deserialize_str(KeyVisitor)
    }
}

struct StrictTrafficSource(TrafficSource);

impl<'de> Deserialize<'de> for StrictTrafficSource {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        struct SourceVisitor;
        impl<'de> Visitor<'de> for SourceVisitor {
            type Value = StrictTrafficSource;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a valid TrafficSource string or {\"Plugin\": string}")
            }
            fn visit_str<E: de::Error>(self, v: &str) -> std::result::Result<Self::Value, E> {
                match v {
                    "Proxy" => Ok(StrictTrafficSource(TrafficSource::Proxy)),
                    "Repeater" => Ok(StrictTrafficSource(TrafficSource::Repeater)),
                    "Intruder" => Ok(StrictTrafficSource(TrafficSource::Intruder)),
                    "Scanner" => Ok(StrictTrafficSource(TrafficSource::Scanner)),
                    _ => Err(de::Error::custom(
                        "Logger 流量来源摘要损坏或未知；未省略无法分类的流量",
                    )),
                }
            }
            fn visit_map<A: MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let mut plugin: Option<String> = None;
                let mut count = 0usize;
                while let Some(BorrowedOrOwnedKey(key)) =
                    map.next_key::<BorrowedOrOwnedKey<'de>>()?
                {
                    count += 1;
                    if key.as_ref() != "Plugin" || plugin.is_some() || count > 1 {
                        return Err(de::Error::custom(
                            "Logger 流量来源摘要损坏或包含重复字段；未省略无法分类的流量",
                        ));
                    }
                    let name: String = map.next_value()?;
                    plugin = Some(name);
                }
                let Some(name) = plugin else {
                    return Err(de::Error::custom(
                        "Logger 流量来源摘要损坏或未知；未省略无法分类的流量",
                    ));
                };
                Ok(StrictTrafficSource(TrafficSource::Plugin(name)))
            }
        }
        deserializer.deserialize_any(SourceVisitor)
    }
}

struct StrictFlowState(FlowState);

impl<'de> Deserialize<'de> for StrictFlowState {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        struct StateVisitor;
        impl<'de> Visitor<'de> for StateVisitor {
            type Value = StrictFlowState;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a valid FlowState string or {\"Failed\": string}")
            }
            fn visit_str<E: de::Error>(self, v: &str) -> std::result::Result<Self::Value, E> {
                match v {
                    "Pending" => Ok(StrictFlowState(FlowState::Pending)),
                    "Intercepted" => Ok(StrictFlowState(FlowState::Intercepted)),
                    "Complete" => Ok(StrictFlowState(FlowState::Complete)),
                    "Dropped" => Ok(StrictFlowState(FlowState::Dropped)),
                    "Cancelled" => Ok(StrictFlowState(FlowState::Cancelled)),
                    _ => Err(de::Error::custom("Logger 流量状态摘要损坏或未知")),
                }
            }
            fn visit_map<A: MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let mut failed: Option<String> = None;
                let mut count = 0usize;
                while let Some(BorrowedOrOwnedKey(key)) =
                    map.next_key::<BorrowedOrOwnedKey<'de>>()?
                {
                    count += 1;
                    if key.as_ref() != "Failed" || failed.is_some() || count > 1 {
                        return Err(de::Error::custom(
                            "Logger 流量状态摘要损坏或包含重复字段",
                        ));
                    }
                    let reason: String = map.next_value()?;
                    failed = Some(reason);
                }
                let Some(reason) = failed else {
                    return Err(de::Error::custom("Logger 流量状态摘要损坏或未知"));
                };
                Ok(StrictFlowState(FlowState::Failed(reason)))
            }
        }
        deserializer.deserialize_any(StateVisitor)
    }
}

fn parse_strict_unique_logger_summary(bytes: &[u8]) -> Result<FlowSummary> {
    const FIELDS: &[&str] = &[
        "id",
        "revision",
        "source",
        "method",
        "url",
        "status",
        "state",
        "request_bytes",
        "response_bytes",
        "started_unix_ms",
        "elapsed_ms",
    ];

    struct SummaryVisitor;
    impl<'de> Visitor<'de> for SummaryVisitor {
        type Value = FlowSummary;
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a strict FlowSummary JSON object with unique keys")
        }
        fn visit_map<A: MapAccess<'de>>(
            self,
            mut map: A,
        ) -> std::result::Result<Self::Value, A::Error> {
            let mut id: Option<crate::FlowId> = None;
            let mut revision: Option<u64> = None;
            let mut source: Option<TrafficSource> = None;
            let mut method: Option<String> = None;
            let mut url: Option<String> = None;
            let mut status_seen = false;
            let mut status: Option<u16> = None;
            let mut state: Option<FlowState> = None;
            let mut request_bytes: Option<u64> = None;
            let mut response_bytes: Option<u64> = None;
            let mut started_unix_ms: Option<i64> = None;
            let mut elapsed_ms: Option<u64> = None;

            while let Some(BorrowedOrOwnedKey(key)) =
                map.next_key::<BorrowedOrOwnedKey<'de>>()?
            {
                match key.as_ref() {
                    "id" => {
                        if id.is_some() {
                            return Err(de::Error::duplicate_field("id"));
                        }
                        id = Some(map.next_value()?);
                    }
                    "revision" => {
                        if revision.is_some() {
                            return Err(de::Error::duplicate_field("revision"));
                        }
                        revision = Some(map.next_value()?);
                    }
                    "source" => {
                        if source.is_some() {
                            return Err(de::Error::duplicate_field("source"));
                        }
                        let StrictTrafficSource(s) = map.next_value()?;
                        source = Some(s);
                    }
                    "method" => {
                        if method.is_some() {
                            return Err(de::Error::duplicate_field("method"));
                        }
                        method = Some(map.next_value()?);
                    }
                    "url" => {
                        if url.is_some() {
                            return Err(de::Error::duplicate_field("url"));
                        }
                        url = Some(map.next_value()?);
                    }
                    "status" => {
                        if status_seen {
                            return Err(de::Error::duplicate_field("status"));
                        }
                        status_seen = true;
                        status = map.next_value()?;
                    }
                    "state" => {
                        if state.is_some() {
                            return Err(de::Error::duplicate_field("state"));
                        }
                        let StrictFlowState(st) = map.next_value()?;
                        state = Some(st);
                    }
                    "request_bytes" => {
                        if request_bytes.is_some() {
                            return Err(de::Error::duplicate_field("request_bytes"));
                        }
                        request_bytes = Some(map.next_value()?);
                    }
                    "response_bytes" => {
                        if response_bytes.is_some() {
                            return Err(de::Error::duplicate_field("response_bytes"));
                        }
                        response_bytes = Some(map.next_value()?);
                    }
                    "started_unix_ms" => {
                        if started_unix_ms.is_some() {
                            return Err(de::Error::duplicate_field("started_unix_ms"));
                        }
                        started_unix_ms = Some(map.next_value()?);
                    }
                    "elapsed_ms" => {
                        if elapsed_ms.is_some() {
                            return Err(de::Error::duplicate_field("elapsed_ms"));
                        }
                        elapsed_ms = Some(map.next_value()?);
                    }
                    other => return Err(de::Error::unknown_field(other, FIELDS)),
                }
            }

            Ok(FlowSummary {
                id: id.ok_or_else(|| de::Error::missing_field("id"))?,
                revision: revision.ok_or_else(|| de::Error::missing_field("revision"))?,
                source: source.ok_or_else(|| de::Error::missing_field("source"))?,
                method: method.ok_or_else(|| de::Error::missing_field("method"))?,
                url: url.ok_or_else(|| de::Error::missing_field("url"))?,
                status,
                state: state.ok_or_else(|| de::Error::missing_field("state"))?,
                request_bytes: request_bytes
                    .ok_or_else(|| de::Error::missing_field("request_bytes"))?,
                response_bytes: response_bytes
                    .ok_or_else(|| de::Error::missing_field("response_bytes"))?,
                started_unix_ms: started_unix_ms
                    .ok_or_else(|| de::Error::missing_field("started_unix_ms"))?,
                elapsed_ms: elapsed_ms.ok_or_else(|| de::Error::missing_field("elapsed_ms"))?,
            })
        }
    }

    let mut de = serde_json::Deserializer::from_slice(bytes);
    let summary = de
        .deserialize_map(SummaryVisitor)
        .context("Logger 流量摘要 JSON 损坏或包含重复字段；未省略无法分类的记录")?;
    de.end()
        .context("Logger 流量摘要 JSON 损坏或包含尾随数据；未省略无法分类的记录")?;
    Ok(summary)
}

fn logger_state_code(state: &FlowState) -> &'static str {
    match state {
        FlowState::Pending => "pending",
        FlowState::Intercepted => "intercepted",
        FlowState::Complete => "complete",
        FlowState::Dropped => "dropped",
        FlowState::Cancelled => "cancelled",
        FlowState::Failed(_) => "failed",
    }
}

fn matches_logger_source(actual: &TrafficSource, filter: Option<&TrafficSource>) -> bool {
    match filter {
        None => true,
        Some(TrafficSource::Plugin(expected)) if expected.is_empty() => {
            matches!(actual, TrafficSource::Plugin(_))
        }
        Some(expected) => actual == expected,
    }
}

fn contains_ascii_case_insensitive(haystack: &str, needle_lower_ascii: &[u8]) -> bool {
    let h = haystack.as_bytes();
    let n = needle_lower_ascii;
    if n.is_empty() {
        return true;
    }
    if n.len() > h.len() {
        return false;
    }
    let first = n[0];
    let first_upper = first.to_ascii_uppercase();
    let limit = h.len() - n.len();
    let mut i = 0;
    while i <= limit {
        let b = h[i];
        if b == first || b == first_upper {
            let mut j = 1;
            while j < n.len() && h[i + j].to_ascii_lowercase() == n[j] {
                j += 1;
            }
            if j == n.len() {
                return true;
            }
        }
        i += 1;
    }
    false
}

fn status_matches_needle(status: u16, needle_bytes: &[u8]) -> bool {
    if needle_bytes.len() > 5 || !needle_bytes.iter().all(u8::is_ascii_digit) {
        return false;
    }
    let mut buf = [0u8; 5];
    let mut n = status;
    let mut len = 0usize;
    if n == 0 {
        buf[0] = b'0';
        len = 1;
    } else {
        while n > 0 {
            buf[len] = b'0' + (n % 10) as u8;
            n /= 10;
            len += 1;
        }
        buf[..len].reverse();
    }
    buf[..len].windows(needle_bytes.len()).any(|w| w == needle_bytes)
}

fn matches_logger_filter(summary: &FlowSummary, needle: &str, needle_is_ascii: bool) -> bool {
    if needle.is_empty() {
        return true;
    }
    if needle_is_ascii {
        let needle_bytes = needle.as_bytes();
        let url_match = if summary.url.is_ascii() {
            contains_ascii_case_insensitive(&summary.url, needle_bytes)
        } else {
            summary.url.to_lowercase().contains(needle)
        };
        if url_match {
            return true;
        }
        let method_match = if summary.method.is_ascii() {
            contains_ascii_case_insensitive(&summary.method, needle_bytes)
        } else {
            summary.method.to_lowercase().contains(needle)
        };
        if method_match {
            return true;
        }
        summary
            .status
            .is_some_and(|status| status_matches_needle(status, needle_bytes))
    } else {
        summary.url.to_lowercase().contains(needle)
            || summary.method.to_lowercase().contains(needle)
            || summary
                .status
                .is_some_and(|status| status.to_string().contains(needle))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        FlowRecord, FlowState, HttpRequest, HttpResponse, HttpVersion, WebSocketDirection,
        WebSocketKind, WebSocketMessage,
    };

    fn sample_proxy_flow(url: &str, started: i64) -> FlowRecord {
        let id = Uuid::new_v4();
        let req = HttpRequest {
            method: "GET".into(),
            url: url.into(),
            version: HttpVersion::Http11,
            headers: Vec::new(),
            body: Vec::new(),
            trailers: Vec::new(),
        };
        let resp = HttpResponse {
            status: 200,
            version: HttpVersion::Http11,
            reason_phrase: Some(b"OK".to_vec()),
            headers: Vec::new(),
            body: b"ok".to_vec(),
            trailers: Vec::new(),
        };
        FlowRecord {
            summary: FlowSummary {
                id,
                revision: 1,
                source: TrafficSource::Proxy,
                method: "GET".into(),
                url: url.into(),
                state: FlowState::Complete,
                status: Some(200),
                started_unix_ms: started,
                elapsed_ms: 5,
                request_bytes: 0,
                response_bytes: 2,
            },
            request: req,
            response: Some(resp),
        }
    }

    #[test]
    fn delete_and_clear_live_proxy_history_succeed_when_only_site_map_tracks_flow() {
        let mut store = ProjectStore::create(None).unwrap();
        let first = sample_proxy_flow("http://example.invalid/one", 10);
        let second = sample_proxy_flow("http://example.invalid/two", 20);
        store.flows_mut().put(&first).unwrap();
        store.flows_mut().put(&second).unwrap();
        let ws_rev = store.metadata().workspace().unwrap().revision;
        let cancel = tokio_util::sync::CancellationToken::new();
        for flow in [&first, &second] {
            let owner = format!("live:{}", flow.summary.id);
            let row = crate::HistoryRow::Live(flow.summary.clone());
            let detail = crate::SiteMapEntryDetail {
                row_id: crate::HistoryEntryId::Live(flow.summary.id),
                record: flow.clone(),
                original: crate::OriginalMessages::default(),
                request_raw: crate::request_to_raw(&flow.request),
                response_raw: flow.response.as_ref().map(crate::response_to_raw),
                original_request_raw: None,
                original_response_raw: None,
            };
            store
                .site_map_mut()
                .add_entry(ws_rev, &owner, row, detail, false, &cancel)
                .unwrap();
        }

        let deleted = store
            .flows_mut()
            .delete_live_proxy_flows(&[first.summary.id])
            .unwrap();
        assert_eq!(deleted, vec![first.summary.id]);
        assert!(store.flows().read_optional(first.summary.id).unwrap().is_none());

        let (cleared, _) = store
            .flows_mut()
            .clear_live_proxy_history_with_audit_changed()
            .unwrap();
        assert_eq!(cleared, vec![second.summary.id]);
        assert!(store.flows().read_optional(second.summary.id).unwrap().is_none());
    }

    #[test]
    fn delete_live_proxy_flow_reports_exact_holder_and_succeeds_after_ws_delete() {
        let mut store = ProjectStore::create(None).unwrap();
        let ws_flow = sample_proxy_flow("http://example.invalid/ws", 30);
        store.flows_mut().put(&ws_flow).unwrap();
        let msg = WebSocketMessage {
            id: Uuid::new_v4(),
            revision: 1,
            flow_id: ws_flow.summary.id,
            sequence: 1,
            direction: WebSocketDirection::ClientToServer,
            kind: WebSocketKind::Text,
            payload: b"hello".to_vec(),
            observed_unix_ms: 31,
        };
        store.websocket_mut().put(&msg).unwrap();

        let err = store
            .flows_mut()
            .delete_live_proxy_flows(&[ws_flow.summary.id])
            .unwrap_err()
            .to_string();
        assert!(err.contains("WebSocket"), "unexpected error: {err}");
        assert!(
            !err.contains("Repeater") && !err.contains("Intruder"),
            "must not blame unreferenced tools: {err}"
        );

        let removed_ws = store.websocket_mut().delete_live_messages(&[msg.id]).unwrap();
        assert_eq!(removed_ws, vec![msg.id]);

        let deleted = store
            .flows_mut()
            .delete_live_proxy_flows(&[ws_flow.summary.id])
            .unwrap();
        assert_eq!(deleted, vec![ws_flow.summary.id]);
        assert!(store.flows().read_optional(ws_flow.summary.id).unwrap().is_none());
    }

    #[test]
    fn logger_history_page_single_pass_validation_cache_and_ascii_case_insensitive_filter() {
        let mut store = ProjectStore::create(None).unwrap();
        let cancel = CancellationToken::new();

        let mut f_proxy = sample_proxy_flow("http://example.invalid/MiXeD-Path/Alpha", 100);
        f_proxy.summary.method = "POST".into();
        f_proxy.request.method = "POST".into();
        f_proxy.summary.status = Some(404);
        f_proxy.response.as_mut().unwrap().status = 404;

        let mut f_rep = sample_proxy_flow("http://example.invalid/other/Übung", 200);
        f_rep.summary.source = TrafficSource::Repeater;
        f_rep.summary.status = Some(201);
        f_rep.response.as_mut().unwrap().status = 201;

        let mut f_plugin = sample_proxy_flow("http://example.invalid/plugin-endpoint", 300);
        f_plugin.summary.source = TrafficSource::Plugin("demo-ext".into());
        f_plugin.summary.state = FlowState::Failed("upstream reset".into());
        f_plugin.summary.status = None;
        f_plugin.summary.response_bytes = 0;
        f_plugin.response = None;

        store.flows_mut().put(&f_proxy).unwrap();
        store.flows_mut().put(&f_rep).unwrap();
        store.flows_mut().put(&f_plugin).unwrap();

        // ASCII case-insensitive URL, method, and status matching + Unicode fallback.
        let (total, rows) = store
            .flows()
            .logger_history_page(0, 50, "mIxEd-pAtH", None, &cancel)
            .unwrap();
        assert_eq!((total, rows.len()), (1, 1));
        assert_eq!(rows[0].id, f_proxy.summary.id);

        let (total, rows) = store
            .flows()
            .logger_history_page(0, 50, "pOsT", None, &cancel)
            .unwrap();
        assert_eq!((total, rows.len()), (1, 1));
        assert_eq!(rows[0].id, f_proxy.summary.id);

        let (total, rows) = store
            .flows()
            .logger_history_page(0, 50, "04", None, &cancel)
            .unwrap();
        assert_eq!((total, rows.len()), (1, 1));
        assert_eq!(rows[0].id, f_proxy.summary.id);

        let (total, rows) = store
            .flows()
            .logger_history_page(0, 50, "übung", None, &cancel)
            .unwrap();
        assert_eq!((total, rows.len()), (1, 1));
        assert_eq!(rows[0].id, f_rep.summary.id);

        // Validation cache must be populated and survive unrelated workspace save.
        assert!(store.cache.lock().unwrap().validated_logger_flows.is_some());
        let mut ws = store.metadata().workspace().unwrap();
        ws.revision += 1;
        store.metadata_mut().save_workspace(&ws).unwrap();
        let tc = crate::store::query_total_changes(&store.connection).unwrap();
        assert_eq!(
            store.cache.lock().unwrap().validated_logger_flows.map(|k| k.2),
            Some(tc)
        );

        let (total, rows) = store
            .flows()
            .logger_history_page(0, 50, "", Some(&TrafficSource::Proxy), &cancel)
            .unwrap();
        assert_eq!((total, rows.len()), (1, 1));
        assert_eq!(rows[0].id, f_proxy.summary.id);

        // Tampering an excluded row (Repeater) with duplicate nested keys, unknown fields,
        // or trailing bytes must invalidate the cache and fail both filtered and unfiltered queries.
        let orig_rep_json = serde_json::to_string(&f_rep.summary).unwrap();
        let orig_plugin_json = serde_json::to_string(&f_plugin.summary).unwrap();
        let bad_cases = [
            (
                f_rep.summary.id,
                orig_rep_json.replacen("\"method\":\"GET\"", "\"method\":\"GET\",\"method\":\"GET\"", 1),
            ),
            (
                f_rep.summary.id,
                orig_rep_json.replacen("\"elapsed_ms\":5}", "\"elapsed_ms\":5,\"extra\":1}", 1),
            ),
            (
                f_rep.summary.id,
                format!("{orig_rep_json} trailing"),
            ),
            (
                f_plugin.summary.id,
                orig_plugin_json.replacen(
                    "{\"Plugin\":\"demo-ext\"}",
                    "{\"Plugin\":\"demo-ext\",\"Plugin\":\"dup\"}",
                    1,
                ),
            ),
            (
                f_plugin.summary.id,
                orig_plugin_json.replacen(
                    "{\"Failed\":\"upstream reset\"}",
                    "{\"Failed\":\"upstream reset\",\"Failed\":\"dup\"}",
                    1,
                ),
            ),
        ];

        for (target_id, bad_json) in bad_cases {
            // Re-prime cache on clean DB before each tamper case.
            store
                .connection
                .execute(
                    "UPDATE flows SET summary=?2 WHERE id=?1",
                    params![f_rep.summary.id.to_string(), orig_rep_json.as_bytes()],
                )
                .unwrap();
            store
                .connection
                .execute(
                    "UPDATE flows SET summary=?2 WHERE id=?1",
                    params![f_plugin.summary.id.to_string(), orig_plugin_json.as_bytes()],
                )
                .unwrap();
            store
                .flows()
                .logger_history_page(0, 50, "", Some(&TrafficSource::Proxy), &cancel)
                .unwrap();
            assert!(store.cache.lock().unwrap().validated_logger_flows.is_some());

            store
                .connection
                .execute(
                    "UPDATE flows SET summary=?2 WHERE id=?1",
                    params![target_id.to_string(), bad_json.as_bytes()],
                )
                .unwrap();
            assert!(
                store
                    .flows()
                    .logger_history_page(0, 50, "", Some(&TrafficSource::Proxy), &cancel)
                    .is_err(),
                "source-filtered query must reject tampered summary: {bad_json}"
            );
            assert!(
                store
                    .flows()
                    .logger_history_page(0, 50, "", None, &cancel)
                    .is_err(),
                "unfiltered query must reject tampered summary: {bad_json}"
            );
        }
    }
}
