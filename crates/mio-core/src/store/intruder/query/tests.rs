use super::*;
use crate::{
    Header, HttpResponse, HttpVersion, IntruderGrepConfig, IntruderGrepExtractRule,
    IntruderResultFilter, IntruderResultSort,
};
use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

mod recovery;
mod search_and_payloads;

fn fixture(session: bool, count: usize, baseline: bool) -> (ProjectStore, IntruderRunSummary) {
    let spec = IntruderSpec {
        revision: 1,
        draft: Draft {
            revision: 1,
            target: "http://127.0.0.1:9".into(),
            raw: b"GET / HTTP/1.1\r\n\r\nx".to_vec(),
            version: HttpVersion::Http11,
        },
        attack_type: AttackType::Sniper,
        positions: vec![Position { start: 18, end: 19 }],
        payload_sets: vec![
            (0..count)
                .map(|index| format!("payload-{index}").into_bytes())
                .collect(),
        ],
        max_concurrent_requests: 1,
        request_timeout_ms: 1000,
        update_host_header: true,
        save_to_project: !session,
        baseline_request: baseline,
        resource_pool: None,
    };
    let mut store = ProjectStore::create(None).unwrap();
    let tab = Uuid::new_v4();
    let mut workspace = store.workspace().unwrap();
    workspace.revision += 1;
    workspace.intruder.active = Some(tab);
    workspace.intruder.tabs.push(crate::IntruderTab {
        id: tab,
        title: "query fixture".into(),
        group: None,
        spec: spec.clone(),
        last_run: None,
    });
    store.save_workspace(&workspace).unwrap();
    let run = store
        .create_intruder_run_with_retention(
            ProjectKey {
                id: store.id,
                generation: 1,
            },
            Uuid::new_v4(),
            tab,
            &spec,
            10,
        )
        .unwrap();
    (store, run)
}

fn query(store: &ProjectStore, run: &IntruderRunSummary) -> IntruderResultViewQuery {
    IntruderResultViewQuery {
        project: ProjectKey {
            id: store.id,
            generation: 1,
        },
        run_id: run.id,
        view_id: Uuid::new_v4(),
        query_revision: 1,
        offset: 0,
        limit: 2,
        filter: IntruderResultFilter::default(),
        sort: IntruderResultSort::default(),
        selected_ordinal: None,
        grep_config: IntruderGrepConfig::default(),
    }
}

fn response(status: u16) -> FlowRecord {
    let mut record = crate::store::tests::record();
    record.summary.source = TrafficSource::Intruder;
    record.summary.state = FlowState::Complete;
    record.summary.status = Some(status);
    record.summary.response_bytes = 3;
    record.response = Some(HttpResponse {
        status,
        version: HttpVersion::Http11,
        reason_phrase: None,
        headers: vec![],
        body: vec![255, 0, 42],
        trailers: vec![],
    });
    record
}

fn insert_record(store: &mut ProjectStore, run: Uuid, ordinal: u64, record: &FlowRecord) {
    let mut pending = record.clone();
    pending.summary.state = FlowState::Pending;
    pending.summary.status = None;
    pending.summary.response_bytes = 0;
    pending.response = None;
    assert!(
        store
            .preflight_intruder_result(run, ordinal, &pending)
            .unwrap()
    );
    store.put_intruder_result(run, ordinal, Ok(record)).unwrap();
}

fn fetch(store: &ProjectStore, query: &IntruderResultViewQuery) -> IntruderResultViewPage {
    store
        .query_intruder_result_view(
            query,
            None,
            &[],
            &CancellationToken::new(),
            &CancellationToken::new(),
        )
        .unwrap()
}

fn ordinals(page: &IntruderResultViewPage) -> Vec<u64> {
    page.rows.iter().map(|row| row.ordinal).collect()
}

fn row_lengths(page: &IntruderResultViewPage) -> Vec<Option<u64>> {
    page.rows.iter().map(|row| row.response_length).collect()
}

