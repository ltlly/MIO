#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::{
    collections::{HashSet, VecDeque},
    fs::{self, OpenOptions},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use mio_proxy::{CapturedFlow, StreamedResponse};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use tempfile::{NamedTempFile, TempDir};
use tokio_util::sync::CancellationToken;

use crate::{
    ExtHttpHighlightChange, ExtHttpNotesChange, FlowId, FlowRecord, FlowSummary, HttpRequest,
    HttpResponse, IntruderRunSummary, OriginalMessages, Uuid, WebSocketMessage,
    WebSocketNotesChange, Workspace,
};

pub(crate) mod audit;
mod body_codec;
pub(crate) mod ext_archive;
mod ext_direct;
#[cfg(test)]
pub(crate) use ext_archive::http_query::http_history_snapshot;
pub(crate) use ext_archive::http_query::{
    LiveHistoryIndex, http_history_snapshot_cached, search::global_search_snapshot,
};
pub use ext_archive::{inspect_mio_ext_archive, read_mio_ext_websocket_fragment};
pub(crate) use websocket::query::websocket_query_snapshot;
mod flows;
mod heads;
mod intruder;
pub(in crate::store) mod json_validate;
mod lifecycle;
mod messages;
#[cfg(test)]
mod migrate_tests;
mod migrate;
mod metadata;
mod plugin_storage;
pub(crate) mod provenance;
mod repeater_history;
mod resource_pools;
mod save;
mod schema_guard;
mod slim_save;
#[cfg(test)]
mod slim_save_tests;
pub(crate) mod startup_config;
#[cfg(test)]
mod streaming_tests;
pub(crate) mod target_site_map;
#[cfg(test)]
mod tests;
mod websocket;
mod websocket_notes;
#[cfg(test)]
mod workspace_tests;

pub(in crate::store) use body_codec::{
    BODY_CODEC_RAW, decode_message_body, decoded_message_body_len, encode_message_body,
};
use flows::{
    put_current_message, put_message, read_message, read_record, read_response_head,
    request_from_parts, response_from_parts, response_with_stream, state_code,
};
use heads::{OwnedRequestHead, OwnedResponseHead, RequestHead, ResponseHead};
pub(crate) use messages::validate_repeater_completion;
#[cfg(test)]
use messages::write_capture_with_port;
use messages::{
    finish_pending_records, write_record, write_repeater_completion,
};
use save::write_workspace;

const APPLICATION_ID: i32 = 0x4d494f31;
pub(in crate::store) const LEGACY_SCHEMA: i32 = 1;
pub(in crate::store) const SCHEMA: i32 = 2;
const MAX_MESSAGE_HEAD_BYTES: usize = 4 * 1024 * 1024;
pub(super) const FLOW_LISTENER_PORT_COLUMN: &str = "listener_port INTEGER CHECK(listener_port IS NULL OR (typeof(listener_port)='integer' AND listener_port BETWEEN 1 AND 65535))";
pub(super) const FLOW_SOURCE_COLUMN: &str = "source TEXT CHECK(source IS NULL OR (typeof(source)='text' AND source IN ('Proxy','Repeater','Intruder','Scanner','Plugin')))";
pub(super) const FLOW_STATUS_COLUMN: &str = "status INTEGER CHECK(status IS NULL OR (typeof(status)='integer' AND status BETWEEN 100 AND 999))";
pub(super) const FLOW_RESPONSE_BYTES_COLUMN: &str = "response_bytes INTEGER CHECK(response_bytes IS NULL OR (typeof(response_bytes)='integer' AND response_bytes>=0))";
pub(super) const FLOW_ELAPSED_MS_COLUMN: &str = "elapsed_ms INTEGER CHECK(elapsed_ms IS NULL OR (typeof(elapsed_ms)='integer' AND elapsed_ms>=0))";
pub(super) const FLOW_CAPTURE_NUMBER_COLUMN: &str = "capture_number INTEGER CHECK(capture_number IS NULL OR (typeof(capture_number)='integer' AND capture_number>0))";
pub(super) const FLOW_RESPONSE_LENGTH_COLUMN: &str = "response_length INTEGER CHECK(response_length IS NULL OR (typeof(response_length)='integer' AND response_length>=0))";

