use super::*;

#[derive(Clone, Copy)]
enum SessionMutationScope<'a> {
    RunOnly,
    SingleResult {
        ordinal: u64,
        terminal: bool,
        flow: Option<FlowId>,
    },
    ResultAnnotations(&'a [u64]),
}

impl store::IntruderRepo<&mut ProjectStore> {
    /// Reserves the request plus the maximum legal response before any socket is created.
    /// False means outstanding reservations may free enough space; the caller must wait for a completion.
    pub fn preflight_result(
        &mut self,
        id: Uuid,
        ordinal: u64,
        record: &FlowRecord,
    ) -> Result<bool> {
        let Some(dataset) = self.0.intruder_sessions.runs.get(&id) else {
            return Ok(true);
        };
        require_session_mutation(dataset, Some(ordinal))?;
        if dataset.disk_ticket.is_some() {
            let ticket = self.0.connection.unchecked_transaction()?;
            validate_ticket(&ticket, self.0.id, dataset)?;
        }
        validate_record(record)?;
        ensure!(
            record.summary.state == FlowState::Pending && record.response.is_none(),
            "Intruder 预留必须对应未发送请求"
        );
        ensure!(
            dataset.run.state == IntruderRunState::Running && ordinal == dataset.run.dispatched,
            "Intruder 预留序号或状态无效"
        );
        if let Some(reservation) = dataset.reservations.get(&ordinal) {
            ensure!(
                reservation.flow == record.summary.id,
                "Intruder 预留请求身份已改变"
            );
            return Ok(true);
        }
        ensure!(
            !has_flow(&self.0.connection, record.summary.id)?,
            "Intruder Session flow ID 与磁盘冲突"
        );
        for other in self.0.intruder_sessions.runs.values() {
            ensure!(
                !other.data.has_flow(record.summary.id),
                "Intruder Session flow ID 已存在"
            );
        }
        let summary = serde_json::to_vec(&record.summary)?.len();
        let head = serde_json::to_vec(&store::RequestHead::from(&record.request))?.len();
        let bytes = (summary
            + head
            + record.request.body.len()
            + record.summary.url.len()
            + record.summary.method.len()
            + 1024) as u64
            + COMPLETION_RESERVE;
        let used = self.0.intruder_sessions.logical_bytes + self.0.intruder_sessions.reserved_bytes;
        if bytes > self.0.intruder_sessions.quota.saturating_sub(used) {
            let releasable = self
                .0
                .intruder_sessions
                .runs
                .values()
                .flat_map(|dataset| dataset.reservations.values())
                .map(|reservation| reservation.bytes)
                .sum::<u64>();
            ensure!(
                releasable > 0
                    && bytes
                        <= self
                            .0
                            .intruder_sessions
                            .quota
                            .saturating_sub(used - releasable),
                "Intruder Session 容量不足以保留完整响应；未发送请求，请保存或丢弃已有攻击"
            );
            return Ok(false);
        }
        self.0.intruder_sessions.reserved_bytes += bytes;
        self.0
            .intruder_sessions
            .runs
            .get_mut(&id)
            .unwrap()
            .reservations
            .insert(
                ordinal,
                Reservation {
                    bytes,
                    flow: record.summary.id,
                },
            );
        Ok(true)
    }

    pub(in crate::store) fn write_session_result_with_reason_phrase(
        &mut self,
        id: Uuid,
        ordinal: u64,
        result: std::result::Result<&FlowRecord, &str>,
        reason_phrase: Option<&[u8]>,
    ) -> Result<IntruderRunSummary> {
        let terminal = result
            .as_ref()
            .map_or(true, |record| is_flow_terminal(&record.summary.state));
        let flow = result.as_ref().ok().map(|record| record.summary.id);
        #[cfg(test)]
        let hook = self.0.intruder_sessions.runs.get(&id).and_then(|d| {
            d.write_hook
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
        });
        let (_, run) = self.mutate_session(
            id,
            SessionMutationScope::SingleResult {
                ordinal,
                terminal,
                flow,
            },
            |data| {
                let run = data.write_result_with_reason_phrase(
                    ordinal,
                    result,
                    reason_phrase,
                    #[cfg(test)]
                    hook.as_ref(),
                )?;
                Ok(((), run))
            },
        )?;
        Ok(run)
    }

    pub(in crate::store) fn write_session_state(
        &mut self,
        id: Uuid,
        state: IntruderRunState,
    ) -> Result<IntruderRunSummary> {
        let (_, run) = self.mutate_session(id, SessionMutationScope::RunOnly, |data| {
            let run = data.write_state(state)?;
            Ok(((), run))
        })?;
        Ok(run)
    }