#[test]
fn result_query_globally_filters_sorts_and_keeps_offpage_selection_without_bodies() {
    for session in [false, true] {
        let (mut store, run) = fixture(session, 5, false);
        for (ordinal, status) in [500, 201, 404, 202].into_iter().enumerate() {
            insert_record(&mut store, run.id, ordinal as u64, &response(status));
        }
        store
            .put_intruder_result(run.id, 4, Err("not sent"))
            .unwrap();
        store
            .set_intruder_state(run.id, IntruderRunState::Completed)
            .unwrap();
        let original = store.intruder_results(run.id, None, 10).unwrap();
        let bodies = Arc::new(AtomicUsize::new(0));
        let authorizer = || {
            let bodies = bodies.clone();
            move |context: AuthContext<'_>| match context.action {
                AuthAction::Read {
                    table_name: "messages",
                    column_name: "body",
                    ..
                } => {
                    bodies.fetch_add(1, Ordering::SeqCst);
                    Authorization::Deny
                }
                AuthAction::Insert { .. }
                | AuthAction::Update { .. }
                | AuthAction::Delete { .. } => Authorization::Deny,
                _ => Authorization::Allow,
            }
        };
        store.connection.authorizer(Some(authorizer()));
        let mut query = query(&store, &run);
        query.filter.status_classes = [true, false, false, true];
        query.sort.column = IntruderResultSortColumn::Status;
        query.offset = 1;
        query.selected_ordinal = Some(0);
        let page = fetch(&store, &query);
        assert_eq!(page.total, 4);
        assert_eq!(ordinals(&page), [1, 3]);
        assert_eq!(page.next_offset, Some(3));
        assert_eq!(page.selected_rank, Some(3));
        assert_eq!(page.selected_row.as_ref().unwrap().ordinal, 0);
        assert_eq!(page.rows[0].payloads[0].prefix, b"payload-1");
        assert_eq!(page.persisted, !session);
        query.offset = 3;
        let page = fetch(&store, &query);
        assert_eq!(ordinals(&page), [0]);
        assert_eq!(page.selected_rank, Some(3));
        assert!(page.selected_row.is_none());
        assert!(page.next_offset.is_none());
        query.selected_ordinal = Some(2);
        let page = fetch(&store, &query);
        assert!(page.selected_rank.is_none() && page.selected_row.is_none());
        query.offset = 50;
        assert_eq!(fetch(&store, &query).total, 4);
        assert_eq!(bodies.load(Ordering::SeqCst), 0);
        if session {
            assert_eq!(
                store.intruder_sessions.runs[&run.id]
                    .body_reads
                    .load(Ordering::SeqCst),
                0
            );
        }
        store
            .connection
            .authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
        assert_eq!(store.intruder_results(run.id, None, 10).unwrap(), original);
        store.close().unwrap();
    }
}

#[test]
fn result_query_filters_and_reads_notes_and_highlight_overlays() {
    for session in [false, true] {
        let (mut store, run) = fixture(session, 3, false);
        insert_record(&mut store, run.id, 0, &response(200));
        insert_record(&mut store, run.id, 1, &response(201));
        store
            .put_intruder_result(run.id, 2, Err("not sent"))
            .unwrap();
        let project = ProjectKey {
            id: store.id,
            generation: 1,
        };
        store
            .set_intruder_result_notes(
                project,
                run.id,
                0,
                0,
                b"\xffbinary",
                &CancellationToken::new(),
            )
            .unwrap();
        store
            .set_intruder_result_highlight(
                project,
                run.id,
                &[(1, 0)],
                Some(3),
                &CancellationToken::new(),
            )
            .unwrap();
        let mut q = query(&store, &run);
        q.limit = 10;
        let page = fetch(&store, &q);
        assert_eq!(page.rows[0].notes_revision, 1);
        assert_eq!(page.rows[0].notes_preview, "\u{fffd}binary");
        assert_eq!(page.rows[1].highlight, Some(3));
        assert_eq!(page.rows[1].highlight_revision, 1);
        q.filter.only_with_notes = true;
        assert_eq!(ordinals(&fetch(&store, &q)), [0]);
        q.filter.only_with_notes = false;
        q.filter.only_highlighted = true;
        assert_eq!(ordinals(&fetch(&store, &q)), [1]);
        q.filter.only_highlighted = false;
        let mut utf8_boundary_notes = vec![b'a'; 255];
        utf8_boundary_notes.extend_from_slice("中尾".as_bytes());
        store
            .set_intruder_result_notes(
                project,
                run.id,
                1,
                0,
                &utf8_boundary_notes,
                &CancellationToken::new(),
            )
            .unwrap();
        let boundary_page = fetch(&store, &q);
        assert_eq!(boundary_page.rows[1].notes_preview.len(), 255);
        assert!(!boundary_page.rows[1].notes_preview.contains('\u{fffd}'));
        store.close().unwrap();
    }
}

