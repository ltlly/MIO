use super::super as store;
use super::*;
use crate::{FlowId, IntruderRetention, IntruderRetentionReceipt, OriginalMessages, ProjectKey};

mod convert;
#[path = "pool_delete.rs"]
mod pool_delete;
mod project;
#[path = "session.rs"]
mod session;
mod session_data;
mod session_views;

#[cfg(test)]
mod tests;

#[cfg(test)]
use convert::{DATA_SELECTORS as DATA, select};
pub(in crate::store::intruder) use convert::strict_json;
use convert::{
    dataset_logical_bytes, ensure_no_run_rows, has_flow, retirement_bytes, same_flow, ticket_bytes,
    validate_dataset, validate_dataset_snapshot, validate_ticket, validate_workspace_links,
};
use session_data::SessionData;
#[cfg(test)]
pub(in crate::store) use session_data::SessionWriteHook;

// MIO logical SQL-data limits, not External defaults or a process RSS guarantee.
const SESSION_LOGICAL_QUOTA: u64 = 64 * 1024 * 1024;
const MAX_SESSION_DATASETS: usize = 64;
const OWNERSHIP_BYTES: u64 = 256;
const ROW_ACCOUNTING_BYTES: u64 = 64;

pub(in crate::store::intruder) struct SessionDataset {
    pub(super) data: SessionData,
    owner: ProjectKey,
    pub(in crate::store::intruder) run: IntruderRunSummary,
    logical_bytes: u64,
    // Only these exact pre-existing disk identities may be reused during promotion.
    disk_flows: BTreeSet<FlowId>,
    disk_ticket: Option<(u64, i64)>,
    reservations: BTreeMap<u64, session::Reservation>,
    state_reserve: u64,
    // A ticketed snapshot can only be reactivated by its explicit one-time baseline admission.
    reactivated_baseline: Option<u64>,
    #[cfg(test)]
    pub(in crate::store::intruder) reject_writes: std::sync::atomic::AtomicBool,
    #[cfg(test)]
    pub(in crate::store::intruder) write_hook: std::sync::Mutex<Option<session_data::SessionWriteHook>>,
    #[cfg(test)]
    pub(in crate::store::intruder) body_reads: std::sync::atomic::AtomicUsize,
}

pub(in crate::store) struct IntruderSessions {
    pub(in crate::store::intruder) runs: BTreeMap<Uuid, SessionDataset>,
    logical_bytes: u64,
    quota: u64,
    reserved_bytes: u64,
    #[cfg(test)]
    fail_pool_delete_commit: Option<Uuid>,
}

impl Default for IntruderSessions {
    fn default() -> Self {
        Self {
            runs: BTreeMap::new(),
            logical_bytes: 0,
            quota: SESSION_LOGICAL_QUOTA,
            reserved_bytes: 0,
            #[cfg(test)]
            fail_pool_delete_commit: None,
        }
    }
}

impl IntruderSessions {
    pub(in crate::store) fn contains(&self, id: Uuid) -> bool {
        self.runs.contains_key(&id)
    }

    fn remove(&mut self, id: Uuid) {
        let removed = self.runs.remove(&id).expect("Session dataset is owned");
        self.logical_bytes -= removed.logical_bytes;
        self.reserved_bytes -= removed.state_reserve
            + removed
                .reservations
                .values()
                .map(|reservation| reservation.bytes)
                .sum::<u64>();
    }
}

pub(in crate::store) fn ensure_resource_pools_unreferenced(
    connection: &Transaction<'_>,
    sessions: &IntruderSessions,
    removed: &BTreeSet<Uuid>,
    cancel: &CancellationToken,
) -> Result<()> {
    let workspace = store::metadata::workspace_for_update(connection)?;
    for tab in workspace
        .intruder
        .tabs
        .iter()
        .chain(&workspace.intruder.closed)
    {
        ensure!(
            tab.spec
                .resource_pool
                .as_ref()
                .is_none_or(|selection| !removed.contains(&selection.id())),
            "Intruder 资源池仍被工作标签引用；未删除"
        );
    }
    ensure_no_pool_references(connection, None, removed, cancel)?;
    for dataset in sessions.runs.values() {
        validate_ticket(connection, dataset.owner.id, dataset)?;
        dataset.data.ensure_no_pool_references(removed, cancel)?;
    }
    Ok(())
}

impl<S: std::ops::Deref<Target = ProjectStore>> store::IntruderRepo<S> {
    pub(in crate::store) fn validate_session_snapshot(&self, reopened: &ProjectStore) -> Result<()> {
        if self.0.intruder_sessions.runs.is_empty() {
            return Ok(());
        }
        let source = self.0.connection.unchecked_transaction()?;
        let destination = reopened.connection.unchecked_transaction()?;
        ensure!(
            store::resource_pools::read(&source)? == store::resource_pools::read(&destination)?,
            "另存为的 Intruder 资源池目录已改变；Session 数据保留"
        );
        for dataset in self.0.intruder_sessions.runs.values() {
            validate_pool_binding(&source, &dataset.run)?;
            validate_ticket(&source, self.0.id, dataset)?;
            validate_ticket(&destination, self.0.id, dataset)?;
            for flow in dataset.data.flow_ids_in_order() {
                ensure!(
                    same_flow(&source, &destination, flow, true)?,
                    "另存为的 Intruder 共享流量或 ID 归属已改变；原项目与 Session 数据保留"
                );
            }
        }
        destination.commit()?;
        source.commit()?;
        Ok(())
    }