type NotesSaveReceipt = (
    Vec<(Uuid, u64)>,
    Vec<(Uuid, Uuid, u64)>,
    Vec<(Uuid, Uuid, u64)>,
);
type ProjectSaveReceipt = (PathBuf, u64, NotesSaveReceipt);
type ProjectEdits<'a> = (
    Option<&'a Workspace>,
    &'a [WebSocketNotesChange],
    &'a [ExtHttpNotesChange],
    &'a [ExtHttpHighlightChange],
);

#[derive(Clone, Debug)]
pub(crate) struct CapturedWebSocket {
    pub record: Arc<WebSocketMessage>,
    pub listener_port: Option<u16>,
    pub original_payload: Option<Arc<Vec<u8>>>,
}

impl CapturedWebSocket {
    pub(crate) fn edited_original(&self) -> Option<&[u8]> {
        self.original_payload
            .as_deref()
            .filter(|original| original.as_slice() != self.record.payload.as_slice())
            .map(|original| original.as_slice())
    }
}

#[cfg(test)]
impl From<WebSocketMessage> for CapturedWebSocket {
    fn from(record: WebSocketMessage) -> Self {
        Self {
            record: record.into(),
            listener_port: None,
            original_payload: None,
        }
    }
}

#[derive(Clone)]
pub(crate) enum IntruderMutation {
    Result {
        run: IntruderRunSummary,
        ordinal: u64,
        result: std::result::Result<Box<FlowRecord>, String>,
    },
    State {
        run: IntruderRunSummary,
    },
}

pub(crate) fn check_new_project_path(path: &Path) -> Result<()> {
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let mut candidate = path.as_os_str().to_os_string();
        candidate.push(suffix);
        let candidate = PathBuf::from(candidate);
        match fs::symlink_metadata(&candidate) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Ok(_) => bail!(
                "保存目标或其 SQLite 关联文件已存在：{}；不会覆盖已有数据",
                candidate.display()
            ),
            Err(error) => {
                return Err(error).with_context(|| {
                    format!(
                        "不能确认新项目路径可用：{}；未发布项目",
                        candidate.display()
                    )
                });
            }
        }
    }
    Ok(())
}

pub(crate) fn check_outside_owned_directory(path: &Path, owned: &Path) -> Result<()> {
    let owned = owned.canonicalize().context("不能确认待清理的临时目录")?;
    let input = if path.is_absolute() {
        path.to_owned()
    } else {
        std::env::current_dir()?.join(path)
    };
    let input = match fs::symlink_metadata(&input) {
        Ok(_) => input,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            input.parent().context("项目目标缺少父目录")?.to_owned()
        }
        Err(error) => return Err(error).context("不能确认项目目标归属"),
    };
    let mut pending = vec![input];
    let mut links = std::collections::HashSet::new();
    while let Some(path) = pending.pop() {
        // Resolving only the final target hides aliases that enter owned storage and leave it.
        for ancestor in path.ancestors() {
            let metadata = fs::symlink_metadata(ancestor).context("不能检查项目路径祖先")?;
            let resolved = ancestor.canonicalize().context("不能解析项目路径归属")?;
            ensure!(
                !resolved.starts_with(&owned),
                "项目目标经过待清理的临时目录；请选择其它目录"
            );
            if metadata.file_type().is_symlink() {
                let parent = ancestor
                    .parent()
                    .context("符号链接缺少父目录")?
                    .canonicalize()?;
                let link = parent.join(ancestor.file_name().context("符号链接缺少名称")?);
                if links.insert(link.clone()) {
                    ensure!(links.len() <= 64, "项目路径符号链接过多；未修改项目");
                    let target = fs::read_link(&link).context("不能读取项目路径符号链接")?;
                    pending.push(if target.is_absolute() {
                        target
                    } else {
                        parent.join(target)
                    });
                }
            }
        }
    }
    Ok(())
}