#[test]
fn result_query_sorts_response_received_and_length_globally_and_fills_lengths() {
    let (mut store, run) = fixture(false, 5, false);

    let mut r0 = response(200);
    r0.summary.elapsed_ms = 100;
    r0.response.as_mut().unwrap().body = b"aaaa".to_vec();
    r0.summary.response_bytes = 4;
    insert_record(&mut store, run.id, 0, &r0);

    let mut r1 = response(201);
    r1.summary.elapsed_ms = 40;
    r1.response.as_mut().unwrap().headers = vec![Header {
        name: "X-H".into(),
        value: b"1".to_vec(),
    }];
    r1.response.as_mut().unwrap().body = b"bb".to_vec();
    r1.response.as_mut().unwrap().trailers = vec![Header {
        name: "X-End".into(),
        value: b"z".to_vec(),
    }];
    r1.summary.response_bytes = 2;
    insert_record(&mut store, run.id, 1, &r1);

    let mut r2 = response(500);
    r2.summary.elapsed_ms = 70;
    r2.response.as_mut().unwrap().body = Vec::new();
    r2.summary.response_bytes = 0;
    insert_record(&mut store, run.id, 2, &r2);

    let mut failed = response(200);
    failed.summary.state = FlowState::Failed("boom".into());
    failed.summary.status = None;
    failed.summary.response_bytes = 0;
    failed.summary.elapsed_ms = 999;
    failed.response = None;
    insert_record(&mut store, run.id, 3, &failed);

    store
        .put_intruder_result(run.id, 4, Err("not sent"))
        .unwrap();
    store
        .set_intruder_state(run.id, IntruderRunState::Completed)
        .unwrap();

    let expected = [
        crate::http::intruder_response_len(
            r0.response.as_ref().unwrap().version,
            r0.response.as_ref().unwrap().status,
            None,
            &r0.response.as_ref().unwrap().headers,
            r0.summary.response_bytes,
        ),
        crate::http::intruder_response_len(
            r1.response.as_ref().unwrap().version,
            r1.response.as_ref().unwrap().status,
            None,
            &r1.response.as_ref().unwrap().headers,
            r1.summary.response_bytes,
        ),
        crate::http::intruder_response_len(
            r2.response.as_ref().unwrap().version,
            r2.response.as_ref().unwrap().status,
            None,
            &r2.response.as_ref().unwrap().headers,
            r2.summary.response_bytes,
        ),
    ];
    assert_eq!(expected, [23, 34, 38]);

    let connection = store.test_intruder_connection(run.id).unwrap();
    let bodies = Arc::new(AtomicUsize::new(0));
    connection.authorizer(Some({
        let bodies = bodies.clone();
        move |context: AuthContext<'_>| match context.action {
            AuthAction::Read {
                table_name: "messages",
                column_name: "body",
                ..
            } => {
                bodies.fetch_add(1, Ordering::SeqCst);
                Authorization::Deny
            }
            _ => Authorization::Allow,
        }
    }));

    let mut q = query(&store, &run);
    q.limit = 10;

    q.sort = IntruderResultSort {
        column: IntruderResultSortColumn::ResponseReceived,
        ascending: true,
    };
    let asc = fetch(&store, &q);
    assert_eq!(ordinals(&asc), [3, 4, 1, 2, 0]);
    assert_eq!(
        row_lengths(&asc),
        [None, None, Some(34), Some(38), Some(23)]
    );

    q.sort.ascending = false;
    let desc = fetch(&store, &q);
    assert_eq!(ordinals(&desc), [0, 2, 1, 3, 4]);
    assert_eq!(
        row_lengths(&desc),
        [Some(23), Some(38), Some(34), None, None]
    );

    q.sort = IntruderResultSort {
        column: IntruderResultSortColumn::Length,
        ascending: true,
    };
    let len_asc = fetch(&store, &q);
    assert_eq!(ordinals(&len_asc), [3, 4, 0, 1, 2]);
    assert_eq!(
        row_lengths(&len_asc),
        [None, None, Some(23), Some(34), Some(38)]
    );

    q.sort.ascending = false;
    let len_desc = fetch(&store, &q);
    assert_eq!(ordinals(&len_desc), [2, 1, 0, 3, 4]);
    assert_eq!(
        row_lengths(&len_desc),
        [Some(38), Some(34), Some(23), None, None]
    );

    assert_eq!(bodies.load(Ordering::SeqCst), 0);
    connection.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
    store.close().unwrap();
}

