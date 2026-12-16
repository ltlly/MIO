use std::collections::HashMap;

use super::*;
use crate::store::ext_archive::proxy_history::{canonical_item_ids, read_http_item, validate_http_source};
use crate::{ExtHttpNotesBatch, ExtHttpNotesBatchError};

type NoteReceipts = Vec<(Uuid, Uuid, u64)>;

fn owners(
    transaction: &Transaction<'_>,
    ids: &[(Uuid, Uuid)],
    cancel: &CancellationToken,
) -> Result<HashMap<(Uuid, Uuid), Uuid>> {
    ensure!(!cancel.is_cancelled(), "外部归档 HTTP 批量备注已取消");
    ensure!(
        !ids.is_empty() && ids.len() <= 500,
        "外部归档 HTTP 批量备注需要 1–500 个条目"
    );
    let mut seen = HashSet::new();
    let mut sources = HashMap::<_, Vec<_>>::new();
    let mut owners = HashMap::new();
    let mut unique = HashSet::new();
    for &(source, item) in ids {
        ensure!(
            !item.is_nil() && seen.insert((source, item)),
            "外部归档 HTTP 批量备注来源或条目 ID 为空或重复"
        );
        if source.is_nil() {
            validate_live_proxy_flow(transaction, item)?;
            ensure!(
                unique.insert((Uuid::nil(), item)),
                "同一批 外部归档 HTTP 备注包含同一条目的多个目录别名"
            );
            owners.insert((source, item), item);
            continue;
        }
        sources.entry(source).or_default().push(item);
    }
    for (source, ids) in sources {
        ensure!(!cancel.is_cancelled(), "外部归档 HTTP 批量备注已取消");
        validate_http_source(transaction, source)?;
        let found = canonical_item_ids(transaction, source, &ids)?;
        for item in ids {
            let owner = *found.get(&item).context("外部归档 HTTP 批量备注条目未找到")?;
            ensure!(
                unique.insert((source, owner)),
                "同一批 外部归档 HTTP 备注包含同一条目的多个目录别名"
            );
            owners.insert((source, item), owner);
        }
    }
    Ok(owners)
}

fn read_alias(
    transaction: &Transaction<'_>,
    source: Uuid,
    item: Uuid,
    owner: Uuid,
) -> Result<(ExtItem, Value)> {
    let (input, metadata) = read_http_item(transaction, source, item)?;
    validate_notes_item(&input, &metadata)?;
    if item == owner {
        return Ok((input, metadata));
    }
    let (canonical, canonical_metadata) = read_http_item(transaction, source, owner)?;
    validate_notes_item(&canonical, &canonical_metadata)?;
    ensure!(
        metadata["record"]["object"]["address"]
            == canonical_metadata["record"]["object"]["address"]
            && metadata["record"]["mapping"]["value"]["annotations"]["observation"]
                == canonical_metadata["record"]["mapping"]["value"]["annotations"]["observation"],
        "外部归档 HTTP 备注别名不是同一源对象"
    );
    Ok((canonical, canonical_metadata))
}

impl<S: std::ops::Deref<Target = ProjectStore>> crate::store::ExtArchiveRepo<S> {
    pub(crate) fn http_notes_batch(
        &self,
        project: ProjectKey,
        ids: &[(Uuid, Uuid)],
        cancel: &CancellationToken,
    ) -> Result<ExtHttpNotesBatch> {
        ensure!(!cancel.is_cancelled(), "外部归档 HTTP 批量备注读取已取消");
        let transaction = self.0.connection.unchecked_transaction()?;
        project_guard(&transaction, project, self.0.id)?;
        let owners = owners(&transaction, ids, cancel)?;
        let live_ids: Vec<Uuid> = ids
            .iter()
            .filter_map(|&(source, item)| source.is_nil().then_some(item))
            .collect();
        let live_map = if live_ids.is_empty() {
            std::collections::BTreeMap::new()
        } else {
            read_live_http_annotations_subset(&transaction, &live_ids)?
        };
        let mut states = Vec::with_capacity(ids.len());
        let mut common_text: Option<String> = None;
        for &(source, item) in ids {
            ensure!(!cancel.is_cancelled(), "外部归档 HTTP 批量备注读取已取消");
            let note = if source.is_nil() {
                live_map
                    .get(&item)
                    .map_or_else(ExtHttpNotes::default, |entry| ExtHttpNotes {
                        revision: entry.notes_revision,
                        text: entry.notes.clone(),
                    })
            } else {
                let (owner, metadata) =
                    read_alias(&transaction, source, item, owners[&(source, item)])?;
                // Reuse strict UTF-8/source validation without retaining text for the whole selection.
                read_owned(&transaction, &owner, &metadata, false)?
            };
            let has_notes = !note.text.is_empty();
            if states.is_empty() {
                common_text = Some(note.text);
            } else if common_text.as_ref().is_some_and(|text| *text != note.text) {
                common_text = None;
            }
            states.push((source, item, note.revision, has_notes));
        }
        ensure!(!cancel.is_cancelled(), "外部归档 HTTP 批量备注读取已取消");
        transaction.commit()?;
        Ok(ExtHttpNotesBatch {
            states,
            common_text,
        })
    }
}

