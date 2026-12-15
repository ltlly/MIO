use super::*;

mod recovery;

fn query(project: ProjectKey, revision: u64) -> HttpHistoryQuery {
    HttpHistoryQuery {
        project,
        query_revision: revision,
        offset: 0,
        limit: 20,
        url_filter: "fixture".into(),
        filter: HttpHistoryFilter::default(),
        sort: HttpHistorySort::default(),
        selected_ids: Vec::new(),
    }
}

fn empty_result() -> HttpHistoryResult {
    HttpHistoryResult {
        total: 0,
        rows: Vec::new(),
        selected_matches: Vec::new(),
        selected_ranks: Vec::new(),
        selected_rows: Vec::new(),
        live_annotations: Vec::new(),
        live_numbers: Vec::new(),
        row_metadata: Vec::new(),
    }
}

fn parked(state: &mut State, revision: u64) -> oneshot::Sender<()> {
    let (release, wait) = oneshot::channel();
    state.queries.http.active = Some(Active {
        query: query(state.project, revision),
        cancel: state.cancel.child_token(),
        worker: tokio::spawn(async move {
            wait.await.context("HTTP query fixture release dropped")?;
            Ok((empty_result(), None))
        }),
    });
    release
}

async fn complete_next(state: &mut State) {
    let signal = tokio::time::timeout(
        Duration::from_secs(3),
        state.queries.http.next_signal(&state.events, true),
    )
    .await
    .expect("HTTP query worker must join within the fixture budget");
    assert!(matches!(signal, Signal::Finished(_)));
    state.http_query_signal(signal);
}

#[tokio::test]
async fn latest_http_query_starts_only_after_the_same_cancelled_worker_joins() {
    let (events, _receiver) = mpsc::channel(8);
    let mut state = State::new(events, CancellationToken::new()).unwrap();
    let release = parked(&mut state, 1);
    let first_id = state.queries.http.active.as_ref().unwrap().worker.id();
    for revision in [2, 3] {
        state
            .command(Command::QueryHttpHistory {
                query: query(state.project, revision),
            })
            .await
            .unwrap();
    }
    let retained_id = state.queries.http.active.as_ref().unwrap().worker.id();
    let cancelled = state
        .queries.http
        .active
        .as_ref()
        .unwrap()
        .cancel
        .is_cancelled();
    let latest = state.queries.http.latest.as_ref().unwrap().query_revision;
    let no_premature_result = state.queries.http.result.is_none();
    release.send(()).unwrap();
    complete_next(&mut state).await;
    let started_id = state.queries.http.active.as_ref().unwrap().worker.id();
    let started_revision = state
        .queries.http
        .active
        .as_ref()
        .unwrap()
        .query
        .query_revision;
    complete_next(&mut state).await;

    assert_eq!(retained_id, first_id);
    assert!(cancelled && no_premature_result);
    assert_ne!(started_id, first_id);
    assert_eq!((latest, started_revision), (3, 3));
    assert!(!state.queries.http.has_worker());
    assert!(state.queries.http.latest.is_none());
    let Some(Event::HttpHistoryPage {
        query: actual,
        result: Ok(result),
    }) = &state.queries.http.result
    else {
        panic!("the latest query must own the completed result")
    };
    assert_eq!(actual, &query(state.project, 3));
    assert_eq!(result, &empty_result());
}