#[test]
fn cached_validation_skips_redundant_scans_and_invalidates_on_tampering() {
    let (mut store, run) = fixture(false, 3, false);
    for ordinal in 0..3 {
        let mut r = response(200);
        r.response.as_mut().unwrap().body = format!("needle-{ordinal}-body").into_bytes();
        r.summary.response_bytes = r.response.as_ref().unwrap().body.len() as u64;
        insert_record(&mut store, run.id, ordinal, &r);
    }
    store
        .set_intruder_state(run.id, IntruderRunState::Completed)
        .unwrap();

    let mut q = query(&store, &run);
    q.limit = 10;
    // First query validates and populates StoreCache.validated_intruder_runs.
    let first = fetch(&store, &q);
    assert_eq!(first.total, 3);
    assert!(
        store
            .cache
            .lock()
            .unwrap()
            .validated_intruder_runs
            .contains_key(&run.id)
    );

    // Second query hits cache and still returns identical results.
    let second = fetch(&store, &q);
    assert_eq!(ordinals(&second), [0, 1, 2]);

    // Tampering on the same connection increments total_changes and invalidates cache.
    store
        .connection
        .execute(
            "UPDATE flows SET revision = revision + 100 WHERE id = (SELECT flow FROM intruder_results WHERE run=?1 AND ordinal=1)",
            [run.id.to_string()],
        )
        .unwrap();
    let err = store
        .query_intruder_result_view(
            &q,
            None,
            &[],
            &CancellationToken::new(),
            &CancellationToken::new(),
        )
        .unwrap_err();
    assert!(
        err.to_string().contains("摘要与索引不一致"),
        "expected tampered summary rejection, got: {err:#}"
    );
    store.close().unwrap();
}

