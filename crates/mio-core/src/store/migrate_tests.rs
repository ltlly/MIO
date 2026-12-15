use std::{
    fs,
    io::Write,
    path::Path,
};

use flate2::{Compression, write::ZlibEncoder};
use rusqlite::{Connection, OpenFlags, params};
use tokio_util::sync::CancellationToken;

use crate::{
    FlowProvenance, FlowRecord, FlowState, FlowSummary, Header, HttpHistoryFilter,
    HttpHistoryQuery, HttpRequest, HttpResponse, HttpVersion, ProjectKey, ProvenanceActor,
    ResponseProvenanceStep, SlimSaveOptions, TrafficSource, Uuid,
    Workspace,
};

use super::{
    APPLICATION_ID, BODY_CODEC_RAW, LEGACY_SCHEMA, ProjectStore, SCHEMA,
    body_codec::BODY_CODEC_ZSTD,
    heads::{RequestHead, ResponseHead},
    json_validate::{is_valid_unique_json_object, validate_request_head_blob, validate_response_head_blob},
    lifecycle::sqlite_sidecar_path,
    messages::source_code,
    provenance,
};

fn make_req(url: &str, body: Vec<u8>, content_type: Option<&str>) -> HttpRequest {
    let mut headers = vec![
        Header {
            name: "Host".into(),
            value: b"app.example.invalid".to_vec(),
        },
        Header {
            name: "X-Binary".into(),
            value: vec![0x01, 0x02, 0xfe, 0xff],
        },
    ];
    if let Some(ct) = content_type {
        headers.push(Header {
            name: "Content-Type".into(),
            value: ct.as_bytes().to_vec(),
        });
    }
    HttpRequest {
        method: "POST".into(),
        url: url.into(),
        version: HttpVersion::Http11,
        headers,
        body,
        trailers: Vec::new(),
    }
}

fn make_resp(status: u16, body: Vec<u8>, content_type: Option<&str>) -> HttpResponse {
    let mut headers = Vec::new();
    if let Some(ct) = content_type {
        headers.push(Header {
            name: "Content-Type".into(),
            value: ct.as_bytes().to_vec(),
        });
    }
    HttpResponse {
        status,
        version: HttpVersion::Http11,
        reason_phrase: Some(b"OK".to_vec()),
        headers,
        body,
        trailers: Vec::new(),
    }
}

fn make_flow(id: Uuid, started: i64, req: HttpRequest, resp: Option<HttpResponse>) -> FlowRecord {
    let status = resp.as_ref().map(|r| r.status);
    let response_bytes = resp.as_ref().map_or(0, |r| r.body.len() as u64);
    FlowRecord {
        summary: FlowSummary {
            id,
            revision: 1,
            source: TrafficSource::Proxy,
            method: req.method.clone(),
            url: req.url.clone(),
            state: FlowState::Complete,
            status,
            request_bytes: req.body.len() as u64,
            response_bytes,
            started_unix_ms: started,
            elapsed_ms: 12,
        },
        request: req,
        response: resp,
    }
}

fn encode_legacy_zlib_provenance(prov: &FlowProvenance) -> Vec<u8> {
    let json = serde_json::to_vec(prov).unwrap();
    let mut out = Vec::new();
    out.extend_from_slice(b"Z\x01");
    let mut encoder = ZlibEncoder::new(&mut out, Compression::new(1));
    encoder.write_all(&json).unwrap();
    encoder.finish().unwrap();
    out
}