    pub(in crate::store) fn write_session_result_notes(
        &mut self,
        id: Uuid,
        ordinal: u64,
        expected_notes_revision: u64,
        notes: &[u8],
        cancel: &CancellationToken,
    ) -> Result<(u64, Vec<u8>)> {
        ensure!(
            !cancel.is_cancelled(),
            "Intruder 结果备注修改已取消；数据保留"
        );
        ensure!(
            notes.len() <= MAX_ERROR_BYTES,
            "Intruder 结果备注超过 64 KiB 字节限额"
        );
        let (saved, _run) = self.mutate_session(
            id,
            SessionMutationScope::ResultAnnotations(&[ordinal]),
            |data| {
                let saved =
                    data.write_result_notes(ordinal, expected_notes_revision, notes, cancel)?;
                let run = data.run.clone();
                Ok((saved, run))
            },
        )?;
        Ok(saved)
    }

    pub(in crate::store) fn write_session_result_highlight(
        &mut self,
        id: Uuid,
        entries: &[(u64, u64)],
        highlight: Option<u8>,
        cancel: &CancellationToken,
    ) -> Result<Vec<(u64, u64)>> {
        ensure!(
            !cancel.is_cancelled(),
            "Intruder 结果高亮修改已取消；数据保留"
        );
        let mut ordinals: Vec<u64> = entries.iter().map(|&(ord, _)| ord).collect();
        ordinals.sort_unstable();
        ordinals.dedup();
        let (saved, _run) = self.mutate_session(
            id,
            SessionMutationScope::ResultAnnotations(&ordinals),
            |data| {
                let saved = data.write_result_highlights(entries, highlight, cancel)?;
                let run = data.run.clone();
                Ok((saved, run))
            },
        )?;
        Ok(saved)
    }