pub(in crate::store) struct WorkspaceCacheEntry {
    pub(in crate::store) data_version: i64,
    pub(in crate::store) schema_version: i64,
    pub(in crate::store) total_changes: i64,
    pub(in crate::store) workspace: Arc<Workspace>,
}

const MAX_HISTORY_DELTA_LOG: usize = 4096;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct LiveHistoryVersion {
    pub(crate) data_version: i64,
    pub(crate) schema_version: i64,
    pub(crate) base_epoch: u64,
    pub(crate) delta_seq: u64,
}

#[derive(Default)]
pub(in crate::store) struct HistoryDeltaTracker {
    initialized: bool,
    base_epoch: u64,
    delta_seq: u64,
    accounted_tc: i64,
    deltas: VecDeque<(u64, FlowId)>,
}

pub(in crate::store) const MAX_SITE_MAP_DELTA_FLOWS: usize = 4096;

#[derive(Default)]
pub(in crate::store) struct SiteMapDeltaState {
    pub(in crate::store) accounted_tc: Option<i64>,
    pub(in crate::store) dirty_flows: HashSet<FlowId>,
    pub(in crate::store) explicit_dirty: bool,
    pub(in crate::store) force_full_rebuild: bool,
}

impl SiteMapDeltaState {
    fn advance_unrelated(&mut self, before_tc: i64, after_tc: i64) {
        if after_tc != before_tc && self.accounted_tc == Some(before_tc) {
            self.accounted_tc = Some(after_tc);
        }
    }

    fn record_flow_changes(&mut self, before_tc: i64, after_tc: i64, flow_ids: &[FlowId]) {
        if after_tc != before_tc && self.accounted_tc == Some(before_tc) {
            if !self.force_full_rebuild {
                if self.dirty_flows.len() + flow_ids.len() <= MAX_SITE_MAP_DELTA_FLOWS {
                    self.dirty_flows.extend(flow_ids.iter().copied());
                } else {
                    self.force_full_rebuild = true;
                    self.dirty_flows.clear();
                }
            }
            self.accounted_tc = Some(after_tc);
        }
    }