#[tokio::test]
async fn foreign_http_query_cannot_steal_current_delivery_behind_a_full_event_queue() {
    let (events, mut receiver) = mpsc::channel(1);
    let mut state = State::new(events, CancellationToken::new()).unwrap();
    let release = parked(&mut state, 1);
    state.events.try_send(Event::Stopped).unwrap();
    let foreign = ProjectKey {
        generation: state.project.generation - 1,
        ..state.project
    };
    state
        .command(Command::QueryHttpHistory {
            query: query(foreign, 99),
        })
        .await
        .unwrap();
    let active_not_cancelled = !state
        .queries.http
        .active
        .as_ref()
        .unwrap()
        .cancel
        .is_cancelled();
    release.send(()).unwrap();
    complete_next(&mut state).await;
    assert!(matches!(receiver.try_recv(), Ok(Event::Stopped)));
    let signal = tokio::time::timeout(
        Duration::from_secs(3),
        state.queries.http.next_signal(&state.events, false),
    )
    .await
    .unwrap();
    assert!(matches!(signal, Signal::Ready(_)));
    state.http_query_signal(signal);
    let Event::HttpHistoryPage {
        query: actual,
        result: Ok(result),
    } = receiver.try_recv().unwrap()
    else {
        panic!("the current query must keep the single delivery slot")
    };
    assert!(active_not_cancelled);
    assert!(!state.queries.http.has_worker());
    assert_eq!(actual, query(state.project, 1));
    assert_eq!(result, empty_result());
    assert!(receiver.try_recv().is_err());
}

#[tokio::test(start_paused = true)]
async fn http_query_deadline_and_save_as_retain_the_reader_without_publishing_files() {
    let (events, _receiver) = mpsc::channel(8);
    let mut state = State::new(events, CancellationToken::new()).unwrap();
    let release = parked(&mut state, 1);
    let id = state.queries.http.active.as_ref().unwrap().worker.id();
    let source = state.store.test_actual_path();
    let original = state.store.workspace().unwrap();
    let project = state.project;
    let deadline = state
        .stop_http_query_until(tokio::time::Instant::now())
        .await;
    let retained_after_deadline = state.queries.http.active.as_ref().unwrap().worker.id() == id;
    let directory = tempfile::tempdir().unwrap();
    let destination = directory.path().join("not-published.mio");
    let save = state
        .command(Command::SaveProject {
            project,
            path: Some(destination.clone()),
            workspace: None,
            websocket_notes: Vec::new(),
            ext_http_notes: Vec::new(),
            ext_http_highlights: Vec::new(),
        })
        .await;
    let retained_after_save = state.queries.http.active.as_ref().unwrap().worker.id() == id;
    let cancelled = state
        .queries.http
        .active
        .as_ref()
        .unwrap()
        .cancel
        .is_cancelled();
    let unpublished =
        !destination.exists() && std::fs::read_dir(directory.path()).unwrap().count() == 0;
    release.send(()).unwrap();
    state.finish_http_query_shutdown().await.unwrap();

    assert!(deadline.is_err() && save.is_err());
    assert!(retained_after_deadline && retained_after_save && cancelled);
    assert!(
        unpublished,
        "Save As must wait before creating staging or destination"
    );
    assert_eq!(state.project, project);
    assert_eq!(state.store.test_actual_path(), source);
    assert_eq!(state.store.workspace().unwrap(), original);
    assert!(source.exists());
    assert!(!state.queries.http.has_worker());
}

#[tokio::test]
async fn full_event_queue_proxy_stop_cancels_but_does_not_wait_for_http_reader() {
    let (events, mut receiver) = mpsc::channel(1);
    let mut state = State::new(events, CancellationToken::new()).unwrap();
    state.proxy.primary = Some(
        mio_proxy::start(
            ProxyConfig::new(MitmAuthority::generate().unwrap()),
            state.project,
            state.proxy.sender.clone(),
        )
        .await
        .unwrap(),
    );
    let release = parked(&mut state, 1);
    let id = state.queries.http.active.as_ref().unwrap().worker.id();
    state.queries.http.result = Some(Event::HttpHistoryPage {
        query: query(state.project, 1),
        result: Ok(empty_result()),
    });
    state.events.try_send(Event::Stopped).unwrap();
    let stopped = tokio::time::timeout(
        Duration::from_secs(2),
        state.command(Command::StopProxy {
            project: state.project,
        }),
    )
    .await;
    let proxy_joined = state.proxy.primary.is_none();
    let reader_retained = state
        .queries.http
        .active
        .as_ref()
        .is_some_and(|active| active.worker.id() == id && active.cancel.is_cancelled());
    release.send(()).unwrap();
    state.finish_http_query_shutdown().await.unwrap();
    if state.proxy.primary.is_some() {
        state.finish_proxy_shutdown().await.unwrap();
    }

    assert!(stopped.is_ok_and(|result| result.is_ok()));
    assert!(proxy_joined && reader_retained);
    assert!(matches!(receiver.try_recv(), Ok(Event::Stopped)));
    assert!(
        receiver.try_recv().is_err(),
        "query delivery cannot bypass backpressure"
    );
    assert!(!state.queries.http.has_worker());
}

