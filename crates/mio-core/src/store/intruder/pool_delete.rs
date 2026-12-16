use super::*;

impl IntruderSessions {
    pub(in crate::store) fn check_pool_delete_owner(&self, project: ProjectKey) -> Result<()> {
        ensure!(
            self.runs.values().all(|dataset| dataset.owner == project),
            "Intruder Session generation 或项目归属已改变；未删除资源池"
        );
        Ok(())
    }

    pub(in crate::store) fn add_pool_usage(
        &self,
        source: &Transaction<'_>,
        usage: &mut crate::IntruderPoolUsage,
        cancel: &CancellationToken,
    ) -> Result<()> {
        for dataset in self.runs.values() {
            ensure!(!cancel.is_cancelled(), "Intruder 资源池查询已取消");
            validate_ticket(source, dataset.owner.id, dataset)?;
            ensure!(
                dataset.data.run == dataset.run,
                "Intruder RAM 摘要已改变"
            );
            if let Some(id) = dataset.data.run.resource_pool {
                let count = usage
                    .task_counts
                    .get_mut(&id)
                    .context("Intruder 当前资源池缺失")?;
                *count = count.checked_add(1).context("Intruder 任务计数溢出")?;
                usage.requires_confirmation.insert(id);
            }
        }
        Ok(())
    }

    pub(in crate::store) fn preflight_pool_delete(
        &mut self,
        source: &Transaction<'_>,
        from: Uuid,
        to: Uuid,
        cancel: &CancellationToken,
    ) -> Result<()> {
        for dataset in self
            .runs
            .values_mut()
            .filter(|d| d.run.resource_pool == Some(from))
        {
            validate_ticket(source, dataset.owner.id, dataset)?;
            // Existing and replacement UUIDs have the same logical byte length.
            ensure!(
                self.logical_bytes
                    .checked_add(self.reserved_bytes)
                    .is_some_and(|n| n <= self.quota),
                "Intruder Session 配额计量无效；未删除资源池"
            );
            reassign_session(dataset, to, cancel, false, false)?;
        }
        Ok(())
    }

    pub(in crate::store) fn reassign_deleted_pool(
        &mut self,
        source: &Transaction<'_>,
        from: Uuid,
        to: Uuid,
        cancel: &CancellationToken,
        changed: &mut u64,
    ) -> Result<()> {
        for dataset in self
            .runs
            .values_mut()
            .filter(|d| d.run.resource_pool == Some(from))
        {
            ensure!(!cancel.is_cancelled(), "Intruder 资源池删除已取消");
            validate_ticket(source, dataset.owner.id, dataset)?;
            #[cfg(test)]
            let fail_commit = self.fail_pool_delete_commit == Some(dataset.run.id);
            #[cfg(not(test))]
            let fail_commit = false;
            #[cfg(test)]
            if fail_commit {
                self.fail_pool_delete_commit = None;
            }
            reassign_session(dataset, to, cancel, true, fail_commit)?;
            *changed += 1;
        }
        Ok(())
    }
}

fn reassign_session(
    dataset: &mut SessionDataset,
    to: Uuid,
    cancel: &CancellationToken,
    commit: bool,
    fail_commit: bool,
) -> Result<()> {
    ensure!(
        dataset.data.run == dataset.run,
        "Intruder RAM 摘要已改变；未删除资源池"
    );
    #[cfg(test)]
    ensure!(
        !dataset
            .reject_writes
            .load(std::sync::atomic::Ordering::SeqCst),
        "Intruder RAM 只读保护已启用"
    );
    let before = dataset.data.run_mutable_bytes()?;
    let backup_run = dataset.data.run.clone();
    let expected = dataset.data.run.resource_pool_revision;
    let run = match dataset.data.bind_resource_pool(expected, to, cancel) {
        Ok(run) => run,
        Err(err) => {
            dataset.data.run = backup_run;
            return Err(err);
        }
    };
    let after = dataset.data.run_mutable_bytes()?;
    if after != before {
        dataset.data.run = backup_run;
        bail!("Intruder Session 改绑改变逻辑字节数；未提交");
    }
    if commit {
        if fail_commit {
            dataset.data.run = backup_run;
            bail!("injected Session pool delete commit failure");
        }
        if cancel.is_cancelled() {
            dataset.data.run = backup_run;
            bail!("Intruder 资源池删除已取消");
        }
        dataset.run = run;
    } else {
        dataset.data.run = backup_run;
    }
    Ok(())
}

#[cfg(test)]
impl store::IntruderRepo<&mut ProjectStore> {
    pub(crate) fn fail_session_pool_delete_commit(&mut self, id: Uuid) {
        self.0.intruder_sessions.fail_pool_delete_commit = Some(id);
    }
}

impl<'a> store::IntruderRepo<&'a ProjectStore> {
    pub(crate) fn session_summary(self, id: Uuid) -> Option<&'a IntruderRunSummary> {
        self.0
            .intruder_sessions
            .runs
            .get(&id)
            .map(|dataset| &dataset.run)
    }
}
