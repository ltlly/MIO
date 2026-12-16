use std::collections::{BTreeMap, HashSet};

use anyhow::{Context, Result, ensure};
use mio_plugin_api::protocol::{MAX_STORAGE_KEY_BYTES, MAX_STORAGE_VALUE_BYTES};
use rusqlite::{Connection, Row, Transaction, params};
use serde::{Deserialize, Deserializer as _, Serialize};
use tokio_util::sync::CancellationToken;

use crate::{FlowId, TrafficSource, Uuid};

mod ops;

const PREFIX: &str = "plugin_storage:";
pub(in crate::store) const LIVE_HTTP_ANNOTATIONS_KEY: &str = "live_http_annotations";
pub(in crate::store) const LIVE_HTTP_ANNOTATIONS_TABLE: &str = "live_http_annotations";
pub(in crate::store) const LIVE_HTTP_ANNOTATIONS_COLUMNS: &[&str] = &[
    "flow",
    "notes_revision",
    "notes",
    "highlight_revision",
    "highlight",
];
const MAX_PLUGIN_STORAGE_BYTES: usize = 2 * 1024 * 1024;
pub(in crate::store) const MAX_LIVE_ANNOTATIONS_BYTES: usize = 8 * 1024 * 1024;
const MAX_LIVE_NOTE_BYTES: usize = 64 * 1024;
const LIVE_ANNOTATION_ROW_OVERHEAD_BYTES: usize = 96;
const MAX_ENTRIES: usize = 256;
const MAX_NAMESPACES: usize = 64;

pub(in crate::store) use ops::{audit_pinned_flows, read_audit_state};

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::store) struct LiveHttpAnnotation {
    #[serde(default)]
    pub notes_revision: u64,
    #[serde(default)]
    pub notes: String,
    #[serde(default)]
    pub highlight_revision: u64,
    #[serde(default)]
    pub highlight: u8,
}

impl LiveHttpAnnotation {
    pub(in crate::store) fn is_default(&self) -> bool {
        self.notes_revision == 0
            && self.notes.is_empty()
            && self.highlight_revision == 0
            && self.highlight == 0
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PluginKvMap {
    entries: BTreeMap<String, Vec<u8>>,
}

fn validate_plugin_id(plugin_id: &str) -> Result<()> {
    ensure!(
        !plugin_id.is_empty() && plugin_id.len() <= 128,
        "插件存储插件 ID 为空或超过 128 字节"
    );
    ensure!(
        plugin_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-')),
        "插件存储插件 ID 含未授权字符"
    );
    Ok(())
}

fn validate_key(key: &str) -> Result<()> {
    ensure!(
        !key.is_empty() && key.len() <= MAX_STORAGE_KEY_BYTES,
        "插件存储 key 为空或超过限额"
    );
    Ok(())
}

fn validate_value(value: &[u8]) -> Result<()> {
    ensure!(
        value.len() <= MAX_STORAGE_VALUE_BYTES,
        "插件存储 value 超过限额"
    );
    Ok(())
}

fn namespace(plugin_id: &str) -> Result<String> {
    validate_plugin_id(plugin_id)?;
    Ok(format!("{PREFIX}{plugin_id}"))
}

fn decode_map(plugin_id: &str, bytes: &[u8]) -> Result<PluginKvMap> {
    validate_plugin_id(plugin_id)?;
    ensure!(
        bytes.len() <= MAX_PLUGIN_STORAGE_BYTES,
        "插件存储超过编码限额"
    );
    let map: PluginKvMap =
        serde_json::from_slice(bytes).context("插件存储 JSON 损坏或包含未知字段")?;
    ensure!(map.entries.len() <= MAX_ENTRIES, "插件存储键数量超过限额");
    for (key, value) in &map.entries {
        validate_key(key)?;
        validate_value(value)?;
    }
    Ok(map)
}

fn read_map(transaction: &Transaction<'_>, plugin_id: &str) -> Result<Option<PluginKvMap>> {
    let key = namespace(plugin_id)?;
    let mut statement = transaction.prepare(
        "SELECT key,typeof(value),
                CASE WHEN typeof(value)='blob' AND length(value)<=?2 THEN value END
         FROM main.metadata WHERE key=?1 COLLATE BINARY",
    )?;
    let mut rows = statement.query(params![
        key.as_str(),
        i64::try_from(MAX_PLUGIN_STORAGE_BYTES)?
    ])?;
    let Some(row) = rows.next()? else {
        return Ok(None);
    };
    ensure!(row.get::<_, String>(0)? == key, "插件存储键编码无效");
    ensure!(
        row.get::<_, String>(1)? == "blob",
        "插件存储必须为二进制 JSON"
    );
    let bytes = row
        .get_ref(2)?
        .as_blob()
        .context("插件存储类型或长度无效")?;
    let map = decode_map(plugin_id, bytes)?;
    ensure!(rows.next()?.is_none(), "插件存储记录重复");
    Ok(Some(map))
}

fn namespace_count(transaction: &Transaction<'_>) -> Result<usize> {
    let count: i64 = transaction.query_row(
        "SELECT count(*) FROM main.metadata WHERE key GLOB 'plugin_storage:*'",
        [],
        |row| row.get(0),
    )?;
    Ok(usize::try_from(count)?)
}

struct LiveAnnotationsVisitor;

impl<'de> serde::de::Visitor<'de> for LiveAnnotationsVisitor {
    type Value = BTreeMap<Uuid, LiveHttpAnnotation>;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("实时 HTTP 注解 JSON 对象")
    }

    fn visit_map<A>(self, mut access: A) -> std::result::Result<Self::Value, A::Error>
    where
        A: serde::de::MapAccess<'de>,
    {
        let mut map = BTreeMap::new();
        while let Some((key, value)) = access.next_entry::<Uuid, LiveHttpAnnotation>()? {
            if map.insert(key, value).is_some() {
                return Err(serde::de::Error::custom("实时 HTTP 注解包含重复键"));
            }
        }
        Ok(map)
    }
}

pub(in crate::store) fn create_live_http_annotations_schema(
    connection: &Connection,
) -> Result<()> {
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS live_http_annotations (
            flow TEXT PRIMARY KEY NOT NULL,
            notes_revision INTEGER NOT NULL DEFAULT 0 CHECK(typeof(notes_revision)='integer' AND notes_revision>=0),
            notes TEXT NOT NULL DEFAULT '' CHECK(typeof(notes)='text' AND length(CAST(notes AS BLOB))<=65536),
            highlight_revision INTEGER NOT NULL DEFAULT 0 CHECK(typeof(highlight_revision)='integer' AND highlight_revision>=0),
            highlight INTEGER NOT NULL DEFAULT 0 CHECK(typeof(highlight)='integer' AND highlight BETWEEN 0 AND 9)
        ) WITHOUT ROWID;",
    )?;
    Ok(())
}