#[test]
fn search_grep_length_sort_reuses_precomputed_data_without_duplicate_message_reads() {
    let (mut store, run) = fixture(false, 3, false);
    let bodies_data = [
        b"alpha-short token=one;".to_vec(),
        b"alpha-medium-body token=two-longer;".to_vec(),
        b"beta-nomatch".to_vec(),
    ];
    for (idx, body) in bodies_data.iter().enumerate() {
        let mut r = response(200);
        r.response.as_mut().unwrap().body = body.clone();
        r.summary.response_bytes = body.len() as u64;
        insert_record(&mut store, run.id, idx as u64, &r);
    }
    store
        .set_intruder_state(run.id, IntruderRunState::Completed)
        .unwrap();

    let mut q = query(&store, &run);
    q.limit = 10;
    q.filter.search_term = "alpha".into();
    q.filter.only_grep_matched = true;
    q.sort = IntruderResultSort {
        column: IntruderResultSortColumn::Length,
        ascending: false,
    };
    let rule = IntruderGrepExtractRule::delimited("token=", ";");
    let rule_key = rule.key_label();
    q.grep_config = IntruderGrepConfig {
        match_expressions: vec!["alpha".into()],
        match_case_sensitive: false,
        extract_rules: vec![rule],
        grep_payloads: true,
        grep_payloads_case_sensitive: false,
    };

    // Warm validation cache, then verify search+grep+length sort prepares messages.body only ONCE.
    let page = fetch(&store, &q);
    assert_eq!(page.total, 2);
    assert_eq!(ordinals(&page), [1, 0]);
    assert_eq!(page.rows[0].grep_matches, vec!["alpha".to_string()]);
    assert_eq!(
        page.rows[0].grep_extracts,
        vec![(rule_key, "two-longer".to_string())]
    );
    assert!(page.rows[0].response_length > page.rows[1].response_length);

    let body_col_refs = Arc::new(AtomicUsize::new(0));
    let head_col_refs = Arc::new(AtomicUsize::new(0));
    store.connection.authorizer(Some({
        let body_col_refs = body_col_refs.clone();
        let head_col_refs = head_col_refs.clone();
        move |context: AuthContext<'_>| {
            match context.action {
                AuthAction::Read {
                    table_name: "messages",
                    column_name: "body",
                    ..
                } => {
                    body_col_refs.fetch_add(1, Ordering::SeqCst);
                }
                AuthAction::Read {
                    table_name: "messages",
                    column_name: "head",
                    ..
                } => {
                    head_col_refs.fetch_add(1, Ordering::SeqCst);
                }
                _ => {}
            }
            Authorization::Allow
        }
    }));
    let page2 = fetch(&store, &q);
    store
        .connection
        .authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
    assert_eq!(ordinals(&page2), [1, 0]);
    // FULL_MESSAGE_QUERY references `body` 5 times and `head` 5 times in a single prepare;
    // neither HEAD_MESSAGE_QUERY nor FULL_MESSAGE_QUERY is prepared again in view_row or length sort.
    assert_eq!(body_col_refs.load(Ordering::SeqCst), 5);
    assert_eq!(head_col_refs.load(Ordering::SeqCst), 5);
    store.close().unwrap();
}