#[tokio::test]
async fn http_query_keeps_original_scalars_and_latest_recovery_state_without_changing_records() {
    for persisted in [false, true] {
        let (events, _receiver) = mpsc::channel(8);
        let mut state = State::new(events, CancellationToken::new()).unwrap();
        let mut original = super::super::tests::completed_flow();
        original.summary.source = TrafficSource::Proxy;
        original.summary.url = "http://127.0.0.1:9001/fixture/original-only".into();
        original.request.url = original.summary.url.clone();
        original.summary.status = Some(201);
        original.response.as_mut().unwrap().status = 201;
        if persisted {
            state.store.put(&original).unwrap();
        }
        let mut intermediate = original.clone();
        intermediate.summary.revision += 1;
        if persisted {
            intermediate.summary.status = Some(202);
            intermediate.response.as_mut().unwrap().status = 202;
        }
        let mut latest = intermediate.clone();
        latest.summary.revision += 1;
        latest.summary.status = Some(404);
        latest.response.as_mut().unwrap().status = 404;
        latest.summary.method = "PUT".into();
        latest.request.method = "PUT".into();
        latest.summary.url = "http://127.0.0.1:9001/fixture/edited-only".into();
        latest.request.url = latest.summary.url.clone();
        latest.response.as_mut().unwrap().body = vec![0, 254, b'B'];
        latest.summary.response_bytes = 3;
        let mut foreign = latest.clone();
        foreign.summary.id = Uuid::new_v4();
        foreign.summary.source = TrafficSource::Repeater;
        state.storage.recovery.extend([
            intermediate.into(),
            latest.clone().into(),
            foreign.clone().into(),
        ]);
        let source_path = state.store.test_actual_path();
        let original_workspace = state.store.workspace().unwrap();
        let original_recovery = state
            .storage.recovery
            .iter()
            .map(|capture| capture.record.clone())
            .collect::<Vec<_>>();
        let mut requested = query(state.project, 1);
        requested.filter.status_classes = [true, false, false, false];
        requested.url_filter = "original-only".into();
        requested.selected_ids = vec![HistoryEntryId::Live(original.summary.id)];
        state
            .command(Command::QueryHttpHistory {
                query: requested.clone(),
            })
            .await
            .unwrap();
        complete_next(&mut state).await;
        let Some(Event::HttpHistoryPage {
            query: actual,
            result: Ok(result),
        }) = &state.queries.http.result
        else {
            panic!("valid recovered flow must produce a query result")
        };
        let mut displayed = latest.summary.clone();
        displayed.method = original.request.method.clone();
        displayed.url = original.request.url.clone();
        displayed.status = Some(201);
        assert_eq!(actual, &requested);
        assert_eq!(result.total, 1);
        assert_eq!(result.rows, [HistoryRow::Live(displayed)]);
        assert_eq!(result.selected_matches, [(requested.selected_ids[0], true)]);
        assert_eq!(result.selected_ranks, [(requested.selected_ids[0], 0)]);
        requested.query_revision += 1;
        requested.filter.search_term = r"\x00\xFEB".into();
        requested.filter.regex = true;
        state
            .command(Command::QueryHttpHistory {
                query: requested.clone(),
            })
            .await
            .unwrap();
        complete_next(&mut state).await;
        assert!(
            matches!(&state.queries.http.result, Some(Event::HttpHistoryPage { result: Ok(result), .. })
            if result.total == 1 && result.rows.len() == 1
            && result.selected_matches == [(requested.selected_ids[0], true)]
            && result.selected_ranks == [(requested.selected_ids[0], 0)])
        );
        requested.query_revision += 1;
        requested.filter.search_term.clear();
        requested.filter.regex = false;
        requested.filter.status_classes = [false, false, true, false];
        requested.url_filter.clear();
        state
            .command(Command::QueryHttpHistory {
                query: requested.clone(),
            })
            .await
            .unwrap();
        complete_next(&mut state).await;
        assert!(
            matches!(&state.queries.http.result, Some(Event::HttpHistoryPage { result: Ok(result), .. })
            if result.total == 0 && result.rows.is_empty()
            && result.selected_matches == [(requested.selected_ids[0], false)]
            && result.selected_ranks.is_empty())
        );
        if persisted {
            assert_eq!(state.store.read(original.summary.id).unwrap(), original);
        } else {
            assert!(
                state
                    .store
                    .read_optional(original.summary.id)
                    .unwrap()
                    .is_none()
            );
        }
        assert_eq!(state.read_flow(latest.summary.id).unwrap(), latest);
        assert_eq!(state.read_flow(foreign.summary.id).unwrap(), foreign);
        assert_eq!(state.store.test_actual_path(), source_path);
        assert_eq!(state.store.workspace().unwrap(), original_workspace);
        assert_eq!(
            state
                .storage.recovery
                .iter()
                .map(|capture| capture.record.clone())
                .collect::<Vec<_>>(),
            original_recovery
        );
        assert!(!state.queries.http.has_worker());
    }
}