fn live_http_annotations_table_exists(connection: &Connection) -> Result<bool> {
    let mut stmt = connection.prepare(
        "SELECT EXISTS(
            SELECT 1 FROM main.sqlite_schema
            WHERE type='table' AND name='live_http_annotations' COLLATE NOCASE
        )",
    )?;
    Ok(stmt.query_row([], |row| row.get(0))?)
}

fn validate_live_annotation_entry(id: Uuid, entry: &LiveHttpAnnotation) -> Result<()> {
    ensure!(!id.is_nil(), "实时 HTTP 注解包含空 Flow ID");
    ensure!(
        entry.notes_revision <= i64::MAX as u64
            && entry.highlight_revision <= i64::MAX as u64
            && entry.notes.len() <= MAX_LIVE_NOTE_BYTES
            && entry.highlight <= 9
            && (entry.notes_revision > 0 || entry.notes.is_empty())
            && (entry.highlight_revision > 0 || entry.highlight == 0),
        "实时 HTTP 注解 revision、文本长度或颜色无效"
    );
    Ok(())
}

fn decode_live_annotation_row(row: &Row<'_>) -> Result<(Uuid, LiveHttpAnnotation)> {
    ensure!(
        row.get::<_, String>(1)? == "text",
        "实时 HTTP 注解目录键编码无效"
    );
    let flow_raw: String = row.get(0)?;
    let id = Uuid::parse_str(&flow_raw).context("实时 HTTP 注解 Flow ID 无效")?;
    ensure!(!id.is_nil(), "实时 HTTP 注解包含空 Flow ID");
    ensure!(id.to_string() == flow_raw, "实时 HTTP 注解目录键编码无效");
    ensure!(
        row.get::<_, String>(2)? == "integer"
            && row.get::<_, String>(4)? == "text"
            && row.get::<_, String>(7)? == "integer"
            && row.get::<_, String>(9)? == "integer",
        "实时 HTTP 注解 revision、文本长度或颜色无效"
    );
    let notes_revision = u64::try_from(row.get::<_, i64>(3)?)
        .context("实时 HTTP 注解 revision、文本长度或颜色无效")?;
    let notes_len = row.get::<_, i64>(5)?;
    ensure!(
        (0..=MAX_LIVE_NOTE_BYTES as i64).contains(&notes_len),
        "实时 HTTP 注解 revision、文本长度或颜色无效"
    );
    let notes = row
        .get::<_, Option<String>>(6)?
        .context("实时 HTTP 注解 revision、文本长度或颜色无效")?;
    let highlight_revision = u64::try_from(row.get::<_, i64>(8)?)
        .context("实时 HTTP 注解 revision、文本长度或颜色无效")?;
    let highlight = u8::try_from(row.get::<_, i64>(10)?)
        .context("实时 HTTP 注解 revision、文本长度或颜色无效")?;
    let entry = LiveHttpAnnotation {
        notes_revision,
        notes,
        highlight_revision,
        highlight,
    };
    validate_live_annotation_entry(id, &entry)?;
    Ok((id, entry))
}