impl crate::store::ExtArchiveRepo<&mut ProjectStore> {
    pub(crate) fn set_http_notes_batch(
        &mut self,
        project: ProjectKey,
        changes: &[(Uuid, Uuid, u64)],
        text: &str,
        cancel: &CancellationToken,
    ) -> std::result::Result<NoteReceipts, ExtHttpNotesBatchError> {
        let ids: Vec<_> = changes
            .iter()
            .take(501)
            .map(|&(source, item, _)| (source, item))
            .collect();
        let result = (|| {
            ensure!(!cancel.is_cancelled(), "外部归档 HTTP 批量备注修改已取消");
            ensure!(
                !changes.is_empty() && changes.len() <= 500,
                "外部归档 HTTP 批量备注需要 1–500 个条目"
            );
            ensure!(
                text.len() <= MAX_NOTES_BYTES,
                "外部归档 HTTP 备注超过 64 KiB UTF-8 资源限额"
            );
            ensure!(
                changes
                    .iter()
                    .all(|&(_, _, revision)| revision <= i64::MAX as u64),
                "外部归档 HTTP 备注 revision 无效"
            );
            let before_tc = crate::store::query_total_changes(&self.0.connection)?;
            let transaction = self
                .0
                .connection
                .transaction_with_behavior(TransactionBehavior::Immediate)?;
            project_guard(&transaction, project, self.0.id)?;
            let owners = owners(&transaction, &ids, cancel)?;
            let live_ids: Vec<Uuid> = changes
                .iter()
                .filter_map(|&(source, item, _)| source.is_nil().then_some(item))
                .collect();
            let live_map = if live_ids.is_empty() {
                std::collections::BTreeMap::new()
            } else {
                read_live_http_annotations_subset(&transaction, &live_ids)?
            };
            let mut live_updates = Vec::with_capacity(live_ids.len());
            let mut receipts = Vec::with_capacity(changes.len());
            for &(source, item, revision) in changes {
                ensure!(!cancel.is_cancelled(), "外部归档 HTTP 批量备注修改已取消");
                let saved_revision = if source.is_nil() {
                    let mut current = live_map.get(&item).cloned().unwrap_or_default();
                    ensure!(
                        current.notes_revision == revision,
                        "外部归档 HTTP 备注已改变；请确认当前备注后重试"
                    );
                    if current.notes == text {
                        current.notes_revision
                    } else {
                        let next_revision = current.notes_revision + 1;
                        current.notes_revision = next_revision;
                        current.notes = text.into();
                        live_updates.push((item, current));
                        next_revision
                    }
                } else {
                    let (owner, metadata) =
                        read_alias(&transaction, source, item, owners[&(source, item)])?;
                    write(&transaction, &owner, &metadata, revision, text, cancel)?.revision
                };
                receipts.push((source, item, saved_revision));
            }
            if !live_updates.is_empty() {
                upsert_live_http_annotations(&transaction, &live_updates, cancel)?;
            }
            ensure!(!cancel.is_cancelled(), "外部归档 HTTP 批量备注修改已取消");
            transaction.commit()?;
            if changes.iter().any(|&(source, _, _)| !source.is_nil()) {
                self.0.record_site_map_entries_change(before_tc)?;
            } else {
                self.0.record_non_proxy_history_changes(before_tc)?;
            }
            Ok(receipts)
        })();
        result.map_err(|error: anyhow::Error| ExtHttpNotesBatchError {
            message: error.to_string(),
            stored: if cancel.is_cancelled() {
                Vec::new()
            } else {
                self.0
                    .ext_archive()
                    .http_notes_batch(project, &ids, cancel)
                    .map(|batch| batch.states)
                    .unwrap_or_default()
            },
        })
    }
}

#[cfg(test)]
mod tests;
