use super::*;

pub(in crate::store::intruder) fn sort_by_length(
    rows: &mut [(u64, u64, Option<u64>)],
    ascending: bool,
    check: &dyn Fn() -> Result<()>,
) -> Result<()> {
    let mut comparisons = 0usize;
    let mut aborted = None;
    rows.sort_by(|left, right| {
        if aborted.is_some() {
            return std::cmp::Ordering::Equal;
        }
        comparisons = comparisons.wrapping_add(1);
        if comparisons.is_multiple_of(1024)
            && let Err(error) = check()
        {
            aborted = Some(error);
            return std::cmp::Ordering::Equal;
        }
        let ordering = left.2.cmp(&right.2);
        let ordering = if ascending {
            ordering
        } else {
            ordering.reverse()
        };
        ordering.then_with(|| left.1.cmp(&right.1))
    });
    if let Some(error) = aborted {
        return Err(error);
    }
    Ok(())
}

fn read_response_head(
    statement: &mut rusqlite::Statement<'_>,
    flow: &str,
    expected_status: u16,
    check: &dyn Fn() -> Result<()>,
) -> Result<Option<crate::store::OwnedResponseHead>> {
    check()?;
    let Some(row) = statement
        .query_row(params![flow, MAX_SEARCH_HEAD_BYTES], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, usize>(1)?,
                row.get::<_, Option<Vec<u8>>>(2)?,
            ))
        })
        .optional()?
    else {
        return Ok(None);
    };
    ensure!(
        row.0 == "blob" && row.1 <= MAX_SEARCH_HEAD_BYTES,
        "Intruder 结果响应消息类型或长度无效"
    );
    let head_bytes = row.2.context("Intruder 结果响应头超过 128 KiB 限额")?;
    ensure!(
        head_bytes.len() == row.1,
        "Intruder 结果响应消息长度与摘要不一致"
    );
    let head: crate::store::OwnedResponseHead = retention::strict_json(&head_bytes)?;
    ensure!(
        head.stream.is_none() && head.status == expected_status,
        "Intruder 结果响应状态或流式元数据无效"
    );
    check()?;
    Ok(Some(head))
}

pub(super) fn response_length(
    recovery_responses: &BTreeMap<u64, &crate::HttpResponse>,
    ordinal: u64,
    status: Option<u16>,
    response_bytes: u64,
    flow: Option<&str>,
    message_query: &mut rusqlite::Statement<'_>,
    check: &dyn Fn() -> Result<()>,
) -> Result<Option<u64>> {
    let Some(status) = status else {
        return Ok(None);
    };
    if let Some(&response) = recovery_responses.get(&ordinal) {
        ensure!(
            response.status == status && response.body.len() as u64 == response_bytes,
            "Intruder 恢复响应状态或长度不一致"
        );
        return Ok(Some(crate::http::intruder_response_len(
            response.version,
            response.status,
            response.reason_phrase.as_deref(),
            &response.headers,
            response.body.len() as u64,
        )));
    }
    let flow = flow.context("Intruder 已完成响应缺少关联 flow")?;
    let Some(head) = read_response_head(message_query, flow, status, check)? else {
        bail!("Intruder 结果响应消息缺失");
    };
    Ok(Some(crate::http::intruder_response_len(
        head.version,
        head.status,
        head.reason_phrase.as_deref(),
        &head.headers,
        response_bytes,
    )))
}

fn apply_permutation_in_place<T>(slice: &mut [T], src_for_pos: &mut [usize]) {
    for i in 0..slice.len() {
        let mut cur = i;
        while src_for_pos[cur] != i {
            let next = src_for_pos[cur];
            slice.swap(cur, next);
            src_for_pos[cur] = cur;
            cur = next;
        }
        src_for_pos[cur] = cur;
    }
}