fn read_legacy_live_http_annotations(
    connection: &Connection,
) -> Result<Option<BTreeMap<Uuid, LiveHttpAnnotation>>> {
    let mut query = connection.prepare(
        "SELECT key, typeof(value),
                CASE WHEN typeof(value)='blob' AND length(value)<=?2 THEN value END
         FROM main.metadata WHERE key=?1 COLLATE BINARY",
    )?;
    let mut rows = query.query(params![
        LIVE_HTTP_ANNOTATIONS_KEY,
        i64::try_from(MAX_LIVE_ANNOTATIONS_BYTES)?
    ])?;
    let Some(row) = rows.next()? else {
        return Ok(None);
    };
    ensure!(
        row.get::<_, String>(0)? == LIVE_HTTP_ANNOTATIONS_KEY,
        "实时 HTTP 注解目录键编码无效"
    );
    ensure!(
        row.get::<_, String>(1)? == "blob",
        "实时 HTTP 注解必须为二进制 JSON"
    );
    let bytes = row
        .get_ref(2)?
        .as_blob()
        .context("实时 HTTP 注解类型无效或超过 8 MiB 限额")?;
    let mut deserializer = serde_json::Deserializer::from_slice(bytes);
    let map = deserializer
        .deserialize_map(LiveAnnotationsVisitor)
        .and_then(|map| {
            deserializer.end()?;
            Ok(map)
        })
        .context("实时 HTTP 注解结构或字段无效")?;
    ensure!(rows.next()?.is_none(), "实时 HTTP 注解记录重复");
    for (&id, entry) in &map {
        validate_live_annotation_entry(id, entry)?;
    }
    Ok(Some(map))
}

fn ensure_live_annotations_within_budget(connection: &Connection) -> Result<()> {
    let total_bytes: i64 = connection.query_row(
        "SELECT coalesce(sum(coalesce(length(CAST(notes AS BLOB)), 0) + ?1), 0)
         FROM main.live_http_annotations",
        [LIVE_ANNOTATION_ROW_OVERHEAD_BYTES as i64],
        |row| row.get(0),
    )?;
    ensure!(
        total_bytes >= 0 && total_bytes <= i64::try_from(MAX_LIVE_ANNOTATIONS_BYTES)?,
        "实时 HTTP 注解超过 8 MiB 限额"
    );
    Ok(())
}

fn migrate_legacy_live_http_annotations(
    transaction: &Transaction<'_>,
    legacy: BTreeMap<Uuid, LiveHttpAnnotation>,
    cancel: &CancellationToken,
) -> Result<()> {
    if !legacy.is_empty() {
        let mut stmt = transaction.prepare(
            "INSERT INTO main.live_http_annotations(
                flow, notes_revision, notes, highlight_revision, highlight
             ) VALUES(?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(flow) DO NOTHING",
        )?;
        for (idx, (id, entry)) in legacy.into_iter().enumerate() {
            if idx.is_multiple_of(256) {
                ensure!(!cancel.is_cancelled(), "实时 HTTP 注解写入已取消");
            }
            if entry.is_default() {
                continue;
            }
            stmt.execute(params![
                id.to_string(),
                i64::try_from(entry.notes_revision)?,
                entry.notes.as_str(),
                i64::try_from(entry.highlight_revision)?,
                i64::from(entry.highlight),
            ])?;
        }
    }
    transaction.execute(
        "DELETE FROM main.metadata WHERE key=?1 COLLATE BINARY",
        [LIVE_HTTP_ANNOTATIONS_KEY],
    )?;
    Ok(())
}