#[tokio::test]
async fn single_matching_pending_row_sort_by_params_and_title_does_not_panic() {
    let (events, _receiver) = mpsc::channel(8);
    let mut state = State::new(events, CancellationToken::new()).unwrap();
    let mut pending_flow = super::super::tests::completed_flow();
    pending_flow.summary.source = TrafficSource::Proxy;
    pending_flow.summary.url = "http://127.0.0.1:9001/fixture/only-pending?a=1".into();
    pending_flow.request.url = pending_flow.summary.url.clone();
    pending_flow.response.as_mut().unwrap().headers.push(crate::Header {
        name: "Content-Type".into(),
        value: b"text/html".to_vec(),
    });
    pending_flow.response.as_mut().unwrap().body = b"<title>Pending Title</title>".to_vec();
    pending_flow.summary.response_bytes = pending_flow.response.as_ref().unwrap().body.len() as u64;
    state.storage.recovery.push_back(pending_flow.clone().into());

    for column in [HttpHistorySortColumn::Params, HttpHistorySortColumn::Title] {
        let mut req = query(state.project, 1);
        req.sort.column = column;
        state
            .command(Command::QueryHttpHistory { query: req })
            .await
            .unwrap();
        complete_next(&mut state).await;
        let Some(Event::HttpHistoryPage { result: Ok(page), .. }) =
            state.queries.http.history.result.take()
        else {
            panic!("expected successful page for single pending row sorted by {column:?}");
        };
        assert_eq!(page.total, 1);
        assert_eq!(page.rows.len(), 1);
    }
}