/// Creates a genuine v1 SQLite project (user_version=1, messages table without body_codec,
/// uncompressed bodies, legacy Z\x01 duplicated provenance, custom table, and uncheckpointed WAL).
fn create_v1_fixture(path: &Path) -> (Uuid, Vec<(FlowRecord, Option<HttpResponse>, Option<FlowProvenance>)>) {
    // First create a v2 store in temp, then downgrade its DDL to genuine v1.
    let conn = Connection::open(path).unwrap();
    conn.execute_batch(&format!("
        PRAGMA application_id = {APPLICATION_ID};
        PRAGMA user_version = {LEGACY_SCHEMA};
        PRAGMA journal_mode = WAL;
        PRAGMA wal_autocheckpoint = 0;
        CREATE TABLE metadata (key TEXT PRIMARY KEY, value BLOB NOT NULL) WITHOUT ROWID;
        CREATE TABLE flows (
            id TEXT PRIMARY KEY, revision INTEGER NOT NULL, started INTEGER NOT NULL,
            url TEXT NOT NULL, method TEXT NOT NULL, state TEXT NOT NULL, summary BLOB NOT NULL,
            listener_port INTEGER, source TEXT, status INTEGER, response_bytes INTEGER,
            elapsed_ms INTEGER, capture_number INTEGER, response_length INTEGER
        );
        CREATE INDEX flows_started ON flows(started DESC, id);
        CREATE INDEX flows_state ON flows(state);
        CREATE INDEX flows_source_started ON flows(source, started DESC, id);
        CREATE INDEX flows_source_status ON flows(source, status);
        CREATE INDEX flows_source_capture ON flows(source, capture_number);
        CREATE TABLE messages (
            flow TEXT NOT NULL REFERENCES flows(id) ON DELETE CASCADE,
            side INTEGER NOT NULL, head BLOB NOT NULL, body BLOB NOT NULL,
            PRIMARY KEY(flow, side)
        ) WITHOUT ROWID;
    ")).unwrap();
    super::websocket::create_schema(&conn).unwrap();
    super::websocket::create_originals(&conn).unwrap();
    super::websocket::create_connections(&conn).unwrap();
    super::websocket_notes::create_schema(&conn).unwrap();
    super::ext_archive::create_schema(&conn).unwrap();
    super::ext_archive::http_notes::create_schema(&conn).unwrap();
    super::ext_archive::http_highlights::create_schema(&conn).unwrap();
    super::intruder::create_schema(&conn).unwrap();
    super::repeater_history::create_schema(&conn).unwrap();
    super::target_site_map::create_schema(&conn).unwrap();
    conn.execute_batch("
        CREATE TABLE custom_user_ext (k TEXT PRIMARY KEY, v BLOB NOT NULL);
        CREATE INDEX custom_user_ext_v ON custom_user_ext(length(v));
        INSERT INTO custom_user_ext VALUES ('alpha', X'DEADBEEF');
    ").unwrap();

    let project_id = Uuid::new_v4();
    conn.execute("INSERT INTO metadata VALUES ('id', ?1)", [project_id.to_string()]).unwrap();
    conn.execute(
        "INSERT INTO metadata VALUES ('workspace', ?1)",
        [serde_json::to_vec(&Workspace::default()).unwrap()],
    ).unwrap();

    let mut expected = Vec::new();
    let big_json: Vec<u8> = format!(
        "{{\"items\":[{}]}}",
        (0..600)
            .map(|i| format!("{{\"id\":{i},\"name\":\"entry-{i}-synthetic-payload-data\"}}"))
            .collect::<Vec<_>>()
            .join(",")
    )
    .into_bytes();
    let big_orig_body: Vec<u8> = [b"compressed-or-pre-edit-".as_slice(), &big_json[..big_json.len() / 2]].concat();
    let big_mid_body: Vec<u8> = [b"intermediate-step-".as_slice(), &big_json[..big_json.len() / 3]].concat();

    // Put first half into main DB, checkpoint, then put second half purely in WAL.
    for idx in 0..24usize {
        let id = Uuid::new_v4();
        let req_body = if idx % 3 == 0 {
            b"tiny".to_vec()
        } else {
            format!("{{\"token\":\"abc-{idx}\",\"pad\":\"{}\"}}", "x".repeat(512)).into_bytes()
        };
        let req = make_req(
            &format!("https://app.example.invalid/api/v1/item/{idx}"),
            req_body,
            Some("application/json"),
        );
        let orig_resp = make_resp(200, big_orig_body.clone(), Some("application/json"));
        let final_resp = make_resp(200, big_json.clone(), Some("application/json"));
        let flow = make_flow(id, 1_700_000_000_000 + idx as i64, req.clone(), Some(final_resp.clone()));
        let mut req_head = RequestHead::from(&req);
        req_head.capture_number = Some((idx + 1) as u64);
        let mut resp_head = ResponseHead::from(&final_resp);
        resp_head.body_bytes = Some(final_resp.body.len() as u64);
        let mut orig_resp_head = ResponseHead::from(&orig_resp);
        orig_resp_head.body_bytes = Some(orig_resp.body.len() as u64);

        conn.execute(
            "INSERT INTO flows(id, revision, started, url, method, state, summary, source, status, response_bytes, elapsed_ms, capture_number)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)",
            params![
                id.to_string(),
                flow.summary.revision,
                flow.summary.started_unix_ms,
                &flow.summary.url,
                &flow.summary.method,
                "complete",
                serde_json::to_vec(&flow.summary).unwrap(),
                source_code(&flow.summary.source),
                200i64,
                final_resp.body.len() as i64,
                12i64,
                (idx + 1) as i64,
            ],
        ).unwrap();
        conn.execute(
            "INSERT INTO messages(flow, side, head, body) VALUES (?1, 0, ?2, ?3)",
            params![id.to_string(), serde_json::to_vec(&req_head).unwrap(), &req.body],
        ).unwrap();
        conn.execute(
            "INSERT INTO messages(flow, side, head, body) VALUES (?1, 1, ?2, ?3)",
            params![id.to_string(), serde_json::to_vec(&resp_head).unwrap(), &final_resp.body],
        ).unwrap();
        conn.execute(
            "INSERT INTO messages(flow, side, head, body) VALUES (?1, 3, ?2, ?3)",
            params![id.to_string(), serde_json::to_vec(&orig_resp_head).unwrap(), &orig_resp.body],
        ).unwrap();

        let mut prov = FlowProvenance::default();
        prov.response_steps.push(ResponseProvenanceStep {
            label: ProvenanceActor::Original.default_label(),
            actor: ProvenanceActor::Original,
            response: orig_resp.clone(),
        });
        if idx == 5 {
            let mid_resp = make_resp(200, big_mid_body.clone(), Some("application/json"));
            prov.response_steps.push(ResponseProvenanceStep {
                label: "Custom Middle Step".into(),
                actor: ProvenanceActor::PluginHook {
                    plugin_id: "lab.test".into(),
                    hook: "on_response".into(),
                },
                response: mid_resp,
            });
        }
        prov.response_steps.push(ResponseProvenanceStep {
            label: ProvenanceActor::UnpackCompressed.default_label(),
            actor: ProvenanceActor::UnpackCompressed,
            response: final_resp.clone(),
        });
        let legacy_blob = encode_legacy_zlib_provenance(&prov);
        conn.execute(
            "INSERT INTO metadata(key, value) VALUES (?1, ?2)",
            params![provenance::provenance_key(id), legacy_blob],
        ).unwrap();

        if idx == 11 {
            // Checkpoint first 12 flows into main DB; remaining 12 stay only in -wal!
            let _: (i32, i32, i32) = conn
                .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                })
                .unwrap();
        }
        expected.push((flow, Some(orig_resp), Some(prov)));
    }

    // Keep a dummy websocket_connections row and delete it so sqlite_sequence > max(id).
    let first_flow_id = expected[0].0.summary.id.to_string();
    conn.execute(
        "INSERT INTO websocket_connections(id, flow, listener_port) VALUES (42, ?1, 8080)",
        [&first_flow_id],
    ).unwrap();
    conn.execute("DELETE FROM websocket_connections WHERE id=42", []).unwrap();

    // Close without checkpointing the second half (simulate active/dirty WAL).
    // Open a second reader before closing writer so SQLite does NOT auto-checkpoint on close.
    let hold_reader = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let hold_tx = hold_reader.unchecked_transaction().unwrap();
    let _: i64 = hold_tx.query_row("SELECT count(*) FROM flows", [], |r| r.get(0)).unwrap();
    conn.close().unwrap();
    drop(hold_tx);
    hold_reader.close().unwrap();
    (project_id, expected)
}

#[test]
fn v1_project_with_uncompressed_bodies_legacy_provenance_and_wal_auto_compacts_on_open() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("legacy-v1.mio");
    let (project_id, expected) = create_v1_fixture(&path);

    let wal_path = sqlite_sidecar_path(&path, "-wal");
    assert!(wal_path.exists() && fs::metadata(&wal_path).unwrap().len() > 0, "fixture must have uncheckpointed WAL frames");
    let before_total = crate::sys_metrics::measure_project_disk_bytes(&path).unwrap();

    let store = ProjectStore::open(&path).unwrap();
    assert_eq!(store.id, project_id);
    let version: i32 = store
        .connection
        .pragma_query_value(None, "user_version", |r| r.get(0))
        .unwrap();
    assert_eq!(version, SCHEMA);
    let journal_limit: i64 = store
        .connection
        .pragma_query_value(None, "journal_size_limit", |r| r.get(0))
        .unwrap();
    assert_eq!(journal_limit, 64 * 1024 * 1024);

    let after_total = store.total_bytes().unwrap();
    assert!(
        after_total * 5 < before_total,
        "auto-compaction must shrink v1 project dramatically: before={before_total}, after={after_total}"
    );

    // Verify all 24 flows (both main DB and previously-WAL-only flows) survived byte-for-byte.
    for (idx, (flow, orig_resp, expected_prov)) in expected.iter().enumerate() {
        let actual = store.flows().read(flow.summary.id).unwrap();
        assert_eq!(actual, *flow, "flow {idx} mismatch");
        let orig = store.flows().original(flow.summary.id).unwrap();
        assert_eq!(orig.response.as_ref(), orig_resp.as_ref(), "orig response {idx} mismatch");
        assert_eq!(&orig.provenance, expected_prov.as_ref().unwrap(), "provenance {idx} mismatch");

        // Verify response body is zstd-compressed on disk.
        let (codec, stored_len): (u8, usize) = store
            .connection
            .query_row(
                "SELECT body_codec, length(body) FROM messages WHERE flow=?1 AND side=1",
                [flow.summary.id.to_string()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(codec, BODY_CODEC_ZSTD);
        assert!(stored_len < flow.response.as_ref().unwrap().body.len() / 4);

        // Verify 2-step provenance no longer duplicates response bodies.
        let prov_len: usize = store
            .connection
            .query_row(
                "SELECT length(value) FROM metadata WHERE key=?1",
                [provenance::provenance_key(flow.summary.id)],
                |r| r.get(0),
            )
            .unwrap();
        if idx != 5 {
            assert!(prov_len < 256, "2-step provenance for flow {idx} should be tiny ref-only, got {prov_len} bytes");
        }
    }

    // Verify custom table and sqlite_sequence preserved.
    let custom_val: Vec<u8> = store
        .connection
        .query_row("SELECT v FROM custom_user_ext WHERE k='alpha'", [], |r| r.get(0))
        .unwrap();
    assert_eq!(custom_val, vec![0xDE, 0xAD, 0xBE, 0xEF]);
    let ws_seq: i64 = store
        .connection
        .query_row("SELECT seq FROM sqlite_sequence WHERE name='websocket_connections'", [], |r| r.get(0))
        .unwrap();
    assert_eq!(ws_seq, 42);

    // Verify http_history_snapshot works over the compacted v2 project (including search & params).
    let mut query = HttpHistoryQuery {
        project: ProjectKey { id: store.id, generation: 1 },
        query_revision: 1,
        offset: 0,
        limit: 100,
        url_filter: String::new(),
        filter: HttpHistoryFilter::default(),
        sort: Default::default(),
        selected_ids: Vec::new(),
    };
    let res = store.flows().query_http_history(&query, &CancellationToken::new()).unwrap();
    assert_eq!(res.total, 24);

    query.filter.search_term = "entry-599-synthetic-payload-data".into();
    let searched = store.flows().query_http_history(&query, &CancellationToken::new()).unwrap();
    assert_eq!(searched.total, 24);

    query.filter.search_term.clear();
    query.filter.parameterized_only = true;
    let param_res = store.flows().query_http_history(&query, &CancellationToken::new()).unwrap();
    assert_eq!(param_res.total, 16, "16 of 24 flows have JSON bodies with parameters");

    store.close().unwrap();

    // Reopen as v2 cleanly without re-migrating.
    let reopened = ProjectStore::open(&path).unwrap();
    assert_eq!(reopened.id, project_id);
    assert_eq!(reopened.flows().read(expected[23].0.summary.id).unwrap(), expected[23].0);
    reopened.close().unwrap();
}

#[test]
fn corrupt_or_readonly_v1_project_is_rejected_without_modification() {
    // 1. Corrupt v1 (missing required table) must not modify the source file.
    let dir = tempfile::tempdir().unwrap();
    let corrupt_path = dir.path().join("corrupt-v1.mio");
    create_v1_fixture(&corrupt_path);
    {
        let conn = Connection::open(&corrupt_path).unwrap();
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE); PRAGMA journal_mode=DELETE; DROP TABLE ext_sources;").unwrap();
        conn.close().unwrap();
    }
    let before = fs::read(&corrupt_path).unwrap();
    assert!(ProjectStore::open(&corrupt_path).is_err());
    assert_eq!(fs::read(&corrupt_path).unwrap(), before);

    // 2. Read-only (0444) valid v1 file must not be replaced via rename.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let ro_path = dir.path().join("readonly-v1.mio");
        create_v1_fixture(&ro_path);
        {
            let conn = Connection::open(&ro_path).unwrap();
            conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE); PRAGMA journal_mode=DELETE;").unwrap();
            conn.close().unwrap();
        }
        let before_ro = fs::read(&ro_path).unwrap();
        fs::set_permissions(&ro_path, fs::Permissions::from_mode(0o444)).unwrap();
        let opened = ProjectStore::open(&ro_path);
        assert!(opened.is_err(), "read-only v1 file must not be silently replaced");
        assert_eq!(fs::read(&ro_path).unwrap(), before_ro);
        fs::set_permissions(&ro_path, fs::Permissions::from_mode(0o600)).unwrap();
    }
}