pub(in crate::store) fn read_live_http_annotations(
    connection: &Connection,
) -> Result<BTreeMap<Uuid, LiveHttpAnnotation>> {
    let legacy = read_legacy_live_http_annotations(connection)?;
    if !live_http_annotations_table_exists(connection)? {
        return Ok(legacy.unwrap_or_default());
    }
    let mut map = BTreeMap::new();
    let mut total_bytes = 0usize;
    {
        let mut query = connection.prepare(
            "SELECT flow, typeof(flow),
                    typeof(notes_revision), notes_revision,
                    typeof(notes), length(CAST(notes AS BLOB)),
                    CASE WHEN typeof(notes)='text' AND length(CAST(notes AS BLOB))<=?1 THEN notes END,
                    typeof(highlight_revision), highlight_revision,
                    typeof(highlight), highlight
             FROM main.live_http_annotations",
        )?;
        let mut rows = query.query([MAX_LIVE_NOTE_BYTES as i64])?;
        while let Some(row) = rows.next()? {
            let (id, entry) = decode_live_annotation_row(row)?;
            total_bytes = total_bytes
                .checked_add(entry.notes.len())
                .and_then(|v| v.checked_add(LIVE_ANNOTATION_ROW_OVERHEAD_BYTES))
                .context("实时 HTTP 注解总大小溢出")?;
            ensure!(
                total_bytes <= MAX_LIVE_ANNOTATIONS_BYTES,
                "实时 HTTP 注解超过 8 MiB 限额"
            );
            ensure!(map.insert(id, entry).is_none(), "实时 HTTP 注解记录重复");
        }
    }
    if let Some(legacy_map) = legacy {
        for (id, entry) in legacy_map {
            if let std::collections::btree_map::Entry::Vacant(slot) = map.entry(id) {
                total_bytes = total_bytes
                    .checked_add(entry.notes.len())
                    .and_then(|v| v.checked_add(LIVE_ANNOTATION_ROW_OVERHEAD_BYTES))
                    .context("实时 HTTP 注解总大小溢出")?;
                ensure!(
                    total_bytes <= MAX_LIVE_ANNOTATIONS_BYTES,
                    "实时 HTTP 注解超过 8 MiB 限额"
                );
                slot.insert(entry);
            }
        }
    }
    Ok(map)
}

pub(in crate::store) fn read_live_http_annotation(
    connection: &Connection,
    flow_id: FlowId,
) -> Result<Option<LiveHttpAnnotation>> {
    ensure!(!flow_id.is_nil(), "实时 HTTP 注解包含空 Flow ID");
    let legacy = read_legacy_live_http_annotations(connection)?;
    if live_http_annotations_table_exists(connection)? {
        let mut query = connection.prepare(
            "SELECT flow, typeof(flow),
                    typeof(notes_revision), notes_revision,
                    typeof(notes), length(CAST(notes AS BLOB)),
                    CASE WHEN typeof(notes)='text' AND length(CAST(notes AS BLOB))<=?2 THEN notes END,
                    typeof(highlight_revision), highlight_revision,
                    typeof(highlight), highlight
             FROM main.live_http_annotations
             WHERE flow=?1 COLLATE BINARY",
        )?;
        let mut rows = query.query(params![flow_id.to_string(), MAX_LIVE_NOTE_BYTES as i64])?;
        if let Some(row) = rows.next()? {
            let (id, entry) = decode_live_annotation_row(row)?;
            ensure!(id == flow_id, "实时 HTTP 注解目录键编码无效");
            ensure!(rows.next()?.is_none(), "实时 HTTP 注解记录重复");
            return Ok(Some(entry));
        }
    }
    Ok(legacy.and_then(|mut map| map.remove(&flow_id)))
}