pub(in crate::store::intruder) fn sort_filtered_rows(
    rows: &mut [MatchedResult],
    sort: crate::IntruderResultSort,
    grep_config: &crate::IntruderGrepConfig,
    payload_order: Option<&result_view::PayloadOrder>,
    check: &dyn Fn() -> Result<()>,
) -> Result<()> {
    check()?;
    match sort.column {
        IntruderResultSortColumn::Request => {
            if !sort.ascending {
                rows.reverse();
            }
        }
        IntruderResultSortColumn::Status => {
            let mut comparisons = 0usize;
            let mut aborted = None;
            rows.sort_by(|left, right| {
                if aborted.is_some() {
                    return std::cmp::Ordering::Equal;
                }
                comparisons = comparisons.wrapping_add(1);
                if comparisons.is_multiple_of(1024)
                    && let Err(error) = check()
                {
                    aborted = Some(error);
                    return std::cmp::Ordering::Equal;
                }
                let ordering = left.status.cmp(&right.status);
                let ordering = if sort.ascending {
                    ordering
                } else {
                    ordering.reverse()
                };
                ordering.then_with(|| left.number.cmp(&right.number))
            });
            if let Some(error) = aborted {
                return Err(error);
            }
        }
        IntruderResultSortColumn::Payload => {
            let order = payload_order.expect("payload order loaded");
            let mut comparisons = 0usize;
            let mut aborted = None;
            rows.sort_by(|left, right| {
                if aborted.is_some() {
                    return std::cmp::Ordering::Equal;
                }
                comparisons = comparisons.wrapping_add(1);
                if comparisons.is_multiple_of(1024)
                    && let Err(error) = check()
                {
                    aborted = Some(error);
                    return std::cmp::Ordering::Equal;
                }
                order
                    .compare_indices(left.payload_index, right.payload_index, sort.ascending)
                    .then_with(|| left.number.cmp(&right.number))
            });
            if let Some(error) = aborted {
                return Err(error);
            }
        }
        IntruderResultSortColumn::ResponseReceived => {
            let mut comparisons = 0usize;
            let mut aborted = None;
            rows.sort_by(|left, right| {
                if aborted.is_some() {
                    return std::cmp::Ordering::Equal;
                }
                comparisons = comparisons.wrapping_add(1);
                if comparisons.is_multiple_of(1024)
                    && let Err(error) = check()
                {
                    aborted = Some(error);
                    return std::cmp::Ordering::Equal;
                }
                let ordering = left.response_received.cmp(&right.response_received);
                let ordering = if sort.ascending {
                    ordering
                } else {
                    ordering.reverse()
                };
                ordering.then_with(|| left.number.cmp(&right.number))
            });
            if let Some(error) = aborted {
                return Err(error);
            }
        }
        IntruderResultSortColumn::GrepMatch(idx) => {
            let target = grep_config.match_expressions.get(idx).map(String::as_str);
            let mut keyed: Vec<(bool, u64, usize)> = Vec::with_capacity(rows.len());
            for (i, row) in rows.iter().enumerate() {
                if i.is_multiple_of(1024) {
                    check()?;
                }
                let hit = target.is_some_and(|expr| row.grep_matches.iter().any(|m| m == expr));
                keyed.push((hit, row.number, i));
            }
            let mut comparisons = 0usize;
            let mut aborted = None;
            keyed.sort_by(|left, right| {
                if aborted.is_some() {
                    return std::cmp::Ordering::Equal;
                }
                comparisons = comparisons.wrapping_add(1);
                if comparisons.is_multiple_of(1024)
                    && let Err(error) = check()
                {
                    aborted = Some(error);
                    return std::cmp::Ordering::Equal;
                }
                let ordering = left.0.cmp(&right.0);
                let ordering = if sort.ascending {
                    ordering
                } else {
                    ordering.reverse()
                };
                ordering.then_with(|| left.1.cmp(&right.1))
            });
            if let Some(error) = aborted {
                return Err(error);
            }
            let mut order: Vec<usize> = keyed.into_iter().map(|(_, _, idx)| idx).collect();
            apply_permutation_in_place(rows, &mut order);
        }
        IntruderResultSortColumn::GrepExtract(idx) => {
            let key_label = grep_config
                .extract_rules
                .get(idx)
                .map(crate::IntruderGrepExtractRule::key_label);
            let mut keyed: Vec<(Option<usize>, u64, usize)> = Vec::with_capacity(rows.len());
            for (i, row) in rows.iter().enumerate() {
                if i.is_multiple_of(1024) {
                    check()?;
                }
                let extract_pos = key_label
                    .as_deref()
                    .and_then(|key| row.grep_extracts.iter().position(|(k, _)| k == key));
                keyed.push((extract_pos, row.number, i));
            }
            let mut comparisons = 0usize;
            let mut aborted = None;
            keyed.sort_by(|left, right| {
                if aborted.is_some() {
                    return std::cmp::Ordering::Equal;
                }
                comparisons = comparisons.wrapping_add(1);
                if comparisons.is_multiple_of(1024)
                    && let Err(error) = check()
                {
                    aborted = Some(error);
                    return std::cmp::Ordering::Equal;
                }
                let left_val = left
                    .0
                    .map(|p| rows[left.2].grep_extracts[p].1.as_str());
                let right_val = right
                    .0
                    .map(|p| rows[right.2].grep_extracts[p].1.as_str());
                let ordering = left_val.cmp(&right_val);
                let ordering = if sort.ascending {
                    ordering
                } else {
                    ordering.reverse()
                };
                ordering.then_with(|| left.1.cmp(&right.1))
            });
            if let Some(error) = aborted {
                return Err(error);
            }
            let mut order: Vec<usize> = keyed.into_iter().map(|(_, _, idx)| idx).collect();
            apply_permutation_in_place(rows, &mut order);
        }
        IntruderResultSortColumn::GrepPayload(idx) => {
            let mut comparisons = 0usize;
            let mut aborted = None;
            rows.sort_by(|left, right| {
                if aborted.is_some() {
                    return std::cmp::Ordering::Equal;
                }
                comparisons = comparisons.wrapping_add(1);
                if comparisons.is_multiple_of(1024)
                    && let Err(error) = check()
                {
                    aborted = Some(error);
                    return std::cmp::Ordering::Equal;
                }
                let left_hit = left.grep_payload_hits.get(idx).copied().unwrap_or(false);
                let right_hit = right.grep_payload_hits.get(idx).copied().unwrap_or(false);
                let ordering = left_hit.cmp(&right_hit);
                let ordering = if sort.ascending {
                    ordering
                } else {
                    ordering.reverse()
                };
                ordering.then_with(|| left.number.cmp(&right.number))
            });
            if let Some(error) = aborted {
                return Err(error);
            }
        }
        IntruderResultSortColumn::Length => unreachable!("handled by length sort"),
    }
    check()?;
    Ok(())
}