#[test]
fn compact_provenance_materializes_before_message_overwrite_or_delete() {
    let mut store = ProjectStore::create(None).unwrap();
    let id = Uuid::new_v4();
    let req = make_req("https://app.example.invalid/prov", b"req".to_vec(), None);
    let resp_v1 = make_resp(200, "original-body-".repeat(200).into_bytes(), Some("text/plain"));
    let resp_v2 = make_resp(200, "edited-v2-body-".repeat(200).into_bytes(), Some("text/plain"));
    let resp_v3 = make_resp(200, "edited-v3-body-".repeat(200).into_bytes(), Some("text/plain"));

    let mut flow = make_flow(id, 1000, req.clone(), Some(resp_v1.clone()));
    store.flows_mut().put(&flow).unwrap();
    flow.summary.revision += 1;
    flow.response = Some(resp_v2.clone());
    flow.summary.response_bytes = resp_v2.body.len() as u64;
    store.flows_mut().put(&flow).unwrap();

    let mut prov = FlowProvenance::default();
    prov.push_response_step(&resp_v1, ProvenanceActor::UnpackCompressed, &resp_v2);
    store.flows_mut().put_provenance(id, &prov).unwrap();

    // Compact provenance referencing side=3 and side=1 must be tiny.
    let stored_len: usize = store
        .connection
        .query_row(
            "SELECT length(value) FROM metadata WHERE key=?1",
            [provenance::provenance_key(id)],
            |r| r.get(0),
        )
        .unwrap();
    assert!(stored_len < 200, "ref-based provenance must be tiny, got {stored_len}");

    // Now overwrite side=1 with v3 WITHOUT updating provenance: step 1 (resp_v2) must be materialized!
    flow.summary.revision += 1;
    flow.response = Some(resp_v3.clone());
    flow.summary.response_bytes = resp_v3.body.len() as u64;
    store.flows_mut().put(&flow).unwrap();

    let orig = store.flows().original(id).unwrap();
    assert_eq!(orig.response.as_ref(), Some(&resp_v1));
    assert_eq!(orig.provenance.response_steps.len(), 3);
    assert_eq!(orig.provenance.response_steps[0].response, resp_v1);
    assert_eq!(orig.provenance.response_steps[1].response, resp_v2);
    assert_eq!(orig.provenance.response_steps[2].response, resp_v3);

    // Now clear response (side=1 deleted): provenance must still read cleanly.
    flow.summary.revision += 1;
    flow.response = None;
    flow.summary.status = None;
    flow.summary.response_bytes = 0;
    store.flows_mut().put(&flow).unwrap();
    let orig_after_del = store.flows().original(id).unwrap();
    assert_eq!(orig_after_del.provenance.response_steps[0].response, resp_v1);
    assert_eq!(orig_after_del.provenance.response_steps[1].response, resp_v2);
}