pub(in crate::store) fn read_live_http_annotations_subset(
    connection: &Connection,
    flow_ids: &[FlowId],
) -> Result<BTreeMap<Uuid, LiveHttpAnnotation>> {
    let legacy = read_legacy_live_http_annotations(connection)?;
    if flow_ids.is_empty() {
        return Ok(BTreeMap::new());
    }
    let mut map = BTreeMap::new();
    let table_exists = live_http_annotations_table_exists(connection)?;
    let mut seen = HashSet::with_capacity(flow_ids.len());
    if table_exists {
        let mut query = connection.prepare(
            "SELECT flow, typeof(flow),
                    typeof(notes_revision), notes_revision,
                    typeof(notes), length(CAST(notes AS BLOB)),
                    CASE WHEN typeof(notes)='text' AND length(CAST(notes AS BLOB))<=?2 THEN notes END,
                    typeof(highlight_revision), highlight_revision,
                    typeof(highlight), highlight
             FROM main.live_http_annotations
             WHERE flow=?1 COLLATE BINARY",
        )?;
        for &flow_id in flow_ids {
            ensure!(!flow_id.is_nil(), "实时 HTTP 注解包含空 Flow ID");
            if !seen.insert(flow_id) {
                continue;
            }
            let mut rows =
                query.query(params![flow_id.to_string(), MAX_LIVE_NOTE_BYTES as i64])?;
            if let Some(row) = rows.next()? {
                let (id, entry) = decode_live_annotation_row(row)?;
                ensure!(id == flow_id, "实时 HTTP 注解目录键编码无效");
                ensure!(rows.next()?.is_none(), "实时 HTTP 注解记录重复");
                map.insert(id, entry);
            } else if let Some(entry) = legacy.as_ref().and_then(|m| m.get(&flow_id)) {
                map.insert(flow_id, entry.clone());
            }
        }
    } else if let Some(legacy_map) = legacy {
        for &flow_id in flow_ids {
            ensure!(!flow_id.is_nil(), "实时 HTTP 注解包含空 Flow ID");
            if !seen.insert(flow_id) {
                continue;
            }
            if let Some(entry) = legacy_map.get(&flow_id) {
                map.insert(flow_id, entry.clone());
            }
        }
    } else {
        for &flow_id in flow_ids {
            ensure!(!flow_id.is_nil(), "实时 HTTP 注解包含空 Flow ID");
        }
    }
    Ok(map)
}

pub(in crate::store) fn upsert_live_http_annotations(
    transaction: &Transaction<'_>,
    updates: &[(Uuid, LiveHttpAnnotation)],
    cancel: &CancellationToken,
) -> Result<()> {
    ensure!(!cancel.is_cancelled(), "实时 HTTP 注解写入已取消");
    if updates.is_empty() {
        return Ok(());
    }
    for (id, entry) in updates {
        if entry.is_default() {
            ensure!(!id.is_nil(), "实时 HTTP 注解包含空 Flow ID");
        } else {
            validate_live_annotation_entry(*id, entry)?;
        }
    }
    let legacy = read_legacy_live_http_annotations(transaction)?;
    if !live_http_annotations_table_exists(transaction)? {
        create_live_http_annotations_schema(transaction)?;
    }
    if let Some(legacy_map) = legacy {
        migrate_legacy_live_http_annotations(transaction, legacy_map, cancel)?;
    }
    let mut upsert_stmt = transaction.prepare(
        "INSERT INTO main.live_http_annotations(
            flow, notes_revision, notes, highlight_revision, highlight
         ) VALUES(?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(flow) DO UPDATE SET
            notes_revision = excluded.notes_revision,
            notes = excluded.notes,
            highlight_revision = excluded.highlight_revision,
            highlight = excluded.highlight",
    )?;
    let mut delete_stmt = transaction
        .prepare("DELETE FROM main.live_http_annotations WHERE flow=?1 COLLATE BINARY")?;
    let mut any_upserted = false;
    for (id, entry) in updates {
        ensure!(!cancel.is_cancelled(), "实时 HTTP 注解写入已取消");
        if entry.is_default() {
            delete_stmt.execute([id.to_string()])?;
        } else {
            upsert_stmt.execute(params![
                id.to_string(),
                i64::try_from(entry.notes_revision)?,
                entry.notes.as_str(),
                i64::try_from(entry.highlight_revision)?,
                i64::from(entry.highlight),
            ])?;
            any_upserted = true;
        }
    }
    if any_upserted {
        ensure_live_annotations_within_budget(transaction)?;
    }
    ensure!(!cancel.is_cancelled(), "实时 HTTP 注解写入已取消");
    Ok(())
}