    /// New/Open must refuse before replacing a store that still owns Session datasets.
    pub fn require_sessions_resolved(&self) -> Result<()> {
        ensure!(
            self.0.intruder_sessions.runs.is_empty(),
            "仍有 Intruder Session 数据；请显式保存到项目或丢弃后再新建/打开项目（普通保存不会转换）"
        );
        Ok(())
    }

    pub fn check_session_owner(&self, project: ProjectKey, id: Uuid) -> Result<()> {
        ensure!(
            project.id == self.0.id,
            "Intruder 项目归属不匹配；数据保留"
        );
        if let Some(dataset) = self.0.intruder_sessions.runs.get(&id) {
            ensure!(
                dataset.owner == project,
                "Intruder Session generation 或项目归属已改变"
            );
        }
        Ok(())
    }
}

impl store::IntruderRepo<&mut ProjectStore> {
    pub fn rename_run(
        &mut self,
        project: ProjectKey,
        id: Uuid,
        expected_title_revision: u64,
        title: &str,
        cancel: &CancellationToken,
    ) -> Result<IntruderRunSummary> {
        self.0.intruder().check_session_owner(project, id)?;
        ensure!(
            title.len() <= MAX_TITLE_BYTES,
            "Intruder 任务名称超过 4096 字节；名称未改变"
        );
        ensure!(!cancel.is_cancelled(), "Intruder 重命名已取消；名称未改变");
        let Some(dataset) = self.0.intruder_sessions.runs.get_mut(&id) else {
            let before_tc = store::query_total_changes(&self.0.connection)?;
            let transaction = self
                .0
                .connection
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            ensure!(
                store::metadata::project_id(&transaction)? == project.id,
                "Intruder 项目归属已改变；名称未改变"
            );
            let run = rename_run(&transaction, id, expected_title_revision, title, cancel)?;
            transaction.commit()?;
            self.0
                .advance_intruder_validation_after_metadata_write(before_tc, false)?;
            return Ok(run);
        };
        let ticket = self.0.connection.unchecked_transaction()?;
        validate_ticket(&ticket, self.0.id, dataset)?;
        ticket.commit()?;
        ensure!(
            dataset.data.run == dataset.run,
            "Intruder RAM 摘要已改变；名称未改变"
        );
        let previous_bytes = u64::try_from(dataset.run.title.len())?;
        let new_bytes = u64::try_from(title.len())?;
        let logical_bytes = dataset
            .logical_bytes
            .checked_sub(previous_bytes)
            .and_then(|bytes| bytes.checked_add(new_bytes))
            .context("Intruder Session 名称配额计量溢出")?;
        let total_bytes = self
            .0
            .intruder_sessions
            .logical_bytes
            .checked_sub(dataset.logical_bytes)
            .and_then(|bytes| bytes.checked_add(logical_bytes))
            .context("Intruder Session 总配额计量溢出")?;
        ensure!(
            total_bytes
                .checked_add(self.0.intruder_sessions.reserved_bytes)
                .is_some_and(|bytes| bytes <= self.0.intruder_sessions.quota),
            "Intruder Session 逻辑 RAM 数据配额不足；名称未改变"
        );
        #[cfg(test)]
        ensure!(
            !dataset
                .reject_writes
                .load(std::sync::atomic::Ordering::SeqCst),
            "Intruder Session 只读保护已启用；名称未改变"
        );
        #[cfg(test)]
        let hook = dataset
            .write_hook
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let mut run = dataset.data.rename(
            expected_title_revision,
            title,
            cancel,
            #[cfg(test)]
            hook.as_ref(),
        )?;
        run.retention = IntruderRetention::Session;
        dataset.run = run.clone();
        dataset.logical_bytes = logical_bytes;
        self.0.intruder_sessions.logical_bytes = total_bytes;
        Ok(run)
    }

    #[cfg(test)]
    pub fn set_session_quota(&mut self, bytes: u64) {
        assert!(self.0.intruder_sessions.runs.is_empty());
        self.0.intruder_sessions.quota = bytes;
    }

    /// Promotion permits a healthy Running/Paused Session snapshot; reverse transfer remains terminal.
    /// The caller excludes pending recovery and validates active request ownership and ProjectKey.
    pub fn set_retention(
        &mut self,
        project: ProjectKey,
        id: Uuid,
        expected_revision: u64,
        retention: IntruderRetention,
        workspace: Workspace,
        cancel: &CancellationToken,
    ) -> Result<IntruderRetentionReceipt> {
        self.0.intruder().check_session_owner(project, id)?;
        ensure!(!cancel.is_cancelled(), "Intruder 保留切换已取消；数据保留");
        match retention {
            IntruderRetention::Session => {
                ensure!(
                    !self.0.intruder_sessions.contains(id),
                    "Intruder 已在 Session；未重复应用工作区修改"
                );
                self.move_to_session(project, id, expected_revision, workspace, cancel)
            }
            IntruderRetention::Project => {
                ensure!(
                    self.0.intruder_sessions.contains(id),
                    "Intruder 不在 Session；未重复应用工作区修改"
                );
                self.promote_session(id, expected_revision, workspace, cancel)
            }
        }
    }
}