#[test]
fn compressed_messages_work_across_mime_sniff_and_slim_save() {
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("slim.mio");
    let mut store = ProjectStore::create(None).unwrap();

    // 1. Sniffable PNG without Content-Type (> 64 bytes so zstd-compressed).
    let mut png_body = b"\x89PNG\r\n\x1a\n".to_vec();
    png_body.extend(std::iter::repeat_n(0u8, 4096));
    let png_id = Uuid::new_v4();
    let png_flow = make_flow(
        png_id,
        1000,
        make_req("https://app.example.invalid/pic", Vec::new(), None),
        Some(make_resp(200, png_body, None)),
    );
    store.flows_mut().put(&png_flow).unwrap();

    // 2. Large compressible text flow (> 2 KiB uncompressed, < 100 bytes compressed!).
    let large_id = Uuid::new_v4();
    let large_flow = make_flow(
        large_id,
        2000,
        make_req("https://app.example.invalid/large", Vec::new(), None),
        Some(make_resp(200, "A".repeat(8192).into_bytes(), Some("text/plain"))),
    );
    store.flows_mut().put(&large_flow).unwrap();

    // 3. Small kept text flow.
    let small_id = Uuid::new_v4();
    let small_flow = make_flow(
        small_id,
        3000,
        make_req("https://app.example.invalid/small", Vec::new(), None),
        Some(make_resp(200, b"ok".to_vec(), Some("text/plain"))),
    );
    store.flows_mut().put(&small_flow).unwrap();

    let large_codec: u8 = store
        .connection
        .query_row("SELECT body_codec FROM messages WHERE flow=?1 AND side=1", [large_id.to_string()], |r| r.get(0))
        .unwrap();
    assert_eq!(large_codec, BODY_CODEC_ZSTD);
    let small_codec: u8 = store
        .connection
        .query_row("SELECT body_codec FROM messages WHERE flow=?1 AND side=1", [small_id.to_string()], |r| r.get(0))
        .unwrap();
    assert_eq!(small_codec, BODY_CODEC_RAW);

    // Verify MIME filter sniffs compressed PNG without Content-Type.
    let mut query = HttpHistoryQuery {
        project: ProjectKey { id: store.id, generation: 1 },
        query_revision: 1,
        offset: 0,
        limit: 50,
        url_filter: String::new(),
        filter: HttpHistoryFilter::default(),
        sort: Default::default(),
        selected_ids: Vec::new(),
    };
    query.filter.mime_types = [false, false, false, false, false, true, false, false]; // Images only
    let images = store.flows().query_http_history(&query, &CancellationToken::new()).unwrap();
    assert_eq!(images.total, 1);

    // Verify slim_save_as drops PNG (by sniffing compressed prefix) AND drops large_flow (by uncompressed length).
    let report = store
        .slim_save_as(
            &dest,
            &SlimSaveOptions {
                drop_scanner_and_unreferenced_tool_flows: false,
                drop_static_asset_flows: true,
                max_unpinned_body_bytes: Some(1024),
                drop_finished_intruder_results: false,
                compact_ext_source_chunks: false,
            },
            &[],
            &[],
            &[],
            &[],
            &CancellationToken::new(),
        )
        .unwrap();
    assert_eq!(report.removed_flows, 2);
    let slimmed = ProjectStore::open(&dest).unwrap();
    assert!(slimmed.flows().read_optional(png_id).unwrap().is_none());
    assert!(slimmed.flows().read_optional(large_id).unwrap().is_none());
    assert_eq!(slimmed.flows().read(small_id).unwrap(), small_flow);
    slimmed.close().unwrap();
}