pub(in crate::store) fn write_live_http_annotations(
    transaction: &Transaction<'_>,
    map: &mut BTreeMap<Uuid, LiveHttpAnnotation>,
    cancel: &CancellationToken,
) -> Result<()> {
    map.retain(|_, entry| !entry.is_default());
    let mut total_bytes = 0usize;
    for (&id, entry) in &*map {
        validate_live_annotation_entry(id, entry)?;
        total_bytes = total_bytes
            .checked_add(entry.notes.len())
            .and_then(|v| v.checked_add(LIVE_ANNOTATION_ROW_OVERHEAD_BYTES))
            .context("实时 HTTP 注解总大小溢出")?;
    }
    ensure!(
        total_bytes <= MAX_LIVE_ANNOTATIONS_BYTES,
        "实时 HTTP 注解超过 8 MiB 限额"
    );
    ensure!(!cancel.is_cancelled(), "实时 HTTP 注解写入已取消");
    if !live_http_annotations_table_exists(transaction)? {
        create_live_http_annotations_schema(transaction)?;
    }
    transaction.execute("DELETE FROM main.live_http_annotations", [])?;
    transaction.execute(
        "DELETE FROM main.metadata WHERE key=?1 COLLATE BINARY",
        [LIVE_HTTP_ANNOTATIONS_KEY],
    )?;
    if !map.is_empty() {
        let mut stmt = transaction.prepare(
            "INSERT INTO main.live_http_annotations(
                flow, notes_revision, notes, highlight_revision, highlight
             ) VALUES(?1, ?2, ?3, ?4, ?5)",
        )?;
        for (idx, (id, entry)) in map.iter().enumerate() {
            if idx.is_multiple_of(256) {
                ensure!(!cancel.is_cancelled(), "实时 HTTP 注解写入已取消");
            }
            stmt.execute(params![
                id.to_string(),
                i64::try_from(entry.notes_revision)?,
                entry.notes.as_str(),
                i64::try_from(entry.highlight_revision)?,
                i64::from(entry.highlight),
            ])?;
        }
    }
    ensure!(!cancel.is_cancelled(), "实时 HTTP 注解写入已取消");
    Ok(())
}

pub(in crate::store) fn remove_live_http_annotations(
    transaction: &Transaction<'_>,
    flow_ids: &[FlowId],
) -> Result<()> {
    if flow_ids.is_empty() {
        return Ok(());
    }
    let legacy = read_legacy_live_http_annotations(transaction)?;
    let table_exists = live_http_annotations_table_exists(transaction)?;
    if legacy.is_none() && !table_exists {
        return Ok(());
    }
    if !table_exists {
        create_live_http_annotations_schema(transaction)?;
    }
    if let Some(legacy_map) = legacy {
        migrate_legacy_live_http_annotations(transaction, legacy_map, &CancellationToken::new())?;
    }
    let mut stmt = transaction
        .prepare("DELETE FROM main.live_http_annotations WHERE flow=?1 COLLATE BINARY")?;
    for id in flow_ids {
        stmt.execute([id.to_string()])?;
    }
    Ok(())
}

pub(in crate::store) fn validate_live_proxy_flow(
    connection: &Connection,
    flow_id: FlowId,
) -> Result<()> {
    ensure!(!flow_id.is_nil(), "实时 HTTP 记录 ID 为空");
    let mut stmt = connection.prepare(
        "SELECT CASE WHEN typeof(summary)='blob' AND length(summary)<=?2 THEN summary END
         FROM main.flows WHERE id=?1",
    )?;
    let mut rows = stmt.query(params![
        flow_id.to_string(),
        crate::store::ext_archive::MAX_SUMMARY_BYTES as i64
    ])?;
    let Some(row) = rows.next()? else {
        let site_map: bool = connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM main.sqlite_master WHERE type='table' AND name='site_map_entries')
             AND EXISTS(SELECT 1 FROM main.site_map_entries WHERE id=?1)",
            [flow_id.to_string()], |row| row.get(0),
        )?;
        ensure!(site_map, "HTTP 历史记录 {flow_id} 不存在");
        return Ok(());
    };
    let bytes: Vec<u8> = row
        .get::<_, Option<Vec<u8>>>(0)?
        .context("HTTP 历史记录摘要损坏或超过限额")?;
    let summary: crate::FlowSummary =
        serde_json::from_slice(&bytes).context("HTTP 历史记录摘要 JSON 损坏")?;
    ensure!(
        summary.id == flow_id && summary.source == TrafficSource::Proxy,
        "HTTP 历史记录 {flow_id} 不是 Proxy 实时记录"
    );
    ensure!(rows.next()?.is_none(), "HTTP 历史记录重复");
    Ok(())
}

#[cfg(test)]
mod tests;