    fn mutate_session<T>(
        &mut self,
        id: Uuid,
        scope: SessionMutationScope<'_>,
        change: impl FnOnce(
            &mut super::super::session_data::SessionData,
        ) -> Result<(T, IntruderRunSummary)>,
    ) -> Result<(T, IntruderRunSummary)> {
        let dataset = self
            .0
            .intruder_sessions
            .runs
            .get_mut(&id)
            .context("Intruder Session 不存在")?;
        let single_result = match scope {
            SessionMutationScope::SingleResult {
                ordinal,
                terminal,
                flow,
            } => Some((ordinal, terminal, flow)),
            SessionMutationScope::RunOnly | SessionMutationScope::ResultAnnotations(_) => None,
        };
        require_session_mutation(dataset, single_result.map(|(ordinal, _, _)| ordinal))?;
        let ticket = if dataset.disk_ticket.is_some() {
            let ticket = self.0.connection.unchecked_transaction()?;
            validate_ticket(&ticket, self.0.id, dataset)?;
            Some(ticket)
        } else {
            None
        };
        #[cfg(test)]
        ensure!(
            !dataset
                .reject_writes
                .load(std::sync::atomic::Ordering::SeqCst),
            "Intruder RAM 只读保护已启用"
        );
        let credit = single_result
            .and_then(|(ordinal, _, _)| dataset.reservations.get(&ordinal))
            .map_or(0, |reservation| reservation.bytes);
        if let Some((ordinal, _, Some(flow))) = single_result {
            let existing = dataset.data.result_summary(ordinal)?;
            ensure!(
                dataset
                    .reservations
                    .get(&ordinal)
                    .is_some_and(|reservation| reservation.flow == flow)
                    || existing.as_ref().is_some_and(|row| {
                        matches!(
                            &row.outcome,
                            IntruderResultOutcome::Flow(summary)
                                if summary.id == flow && is_flow_terminal(&summary.state)
                        )
                    }),
                "Intruder Session 请求缺少完整结果预留"
            );
        }
        let measure = |data: &super::super::session_data::SessionData| -> Result<u64> {
            let mut bytes = data.run_mutable_bytes()?;
            match scope {
                SessionMutationScope::RunOnly => {}
                SessionMutationScope::SingleResult { ordinal, .. } => {
                    bytes = bytes
                        .checked_add(data.result_mutable_bytes(ordinal)?)
                        .context("Intruder RAM 字节计量溢出")?;
                }
                SessionMutationScope::ResultAnnotations(ordinals) => {
                    for &ord in ordinals {
                        bytes = bytes
                            .checked_add(data.result_mutable_bytes(ord)?)
                            .context("Intruder RAM 字节计量溢出")?;
                    }
                }
            }
            Ok(bytes)
        };
        let before = measure(&dataset.data)?;
        let available = self.0.intruder_sessions.quota.saturating_sub(
            self.0.intruder_sessions.logical_bytes + self.0.intruder_sessions.reserved_bytes,
        ) + credit
            + if single_result.is_none() {
                dataset.state_reserve
            } else {
                0
            };
        // Backup only the touched run/results/flow so every Session mutation stays O(1) or O(K).
        let backup_run = dataset.data.run.clone();
        let backup_results: Vec<(u64, Option<super::super::session_data::SessionResultRow>)> =
            match scope {
                SessionMutationScope::RunOnly => Vec::new(),
                SessionMutationScope::SingleResult { ordinal, .. } => {
                    vec![(ordinal, dataset.data.results.get(&ordinal).cloned())]
                }
                SessionMutationScope::ResultAnnotations(ordinals) => ordinals
                    .iter()
                    .map(|&ord| (ord, dataset.data.results.get(&ord).cloned()))
                    .collect(),
            };
        let backup_flow_id = single_result.and_then(|(_, _, f)| f);
        let backup_flow = backup_flow_id.and_then(|fid| dataset.data.flows.get(&fid).cloned());
        let restore_backup = |data: &mut super::super::session_data::SessionData| {
            data.run = backup_run;
            for (ord, prev) in backup_results {
                match prev {
                    Some(r) => {
                        data.results.insert(ord, r);
                    }
                    None => {
                        data.results.remove(&ord);
                    }
                }
            }
            if let Some(fid) = backup_flow_id {
                match backup_flow {
                    Some(f) => {
                        data.flows.insert(fid, f);
                    }
                    None => {
                        data.flows.remove(&fid);
                    }
                }
            }
        };
        let outcome = change(&mut dataset.data);
        let (saved, mut run, after) = match outcome {
            Ok((saved, run)) => {
                let after = measure(&dataset.data)?;
                let growth = after.saturating_sub(before);
                let ok = growth <= available
                    && (!run.state.is_terminal() || dataset.reservations.is_empty());
                if ok {
                    (saved, run, after)
                } else {
                    restore_backup(&mut dataset.data);
                    if growth > available {
                        bail!("Intruder Session 配额不足；原记录保留，未写入磁盘");
                    }
                    bail!("Intruder 终态仍有结果预留");
                }
            }
            Err(err) => {
                restore_backup(&mut dataset.data);
                return Err(err);
            }
        };
        let growth = after.saturating_sub(before);
        let consumed_credit = credit.min(growth);
        if let Some((ordinal, terminal, _)) = single_result {
            if terminal {
                if let Some(reservation) = dataset.reservations.remove(&ordinal) {
                    self.0.intruder_sessions.reserved_bytes -= reservation.bytes;
                }
            } else if let Some(reservation) = dataset.reservations.get_mut(&ordinal) {
                reservation.bytes -= consumed_credit;
                self.0.intruder_sessions.reserved_bytes -= consumed_credit;
            }
        }
        let consumed_state = if single_result.is_none() {
            dataset.state_reserve.min(growth)
        } else {
            0
        };
        dataset.state_reserve -= consumed_state;
        self.0.intruder_sessions.reserved_bytes -= consumed_state;
        if run.state.is_terminal() {
            self.0.intruder_sessions.reserved_bytes -= dataset.state_reserve;
            dataset.state_reserve = 0;
        }
        self.0.intruder_sessions.logical_bytes =
            self.0.intruder_sessions.logical_bytes - before + after;
        dataset.logical_bytes = dataset.logical_bytes - before + after;
        run.retention = IntruderRetention::Session;
        dataset.run = run.clone();
        drop(ticket);
        Ok((saved, run))
    }