#[test]
fn unique_json_validator_enforces_duplicate_keys_and_head_invariants() {
    assert!(is_valid_unique_json_object(br#"{"a":1,"b":[{"x":1,"y":2}]}"#, 1024));
    assert!(!is_valid_unique_json_object(br#"{"a":1,"a":2}"#, 1024));
    assert!(!is_valid_unique_json_object(br#"{"a":[{"x":1,"x":2}]}"#, 1024));
    assert!(!is_valid_unique_json_object(br#"{"a":1} trailing"#, 1024));
    assert!(!is_valid_unique_json_object(br#"[1,2,3]"#, 1024));
    assert!(!is_valid_unique_json_object(br#"{"a":1}"#, 3));
    assert!(!is_valid_unique_json_object(b"{\"a\":\"\xff\"}", 1024));

    let req = make_req("https://app.example.invalid/check", Vec::new(), Some("text/plain"));
    let req_head_bytes = serde_json::to_vec(&RequestHead::from(&req)).unwrap();
    validate_request_head_blob(&req_head_bytes, 4096).unwrap();

    let resp = make_resp(200, Vec::new(), Some("text/html"));
    let resp_head_bytes = serde_json::to_vec(&ResponseHead::from(&resp)).unwrap();
    validate_response_head_blob(&resp_head_bytes, 4096).unwrap();

    // Invalid header value (non-u8 integer 300) must fail structure check.
    let bad_req = br#"{"method":"GET","url":"https://example.invalid/","version":"Http11","headers":[{"name":"A","value":[300]}],"trailers":[]}"#;
    assert!(validate_request_head_blob(bad_req, 4096).is_err());
}

#[test]
fn wal_journal_size_limit_and_passive_checkpoint_bound_wal_growth() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("wal-bound.mio");
    let mut store = ProjectStore::create(Some(&path)).unwrap();
    let limit: i64 = store
        .connection
        .pragma_query_value(None, "journal_size_limit", |r| r.get(0))
        .unwrap();
    assert_eq!(limit, 64 * 1024 * 1024);
    let autockpt: i64 = store
        .connection
        .pragma_query_value(None, "wal_autocheckpoint", |r| r.get(0))
        .unwrap();
    assert_eq!(autockpt, 1000);

    // Write a flow while an active reader holds a snapshot; passive checkpoint must never error.
    let reader = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let snap = reader.unchecked_transaction().unwrap();
    let _: i64 = snap.query_row("SELECT count(*) FROM flows", [], |r| r.get(0)).unwrap();
    let flow = make_flow(
        Uuid::new_v4(),
        1000,
        make_req("https://app.example.invalid/wal", b"hello".to_vec(), None),
        Some(make_resp(200, "payload-".repeat(512).into_bytes(), Some("text/plain"))),
    );
    store.flows_mut().put(&flow).unwrap();
    store.checkpoint_passive_if_needed().unwrap();
    drop(snap);
    reader.close().unwrap();
    store.checkpoint().unwrap();
    let wal_len = fs::metadata(sqlite_sidecar_path(&path, "-wal")).map(|m| m.len()).unwrap_or(0);
    assert_eq!(wal_len, 0);
    store.close().unwrap();
}

#[test]
fn v1_project_with_repeater_navigation_history_migrates_cleanly() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("repeater-v1.mio");
    let mut store = ProjectStore::create(Some(&path)).unwrap();
    let mut workspace = store.workspace().unwrap();
    let tab_id = workspace.open_request(None).unwrap();
    workspace.tabs[0].draft.raw =
        b"POST /nav HTTP/1.1\r\nHost: app.example.invalid\r\nContent-Length: 5\r\n\r\nhello".to_vec();
    workspace.tabs[0].draft.target = "http://127.0.0.1:18765".into();
    store.save_workspace(&workspace).unwrap();
    let draft = store.workspace().unwrap().tabs[0].draft.clone();
    let req = crate::parse_request(&draft.raw, &draft.target, draft.version).unwrap();
    let rep_flow = FlowRecord {
        summary: FlowSummary {
            id: Uuid::new_v4(),
            revision: 1,
            source: TrafficSource::Repeater,
            method: req.method.clone(),
            url: req.url.clone(),
            status: None,
            state: FlowState::Pending,
            request_bytes: req.body.len() as u64,
            response_bytes: 0,
            started_unix_ms: 17,
            elapsed_ms: 0,
        },
        request: req,
        response: None,
    };
    store
        .begin_repeater_send(tab_id, &draft, &rep_flow, &CancellationToken::new())
        .unwrap();
    let mut ws = store.workspace().unwrap();
    let selected = store
        .load_repeater_history(
            tab_id,
            crate::RepeaterHistoryEntryId::Live(rep_flow.summary.id),
            ws.revision,
            ws.tabs[0].draft.revision,
            &CancellationToken::new(),
        )
        .unwrap();
    ws.tabs[0] = selected;
    ws.revision += 1;
    store.save_workspace(&ws).unwrap();
    let saved_ws = store.workspace().unwrap();
    assert!(saved_ws.tabs[0].history.is_some());
    store.checkpoint().unwrap();
    // Downgrade to authentic v1 schema (no body_codec column, user_version=1).
    store
        .connection
        .execute_batch(&format!(
            "PRAGMA foreign_keys=OFF;
             CREATE TABLE messages_v1 (flow TEXT NOT NULL REFERENCES flows(id) ON DELETE CASCADE, side INTEGER NOT NULL, head BLOB NOT NULL, body BLOB NOT NULL, PRIMARY KEY(flow, side)) WITHOUT ROWID;
             INSERT INTO messages_v1(flow, side, head, body) SELECT flow, side, head, body FROM messages;
             DROP TABLE messages;
             ALTER TABLE messages_v1 RENAME TO messages;
             PRAGMA user_version = {LEGACY_SCHEMA};
             PRAGMA foreign_keys=ON;
             PRAGMA wal_checkpoint(TRUNCATE);
             PRAGMA journal_mode=DELETE;"
        ))
        .unwrap();
    store.close().unwrap();

    let reopened = ProjectStore::open(&path).unwrap();
    let ver: i32 = reopened
        .connection
        .pragma_query_value(None, "user_version", |r| r.get(0))
        .unwrap();
    assert_eq!(ver, SCHEMA);
    assert_eq!(reopened.workspace().unwrap(), saved_ws);
    assert_eq!(reopened.flows().read(rep_flow.summary.id).unwrap(), rep_flow);
    reopened.close().unwrap();
}

#[test]
fn open_cleans_orphan_wal_left_beside_delete_mode_v2_db() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("orphan-wal.mio");
    let mut store = ProjectStore::create(Some(&path)).unwrap();
    let flow = make_flow(
        Uuid::new_v4(),
        100,
        make_req("https://example.invalid/orphan-wal", Vec::new(), None),
        Some(make_resp(200, b"{\"ok\":true}".to_vec(), Some("application/json"))),
    );
    store.flows_mut().put(&flow).unwrap();
    store.checkpoint().unwrap();
    // Simulate a freshly persisted v2 DB in DELETE mode.
    store
        .connection
        .execute_batch("PRAGMA journal_mode=DELETE;")
        .unwrap();
    store.close().unwrap();

    // Plant a stale v1-style WAL header/frame next to the DELETE-mode v2 DB.
    let wal_path = sqlite_sidecar_path(&path, "-wal");
    let shm_path = sqlite_sidecar_path(&path, "-shm");
    fs::write(&wal_path, vec![0x37, 0x7f, 0x06, 0x82, 0, 0, 0, 0]).unwrap();
    fs::write(&shm_path, vec![0u8; 64]).unwrap();

    let reopened = ProjectStore::open(&path).unwrap();
    assert_eq!(reopened.flows().read(flow.summary.id).unwrap(), flow);
    reopened.close().unwrap();
}

#[test]
fn v1_migration_preserves_extra_columns_custom_indexes_and_backfills_denorm() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("extra-cols.mio");
    let mut store = ProjectStore::create(Some(&path)).unwrap();
    let flow = make_flow(
        Uuid::new_v4(),
        101,
        make_req("https://example.invalid/extra", Vec::new(), None),
        Some(make_resp(200, b"hello-world".to_vec(), Some("text/plain"))),
    );
    store.flows_mut().put(&flow).unwrap();
    store.checkpoint().unwrap();
    // Downgrade to v1 with an extra column + custom index on flows and NULL denorm columns.
    store
        .connection
        .execute_batch(&format!(
            "PRAGMA foreign_keys=OFF;
             ALTER TABLE flows ADD COLUMN custom_tag TEXT;
             UPDATE flows SET custom_tag='keep-me', capture_number=NULL, response_length=NULL;
             CREATE INDEX idx_flows_custom_tag ON flows(custom_tag);
             CREATE TABLE messages_v1 (flow TEXT NOT NULL REFERENCES flows(id) ON DELETE CASCADE, side INTEGER NOT NULL, head BLOB NOT NULL, body BLOB NOT NULL, PRIMARY KEY(flow, side)) WITHOUT ROWID;
             INSERT INTO messages_v1(flow, side, head, body) SELECT flow, side, head, body FROM messages;
             DROP TABLE messages;
             ALTER TABLE messages_v1 RENAME TO messages;
             PRAGMA user_version = {LEGACY_SCHEMA};
             PRAGMA foreign_keys=ON;
             PRAGMA wal_checkpoint(TRUNCATE);
             PRAGMA journal_mode=DELETE;"
        ))
        .unwrap();
    store.close().unwrap();

    let reopened = ProjectStore::open(&path).unwrap();
    let ver: i32 = reopened
        .connection
        .pragma_query_value(None, "user_version", |r| r.get(0))
        .unwrap();
    assert_eq!(ver, SCHEMA);
    let (tag, cap_num, resp_len): (Option<String>, Option<i64>, Option<i64>) = reopened
        .connection
        .query_row(
            "SELECT custom_tag, capture_number, response_length FROM flows WHERE id=?1",
            [flow.summary.id.to_string()],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(tag.as_deref(), Some("keep-me"));
    assert!(cap_num.is_some_and(|n| n > 0));
    assert!(resp_len.is_some_and(|n| n > 0));
    let idx_exists: bool = reopened
        .connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='index' AND name='idx_flows_custom_tag')",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(idx_exists);
    reopened.close().unwrap();
}

#[test]
fn open_with_cancel_aborts_v1_migration_without_modifying_source_or_leaking_temp() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cancel-v1.mio");
    let mut store = ProjectStore::create(Some(&path)).unwrap();
    let flow = make_flow(
        Uuid::new_v4(),
        102,
        make_req("https://example.invalid/cancel-v1", Vec::new(), None),
        Some(make_resp(200, b"cancel-body".to_vec(), Some("text/plain"))),
    );
    store.flows_mut().put(&flow).unwrap();
    store.checkpoint().unwrap();
    store
        .connection
        .execute_batch(&format!(
            "PRAGMA foreign_keys=OFF;
             CREATE TABLE messages_v1 (flow TEXT NOT NULL REFERENCES flows(id) ON DELETE CASCADE, side INTEGER NOT NULL, head BLOB NOT NULL, body BLOB NOT NULL, PRIMARY KEY(flow, side)) WITHOUT ROWID;
             INSERT INTO messages_v1(flow, side, head, body) SELECT flow, side, head, body FROM messages;
             DROP TABLE messages;
             ALTER TABLE messages_v1 RENAME TO messages;
             PRAGMA user_version = {LEGACY_SCHEMA};
             PRAGMA foreign_keys=ON;
             PRAGMA wal_checkpoint(TRUNCATE);
             PRAGMA journal_mode=DELETE;"
        ))
        .unwrap();
    store.close().unwrap();

    let before_bytes = fs::read(&path).unwrap();
    let cancelled = tokio_util::sync::CancellationToken::new();
    cancelled.cancel();
    let err = ProjectStore::open_with_cancel(&path, &cancelled)
        .err()
        .expect("pre-cancelled open_with_cancel must fail");
    assert!(
        err.to_string().contains("取消"),
        "unexpected cancel error: {err:#}"
    );
    // Original v1 file must remain byte-for-byte untouched and no temp files left behind.
    assert_eq!(fs::read(&path).unwrap(), before_bytes);
    let entries: Vec<_> = fs::read_dir(dir.path())
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(entries, vec![std::ffi::OsString::from("cancel-v1.mio")]);

    // Opening normally afterwards still migrates cleanly and clears open progress handler.
    let active_cancel = tokio_util::sync::CancellationToken::new();
    let reopened = ProjectStore::open_with_cancel(&path, &active_cancel).unwrap();
    active_cancel.cancel();
    // Cancelling the one-shot open token must not break queries on the opened store.
    assert_eq!(reopened.flows().read(flow.summary.id).unwrap(), flow);
    reopened.close().unwrap();
}

#[test]
fn save_as_detached_and_slim_save_as_detached_roundtrip_and_respect_cancel() {
    let dir = tempfile::tempdir().unwrap();
    let src_path = dir.path().join("src.mio");
    let save_as_path = dir.path().join("saved-as.mio");
    let slim_path = dir.path().join("slim.mio");
    let cancel_path = dir.path().join("cancelled.mio");

    let mut store = ProjectStore::create(Some(&src_path)).unwrap();
    let flow = make_flow(
        Uuid::new_v4(),
        103,
        make_req("https://example.invalid/detached", Vec::new(), None),
        Some(make_resp(200, b"payload-detached".to_vec(), Some("text/plain"))),
    );
    store.flows_mut().put(&flow).unwrap();

    let source = store.backup_source();
    let cancelled = tokio_util::sync::CancellationToken::new();
    cancelled.cancel();
    assert!(
        ProjectStore::save_as_detached(
            &source,
            &cancel_path,
            (None, &[], &[], &[]),
            &[],
            &[],
            &[],
            &[],
            &cancelled,
        )
        .is_err()
    );
    assert!(!cancel_path.exists());

    let ok_cancel = tokio_util::sync::CancellationToken::new();
    let (reopened, receipts) = ProjectStore::save_as_detached(
        &source,
        &save_as_path,
        (None, &[], &[], &[]),
        &[],
        &[],
        &[],
        &[],
        &ok_cancel,
    )
    .unwrap();
    let (adopted_path, _, _) = store.finish_detached_save_as(reopened, receipts).unwrap();
    assert_eq!(adopted_path, save_as_path);
    assert_eq!(store.flows().read(flow.summary.id).unwrap(), flow);

    let (slim_source, old_bytes) = store
        .prepare_slim_save_as(&slim_path, &[], &[], &ok_cancel)
        .unwrap();
    assert!(
        ProjectStore::slim_save_as_detached(
            &slim_source,
            old_bytes,
            &cancel_path,
            &crate::SlimSaveOptions::default(),
            &[],
            &[],
            &[],
            &[],
            &cancelled,
        )
        .is_err()
    );
    assert!(!cancel_path.exists());

    let report = ProjectStore::slim_save_as_detached(
        &slim_source,
        old_bytes,
        &slim_path,
        &crate::SlimSaveOptions::default(),
        &[],
        &[],
        &[],
        &[],
        &ok_cancel,
    )
    .unwrap();
    assert!(report.new_bytes > 0);
    let slim_reopened = ProjectStore::open(&slim_path).unwrap();
    assert_eq!(slim_reopened.flows().read(flow.summary.id).unwrap(), flow);
    slim_reopened.close().unwrap();
    store.close().unwrap();
}