    fn record_explicit_change(&mut self, before_tc: i64, after_tc: i64) {
        if after_tc != before_tc && self.accounted_tc == Some(before_tc) {
            self.explicit_dirty = true;
            self.accounted_tc = Some(after_tc);
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
pub(in crate::store) struct ValidatedIntruderRunKey {
    pub data_version: i64,
    pub schema_version: i64,
    pub total_changes: i64,
    pub run_revision: u64,
    pub dispatched: u64,
    pub completed: u64,
    pub state_terminal: bool,
    pub baseline: Option<(u64, bool)>,
}

pub(in crate::store) struct AuditStateCacheEntry {
    pub(in crate::store) data_version: i64,
    pub(in crate::store) schema_version: i64,
    pub(in crate::store) total_changes: i64,
    pub(in crate::store) state: Arc<crate::AuditStateSnapshot>,
    pub(in crate::store) finding_keys: Arc<HashSet<audit::FindingKey>>,
}

pub(in crate::store) struct SiteMapEntriesSummaryCache {
    pub(in crate::store) data_version: i64,
    pub(in crate::store) schema_version: i64,
    pub(in crate::store) total_changes: i64,
    pub(in crate::store) count: usize,
    pub(in crate::store) total_detail_bytes: usize,
    pub(in crate::store) owners: Arc<HashSet<String>>,
}

#[derive(Default)]
pub(in crate::store) struct StoreCache {
    pub(in crate::store) workspace: Option<WorkspaceCacheEntry>,
    pub(in crate::store) audit: Option<AuditStateCacheEntry>,
    pub(in crate::store) site_map_entries_summary: Option<SiteMapEntriesSummaryCache>,
    pub(in crate::store) validated_schema: Option<(i64, i64)>,
    pub(in crate::store) history_deltas: HistoryDeltaTracker,
    pub(in crate::store) validated_intruder_runs:
        std::collections::HashMap<Uuid, ValidatedIntruderRunKey>,
    pub(in crate::store) validated_logger_flows: Option<(i64, i64, i64)>,
    pub(in crate::store) site_map_base: Option<Arc<target_site_map::CachedSiteMapBase>>,
    pub(in crate::store) site_map_deltas: SiteMapDeltaState,
}

pub(in crate::store) fn query_total_changes(conn: &Connection) -> Result<i64> {
    let mut stmt = conn.prepare_cached("SELECT total_changes()")?;
    Ok(stmt.query_row([], |row| row.get(0))?)
}

pub(in crate::store) fn ensure_schema_validated_in_tx(
    cache: &Mutex<StoreCache>,
    tx: &rusqlite::Transaction<'_>,
) -> Result<()> {
    let actual_schema: i32 = tx.pragma_query_value(None, "user_version", |row| row.get(0))?;
    let sv: i64 = tx.pragma_query_value(None, "schema_version", |row| row.get(0))?;
    let dv: i64 = tx.pragma_query_value(None, "data_version", |row| row.get(0))?;
    if actual_schema == SCHEMA
        && cache
            .lock()
            .ok()
            .is_some_and(|g| g.validated_schema == Some((sv, dv)))
    {
        return Ok(());
    }
    schema_guard::validate(tx)?;
    if actual_schema == SCHEMA
        && let Ok(mut g) = cache.lock()
    {
        g.validated_schema = Some((sv, dv));
    }
    Ok(())
}

impl ProjectStore {
    pub(in crate::store) fn advance_workspace_cache_changes(&self, before_tc: i64) -> Result<()> {
        self.advance_unrelated_caches(before_tc, true, true, true)
    }

    pub(in crate::store) fn advance_unrelated_caches(
        &self,
        before_tc: i64,
        keep_workspace: bool,
        keep_audit: bool,
        keep_site_map_summary: bool,
    ) -> Result<()> {
        let after_tc = query_total_changes(&self.connection)?;
        if after_tc != before_tc
            && let Ok(mut g) = self.cache.lock()
        {
            if keep_workspace
                && let Some(entry) = g.workspace.as_mut()
                && entry.total_changes == before_tc
            {
                entry.total_changes = after_tc;
            }
            if keep_audit
                && let Some(entry) = g.audit.as_mut()
                && entry.total_changes == before_tc
            {
                entry.total_changes = after_tc;
            }
            if keep_site_map_summary
                && let Some(entry) = g.site_map_entries_summary.as_mut()
                && entry.total_changes == before_tc
            {
                entry.total_changes = after_tc;
            }
            for entry in g.validated_intruder_runs.values_mut() {
                if entry.total_changes == before_tc {
                    entry.total_changes = after_tc;
                }
            }
            if !(keep_workspace && keep_audit && keep_site_map_summary)
                && let Some(entry) = g.validated_logger_flows.as_mut()
                && entry.2 == before_tc
            {
                entry.2 = after_tc;
            }
        }
        Ok(())
    }

    pub(in crate::store) fn record_non_proxy_history_changes(&self, before_tc: i64) -> Result<()> {
        let after_tc = query_total_changes(&self.connection)?;
        if after_tc != before_tc
            && let Ok(mut g) = self.cache.lock()
        {
            if g.history_deltas.initialized && g.history_deltas.accounted_tc == before_tc {
                g.history_deltas.accounted_tc = after_tc;
            }
            g.site_map_deltas.advance_unrelated(before_tc, after_tc);
            for entry in g.validated_intruder_runs.values_mut() {
                if entry.total_changes == before_tc {
                    entry.total_changes = after_tc;
                }
            }
        }
        Ok(())
    }

    pub(in crate::store) fn record_non_proxy_flow_changes(
        &self,
        before_tc: i64,
        flow_ids: &[FlowId],
    ) -> Result<()> {
        let after_tc = query_total_changes(&self.connection)?;
        if after_tc != before_tc
            && let Ok(mut g) = self.cache.lock()
        {
            if g.history_deltas.initialized && g.history_deltas.accounted_tc == before_tc {
                g.history_deltas.accounted_tc = after_tc;
            }
            g.site_map_deltas
                .record_flow_changes(before_tc, after_tc, flow_ids);
            for entry in g.validated_intruder_runs.values_mut() {
                if entry.total_changes == before_tc {
                    entry.total_changes = after_tc;
                }
            }
        }
        Ok(())
    }

    pub(in crate::store) fn record_site_map_entries_change(&self, before_tc: i64) -> Result<()> {
        let after_tc = query_total_changes(&self.connection)?;
        if after_tc != before_tc
            && let Ok(mut g) = self.cache.lock()
        {
            if g.history_deltas.initialized && g.history_deltas.accounted_tc == before_tc {
                g.history_deltas.accounted_tc = after_tc;
            }
            g.site_map_deltas
                .record_explicit_change(before_tc, after_tc);
            for entry in g.validated_intruder_runs.values_mut() {
                if entry.total_changes == before_tc {
                    entry.total_changes = after_tc;
                }
            }
            if let Some(entry) = g.validated_logger_flows.as_mut()
                && entry.2 == before_tc
            {
                entry.2 = after_tc;
            }
        }
        Ok(())
    }

    pub(in crate::store) fn record_proxy_history_flow_changes(
        &self,
        before_tc: i64,
        flow_ids: &[FlowId],
    ) -> Result<()> {
        let after_tc = query_total_changes(&self.connection)?;
        if let Ok(mut g) = self.cache.lock() {
            let tracker = &mut g.history_deltas;
            if tracker.initialized && tracker.accounted_tc == before_tc {
                if flow_ids.len() + tracker.deltas.len() <= MAX_HISTORY_DELTA_LOG {
                    for &flow_id in flow_ids {
                        tracker.delta_seq = tracker.delta_seq.saturating_add(1);
                        tracker.deltas.push_back((tracker.delta_seq, flow_id));
                    }
                } else {
                    tracker.base_epoch = tracker.base_epoch.saturating_add(1);
                    tracker.deltas.clear();
                }
                tracker.accounted_tc = after_tc;
            }
            g.site_map_deltas
                .record_flow_changes(before_tc, after_tc, flow_ids);
            if after_tc != before_tc {
                for entry in g.validated_intruder_runs.values_mut() {
                    if entry.total_changes == before_tc {
                        entry.total_changes = after_tc;
                    }
                }
            }
        }
        Ok(())
    }

    pub(in crate::store) fn advance_intruder_validation_after_metadata_write(
        &self,
        before_tc: i64,
        touches_flows: bool,
    ) -> Result<()> {
        let after_tc = query_total_changes(&self.connection)?;
        if after_tc != before_tc
            && let Ok(mut g) = self.cache.lock()
        {
            for entry in g.validated_intruder_runs.values_mut() {
                if entry.total_changes == before_tc {
                    entry.total_changes = after_tc;
                }
            }
            if !touches_flows {
                if g.history_deltas.initialized && g.history_deltas.accounted_tc == before_tc {
                    g.history_deltas.accounted_tc = after_tc;
                }
                g.site_map_deltas.advance_unrelated(before_tc, after_tc);
                if let Some(entry) = g.validated_logger_flows.as_mut()
                    && entry.2 == before_tc
                {
                    entry.2 = after_tc;
                }
            }
        }
        Ok(())
    }

    pub(in crate::store) fn record_intruder_run_created(
        &self,
        before_tc: i64,
        run: &crate::IntruderRunSummary,
    ) -> Result<()> {
        let after_tc = query_total_changes(&self.connection)?;
        let dv: i64 = self
            .connection
            .pragma_query_value(None, "data_version", |row| row.get(0))?;
        let sv: i64 = self
            .connection
            .pragma_query_value(None, "schema_version", |row| row.get(0))?;
        if let Ok(mut g) = self.cache.lock() {
            if after_tc != before_tc {
                if g.history_deltas.initialized && g.history_deltas.accounted_tc == before_tc {
                    g.history_deltas.accounted_tc = after_tc;
                }
                g.site_map_deltas.advance_unrelated(before_tc, after_tc);
                for entry in g.validated_intruder_runs.values_mut() {
                    if entry.total_changes == before_tc {
                        entry.total_changes = after_tc;
                    }
                }
                if let Some(entry) = g.validated_logger_flows.as_mut()
                    && entry.2 == before_tc
                {
                    entry.2 = after_tc;
                }
            }
            if run.dispatched == 0 && run.completed == 0 {
                if g.validated_intruder_runs.len() >= 64
                    && !g.validated_intruder_runs.contains_key(&run.id)
                {
                    g.validated_intruder_runs.clear();
                }
                g.validated_intruder_runs.insert(
                    run.id,
                    ValidatedIntruderRunKey {
                        data_version: dv,
                        schema_version: sv,
                        total_changes: after_tc,
                        run_revision: run.revision,
                        dispatched: run.dispatched,
                        completed: run.completed,
                        state_terminal: run.state.is_terminal(),
                        baseline: run.baseline.map(|b| (b.ordinal, b.completed)),
                    },
                );
            }
        }
        Ok(())
    }

    pub(in crate::store) fn record_intruder_run_mutated(
        &self,
        before_tc: i64,
        run: &crate::IntruderRunSummary,
        expected_prev_revision: u64,
        allow_target_update: bool,
        touches_flows: bool,
    ) -> Result<()> {
        let after_tc = query_total_changes(&self.connection)?;
        if after_tc == before_tc {
            return Ok(());
        }
        if let Ok(mut g) = self.cache.lock() {
            let mut remove_target = false;
            for (&id, entry) in &mut g.validated_intruder_runs {
                if id == run.id {
                    if allow_target_update
                        && entry.total_changes == before_tc
                        && entry.run_revision == expected_prev_revision
                    {
                        entry.total_changes = after_tc;
                        entry.run_revision = run.revision;
                        entry.dispatched = run.dispatched;
                        entry.completed = run.completed;
                        entry.state_terminal = run.state.is_terminal();
                        entry.baseline = run.baseline.map(|b| (b.ordinal, b.completed));
                    } else {
                        remove_target = true;
                    }
                } else if entry.total_changes == before_tc {
                    entry.total_changes = after_tc;
                }
            }
            if remove_target {
                g.validated_intruder_runs.remove(&run.id);
            }
            if !touches_flows {
                if g.history_deltas.initialized && g.history_deltas.accounted_tc == before_tc {
                    g.history_deltas.accounted_tc = after_tc;
                }
                g.site_map_deltas.advance_unrelated(before_tc, after_tc);
                if let Some(entry) = g.validated_logger_flows.as_mut()
                    && entry.2 == before_tc
                {
                    entry.2 = after_tc;
                }
            }
        }
        Ok(())
    }

    pub(in crate::store) fn record_intruder_run_removed(
        &self,
        before_tc: i64,
        run_id: Uuid,
        deletes_only_flows: bool,
    ) -> Result<()> {
        let after_tc = query_total_changes(&self.connection)?;
        if after_tc != before_tc
            && let Ok(mut g) = self.cache.lock()
        {
            g.validated_intruder_runs.remove(&run_id);
            for entry in g.validated_intruder_runs.values_mut() {
                if entry.total_changes == before_tc {
                    entry.total_changes = after_tc;
                }
            }
            if deletes_only_flows
                && let Some(entry) = g.validated_logger_flows.as_mut()
                && entry.2 == before_tc
            {
                entry.2 = after_tc;
            }
        }
        Ok(())
    }

    pub(in crate::store) fn record_intruder_runs_recovered(
        &self,
        before_tc: i64,
        modified_run_ids: &[Uuid],
    ) -> Result<()> {
        let after_tc = query_total_changes(&self.connection)?;
        if after_tc != before_tc
            && let Ok(mut g) = self.cache.lock()
        {
            for id in modified_run_ids {
                g.validated_intruder_runs.remove(id);
            }
            for entry in g.validated_intruder_runs.values_mut() {
                if entry.total_changes == before_tc {
                    entry.total_changes = after_tc;
                }
            }
        }
        Ok(())
    }

    pub(crate) fn snapshot_history_version(&self) -> Result<LiveHistoryVersion> {
        let dv: i64 = self
            .connection
            .pragma_query_value(None, "data_version", |row| row.get(0))?;
        let sv: i64 = self
            .connection
            .pragma_query_value(None, "schema_version", |row| row.get(0))?;
        let tc = query_total_changes(&self.connection)?;
        let mut g = self
            .cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let tracker = &mut g.history_deltas;
        if !tracker.initialized {
            tracker.initialized = true;
            tracker.accounted_tc = tc;
        } else if tracker.accounted_tc != tc {
            // An untracked or bulk SQL mutation occurred on this connection; force full rebuild.
            tracker.base_epoch = tracker.base_epoch.saturating_add(1);
            tracker.deltas.clear();
            tracker.accounted_tc = tc;
        }
        Ok(LiveHistoryVersion {
            data_version: dv,
            schema_version: sv,
            base_epoch: tracker.base_epoch,
            delta_seq: tracker.delta_seq,
        })
    }

    pub(crate) fn proxy_history_deltas_since(
        &self,
        cached: LiveHistoryVersion,
        current: LiveHistoryVersion,
    ) -> Option<Vec<FlowId>> {
        if cached.data_version != current.data_version
            || cached.schema_version != current.schema_version
            || cached.base_epoch != current.base_epoch
            || current.delta_seq < cached.delta_seq
        {
            return None;
        }
        if cached.delta_seq == current.delta_seq {
            return Some(Vec::new());
        }
        let g = self.cache.lock().ok()?;
        let tracker = &g.history_deltas;
        if !tracker.initialized || tracker.base_epoch != current.base_epoch {
            return None;
        }
        let first_seq = tracker.deltas.front()?.0;
        if first_seq > cached.delta_seq.saturating_add(1) {
            return None;
        }
        let mut seen = HashSet::new();
        let mut ids = Vec::new();
        for &(seq, id) in &tracker.deltas {
            if seq > cached.delta_seq && seq <= current.delta_seq && seen.insert(id) {
                ids.push(id);
            }
        }
        Some(ids)
    }
}

#[derive(Clone)]
pub(crate) struct ProjectBackupSource {
    pub(in crate::store) id: Uuid,
    pub(in crate::store) source_path: PathBuf,
    pub(in crate::store) temp_root: Option<PathBuf>,
}

pub(crate) struct ProjectStore {
    cache: Mutex<StoreCache>,
    connection: Connection,
    pub id: Uuid,
    pub path: Option<PathBuf>,
    temporary: Option<TempDir>,
    intruder_sessions: intruder::IntruderSessions,
}

macro_rules! define_store_repo {
    ($($name:ident => ($read_fn:ident, $write_fn:ident)),* $(,)?) => {
        $(
            #[repr(transparent)]
            pub(crate) struct $name<S>(pub(in crate::store) S);
        )*

        impl ProjectStore {
            $(
                pub(crate) fn $read_fn(&self) -> $name<&Self> {
                    $name(self)
                }

                pub(crate) fn $write_fn(&mut self) -> $name<&mut Self> {
                    $name(self)
                }
            )*
        }
    };
}

define_store_repo!(
    FlowsRepo => (flows, flows_mut),
    IntruderRepo => (intruder, intruder_mut),
    AuditRepo => (audit, audit_mut),
    ExtArchiveRepo => (ext_archive, ext_archive_mut),
    WebSocketRepo => (websocket, websocket_mut),
    SiteMapRepo => (site_map, site_map_mut),
    RepeaterHistoryRepo => (repeater_history, repeater_history_mut),
    ResourcePoolsRepo => (resource_pools, resource_pools_mut),
    PluginStorageRepo => (plugin_storage, plugin_storage_mut),
    MetadataRepo => (metadata, metadata_mut),
);

#[cfg(test)]
mod test_compat;