#[test]
fn incremental_validated_intruder_runs_survives_appends_and_unrelated_writes_but_catches_tampering() {
    let (mut store, run_a) = fixture(false, 4, false);
    let project = ProjectKey {
        id: store.id,
        generation: 1,
    };
    let spec_b = store.read_intruder_spec(run_a.id).unwrap();
    let run_b = store
        .create_intruder_run_with_retention(
            project,
            Uuid::new_v4(),
            run_a.tab_id,
            &spec_b,
            20,
        )
        .unwrap();

    insert_record(&mut store, run_a.id, 0, &response(200));
    insert_record(&mut store, run_b.id, 0, &response(201));
    let run_b = store
        .set_intruder_state(run_b.id, IntruderRunState::Stopped)
        .unwrap();

    let mut qa = query(&store, &run_a);
    qa.limit = 10;
    let qb = query(&store, &run_b);
    assert_eq!(fetch(&store, &qa).total, 1);
    assert_eq!(fetch(&store, &qb).total, 1);

    // Append another result, edit notes/highlights/title, write unrelated Proxy flow & workspace,
    // and discard run_b — run_a's validation cache entry must stay warm throughout.
    insert_record(&mut store, run_a.id, 1, &response(202));
    store
        .set_intruder_result_notes(project, run_a.id, 1, 0, b"note", &CancellationToken::new())
        .unwrap();
    store
        .set_intruder_result_highlight(
            project,
            run_a.id,
            &[(1, 0)],
            Some(2),
            &CancellationToken::new(),
        )
        .unwrap();
    store
        .rename_intruder_run(project, run_a.id, 0, "renamed", &CancellationToken::new())
        .unwrap();
    let mut proxy_flow = crate::store::tests::record();
    proxy_flow.summary.source = TrafficSource::Proxy;
    proxy_flow.summary.url = "http://example.invalid/unrelated".into();
    proxy_flow.request.url = proxy_flow.summary.url.clone();
    store.put(&proxy_flow).unwrap();

    let mut ws = store.workspace().unwrap();
    ws.revision += 1;
    store.save_workspace(&ws).unwrap();

    let mut discard_ws = store.workspace().unwrap();
    discard_ws.revision += 1;
    store
        .discard_intruder_run(run_b.id, run_b.revision, discard_ws, &CancellationToken::new())
        .unwrap();

    let run_a_now = store.read_intruder_run(run_a.id).unwrap();
    let tc_now = crate::store::query_total_changes(&store.connection).unwrap();
    {
        let cache = store.cache.lock().unwrap();
        assert!(!cache.validated_intruder_runs.contains_key(&run_b.id));
        let entry = cache
            .validated_intruder_runs
            .get(&run_a.id)
            .expect("run_a must stay cached after legitimate writes");
        assert_eq!(entry.total_changes, tc_now);
        assert_eq!(entry.run_revision, run_a_now.revision);
        assert_eq!(entry.dispatched, run_a_now.dispatched);
        assert_eq!(entry.completed, run_a_now.completed);
    }

    // Verify validate_results is actually skipped: an out-of-range page query does not touch
    // flows.revision (which is only read by result_select / validate_results).
    let revision_reads = Arc::new(AtomicUsize::new(0));
    store.connection.authorizer(Some({
        let revision_reads = revision_reads.clone();
        move |context: AuthContext<'_>| {
            if matches!(
                context.action,
                AuthAction::Read {
                    table_name: "flows",
                    column_name: "revision",
                    ..
                }
            ) {
                revision_reads.fetch_add(1, Ordering::SeqCst);
            }
            Authorization::Allow
        }
    }));
    let mut empty_page_q = qa.clone();
    empty_page_q.offset = 100;
    assert_eq!(fetch(&store, &empty_page_q).total, 2);
    store
        .connection
        .authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
    assert_eq!(revision_reads.load(Ordering::SeqCst), 0);

    // Raw SQLite tampering on flows must invalidate the cache and fail validation immediately.
    store
        .connection
        .execute(
            "UPDATE flows SET revision = revision + 7 WHERE id = (SELECT flow FROM intruder_results WHERE run=?1 AND ordinal=0)",
            [run_a.id.to_string()],
        )
        .unwrap();
    let err = store
        .query_intruder_result_view(
            &qa,
            None,
            &[],
            &CancellationToken::new(),
            &CancellationToken::new(),
        )
        .unwrap_err();
    assert!(
        err.to_string().contains("摘要与索引不一致"),
        "expected tampered flow rejection, got: {err:#}"
    );
    store.close().unwrap();
}