    /// Each batch belongs to one Session dataset and is committed only to its RAM state.
    pub(crate) fn retry_session_mutations(
        &mut self,
        mutations: &[IntruderMutation],
        cancel: &CancellationToken,
    ) -> Result<()> {
        let Some(last) = mutations.last() else {
            return Ok(());
        };
        let expected = match last {
            IntruderMutation::Result { run, .. } | IntruderMutation::State { run } => run,
        };
        let id = expected.id;
        let dataset = self
            .0
            .intruder_sessions
            .runs
            .get_mut(&id)
            .context("RAM 恢复不能写入 Project 攻击")?;
        require_session_mutation(dataset, None)?;
        let ticket = if dataset.disk_ticket.is_some() {
            let ticket = self.0.connection.unchecked_transaction()?;
            validate_ticket(&ticket, self.0.id, dataset)?;
            Some(ticket)
        } else {
            None
        };
        #[cfg(test)]
        ensure!(
            !dataset
                .reject_writes
                .load(std::sync::atomic::Ordering::SeqCst),
            "Intruder RAM 只读保护已启用"
        );
        let mut ordinals = BTreeMap::new();
        for mutation in mutations {
            let run = match mutation {
                IntruderMutation::Result {
                    run,
                    ordinal,
                    result,
                } => {
                    require_session_mutation(dataset, Some(*ordinal))?;
                    ordinals.insert(
                        *ordinal,
                        result
                            .as_ref()
                            .map_or(true, |record| is_flow_terminal(&record.summary.state)),
                    );
                    if let Ok(record) = result {
                        let existing = dataset.data.result_summary(*ordinal)?;
                        ensure!(
                            dataset
                                .reservations
                                .get(ordinal)
                                .is_some_and(|reservation| reservation.flow == record.summary.id)
                                || existing.as_ref().is_some_and(|row| {
                                    matches!(
                                        &row.outcome,
                                        IntruderResultOutcome::Flow(summary)
                                            if summary.id == record.summary.id
                                                && is_flow_terminal(&summary.state)
                                    )
                                }),
                            "RAM 恢复预留身份不匹配"
                        );
                    }
                    run
                }
                IntruderMutation::State { run } => run,
            };
            ensure!(
                run.id == id && run.retention == IntruderRetention::Session,
                "RAM 恢复批次必须仅属于一个Session攻击"
            );
        }
        let bytes = |data: &super::super::session_data::SessionData| -> Result<u64> {
            let run_bytes = data.run_mutable_bytes()?;
            ordinals.keys().try_fold(run_bytes, |bytes, ordinal| {
                bytes
                    .checked_add(data.result_mutable_bytes(*ordinal)?)
                    .context("Intruder RAM 字节计量溢出")
            })
        };
        let before = bytes(&dataset.data)?;
        let credit = ordinals
            .keys()
            .filter_map(|ordinal| dataset.reservations.get(ordinal))
            .map(|reservation| reservation.bytes)
            .sum::<u64>();
        let mut staged = dataset.data.clone();
        ensure!(!cancel.is_cancelled(), "Intruder RAM 恢复已取消");
        #[cfg(test)]
        let hook = dataset
            .write_hook
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        staged.write_recovery(
            mutations,
            #[cfg(test)]
            hook.as_ref(),
        )?;
        let after = bytes(&staged)?;
        let available = self.0.intruder_sessions.quota.saturating_sub(
            self.0.intruder_sessions.logical_bytes + self.0.intruder_sessions.reserved_bytes,
        ) + credit
            + dataset.state_reserve;
        ensure!(
            after.saturating_sub(before) <= available,
            "Intruder RAM 恢复容量不足；数据仍保留，未写盘"
        );
        if expected.state.is_terminal() {
            ensure!(
                dataset
                    .reservations
                    .keys()
                    .all(|ordinal| ordinals.get(ordinal) == Some(&true)),
                "Intruder 终态恢复仍有未确认请求"
            );
        }
        ensure!(!cancel.is_cancelled(), "Intruder RAM 恢复已取消");
        dataset.data = staged;
        let mut growth = after.saturating_sub(before);
        for (ordinal, terminal) in ordinals {
            if terminal {
                if let Some(reservation) = dataset.reservations.remove(&ordinal) {
                    self.0.intruder_sessions.reserved_bytes -= reservation.bytes;
                    growth = growth.saturating_sub(reservation.bytes);
                }
            } else if let Some(reservation) = dataset.reservations.get_mut(&ordinal) {
                let consumed = growth.min(reservation.bytes);
                reservation.bytes -= consumed;
                self.0.intruder_sessions.reserved_bytes -= consumed;
                growth -= consumed;
            }
        }
        let consumed_state = growth.min(dataset.state_reserve);
        dataset.state_reserve -= consumed_state;
        self.0.intruder_sessions.reserved_bytes -= consumed_state;
        if expected.state.is_terminal() {
            self.0.intruder_sessions.reserved_bytes -= dataset.state_reserve;
            dataset.state_reserve = 0;
        }
        self.0.intruder_sessions.logical_bytes =
            self.0.intruder_sessions.logical_bytes - before + after;
        dataset.logical_bytes = dataset.logical_bytes - before + after;
        dataset.run = expected.clone();
        drop(ticket);
        Ok(())
    }
}

fn require_session_mutation(dataset: &SessionDataset, ordinal: Option<u64>) -> Result<()> {
    if dataset.disk_ticket.is_some() {
        let slot = dataset
            .reactivated_baseline
            .context("终态 Project 转入的 Session 快照未显式追加基准请求，不能运行写入")?;
        ensure!(
            dataset
                .run
                .baseline
                .is_some_and(|baseline| baseline.ordinal == slot)
                && ordinal.is_none_or(|ordinal| ordinal == slot),
            "Project 转入的 Session 只允许写入显式追加的基准请求；原结果保留"
        );
    }
    Ok(())
}