#[tokio::test]
async fn live_history_index_applies_incremental_deltas_and_survives_non_proxy_writes() {
    let (events, _receiver) = mpsc::channel(8);
    let mut state = State::new(events, CancellationToken::new()).unwrap();

    let mut flow1 = super::super::tests::completed_flow();
    flow1.summary.source = TrafficSource::Proxy;
    flow1.summary.url = "http://127.0.0.1:9001/fixture/first".into();
    flow1.request.url = flow1.summary.url.clone();
    state.store.put(&flow1).unwrap();

    // Cold query populates LiveHistoryIndex cache.
    state
        .command(Command::QueryHttpHistory {
            query: query(state.project, 1),
        })
        .await
        .unwrap();
    complete_next(&mut state).await;
    let Some(Event::HttpHistoryPage { result: Ok(page1), .. }) =
        state.queries.http.history.result.take()
    else {
        panic!("expected initial page");
    };
    assert_eq!(page1.total, 1);
    let v_after_cold = state.store.snapshot_history_version().unwrap();
    assert!(state.queries.http.cached_live_index.is_some());

    // Non-proxy write (workspace save + Repeater flow) must NOT change base_epoch or delta_seq.
    let mut ws = state.store.workspace().unwrap();
    ws.revision += 1;
    state.store.save_workspace(&ws).unwrap();
    let mut rep_flow = super::super::tests::completed_flow();
    rep_flow.summary.id = Uuid::new_v4();
    rep_flow.summary.source = TrafficSource::Repeater;
    state.store.put(&rep_flow).unwrap();
    let v_after_non_proxy = state.store.snapshot_history_version().unwrap();
    assert_eq!(v_after_non_proxy, v_after_cold);

    // New Proxy flow appends a delta (same base_epoch, incremented delta_seq).
    let mut flow2 = super::super::tests::completed_flow();
    flow2.summary.id = Uuid::new_v4();
    flow2.summary.source = TrafficSource::Proxy;
    flow2.summary.url = "http://127.0.0.1:9001/fixture/second".into();
    flow2.request.url = flow2.summary.url.clone();
    state.store.put(&flow2).unwrap();
    let v_after_proxy = state.store.snapshot_history_version().unwrap();
    assert_eq!(v_after_proxy.base_epoch, v_after_cold.base_epoch);
    assert_eq!(
        state
            .store
            .proxy_history_deltas_since(v_after_cold, v_after_proxy),
        Some(vec![flow2.summary.id])
    );

    // Next query incrementally patches LiveHistoryIndex and returns both rows.
    state
        .command(Command::QueryHttpHistory {
            query: query(state.project, 2),
        })
        .await
        .unwrap();
    complete_next(&mut state).await;
    let Some(Event::HttpHistoryPage { result: Ok(page2), .. }) =
        state.queries.http.history.result.take()
    else {
        panic!("expected incrementally patched page");
    };
    assert_eq!(page2.total, 2);

    // Deleting flow1 also applies via incremental delta.
    state
        .store
        .flows_mut()
        .delete_live_proxy_flows(&[flow1.summary.id])
        .unwrap();
    state
        .command(Command::QueryHttpHistory {
            query: query(state.project, 3),
        })
        .await
        .unwrap();
    complete_next(&mut state).await;
    let Some(Event::HttpHistoryPage { result: Ok(page3), .. }) =
        state.queries.http.history.result.take()
    else {
        panic!("expected incrementally patched page after delete");
    };
    assert_eq!(page3.total, 1);
    assert_eq!(page3.rows[0].id(), HistoryEntryId::Live(flow2.summary.id));
}

