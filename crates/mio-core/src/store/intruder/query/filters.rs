use std::collections::{HashMap, HashSet};

use super::page::{response_length, sort_by_length, sort_filtered_rows};
use super::*;

pub(super) type PrecomputedGrep = (Vec<String>, Vec<(String, String)>, Vec<bool>);

pub(super) struct PrecomputedRowData {
    pub response_length: Option<Option<u64>>,
    pub grep: Option<PrecomputedGrep>,
}

pub(super) type MatchingOrdinalsResult = (
    usize,
    Option<usize>,
    Vec<u64>,
    BTreeMap<u64, PrecomputedRowData>,
);

pub(super) fn matching_ordinals(
    connection: &Connection,
    query: &IntruderResultViewQuery,
    run: &IntruderRunSummary,
    recovery: &BTreeMap<u64, &IntruderResultSummary>,
    recovery_responses: &BTreeMap<u64, &crate::HttpResponse>,
    already_validated: bool,
    check: &dyn Fn() -> Result<()>,
) -> Result<MatchingOrdinalsResult> {
    check()?;
    let matcher = search_matcher(&query.filter, check)?;
    let need_grep_filter = query.filter.only_grep_matched && !query.grep_config.is_empty();
    let is_grep_sort = matches!(
        query.sort.column,
        IntruderResultSortColumn::GrepMatch(_)
            | IntruderResultSortColumn::GrepExtract(_)
            | IntruderResultSortColumn::GrepPayload(_)
    );
    let need_grep = need_grep_filter || (is_grep_sort && !query.grep_config.is_empty());
    let pending: Vec<_> = recovery
        .values()
        .map(|row| {
            let (status, flow, response_bytes, elapsed_ms) = match &row.outcome {
                IntruderResultOutcome::Flow(summary) => (
                    summary.status,
                    Some(summary.id.to_string()),
                    summary.response_bytes,
                    Some(summary.elapsed_ms),
                ),
                IntruderResultOutcome::Rejected(_) => (None, None, 0, None),
            };
            (row.ordinal, status, flow, response_bytes, elapsed_ms)
        })
        .collect();
    let pending = serde_json::to_string(&pending)?;
    check()?;
    let baseline = run.baseline.map(|baseline| baseline.ordinal);
    let admitted = baseline.filter(|ordinal| *ordinal == run.dispatched);
    let enabled = query.filter.status_classes;
    let cte = "WITH recovery AS (SELECT json_extract(value,'$[0]') ordinal,json_extract(value,'$[1]') status,json_extract(value,'$[2]') flow,json_extract(value,'$[3]') response_bytes,json_extract(value,'$[4]') elapsed_ms FROM json_each(?2)),
        results AS (
            SELECT r.ordinal,json_extract(CAST(f.summary AS TEXT),'$.status') status,r.flow flow,COALESCE(json_extract(CAST(f.summary AS TEXT),'$.response_bytes'),0) response_bytes,
                CASE WHEN json_extract(CAST(f.summary AS TEXT),'$.status') IS NOT NULL THEN json_extract(CAST(f.summary AS TEXT),'$.elapsed_ms') END response_received,
                (r.notes IS NOT NULL AND length(r.notes)>0) has_notes,
                (r.highlight IS NOT NULL AND r.highlight>0) has_highlight,
                CASE WHEN json_extract(CAST(f.summary AS TEXT),'$.status') IS NOT NULL
                      AND typeof(f.response_length)='integer'
                      AND f.response_length>=COALESCE(json_extract(CAST(f.summary AS TEXT),'$.response_bytes'),0)
                     THEN f.response_length END response_length
            FROM intruder_results r
            LEFT JOIN flows f ON f.id=r.flow WHERE r.run=?1 AND NOT EXISTS(SELECT 1 FROM recovery p WHERE p.ordinal=r.ordinal)
            UNION ALL SELECT ordinal,status,flow,response_bytes,CASE WHEN status IS NOT NULL THEN elapsed_ms END,0,0,NULL FROM recovery
            UNION ALL SELECT ?4,NULL,NULL,0,NULL,0,0,NULL WHERE ?4 IS NOT NULL),
        matching AS (SELECT ordinal,status,flow,response_bytes,response_received,response_length,CASE WHEN ordinal=?3 THEN 0 ELSE ordinal+1-(?3 IS NOT NULL AND ordinal>?3) END number FROM results
            WHERE (status IS NULL OR (?5 AND ?6 AND ?7 AND ?8)
                OR (status BETWEEN 200 AND 299 AND ?5) OR (status BETWEEN 300 AND 399 AND ?6)
                OR (status BETWEEN 400 AND 499 AND ?7) OR (status BETWEEN 500 AND 599 AND ?8))
                AND (?9=0 OR has_notes) AND (?10=0 OR has_highlight))";
    let parameters = params![
        run.id.to_string(),
        pending,
        baseline,
        admitted,
        enabled[0],
        enabled[1],
        enabled[2],
        enabled[3],
        query.filter.only_with_notes,
        query.filter.only_highlighted
    ];
    if matcher.is_some() || need_grep {
        let payload_order = matches!(query.sort.column, IntruderResultSortColumn::Payload)
            .then(|| result_view::payload_order(connection, run, check))
            .transpose()?;
        let mut statement = connection.prepare(&format!(
            "{cte} SELECT ordinal,status,number,flow,response_bytes,response_received FROM matching ORDER BY number ASC"
        ))?;
        let mut result = statement.query(parameters)?;
        let mut candidates = Vec::new();
        while let Some(row) = result.next()? {
            check()?;
            candidates.push(MatchedResult {
                ordinal: row.get(0)?,
                status: row.get(1)?,
                number: row.get(2)?,
                payload_index: None,
                flow: row.get(3)?,
                response_bytes: row.get(4)?,
                response_received: row.get(5)?,
                grep_matches: Vec::new(),
                grep_extracts: Vec::new(),
                grep_payload_hits: Vec::new(),
            });
        }
        drop(result);
        drop(statement);
        let mut payload_map: BTreeMap<u64, Vec<result_view::PayloadSummary>> = BTreeMap::new();
        if need_grep && query.grep_config.grep_payloads && !candidates.is_empty() {
            let all_ordinals: Vec<u64> = candidates.iter().map(|c| c.ordinal).collect();
            let mut idx = 0usize;
            while idx < all_ordinals.len() {
                let chunk = &all_ordinals[idx..(idx + 500).min(all_ordinals.len())];
                let batch = result_view::payload_summaries(connection, run, chunk, check)?;
                ensure!(!batch.is_empty(), "Intruder payload 单行超过分页限额");
                idx += batch.len();
                for row in batch {
                    payload_map.insert(row.ordinal, row.payloads);
                }
            }
        }
        let mut message_query = connection.prepare(FULL_MESSAGE_QUERY)?;
        let mut decoder = crate::store::body_codec::ReusableBodyDecoder::new();
        let mut body_buf = Vec::new();
        let mut raw_buf = Vec::new();
        let mut filtered = Vec::new();
        let mut resp_lengths = HashMap::new();
        for mut candidate in candidates {
            check()?;
            let mut resp_len = None;
            if let Some(expected_status) = candidate.status {
                let len = if let Some(&response) = recovery_responses.get(&candidate.ordinal) {
                    ensure!(
                        response.status == expected_status
                            && response.body.len() as u64 == candidate.response_bytes,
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
                        &mut raw_buf,
                    );
                    crate::http::append_body_into(
                        &mut raw_buf,
                        &response.body,
                        &response.trailers,
                        chunked,
                    );
                    len
                } else {
                    let flow = candidate
                        .flow
                        .as_deref()
                        .context("Intruder 已完成响应缺少关联 flow")?;
                    read_search_response_into(
                        &mut message_query,
                        &mut decoder,
                        flow,
                        expected_status,
                        candidate.response_bytes,
                        &mut body_buf,
                        &mut raw_buf,
                        check,
                    )?
                };
                resp_len = Some(len);
                check()?;
                if let Some(matcher) = &matcher {
                    let matched = matcher.is_match(&raw_buf);
                    check()?;
                    if matched == query.filter.negative_search {
                        continue;
                    }
                }
                if need_grep {
                    let payload_slices: Vec<&[u8]> = payload_map
                        .get(&candidate.ordinal)
                        .map(|list| {
                            list.iter()
                                .map(|item| item.preview_bytes.as_slice())
                                .collect()
                        })
                        .unwrap_or_default();
                    let (grep_matches, grep_extracts, grep_payload_hits) =
                        crate::intruder::evaluate_grep_row(
                            &raw_buf,
                            &query.grep_config,
                            &payload_slices,
                        );
                    if need_grep_filter
                        && grep_matches.is_empty()
                        && grep_extracts.is_empty()
                        && !grep_payload_hits.iter().any(|&hit| hit)
                    {
                        continue;
                    }
                    candidate.grep_matches = grep_matches;
                    candidate.grep_extracts = grep_extracts;
                    candidate.grep_payload_hits = grep_payload_hits;
                }
                check()?;
            } else {
                if matcher.is_some() && !query.filter.negative_search {
                    continue;
                }
                if need_grep_filter {
                    continue;
                }
            }
            if let Some(order) = &payload_order {
                candidate.payload_index = order.request_index(candidate.ordinal)?;
            }
            resp_lengths.insert(candidate.ordinal, resp_len);
            filtered.push(candidate);
        }
        drop(message_query);
        let ordinals: Vec<u64> = if query.sort.column == IntruderResultSortColumn::Length {
            let mut lengths: Vec<(u64, u64, Option<u64>)> = filtered
                .iter()
                .map(|row| {
                    (
                        row.ordinal,
                        row.number,
                        resp_lengths.get(&row.ordinal).copied().flatten(),
                    )
                })
                .collect();
            sort_by_length(&mut lengths, query.sort.ascending, check)?;
            lengths.into_iter().map(|(ordinal, _, _)| ordinal).collect()
        } else {
            sort_filtered_rows(
                &mut filtered,
                query.sort,
                &query.grep_config,
                payload_order.as_ref(),
                check,
            )?;
            filtered.iter().map(|row| row.ordinal).collect()
        };
        let (total, selected_rank, page) = page_from_ordinals(query, ordinals);
        let mut wanted: HashSet<u64> = page.iter().copied().collect();
        if selected_rank.is_some()
            && let Some(selected) = query.selected_ordinal
        {
            wanted.insert(selected);
        }
        let mut precomputed = BTreeMap::new();
        if !wanted.is_empty() {
            for row in filtered {
                if wanted.contains(&row.ordinal) {
                    let response_length = Some(resp_lengths.get(&row.ordinal).copied().flatten());
                    let grep = need_grep.then_some((
                        row.grep_matches,
                        row.grep_extracts,
                        row.grep_payload_hits,
                    ));
                    precomputed.insert(
                        row.ordinal,
                        PrecomputedRowData {
                            response_length,
                            grep,
                        },
                    );
                }
            }
        }
        return Ok((total, selected_rank, page, precomputed));
    }
    if matches!(query.sort.column, IntruderResultSortColumn::Payload) {
        let order = result_view::payload_order(connection, run, check)?;
        let mut statement = connection.prepare(&format!(
            "{cte} SELECT ordinal,number,status,response_length FROM matching ORDER BY number ASC"
        ))?;
        let mut result = statement.query(parameters)?;
        let mut matching = Vec::new();
        while let Some(row) = result.next()? {
            check()?;
            let ordinal = row.get::<_, u64>(0)?;
            let number = row.get::<_, u64>(1)?;
            let has_status = row.get::<_, Option<u16>>(2)?.is_some();
            let stored_len = row.get::<_, Option<u64>>(3)?;
            matching.push((
                ordinal,
                number,
                order.request_index(ordinal)?,
                has_status,
                stored_len,
            ));
        }
        drop(result);
        drop(statement);
        let mut comparisons = 0usize;
        let mut aborted = None;
        matching.sort_by(|left, right| {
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
                .compare_indices(left.2, right.2, query.sort.ascending)
                .then_with(|| left.1.cmp(&right.1))
        });
        if let Some(error) = aborted {
            return Err(error);
        }
        check()?;
        let total = matching.len();
        let selected_rank = query.selected_ordinal.and_then(|selected| {
            matching
                .iter()
                .position(|(ordinal, _, _, _, _)| *ordinal == selected)
        });
        let mut precomputed = BTreeMap::new();
        let ordinals: Vec<u64> = matching
            .iter()
            .skip(query.offset)
            .take(query.limit)
            .map(|&(ordinal, _, _, has_status, stored_len)| {
                if already_validated && (!has_status || stored_len.is_some()) {
                    precomputed.insert(
                        ordinal,
                        PrecomputedRowData {
                            response_length: Some(stored_len),
                            grep: None,
                        },
                    );
                }
                ordinal
            })
            .collect();
        if already_validated && let Some(rank) = selected_rank {
            let (ordinal, _, _, has_status, stored_len) = matching[rank];
            if !has_status || stored_len.is_some() {
                precomputed.insert(
                    ordinal,
                    PrecomputedRowData {
                        response_length: Some(stored_len),
                        grep: None,
                    },
                );
            }
        }
        return Ok((total, selected_rank, ordinals, precomputed));
    }
    let mut use_sql_length_sort = false;
    let total: usize = if matches!(query.sort.column, IntruderResultSortColumn::Length) {
        let (count, needs_fallback): (usize, bool) = if already_validated && recovery.is_empty() {
            connection.query_row(
                &format!(
                    "{cte} SELECT count(*), EXISTS(SELECT 1 FROM matching WHERE status IS NOT NULL AND response_length IS NULL) FROM matching"
                ),
                parameters,
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?
        } else {
            (0, true)
        };
        if !needs_fallback {
            use_sql_length_sort = true;
            count
        } else {
            let mut statement = connection.prepare(&format!(
                "{cte} SELECT ordinal,status,number,flow,response_bytes,response_length FROM matching ORDER BY number ASC"
            ))?;
            let mut result = statement.query(parameters)?;
            let mut matching = Vec::new();
            while let Some(row) = result.next()? {
                check()?;
                matching.push((
                    row.get::<_, u64>(0)?,
                    row.get::<_, Option<u16>>(1)?,
                    row.get::<_, u64>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, u64>(4)?,
                    row.get::<_, Option<u64>>(5)?,
                ));
            }
            drop(result);
            drop(statement);
            let mut message_query: Option<rusqlite::Statement<'_>> = None;
            let mut lengths = Vec::with_capacity(matching.len());
            for (ordinal, status, number, flow, response_bytes, stored_len) in matching {
                check()?;
                let length = if status.is_none() {
                    None
                } else if already_validated
                    && !recovery.contains_key(&ordinal)
                    && let Some(len) = stored_len
                {
                    Some(len)
                } else {
                    let stmt = match message_query.as_mut() {
                        Some(stmt) => stmt,
                        None => message_query.insert(connection.prepare(HEAD_MESSAGE_QUERY)?),
                    };
                    response_length(
                        recovery_responses,
                        ordinal,
                        status,
                        response_bytes,
                        flow.as_deref(),
                        stmt,
                        check,
                    )?
                };
                lengths.push((ordinal, number, length));
            }
            drop(message_query);
            sort_by_length(&mut lengths, query.sort.ascending, check)?;
            let ordinals = lengths.iter().map(|(ordinal, _, _)| *ordinal).collect();
            let (total, selected_rank, page) = page_from_ordinals(query, ordinals);
            let mut wanted: HashSet<u64> = page.iter().copied().collect();
            if selected_rank.is_some()
                && let Some(selected) = query.selected_ordinal
            {
                wanted.insert(selected);
            }
            let mut precomputed = BTreeMap::new();
            if !wanted.is_empty() {
                for (ordinal, _, length) in lengths {
                    if wanted.contains(&ordinal) {
                        precomputed.insert(
                            ordinal,
                            PrecomputedRowData {
                                response_length: Some(length),
                                grep: None,
                            },
                        );
                    }
                }
            }
            return Ok((total, selected_rank, page, precomputed));
        }
    } else {
        connection.query_row(
            &format!("{cte} SELECT count(*) FROM matching"),
            parameters,
            |row| row.get(0),
        )?
    };
    let direction = if query.sort.ascending { "ASC" } else { "DESC" };
    let order = match query.sort.column {
        IntruderResultSortColumn::Request => format!("number {direction}"),
        IntruderResultSortColumn::Status => format!("status {direction},number ASC"),
        IntruderResultSortColumn::Length if use_sql_length_sort => {
            format!("response_length {direction},number ASC")
        }
        IntruderResultSortColumn::ResponseReceived => {
            format!("response_received {direction},number ASC")
        }
        IntruderResultSortColumn::GrepMatch(_)
        | IntruderResultSortColumn::GrepExtract(_)
        | IntruderResultSortColumn::GrepPayload(_) => "number ASC".to_string(),
        IntruderResultSortColumn::Payload | IntruderResultSortColumn::Length => {
            unreachable!("handled above")
        }
    };
    let end = query
        .offset
        .checked_add(query.limit)
        .context("Intruder 分页位置溢出")?;
    let sql = format!(
        "{cte},ranked AS (SELECT ordinal,status,response_length,row_number() OVER(ORDER BY {order})-1 rank FROM matching)
        SELECT ordinal,rank,status,response_length FROM ranked WHERE (rank>=?11 AND rank<?12) OR ordinal=?13 ORDER BY rank"
    );
    let mut statement = connection.prepare(&sql)?;
    let mut result = statement.query(params![
        run.id.to_string(),
        pending,
        baseline,
        admitted,
        enabled[0],
        enabled[1],
        enabled[2],
        enabled[3],
        query.filter.only_with_notes,
        query.filter.only_highlighted,
        query.offset,
        end,
        query.selected_ordinal
    ])?;
    let mut ordinals = Vec::with_capacity(query.limit);
    let mut selected_rank = None;
    let mut precomputed = BTreeMap::new();
    while let Some(row) = result.next()? {
        check()?;
        let ordinal = row.get::<_, u64>(0)?;
        let rank = row.get::<_, usize>(1)?;
        let has_status = row.get::<_, Option<u16>>(2)?.is_some();
        let stored_len = row.get::<_, Option<u64>>(3)?;
        if Some(ordinal) == query.selected_ordinal {
            selected_rank = Some(rank);
        }
        if (query.offset..end).contains(&rank) {
            ordinals.push(ordinal);
        }
        if already_validated && (!has_status || stored_len.is_some()) {
            precomputed.insert(
                ordinal,
                PrecomputedRowData {
                    response_length: Some(stored_len),
                    grep: None,
                },
            );
        }
    }
    Ok((total, selected_rank, ordinals, precomputed))
}

pub(in crate::store::intruder) fn search_matcher(
    filter: &crate::IntruderResultFilter,
    check: &dyn Fn() -> Result<()>,
) -> Result<Option<regex::bytes::Regex>> {
    check()?;
    if filter.search_term.is_empty() {
        return Ok(None);
    }
    ensure!(
        filter.search_term.len() <= MAX_SEARCH_TERM_BYTES,
        "Intruder 搜索词超过 4096 字节限额"
    );
    let pattern = if filter.regex {
        filter.search_term.clone()
    } else {
        regex::escape(&filter.search_term)
    };
    let matcher = regex::bytes::RegexBuilder::new(&pattern)
        .unicode(false)
        .case_insensitive(!filter.case_sensitive)
        .size_limit(1024 * 1024)
        .dfa_size_limit(1024 * 1024)
        .nest_limit(128)
        .build()
        .map_err(|error| {
            anyhow::anyhow!(
                "Intruder 正则表达式无效或超出限制；当前不支持 Java lookaround / backreference 等语法：{error}"
            )
        })?;
    check()?;
    Ok(Some(matcher))
}

#[allow(clippy::too_many_arguments)]
pub(super) fn read_search_response_into(
    statement: &mut rusqlite::Statement<'_>,
    decoder: &mut crate::store::body_codec::ReusableBodyDecoder,
    flow: &str,
    expected_status: u16,
    expected_bytes: u64,
    body_buf: &mut Vec<u8>,
    raw_buf: &mut Vec<u8>,
    check: &dyn Fn() -> Result<()>,
) -> Result<u64> {
    check()?;
    let inner: Result<u64> = statement
        .query_row(params![flow, MAX_SEARCH_HEAD_BYTES, MAX_BODY], |row| {
            let head_is_blob = row.get_ref(0)?.as_str().ok() == Some("blob");
            let head_len = row.get::<_, usize>(1)?;
            let head_bytes = row.get_ref(2)?.as_blob_or_null()?;
            let body_is_blob = row.get_ref(3)?.as_str().ok() == Some("blob");
            let stored_len = row.get::<_, u64>(4)?;
            let stored_body = row.get_ref(5)?.as_blob_or_null()?;
            let codec = row.get::<_, u8>(6)?;
            Ok((|| -> Result<u64> {
                ensure!(
                    head_is_blob
                        && head_len <= MAX_SEARCH_HEAD_BYTES
                        && body_is_blob
                        && stored_len <= MAX_BODY as u64
                        && (codec != crate::store::BODY_CODEC_RAW || stored_len == expected_bytes),
                    "Intruder 结果响应消息类型或长度无效"
                );
                let head_bytes = head_bytes.context("Intruder 结果响应头超过 128 KiB 限额")?;
                let stored_body = stored_body.context("Intruder 结果响应正文超过 16 MiB 限额")?;
                ensure!(
                    head_bytes.len() == head_len,
                    "Intruder 结果响应消息长度与摘要不一致"
                );
                let head: crate::store::OwnedResponseHead = retention::strict_json(head_bytes)?;
                ensure!(
                    head.stream.is_none() && head.status == expected_status,
                    "Intruder 结果响应状态或流式元数据无效"
                );
                let resp_len = crate::http::intruder_response_len(
                    head.version,
                    head.status,
                    head.reason_phrase.as_deref(),
                    &head.headers,
                    expected_bytes,
                );
                check()?;
                let chunked = crate::http::write_response_head_into(
                    head.version,
                    head.status,
                    head.reason_phrase.as_deref(),
                    &head.headers,
                    &head.trailers,
                    raw_buf,
                );
                if codec == crate::store::BODY_CODEC_RAW {
                    ensure!(
                        stored_body.len() as u64 == expected_bytes,
                        "Intruder 结果响应消息长度与摘要不一致"
                    );
                    crate::http::append_body_into(raw_buf, stored_body, &head.trailers, chunked);
                } else {
                    decoder.decode_full_into(codec, stored_body, MAX_BODY, body_buf)?;
                    ensure!(
                        body_buf.len() as u64 == expected_bytes,
                        "Intruder 结果响应消息长度与摘要不一致"
                    );
                    crate::http::append_body_into(raw_buf, body_buf, &head.trailers, chunked);
                }
                Ok(resp_len)
            })())
        })
        .optional()?
        .context("Intruder 结果响应消息缺失")?;
    inner
}

pub(in crate::store::intruder) fn page_from_ordinals(
    query: &IntruderResultViewQuery,
    ordinals: Vec<u64>,
) -> (usize, Option<usize>, Vec<u64>) {
    let total = ordinals.len();
    let selected_rank = query
        .selected_ordinal
        .and_then(|selected| ordinals.iter().position(|ordinal| *ordinal == selected));
    let page = ordinals
        .into_iter()
        .skip(query.offset)
        .take(query.limit)
        .collect();
    (total, selected_rank, page)
}