pub(super) struct ViewRowContext<'a, 'conn> {
    pub run: &'a IntruderRunSummary,
    pub run_id_str: &'a str,
    pub recovery: &'a BTreeMap<u64, &'a IntruderResultSummary>,
    pub recovery_responses: &'a BTreeMap<u64, &'a crate::HttpResponse>,
    pub payloads: &'a mut BTreeMap<u64, Vec<result_view::PayloadSummary>>,
    pub precomputed: &'a mut BTreeMap<u64, super::filters::PrecomputedRowData>,
    pub grep_config: &'a crate::IntruderGrepConfig,
    pub result_query: Option<&'a mut rusqlite::Statement<'conn>>,
    pub annotation_query: Option<&'a mut rusqlite::Statement<'conn>>,
    pub head_query: Option<&'a mut rusqlite::Statement<'conn>>,
    pub full_query: Option<&'a mut rusqlite::Statement<'conn>>,
    pub decoder: &'a mut crate::store::body_codec::ReusableBodyDecoder,
    pub body_buf: &'a mut Vec<u8>,
    pub raw_buf: &'a mut Vec<u8>,
}

pub(super) fn view_row(
    ctx: &mut ViewRowContext<'_, '_>,
    ordinal: u64,
    check: &dyn Fn() -> Result<()>,
) -> Result<Option<IntruderResultViewRow>> {
    let Some(payloads) = ctx.payloads.remove(&ordinal) else {
        return Ok(None);
    };
    let pre = ctx.precomputed.remove(&ordinal);
    let result = if let Some(result) = ctx.recovery.get(&ordinal) {
        Some((*result).clone())
    } else if ordinal == ctx.run.dispatched
        && ctx
            .run
            .baseline
            .is_some_and(|baseline| baseline.ordinal == ordinal)
    {
        None
    } else {
        let result_stmt = ctx
            .result_query
            .as_deref_mut()
            .context("Intruder 查询缺少结果语句")?;
        Some(
            read_result_with_stmt(result_stmt, ctx.run_id_str, ordinal)?
                .context("Intruder 页面结果缺失")?,
        )
    };
    let (response_length, grep_matches, grep_extracts, grep_payload_hits) = match result.as_ref() {
        Some(IntruderResultSummary {
            outcome: IntruderResultOutcome::Flow(summary),
            ..
        }) if summary.status.is_some() => {
            let flow = summary.id.to_string();
            let pre_len = pre.as_ref().and_then(|p| p.response_length);
            let pre_grep = pre.and_then(|p| p.grep);
            if ctx.grep_config.is_empty() {
                let length = match pre_len {
                    Some(len) => len,
                    None => response_length(
                        ctx.recovery_responses,
                        ordinal,
                        summary.status,
                        summary.response_bytes,
                        Some(&flow),
                        ctx.head_query
                            .as_deref_mut()
                            .context("Intruder 查询缺少响应头语句")?,
                        check,
                    )?,
                };
                (length, Vec::new(), Vec::new(), Vec::new())
            } else if let Some((matches, extracts, hits)) = pre_grep {
                let length = match pre_len {
                    Some(len) => len,
                    None => response_length(
                        ctx.recovery_responses,
                        ordinal,
                        summary.status,
                        summary.response_bytes,
                        Some(&flow),
                        ctx.head_query
                            .as_deref_mut()
                            .context("Intruder 查询缺少响应头语句")?,
                        check,
                    )?,
                };
                (length, matches, extracts, hits)
            } else {
                let expected_status = summary.status.expect("status checked");
                let computed_len = if let Some(&response) = ctx.recovery_responses.get(&ordinal) {
                    ensure!(
                        response.status == expected_status
                            && response.body.len() as u64 == summary.response_bytes,
                        "Intruder 恢复响应状态或长度不一致"
                    );
                    let len = crate::http::intruder_response_len(
                        response.version,
                        response.status,
                        response.reason_phrase.as_deref(),
                        &response.headers,
                        response.body.len() as u64,
                    );
                    let chunked = crate::http::write_response_head_into(
                        response.version,
                        response.status,
                        response.reason_phrase.as_deref(),
                        &response.headers,
                        &response.trailers,
                        ctx.raw_buf,
                    );
                    crate::http::append_body_into(
                        ctx.raw_buf,
                        &response.body,
                        &response.trailers,
                        chunked,
                    );
                    len
                } else {
                    let full_stmt = ctx
                        .full_query
                        .as_deref_mut()
                        .context("Intruder grep 查询缺少完整响应语句")?;
                    super::filters::read_search_response_into(
                        full_stmt,
                        ctx.decoder,
                        &flow,
                        expected_status,
                        summary.response_bytes,
                        ctx.body_buf,
                        ctx.raw_buf,
                        check,
                    )?
                };
                let payload_slices: Vec<&[u8]> = payloads
                    .iter()
                    .map(|payload| payload.preview_bytes.as_slice())
                    .collect();
                let (matches, extracts, hits) = crate::intruder::evaluate_grep_row(
                    ctx.raw_buf,
                    ctx.grep_config,
                    &payload_slices,
                );
                (pre_len.flatten().or(Some(computed_len)), matches, extracts, hits)
            }
        }
        _ => (None, Vec::new(), Vec::new(), Vec::new()),
    };
    let (notes, notes_revision, highlight, highlight_revision): (
        Option<Vec<u8>>,
        u64,
        Option<u8>,
        u64,
    ) = if result.is_none() || ctx.recovery.contains_key(&ordinal) {
        (None, 0, None, 0)
    } else {
        ctx.annotation_query
            .as_deref_mut()
            .context("Intruder 查询缺少注解语句")?
            .query_row(params![MAX_ERROR_BYTES, ctx.run_id_str, ordinal], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })
            .optional()?
            .context("Intruder 结果注解行缺失")?
    };
    let notes_preview = notes
        .as_deref()
        .map(|bytes| {
            let text = String::from_utf8_lossy(bytes);
            let cut = text.floor_char_boundary(256.min(text.len()));
            text[..cut].to_owned()
        })
        .unwrap_or_default();
    Ok(Some(IntruderResultViewRow {
        ordinal,
        result,
        payloads: payloads
            .into_iter()
            .map(|payload| IntruderPayloadPreview {
                set_index: payload.selected.set_index,
                payload_index: payload.selected.payload_index,
                raw_bytes: payload.raw_bytes,
                prefix: payload.preview_bytes,
            })
            .collect(),
        response_length,
        notes_revision,
        notes_preview,
        highlight,
        highlight_revision,
        grep_matches,
        grep_extracts,
        grep_payload_hits,
    }))
}

