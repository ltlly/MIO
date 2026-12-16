use tokio_util::sync::CancellationToken;

use super::*;
use crate::{
    AuditFinding, AuditPhase, AuditStateSnapshot, Draft, FlowId, FlowRecord, FlowState,
    HttpResponse, HttpVersion, IntruderRetention, IntruderRunState, IntruderSpec, IntruderTab,
    IssueConfidence, ProjectKey, TrafficSource, Uuid,
    intruder::{AttackType, Position},
    store::ProjectStore,
};

fn project(store: &ProjectStore) -> ProjectKey {
    ProjectKey {
        id: store.id,
        generation: 1,
    }
}

fn sample_finding(flow_id: Option<FlowId>) -> AuditFinding {
    AuditFinding {
        id: Uuid::new_v4(),
        issue_id: "0x00200300".to_owned(),
        title: "反射告警".to_owned(),
        severity_label: "高".to_owned(),
        severity_rank: 3,
        confidence: IssueConfidence::Firm,
        phase: AuditPhase::Active,
        host: "127.0.0.1".to_owned(),
        url: "http://127.0.0.1/test".to_owned(),
        parameter: Some("q".to_owned()),
        flow_id,
        summary: "摘要".to_owned(),
        evidence: "证据".to_owned(),
        request_highlights: Vec::new(),
        response_highlights: Vec::new(),
        remediation: "修复".to_owned(),
        detected_unix_ms: 1_700_000_000_000,
    }
}

#[test]
fn get_set_overwrite_reopen_and_plugin_isolation() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("plugin-kv.mio");
    let cancel = CancellationToken::new();
    {
        let mut store = ProjectStore::create(Some(&path)).unwrap();
        let key = project(&store);
        assert_eq!(
            store.plugin_storage_get(key, "plugin.a", "k1").unwrap(),
            None
        );
        store
            .plugin_storage_set(key, "plugin.a", "k1", &[0, 255, 1], &cancel)
            .unwrap();
        store
            .plugin_storage_set(key, "plugin.b", "k1", b"other", &cancel)
            .unwrap();
        assert_eq!(
            store
                .plugin_storage_get(key, "plugin.a", "k1")
                .unwrap()
                .as_deref(),
            Some(&[0, 255, 1][..])
        );
        assert_eq!(
            store.plugin_storage_get(key, "plugin.a", "K1").unwrap(),
            None
        );
        assert_eq!(
            store
                .plugin_storage_get(key, "plugin.b", "k1")
                .unwrap()
                .as_deref(),
            Some(&b"other"[..])
        );
        store
            .plugin_storage_set(key, "plugin.a", "k1", b"updated", &cancel)
            .unwrap();
        store.save(None).unwrap();
        store.close().unwrap();
    }
    let reopened = ProjectStore::open(&path).unwrap();
    let key = project(&reopened);
    assert_eq!(
        reopened
            .plugin_storage_get(key, "plugin.a", "k1")
            .unwrap()
            .as_deref(),
        Some(&b"updated"[..])
    );
    assert_eq!(
        reopened
            .plugin_storage_get(key, "plugin.b", "k1")
            .unwrap()
            .as_deref(),
        Some(&b"other"[..])
    );
    reopened.close().unwrap();
}