#[tokio::test]
async fn live_history_index_caches_metadata_sort_columns_and_patches_incrementally() {
    let (events, _receiver) = mpsc::channel(8);
    let mut state = State::new(events, CancellationToken::new()).unwrap();

    let mut flow_b = super::super::tests::completed_flow();
    flow_b.summary.id = Uuid::from_u128(1);
    flow_b.summary.source = TrafficSource::Proxy;
    flow_b.summary.url = "http://127.0.0.1:9001/fixture/b".into();
    flow_b.request.url = flow_b.summary.url.clone();
    flow_b.request.body.clear();
    flow_b.summary.request_bytes = 0;
    flow_b.response.as_mut().unwrap().headers.push(Header {
        name: "Content-Type".into(),
        value: b"text/html".to_vec(),
    });
    flow_b.response.as_mut().unwrap().body =
        b"<!DOCTYPE html><html><head><title>Bravo</title></head><body></body></html>".to_vec();
    flow_b.summary.response_bytes = flow_b.response.as_ref().unwrap().body.len() as u64;
    state.store.put(&flow_b).unwrap();

    let mut flow_a = super::super::tests::completed_flow();
    flow_a.summary.id = Uuid::from_u128(2);
    flow_a.summary.source = TrafficSource::Proxy;
    flow_a.summary.url = "http://127.0.0.1:9001/fixture/a?k=1".into();
    flow_a.request.url = flow_a.summary.url.clone();
    flow_a.response.as_mut().unwrap().headers.push(Header {
        name: "Content-Type".into(),
        value: b"text/html".to_vec(),
    });
    flow_a.response.as_mut().unwrap().body =
        b"<!DOCTYPE html><html><head><title>Alpha</title></head><body></body></html>".to_vec();
    flow_a.summary.response_bytes = flow_a.response.as_ref().unwrap().body.len() as u64;
    state.store.put(&flow_a).unwrap();

    // Sort by Title ASC -> builds cached LiveHistoryIndex with sort_meta_loaded = true.
    let mut q = query(state.project, 1);
    q.sort = HttpHistorySort {
        column: HttpHistorySortColumn::Title,
        ascending: true,
    };
    state
        .command(Command::QueryHttpHistory { query: q.clone() })
        .await
        .unwrap();
    complete_next(&mut state).await;
    let Some(Event::HttpHistoryPage {
        result: Ok(page1), ..
    }) = state.queries.http.history.result.take()
    else {
        panic!("expected title-sorted page");
    };
    assert_eq!(
        page1.rows.iter().map(|r| r.id()).collect::<Vec<_>>(),
        vec![
            HistoryEntryId::Live(flow_a.summary.id),
            HistoryEntryId::Live(flow_b.summary.id),
        ]
    );
    let idx_ptr_before = Arc::as_ptr(
        &state
            .queries
            .http
            .cached_live_index
            .as_ref()
            .expect("cached index after Title sort")
            .1,
    );

    // Switching to another metadata sort column (Params DESC) reuses the exact same cached index!
    q.query_revision = 2;
    q.sort = HttpHistorySort {
        column: HttpHistorySortColumn::Params,
        ascending: false,
    };
    state
        .command(Command::QueryHttpHistory { query: q.clone() })
        .await
        .unwrap();
    complete_next(&mut state).await;
    let Some(Event::HttpHistoryPage {
        result: Ok(page2), ..
    }) = state.queries.http.history.result.take()
    else {
        panic!("expected params-sorted page");
    };
    assert_eq!(
        page2.rows.iter().map(|r| r.id()).collect::<Vec<_>>(),
        vec![
            HistoryEntryId::Live(flow_a.summary.id),
            HistoryEntryId::Live(flow_b.summary.id),
        ]
    );
    let idx_ptr_after = Arc::as_ptr(
        &state
            .queries
            .http
            .cached_live_index
            .as_ref()
            .expect("cached index still present")
            .1,
    );
    assert_eq!(
        idx_ptr_before, idx_ptr_after,
        "switching between metadata sort columns must reuse cached LiveHistoryIndex"
    );

    // Add a new flow ("AAA") and sort by Title ASC -> incrementally patched with CompactSortMeta!
    let mut flow_aaa = super::super::tests::completed_flow();
    flow_aaa.summary.id = Uuid::from_u128(3);
    flow_aaa.summary.source = TrafficSource::Proxy;
    flow_aaa.summary.url = "http://127.0.0.1:9001/fixture/aaa".into();
    flow_aaa.request.url = flow_aaa.summary.url.clone();
    flow_aaa.request.body.clear();
    flow_aaa.summary.request_bytes = 0;
    flow_aaa.response.as_mut().unwrap().headers.push(Header {
        name: "Content-Type".into(),
        value: b"text/html".to_vec(),
    });
    flow_aaa.response.as_mut().unwrap().body =
        b"<!DOCTYPE html><html><head><title>AAA</title></head><body></body></html>".to_vec();
    flow_aaa.summary.response_bytes = flow_aaa.response.as_ref().unwrap().body.len() as u64;
    state.store.put(&flow_aaa).unwrap();

    q.query_revision = 3;
    q.sort = HttpHistorySort {
        column: HttpHistorySortColumn::Title,
        ascending: true,
    };
    state
        .command(Command::QueryHttpHistory { query: q })
        .await
        .unwrap();
    complete_next(&mut state).await;
    let Some(Event::HttpHistoryPage {
        result: Ok(page3), ..
    }) = state.queries.http.history.result.take()
    else {
        panic!("expected incrementally patched title-sorted page");
    };
    assert_eq!(
        page3.rows.iter().map(|r| r.id()).collect::<Vec<_>>(),
        vec![
            HistoryEntryId::Live(flow_aaa.summary.id),
            HistoryEntryId::Live(flow_a.summary.id),
            HistoryEntryId::Live(flow_b.summary.id),
        ]
    );
}