#[test]
fn length_sort_uses_denormalized_flows_response_length_without_reading_messages() {
    let (mut store, run) = fixture(false, 4, false);

    let mut r0 = response(200);
    r0.response.as_mut().unwrap().body = b"short".to_vec();
    r0.summary.response_bytes = 5;
    insert_record(&mut store, run.id, 0, &r0);

    let mut r1 = response(200);
    r1.response.as_mut().unwrap().headers = vec![Header {
        name: "X-Custom".into(),
        value: b"long-header-value".to_vec(),
    }];
    r1.response.as_mut().unwrap().body = b"0123456789".to_vec();
    r1.summary.response_bytes = 10;
    insert_record(&mut store, run.id, 1, &r1);

    let mut r2 = response(404);
    r2.response.as_mut().unwrap().reason_phrase = Some(b"Custom Not Found".to_vec());
    r2.response.as_mut().unwrap().body = b"x".to_vec();
    r2.summary.response_bytes = 1;
    insert_record(&mut store, run.id, 2, &r2);

    store
        .put_intruder_result(run.id, 3, Err("not sent"))
        .unwrap();
    store
        .set_intruder_state(run.id, IntruderRunState::Completed)
        .unwrap();

    let expected_lengths = [
        crate::http::intruder_response_len(
            r0.response.as_ref().unwrap().version,
            200,
            None,
            &r0.response.as_ref().unwrap().headers,
            5,
        ),
        crate::http::intruder_response_len(
            r1.response.as_ref().unwrap().version,
            200,
            None,
            &r1.response.as_ref().unwrap().headers,
            10,
        ),
        crate::http::intruder_response_len(
            r2.response.as_ref().unwrap().version,
            404,
            Some(b"Custom Not Found"),
            &r2.response.as_ref().unwrap().headers,
            1,
        ),
    ];
    for (ordinal, expected) in expected_lengths.iter().enumerate() {
        let stored: Option<u64> = store
            .connection
            .query_row(
                "SELECT f.response_length FROM intruder_results r JOIN flows f ON f.id=r.flow WHERE r.run=?1 AND r.ordinal=?2",
                params![run.id.to_string(), ordinal as u64],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(stored, Some(*expected));
    }

    // Deny ALL reads from `messages` — Length sort and Request sort must succeed using
    // denormalized `flows.response_length` alone.
    let message_reads = Arc::new(AtomicUsize::new(0));
    store.connection.authorizer(Some({
        let message_reads = message_reads.clone();
        move |context: AuthContext<'_>| match context.action {
            AuthAction::Read {
                table_name: "messages",
                ..
            } => {
                message_reads.fetch_add(1, Ordering::SeqCst);
                Authorization::Deny
            }
            _ => Authorization::Allow,
        }
    }));

    let mut q = query(&store, &run);
    q.limit = 10;
    q.sort = IntruderResultSort {
        column: IntruderResultSortColumn::Length,
        ascending: true,
    };
    let asc = fetch(&store, &q);
    assert_eq!(ordinals(&asc), [3, 0, 2, 1]);
    assert_eq!(
        row_lengths(&asc),
        [
            None,
            Some(expected_lengths[0]),
            Some(expected_lengths[2]),
            Some(expected_lengths[1]),
        ]
    );

    q.sort.ascending = false;
    let desc = fetch(&store, &q);
    assert_eq!(ordinals(&desc), [1, 2, 0, 3]);
    assert_eq!(
        row_lengths(&desc),
        [
            Some(expected_lengths[1]),
            Some(expected_lengths[2]),
            Some(expected_lengths[0]),
            None,
        ]
    );
    assert_eq!(message_reads.load(Ordering::SeqCst), 0);

    store
        .connection
        .authorizer(None::<fn(AuthContext<'_>) -> Authorization>);

    // Legacy fallback: clearing response_length to NULL still computes exact length from messages.head,
    // and tampering messages.head directly invalidates the cache and is caught.
    store
        .connection
        .execute(
            "UPDATE flows SET response_length = NULL WHERE id = (SELECT flow FROM intruder_results WHERE run=?1 AND ordinal=1)",
            [run.id.to_string()],
        )
        .unwrap();
    let fallback_desc = fetch(&store, &q);
    assert_eq!(ordinals(&fallback_desc), [1, 2, 0, 3]);
    assert_eq!(row_lengths(&fallback_desc)[0], Some(expected_lengths[1]));

    store
        .connection
        .execute(
            "UPDATE messages SET head = X'00' WHERE flow = (SELECT flow FROM intruder_results WHERE run=?1 AND ordinal=0) AND side = 1",
            [run.id.to_string()],
        )
        .unwrap();
    assert!(
        store
            .query_intruder_result_view(
                &q,
                None,
                &[],
                &CancellationToken::new(),
                &CancellationToken::new(),
            )
            .is_err(),
        "tampering messages.head must invalidate cache and be rejected"
    );
    store.close().unwrap();
}