#[test]
fn limit_rejections_leave_no_partial_writes() {
    let mut store = ProjectStore::create(None).unwrap();
    let key = project(&store);
    let cancel = CancellationToken::new();

    assert!(
        store
            .plugin_storage_set(key, "", "k", b"v", &cancel)
            .is_err()
    );
    assert!(
        store
            .plugin_storage_set(key, &"p".repeat(129), "k", b"v", &cancel)
            .is_err()
    );
    assert!(
        store
            .plugin_storage_set(key, "bad:id", "k", b"v", &cancel)
            .is_err()
    );
    assert!(
        store
            .plugin_storage_set(key, "p", "", b"v", &cancel)
            .is_err()
    );
    assert!(
        store
            .plugin_storage_set(
                key,
                "p",
                &"k".repeat(MAX_STORAGE_KEY_BYTES + 1),
                b"v",
                &cancel
            )
            .is_err()
    );
    assert!(
        store
            .plugin_storage_set(
                key,
                "p",
                "k",
                &vec![1; MAX_STORAGE_VALUE_BYTES + 1],
                &cancel
            )
            .is_err()
    );

    for idx in 0..MAX_ENTRIES {
        store
            .plugin_storage_set(key, "plugin.cap", &format!("k{idx}"), &[1], &cancel)
            .unwrap();
    }
    let before: Vec<u8> = store
        .connection
        .query_row(
            "SELECT value FROM main.metadata WHERE key='plugin_storage:plugin.cap'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(
        store
            .plugin_storage_set(key, "plugin.cap", "extra", &[2], &cancel)
            .is_err()
    );
    let after: Vec<u8> = store
        .connection
        .query_row(
            "SELECT value FROM main.metadata WHERE key='plugin_storage:plugin.cap'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(after, before);
    store
        .plugin_storage_set(key, "plugin.cap", "k0", &[9], &cancel)
        .unwrap();

    for idx in 1..MAX_NAMESPACES {
        store
            .plugin_storage_set(key, &format!("ns.{idx}"), "k", &[1], &cancel)
            .unwrap();
    }
    assert!(
        store
            .plugin_storage_set(key, "ns.overflow", "k", &[1], &cancel)
            .is_err()
    );
    assert_eq!(
        store.plugin_storage_get(key, "ns.overflow", "k").unwrap(),
        None
    );
}

fn finished_intruder_two_flows(
    store: &mut ProjectStore,
    run_id: Uuid,
) -> (crate::IntruderRunSummary, FlowRecord, FlowRecord) {
    let spec = IntruderSpec {
        resource_pool: None,
        baseline_request: false,
        revision: 1,
        draft: Draft {
            revision: 1,
            target: "http://127.0.0.1:1".into(),
            raw: b"POST / HTTP/1.1\r\n\r\nX".to_vec(),
            version: HttpVersion::Http11,
        },
        attack_type: AttackType::Sniper,
        positions: vec![Position { start: 19, end: 20 }],
        payload_sets: vec![vec![b"1".to_vec(), b"2".to_vec()]],
        max_concurrent_requests: 1,
        request_timeout_ms: 1000,
        update_host_header: true,
        save_to_project: true,
    };
    let mut ws = store.workspace().unwrap();
    let tab = Uuid::new_v4();
    ws.intruder.tabs.push(IntruderTab {
        id: tab,
        title: "kv-audit-test".into(),
        group: None,
        spec: spec.clone(),
        last_run: None,
    });
    ws.intruder.active = Some(tab);
    ws.revision += 1;
    store.save_workspace(&ws).unwrap();
    store.create_intruder_run(run_id, tab, &spec, 100).unwrap();
    let mut f1 = super::super::tests::record();
    f1.summary.source = TrafficSource::Intruder;
    f1.summary.state = FlowState::Complete;
    f1.summary.status = Some(200);
    f1.summary.response_bytes = 2;
    f1.response = Some(HttpResponse {
        status: 200,
        version: HttpVersion::Http11,
        reason_phrase: None,
        headers: vec![],
        body: b"ok".to_vec(),
        trailers: vec![],
    });
    let mut f2 = f1.clone();
    f2.summary.id = Uuid::new_v4();
    store.put_intruder_result(run_id, 0, Ok(&f1)).unwrap();
    store.put_intruder_result(run_id, 1, Ok(&f2)).unwrap();
    let run = store
        .set_intruder_state(run_id, IntruderRunState::Completed)
        .unwrap();
    (run, f1, f2)
}

#[test]
fn plugin_storage_and_audit_state_coexist_with_intruder_discard_and_pin_flows() {
    let mut store = ProjectStore::create(None).unwrap();
    let key = project(&store);
    let cancel = CancellationToken::new();
    store
        .plugin_storage_set(key, "scanner.helper", "token", b"secret", &cancel)
        .unwrap();

    let (run, pinned_flow, unpinned_flow) = finished_intruder_two_flows(&mut store, Uuid::new_v4());
    store
        .write_audit_state(
            &AuditStateSnapshot {
                revision: 1,
                live_passive_enabled: true,
                live_passive_crawl_enabled: true,
                live_passive_suite_scope_only: false,
                tasks: Vec::new(),
                findings: vec![sample_finding(Some(pinned_flow.summary.id))],
            },
            &cancel,
        )
        .unwrap();

    let mut next_ws = store.workspace().unwrap();
    next_ws.revision += 1;
    let receipt = store
        .discard_intruder_run(run.id, run.revision, next_ws, &cancel)
        .unwrap();
    assert_eq!((receipt.deleted_flows, receipt.retained_flows), (1, 1));
    assert_eq!(store.read(pinned_flow.summary.id).unwrap(), pinned_flow);
    assert!(
        store
            .read_optional(unpinned_flow.summary.id)
            .unwrap()
            .is_none()
    );

    let (run2, session_pinned, session_unpinned) =
        finished_intruder_two_flows(&mut store, Uuid::new_v4());
    store
        .write_audit_state(
            &AuditStateSnapshot {
                revision: 2,
                live_passive_enabled: true,
                live_passive_crawl_enabled: true,
                live_passive_suite_scope_only: false,
                tasks: Vec::new(),
                findings: vec![
                    sample_finding(Some(pinned_flow.summary.id)),
                    sample_finding(Some(session_pinned.summary.id)),
                ],
            },
            &cancel,
        )
        .unwrap();
    let mut ws2 = store.workspace().unwrap();
    ws2.revision += 1;
    let moved = store
        .set_intruder_retention(
            key,
            run2.id,
            run2.revision,
            IntruderRetention::Session,
            ws2,
            &cancel,
        )
        .unwrap();
    let mut ws3 = store.workspace().unwrap();
    ws3.revision += 1;
    let receipt2 = store
        .discard_intruder_run(run2.id, moved.run.revision, ws3, &cancel)
        .unwrap();
    assert_eq!((receipt2.deleted_flows, receipt2.retained_flows), (1, 1));
    assert_eq!(
        store.read(session_pinned.summary.id).unwrap(),
        session_pinned
    );
    assert!(
        store
            .read_optional(session_unpinned.summary.id)
            .unwrap()
            .is_none()
    );

    assert!(
        store
            .plugin_storage_get(
                ProjectKey {
                    id: store.id,
                    generation: 1
                },
                "bad/id",
                "k"
            )
            .is_err()
    );
    store
        .connection
        .execute(
            "UPDATE main.metadata SET value='corrupt' WHERE key='audit_state'",
            [],
        )
        .unwrap();
    let tx = store.connection.unchecked_transaction().unwrap();
    assert!(ops::audit_pinned_flows(&tx).is_err());
    tx.rollback().unwrap();
}

fn proxy_flow(url: &str, started: i64) -> FlowRecord {
    let mut flow = super::super::tests::record();
    flow.summary.id = Uuid::new_v4();
    flow.summary.source = TrafficSource::Proxy;
    flow.summary.started_unix_ms = started;
    flow.summary.url = url.into();
    flow.request.url = url.into();
    flow
}

#[test]
fn legacy_metadata_live_http_annotations_read_corruption_rejection_and_lazy_migration_on_write() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("legacy-live-annotations.mio");
    let cancel = CancellationToken::new();

    let f1 = proxy_flow("https://example.invalid/one", 10);
    let f2 = proxy_flow("https://example.invalid/two", 20);
    let legacy_map = BTreeMap::from([
        (
            f1.summary.id,
            LiveHttpAnnotation {
                notes_revision: 2,
                notes: "legacy note one".into(),
                highlight_revision: 1,
                highlight: 3,
            },
        ),
        (
            f2.summary.id,
            LiveHttpAnnotation {
                notes_revision: 1,
                notes: "legacy note two".into(),
                highlight_revision: 2,
                highlight: 5,
            },
        ),
    ]);
    let legacy_blob = serde_json::to_vec(&legacy_map).unwrap();

    {
        let mut store = ProjectStore::create(Some(&path)).unwrap();
        store.put(&f1).unwrap();
        store.put(&f2).unwrap();
        // Simulate a legacy schema=2 project created before live_http_annotations table existed.
        store
            .connection
            .execute_batch("DROP TABLE live_http_annotations;")
            .unwrap();
        store
            .connection
            .execute(
                "INSERT INTO main.metadata(key,value) VALUES(?1,?2)",
                params![LIVE_HTTP_ANNOTATIONS_KEY, legacy_blob.as_slice()],
            )
            .unwrap();
        store.save(None).unwrap();
        store.close().unwrap();
    }

    // Legacy schema=2 project without live_http_annotations table must still open cleanly.
    let mut store = ProjectStore::open(&path).unwrap();
    let key = project(&store);
    assert!(!live_http_annotations_table_exists(&store.connection).unwrap());

    // Read-only reads must work seamlessly from legacy metadata without creating the table.
    store.reject_writes(true);
    assert_eq!(
        read_live_http_annotations(&store.connection).unwrap(),
        legacy_map
    );
    assert_eq!(
        read_live_http_annotation(&store.connection, f1.summary.id).unwrap(),
        legacy_map.get(&f1.summary.id).cloned()
    );
    assert_eq!(
        read_live_http_annotations_subset(&store.connection, &[f2.summary.id]).unwrap(),
        BTreeMap::from([(f2.summary.id, legacy_map[&f2.summary.id].clone())])
    );
    let loaded_note = store.ext_http_notes(key, Uuid::nil(), f1.summary.id).unwrap();
    assert_eq!((loaded_note.revision, loaded_note.text.as_str()), (2, "legacy note one"));
    let loaded_hl = store
        .ext_http_highlights(
            key,
            &[crate::ExtHttpHighlightChange {
                source_id: Uuid::nil(),
                item_id: f2.summary.id,
                expected_highlight_revision: 0,
                color: 0,
            }],
        )
        .unwrap();
    assert_eq!(loaded_hl[0].2, crate::ExtHttpHighlight { revision: 2, color: 5 });
    assert!(!live_http_annotations_table_exists(&store.connection).unwrap());
    store.reject_writes(false);

    // Corruption rejection: corrupted legacy metadata must fail reads AND writes without migrating.
    let corrupted_payloads: Vec<Vec<u8>> = vec![
        b"{not-valid-json".to_vec(),
        format!(
            "{{\"{}\":{{\"notes_revision\":1,\"notes\":\"a\"}},\"{}\":{{\"notes_revision\":1,\"notes\":\"b\"}}}}",
            f1.summary.id, f1.summary.id
        )
        .into_bytes(),
        format!(
            "{{\"{}\":{{\"notes_revision\":0,\"notes\":\"rev0-nonempty\",\"highlight_revision\":0,\"highlight\":0}}}}",
            f1.summary.id
        )
        .into_bytes(),
        format!(
            "{{\"{}\":{{\"notes_revision\":0,\"notes\":\"\",\"highlight_revision\":1,\"highlight\":10}}}}",
            f1.summary.id
        )
        .into_bytes(),
    ];
    for bad in &corrupted_payloads {
        store
            .connection
            .execute(
                "UPDATE main.metadata SET value=?2 WHERE key=?1",
                params![LIVE_HTTP_ANNOTATIONS_KEY, bad.as_slice()],
            )
            .unwrap();
        assert!(read_live_http_annotations(&store.connection).is_err());
        assert!(read_live_http_annotation(&store.connection, f1.summary.id).is_err());
        assert!(read_live_http_annotations_subset(&store.connection, &[f1.summary.id]).is_err());
        assert!(
            store
                .set_ext_http_notes(key, Uuid::nil(), f1.summary.id, 2, "overwrite", &cancel)
                .is_err()
        );
        assert!(
            store
                .set_ext_http_highlights(
                    key,
                    &[crate::ExtHttpHighlightChange {
                        source_id: Uuid::nil(),
                        item_id: f1.summary.id,
                        expected_highlight_revision: 1,
                        color: 4,
                    }],
                    &cancel
                )
                .is_err()
        );
        assert!(!live_http_annotations_table_exists(&store.connection).unwrap());
    }
    // Non-blob legacy metadata value must also be rejected.
    store
        .connection
        .execute(
            "UPDATE main.metadata SET value='plain-text' WHERE key=?1",
            [LIVE_HTTP_ANNOTATIONS_KEY],
        )
        .unwrap();
    assert!(read_live_http_annotations(&store.connection).is_err());

    // Restore valid legacy JSON and trigger lazy migration via a point note update.
    store
        .connection
        .execute(
            "UPDATE main.metadata SET value=?2 WHERE key=?1",
            params![LIVE_HTTP_ANNOTATIONS_KEY, legacy_blob.as_slice()],
        )
        .unwrap();
    let saved = store
        .set_ext_http_notes(key, Uuid::nil(), f1.summary.id, 2, "migrated note one", &cancel)
        .unwrap();
    assert_eq!((saved.revision, saved.text.as_str()), (3, "migrated note one"));

    // Table must now exist, legacy metadata row must be deleted, and both entries preserved.
    assert!(live_http_annotations_table_exists(&store.connection).unwrap());
    let legacy_row_count: i64 = store
        .connection
        .query_row(
            "SELECT count(*) FROM main.metadata WHERE key=?1 COLLATE BINARY",
            [LIVE_HTTP_ANNOTATIONS_KEY],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(legacy_row_count, 0);
    let table_map = read_live_http_annotations(&store.connection).unwrap();
    assert_eq!(table_map.len(), 2);
    assert_eq!(
        table_map[&f1.summary.id],
        LiveHttpAnnotation {
            notes_revision: 3,
            notes: "migrated note one".into(),
            highlight_revision: 1,
            highlight: 3,
        }
    );
    assert_eq!(table_map[&f2.summary.id], legacy_map[&f2.summary.id]);

    // Schema guard must reject a malformed live_http_annotations table missing required columns.
    store.save(None).unwrap();
    store.close().unwrap();
    {
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch("ALTER TABLE live_http_annotations DROP COLUMN highlight;")
            .unwrap();
        conn.close().unwrap();
    }
    let err = ProjectStore::open(&path).err().unwrap().to_string();
    assert!(err.contains("live_http_annotations"), "unexpected error: {err}");
}

#[test]
fn live_http_annotations_table_point_updates_removals_budget_and_row_validation() {
    let mut store = ProjectStore::create(None).unwrap();
    let key = project(&store);
    let cancel = CancellationToken::new();

    let f1 = proxy_flow("https://example.invalid/a", 10);
    let f2 = proxy_flow("https://example.invalid/b", 20);
    let f3 = proxy_flow("https://example.invalid/c", 30);
    store.put(&f1).unwrap();
    store.put(&f2).unwrap();
    store.put(&f3).unwrap();

    // Point note and highlight updates write directly to live_http_annotations, not metadata.
    let n1 = store
        .set_ext_http_notes(key, Uuid::nil(), f1.summary.id, 0, "first note", &cancel)
        .unwrap();
    assert_eq!(n1.revision, 1);
    let h1 = store
        .set_ext_http_highlights(
            key,
            &[
                crate::ExtHttpHighlightChange {
                    source_id: Uuid::nil(),
                    item_id: f1.summary.id,
                    expected_highlight_revision: 0,
                    color: 2,
                },
                crate::ExtHttpHighlightChange {
                    source_id: Uuid::nil(),
                    item_id: f2.summary.id,
                    expected_highlight_revision: 0,
                    color: 7,
                },
            ],
            &cancel,
        )
        .unwrap();
    assert_eq!(h1[0].2, crate::ExtHttpHighlight { revision: 1, color: 2 });
    assert_eq!(h1[1].2, crate::ExtHttpHighlight { revision: 1, color: 7 });

    // Batch note update on f2 and f3.
    let batch_receipts = store
        .set_ext_http_notes_batch(
            key,
            &[(Uuid::nil(), f2.summary.id, 0), (Uuid::nil(), f3.summary.id, 0)],
            "shared note",
            &cancel,
        )
        .unwrap();
    assert_eq!(batch_receipts.len(), 2);
    assert_eq!(batch_receipts[0].2, 1);
    assert_eq!(batch_receipts[1].2, 1);

    let legacy_exists: bool = store
        .connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM main.metadata WHERE key=?1 COLLATE BINARY)",
            [LIVE_HTTP_ANNOTATIONS_KEY],
            |row| row.get(0),
        )
        .unwrap();
    assert!(!legacy_exists);

    // Point reads and subset reads return exact per-flow state.
    assert_eq!(
        read_live_http_annotation(&store.connection, f1.summary.id)
            .unwrap()
            .unwrap(),
        LiveHttpAnnotation {
            notes_revision: 1,
            notes: "first note".into(),
            highlight_revision: 1,
            highlight: 2,
        }
    );
    let subset = read_live_http_annotations_subset(
        &store.connection,
        &[f2.summary.id, f3.summary.id, f2.summary.id],
    )
    .unwrap();
    assert_eq!(subset.len(), 2);
    assert_eq!(subset[&f2.summary.id].highlight, 7);
    assert_eq!(subset[&f2.summary.id].notes, "shared note");
    assert_eq!(subset[&f3.summary.id].notes, "shared note");
    assert_eq!(subset[&f3.summary.id].highlight, 0);

    // Upserting a default entry deletes that row; remove_live_http_annotations deletes only targets.
    {
        let tx = store.connection.transaction().unwrap();
        upsert_live_http_annotations(
            &tx,
            &[(f3.summary.id, LiveHttpAnnotation::default())],
            &cancel,
        )
        .unwrap();
        tx.commit().unwrap();
    }
    assert!(
        read_live_http_annotation(&store.connection, f3.summary.id)
            .unwrap()
            .is_none()
    );
    {
        let tx = store.connection.transaction().unwrap();
        remove_live_http_annotations(&tx, &[f2.summary.id]).unwrap();
        tx.commit().unwrap();
    }
    let remaining = read_live_http_annotations(&store.connection).unwrap();
    assert_eq!(remaining.len(), 1);
    assert!(remaining.contains_key(&f1.summary.id));

    // Total 8 MiB budget enforcement rolls back cleanly on overflow.
    let big_note = "x".repeat(MAX_LIVE_NOTE_BYTES);
    let mut fill_updates = Vec::new();
    for _ in 0..127 {
        fill_updates.push((
            Uuid::new_v4(),
            LiveHttpAnnotation {
                notes_revision: 1,
                notes: big_note.clone(),
                highlight_revision: 0,
                highlight: 0,
            },
        ));
    }
    {
        let tx = store.connection.transaction().unwrap();
        upsert_live_http_annotations(&tx, &fill_updates, &cancel).unwrap();
        tx.commit().unwrap();
    }
    let before_count: i64 = store
        .connection
        .query_row("SELECT count(*) FROM main.live_http_annotations", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(before_count, 128);
    {
        let tx = store.connection.transaction().unwrap();
        let overflow_res = upsert_live_http_annotations(
            &tx,
            &[(
                Uuid::new_v4(),
                LiveHttpAnnotation {
                    notes_revision: 1,
                    notes: big_note.clone(),
                    highlight_revision: 0,
                    highlight: 0,
                },
            )],
            &cancel,
        );
        assert!(overflow_res.is_err());
        assert!(overflow_res.unwrap_err().to_string().contains("8 MiB"));
        tx.rollback().unwrap();
    }
    let after_count: i64 = store
        .connection
        .query_row("SELECT count(*) FROM main.live_http_annotations", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(after_count, before_count);

    // Tampered rows in a table recreated without CHECK constraints must be rejected on read.
    store
        .connection
        .execute_batch(
            "DROP TABLE live_http_annotations;
             CREATE TABLE live_http_annotations (
                 flow TEXT PRIMARY KEY NOT NULL,
                 notes_revision INTEGER NOT NULL,
                 notes TEXT NOT NULL,
                 highlight_revision INTEGER NOT NULL,
                 highlight INTEGER NOT NULL
             ) WITHOUT ROWID;",
        )
        .unwrap();
    store
        .connection
        .execute(
            "INSERT INTO live_http_annotations VALUES(?1, 0, 'bad-rev-zero', 0, 0)",
            [f1.summary.id.to_string()],
        )
        .unwrap();
    assert!(read_live_http_annotation(&store.connection, f1.summary.id).is_err());
    assert!(read_live_http_annotations(&store.connection).is_err());

    store
        .connection
        .execute(
            "UPDATE live_http_annotations SET notes_revision=1, notes='ok', highlight_revision=1, highlight=10 WHERE flow=?1",
            [f1.summary.id.to_string()],
        )
        .unwrap();
    assert!(read_live_http_annotation(&store.connection, f1.summary.id).is_err());
    assert!(read_live_http_annotations(&store.connection).is_err());
    store.close().unwrap();
}