pub(in crate::store::intruder) fn view_row_bytes(row: &IntruderResultViewRow) -> Result<usize> {
    let result = match row.result.as_ref().map(|result| &result.outcome) {
        Some(IntruderResultOutcome::Flow(summary)) => serde_json::to_vec(summary)?.len(),
        Some(IntruderResultOutcome::Rejected(error)) => error.len(),
        None => 0,
    };
    let bytes = row
        .payloads
        .iter()
        .try_fold(result + 64, |bytes, payload| {
            bytes
                .checked_add(payload.prefix.len() + 64)
                .context("Intruder 页面 payload 长度溢出")
        })?;
    let bytes = row.grep_matches.iter().try_fold(bytes, |bytes, matched| {
        bytes
            .checked_add(matched.len())
            .context("Intruder 页面 grep match 长度溢出")
    })?;
    let bytes = row
        .grep_extracts
        .iter()
        .try_fold(bytes, |bytes, (key, value)| {
            bytes
                .checked_add(key.len() + value.len())
                .context("Intruder 页面 grep extract 长度溢出")
        })?;
    bytes
        .checked_add(row.grep_payload_hits.len())
        .context("Intruder 页面 grep payload 长度溢出")?
        .checked_add(row.notes_preview.len())
        .context("Intruder 页面备注预览长度溢出")
}
