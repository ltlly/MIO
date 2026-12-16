mod archive;
mod tree;

use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
use serde_json::json;

use super::*;
use crate::{
    ExtCollectionReport, ExtImportReport, ExtItem, ExtMessageSummary, FlowState, HttpResponse,
    HttpVersion, ScopeRule, TrafficSource,
};

fn live_flow(
    url: &str,
    method: &str,
    status: Option<u16>,
    source: TrafficSource,
    state: FlowState,
) -> crate::FlowRecord {
    let mut record = crate::store::tests::record();
    record.summary.id = crate::Uuid::new_v4();
    record.summary.source = source;
    record.summary.url = url.into();
    record.request.url = url.into();
    record.summary.method = method.into();
    record.request.method = method.into();
    record.summary.status = status;
    record.response = status.map(|status| HttpResponse {
        status,
        version: HttpVersion::Http11,
        reason_phrase: None,
        headers: Vec::new(),
        trailers: Vec::new(),
        body: b"bounded body".to_vec(),
    });
    record.summary.response_bytes = record
        .response
        .as_ref()
        .map_or(0, |response| response.body.len() as u64);
    record.summary.state = state;
    record
}

struct ArchiveSpec {
    source_id: crate::Uuid,
    bytes: Vec<u8>,
    items: Vec<ExtItem>,
    messages: Vec<ExtMessageSummary>,
}

struct ArchiveItemSpec<'a> {
    collection: &'a str,
    index: u64,
    address: u64,
    host: &'a str,
    port: u16,
    tls: bool,
    method: &'a str,
    target: &'a str,
    status: u16,
}

impl ArchiveSpec {
    fn new(source_id: crate::Uuid) -> Self {
        Self {
            source_id,
            bytes: Vec::new(),
            items: Vec::new(),
            messages: Vec::new(),
        }
    }

    fn add_item(&mut self, spec: ArchiveItemSpec<'_>) -> crate::Uuid {
        let request = format!(
            "{} {} HTTP/1.1\r\nHost: {}\r\n\r\n",
            spec.method, spec.target, spec.host
        );
        let response = format!(
            "HTTP/1.1 {} Test\r\nContent-Length: 2\r\n\r\nok",
            spec.status
        );
        let item_id = crate::Uuid::new_v4();
        let request_offset = self.bytes.len() as u64 + 8;
        self.bytes.extend_from_slice(&[0; 8]);
        self.bytes.extend_from_slice(request.as_bytes());
        let response_offset = self.bytes.len() as u64 + 8;
        self.bytes.extend_from_slice(&[0; 8]);
        self.bytes.extend_from_slice(response.as_bytes());
        let request_message = ExtMessageSummary {
            id: crate::Uuid::new_v4(),
            source_id: self.source_id,
            item_id,
            collection: spec.collection.into(),
            item_index: spec.index,
            role: "request".into(),
            field_id: 15,
            raw_offset: request_offset,
            raw_bytes: request.len() as u64,
            body_offset: Some(request.len() as u64),
            declared_version: Some(HttpVersion::Http11),
            method: Some(spec.method.into()),
            request_target: Some(spec.target.into()),
            status: None,
            diagnostic: None,
        };
        let response_message = ExtMessageSummary {
            id: crate::Uuid::new_v4(),
            source_id: self.source_id,
            item_id,
            collection: spec.collection.into(),
            item_index: spec.index,
            role: "response".into(),
            field_id: 18,
            raw_offset: response_offset,
            raw_bytes: response.len() as u64,
            body_offset: Some(response.len() as u64 - 2),
            declared_version: Some(HttpVersion::Http11),
            method: None,
            request_target: None,
            status: Some(spec.status),
            diagnostic: None,
        };
        let bytes_field = |offset: u64, length: u64| {
            json!({
                "kind": "bytes", "address": offset - 8, "payload_bytes": length,
                "element_count": length, "total_size": length + 8,
            })
        };
        let service = json!({
            "id": 0,
            "observation": {"state": "value", "value": {
                "object": {"address": 600, "object_type": 0, "subtype": 0},
                "mapping": {"state": "value", "value": {
                    "host": {"id": 0, "observation": {"state": "value", "value": {
                        "object": {"address": 700, "object_type": 0, "subtype": 0},
                        "mapping": {"state": "value", "value": spec.host},
                    }}},
                    "port": {"id": 1, "observation": {"state": "value", "value": spec.port}},
                    "tls": {"id": 2, "observation": {"state": "value", "value": spec.tls}},
                }},
            }},
        });
        let parsed_request = json!({
            "id": 2,
            "observation": {"state": "value", "value": {
                "object": {"address": 500, "object_type": 0, "subtype": 0},
                "mapping": {"state": "value", "value": {"service": service}},
            }},
        });
        let request_value = bytes_field(request_offset, request.len() as u64);
        let response_value = bytes_field(response_offset, response.len() as u64);
        let request_field = json!({
            "id": 15,
            "observation": {"state": "value", "value": request_value},
            "binding": {
                "source_id": self.source_id,
                "item_id": item_id,
                "message_id": request_message.id,
            },
            "parsed_request": parsed_request,
        });
        let response_field = json!({
            "id": 18,
            "observation": {"state": "value", "value": response_value},
        });
        let metadata = json!({
            "version": 1,
            "context": "http_history_229",
            "slot": {"state": "value", "value": spec.address},
            "record": {
                "object": {"address": spec.address, "object_type": 1, "subtype": 0},
                "mapping": {"state": "value", "value": {
                    "request": request_field,
                    "response": response_field,
                }},
            },
        });
        self.items.push(ExtItem {
            id: item_id,
            source_id: self.source_id,
            collection: spec.collection.into(),
            index: spec.index,
            object_address: Some(spec.address),
            state: "mapped".into(),
            metadata_json: serde_json::to_vec(&metadata).unwrap(),
        });
        self.messages.push(request_message);
        self.messages.push(response_message);
        item_id
    }

    fn add_null_slot(&mut self, collection: &str, index: u64) {
        let metadata = json!({
            "version": 1,
            "context": "http_history_229",
            "slot": {"state": "null", "value": null},
            "record": {
                "object": {"address": 0, "object_type": 1, "subtype": 0},
                "mapping": {"state": "failed"},
            },
        });
        self.items.push(ExtItem {
            id: crate::Uuid::new_v4(),
            source_id: self.source_id,
            collection: collection.into(),
            index,
            object_address: None,
            state: "null".into(),
            metadata_json: serde_json::to_vec(&metadata).unwrap(),
        });
    }
}

fn load_archive(store: &mut crate::store::ProjectStore, spec: ArchiveSpec) -> crate::Uuid {
    let mut collections = Vec::new();
    for collection in EXT_PROXY_COLLECTIONS {
        let items: Vec<_> = spec
            .items
            .iter()
            .filter(|item| item.collection == collection)
            .collect();
        if items.is_empty() {
            continue;
        }
        let message_count = spec
            .messages
            .iter()
            .filter(|message| message.collection == collection)
            .count() as u64;
        collections.push(ExtCollectionReport {
            path: collection.into(),
            logical_items: items.iter().map(|item| item.index + 1).max(),
            indexed_items: items.len() as u64,
            message_count,
            state: "indexed".into(),
        });
    }
    let mut report = ExtImportReport {
        schema_floor: 229,
        schema_revision: 229,
        source_bytes: spec.bytes.len() as u64,
        indexed_items: spec.items.len() as u64,
        indexed_messages: spec.messages.len() as u64,
        collections,
        repeater_active_tab: None,
        gaps: Vec::new(),
        complete_archive: false,
    };
    store.begin_source(spec.source_id, &report).unwrap();
    store
        .append_source_chunk(spec.source_id, 0, &spec.bytes)
        .unwrap();
    store.put_ext_batch(&spec.items, &spec.messages).unwrap();
    report.complete_archive = true;
    store.finish_source(spec.source_id, &report).unwrap();
    spec.source_id
}

fn scope_rule(prefix: &str) -> ScopeRule {
    ScopeRule {
        id: crate::Uuid::new_v4(),
        enabled: true,
        prefix: prefix.into(),
        include_subdomains: false,
    }
}

fn deny_bodies(context: AuthContext<'_>) -> Authorization {
    if matches!(
        context.action,
        AuthAction::Read {
            table_name: "messages",
            column_name: "body"
        } | AuthAction::Read {
            table_name: "ext_source_chunks",
            column_name: "data"
        }
    ) {
        Authorization::Deny
    } else {
        Authorization::Allow
    }
}

#[test]
fn site_map_snapshot_extracts_referer_and_redirect_location_crawl_edges() {
    let mut store = crate::store::ProjectStore::create(None).unwrap();
    let mut f_login = live_flow(
        "https://app.example.com:443/login",
        "POST",
        Some(302),
        TrafficSource::Proxy,
        FlowState::Complete,
    );
    f_login.summary.started_unix_ms = 100;
    if let Some(resp) = f_login.response.as_mut() {
        resp.headers.push(crate::Header {
            name: "Location".into(),
            value: b"/dashboard".to_vec(),
        });
    }
    store.put(&f_login).unwrap();

    let mut f_dash = live_flow(
        "https://app.example.com:443/dashboard",
        "GET",
        Some(200),
        TrafficSource::Proxy,
        FlowState::Complete,
    );
    f_dash.summary.started_unix_ms = 200;
    store.put(&f_dash).unwrap();

    let mut f_profile = live_flow(
        "https://app.example.com:443/api/profile",
        "GET",
        Some(200),
        TrafficSource::Proxy,
        FlowState::Complete,
    );
    f_profile.summary.started_unix_ms = 300;
    f_profile.request.headers.push(crate::Header {
        name: "Referer".into(),
        value: b"https://app.example.com:443/dashboard".to_vec(),
    });
    store.put(&f_profile).unwrap();

    let snap = store
        .target_site_map_snapshot(& crate::TargetScope::default(), &SiteMapQuery::default(), &[])
        .unwrap();
    assert_eq!(snap.site_map_items.len(), 3);
    assert_eq!(
        snap.referer_for(crate::HistoryEntryId::Live(f_login.summary.id)),
        None
    );
    assert_eq!(
        snap.referer_for(crate::HistoryEntryId::Live(f_dash.summary.id)),
        Some("https://app.example.com:443/login")
    );
    assert_eq!(
        snap.referer_for(crate::HistoryEntryId::Live(f_profile.summary.id)),
        Some("https://app.example.com/dashboard")
    );
}

#[test]
fn site_map_snapshot_caches_base_across_node_and_filter_changes_and_invalidates_on_write() {
    let mut store = crate::store::ProjectStore::create(None).unwrap();
    let f1 = live_flow(
        "https://cache.example.invalid:443/api/one",
        "GET",
        Some(200),
        TrafficSource::Proxy,
        FlowState::Complete,
    );
    let f2 = live_flow(
        "https://cache.example.invalid:443/static/app.js",
        "GET",
        Some(404),
        TrafficSource::Proxy,
        FlowState::Complete,
    );
    store.put(&f1).unwrap();
    store.put(&f2).unwrap();

    // First snapshot populates StoreCache.site_map_base.
    let s1 = store
        .target_site_map_snapshot(&crate::TargetScope::default(), &SiteMapQuery::default(), &[])
        .unwrap();
    assert_eq!(s1.total_items, 2);

    // Deny all reads to `flows` and `messages` to prove subsequent queries hit CachedSiteMapBase.
    store.connection.authorizer(Some(|context: AuthContext<'_>| {
        if matches!(
            context.action,
            AuthAction::Read {
                table_name: "flows" | "messages",
                ..
            }
        ) {
            Authorization::Deny
        } else {
            Authorization::Allow
        }
    }));
    let mut q_node = SiteMapQuery {
        selected_node_key: Some("https://cache.example.invalid:443/api".into()),
        ..SiteMapQuery::default()
    };
    q_node.filter.hide_not_found = true;
    let s2 = store
        .target_site_map_snapshot(&crate::TargetScope::default(), &q_node, &[])
        .unwrap();
    assert_eq!(s2.total_items, 1);
    assert_eq!(s2.items[0].id(), crate::HistoryEntryId::Live(f1.summary.id));

    // Re-allow reads, insert a third flow -> cache invalidates immediately via total_changes.
    store
        .connection
        .authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
    let f3 = live_flow(
        "https://cache.example.invalid:443/api/two",
        "POST",
        Some(201),
        TrafficSource::Proxy,
        FlowState::Complete,
    );
    store.put(&f3).unwrap();
    let s3 = store
        .target_site_map_snapshot(&crate::TargetScope::default(), &q_node, &[])
        .unwrap();
    assert_eq!(s3.total_items, 2);
}

#[test]
fn site_map_cache_survives_unrelated_writes_with_zero_table_reads() {
    let mut store = crate::store::ProjectStore::create(None).unwrap();
    let f1 = live_flow(
        "https://survive.example.invalid:443/api/a",
        "GET",
        Some(200),
        TrafficSource::Proxy,
        FlowState::Complete,
    );
    let f2 = live_flow(
        "https://survive.example.invalid:443/api/b",
        "POST",
        Some(201),
        TrafficSource::Repeater,
        FlowState::Complete,
    );
    store.put(&f1).unwrap();
    store.put(&f2).unwrap();

    let s1 = store
        .target_site_map_snapshot(&crate::TargetScope::default(), &SiteMapQuery::default(), &[])
        .unwrap();
    assert_eq!(s1.total_items, 2);

    // Unrelated legitimate writes: workspace + audit state.
    let mut ws = store.metadata().workspace().unwrap();
    ws.revision += 1;
    store.save_workspace(&ws).unwrap();
    let cancel = tokio_util::sync::CancellationToken::new();
    let audit_state = store.audit().read_state().unwrap();
    store.audit_mut().write_state(&audit_state, &cancel).unwrap();

    // Deny ALL reads to flows, messages, and site_map_entries -> cache MUST survive with 0 reads!
    store.connection.authorizer(Some(|context: AuthContext<'_>| {
        if matches!(
            context.action,
            AuthAction::Read {
                table_name: "flows" | "messages" | "site_map_entries",
                ..
            }
        ) {
            Authorization::Deny
        } else {
            Authorization::Allow
        }
    }));
    let s2 = store
        .target_site_map_snapshot(&crate::TargetScope::default(), &SiteMapQuery::default(), &[])
        .unwrap();
    assert_eq!(s2.total_items, 2);
    store
        .connection
        .authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
}

#[test]
fn site_map_incremental_flow_delta_updates_add_non_proxy_and_delete_without_rescanning_explicit() {
    let mut store = crate::store::ProjectStore::create(None).unwrap();
    let mut f1 = live_flow(
        "https://delta.example.invalid:443/v1/start",
        "GET",
        Some(200),
        TrafficSource::Proxy,
        FlowState::Complete,
    );
    f1.summary.started_unix_ms = 100;
    let mut f2 = live_flow(
        "https://delta.example.invalid:443/v1/old",
        "GET",
        Some(200),
        TrafficSource::Proxy,
        FlowState::Complete,
    );
    f2.summary.started_unix_ms = 200;
    store.put(&f1).unwrap();
    store.put(&f2).unwrap();

    let s1 = store
        .target_site_map_snapshot(&crate::TargetScope::default(), &SiteMapQuery::default(), &[])
        .unwrap();
    assert_eq!(s1.total_items, 2);

    // Add a non-proxy (Repeater) flow with a 302 redirect and a new Proxy flow with Referer.
    let mut f3 = live_flow(
        "https://delta.example.invalid:443/v1/redirect",
        "POST",
        Some(302),
        TrafficSource::Repeater,
        FlowState::Complete,
    );
    f3.summary.started_unix_ms = 300;
    if let Some(resp) = f3.response.as_mut() {
        resp.headers.push(crate::Header {
            name: "Location".into(),
            value: b"/v1/landed".to_vec(),
        });
    }
    store.put(&f3).unwrap();

    let mut f4 = live_flow(
        "https://delta.example.invalid:443/v1/landed",
        "GET",
        Some(200),
        TrafficSource::Proxy,
        FlowState::Complete,
    );
    f4.summary.started_unix_ms = 400;
    f4.request.headers.push(crate::Header {
        name: "Referer".into(),
        value: b"https://delta.example.invalid:443/v1/start".to_vec(),
    });
    store.put(&f4).unwrap();

    // Deny reads on site_map_entries to prove incremental flow delta does NOT do a cold reload.
    store.connection.authorizer(Some(|context: AuthContext<'_>| {
        if matches!(
            context.action,
            AuthAction::Read {
                table_name: "site_map_entries",
                ..
            }
        ) {
            Authorization::Deny
        } else {
            Authorization::Allow
        }
    }));
    let s2 = store
        .target_site_map_snapshot(&crate::TargetScope::default(), &SiteMapQuery::default(), &[])
        .unwrap();
    assert_eq!(s2.total_items, 4);
    assert_eq!(s2.items[0].id(), crate::HistoryEntryId::Live(f4.summary.id));
    assert_eq!(s2.items[1].id(), crate::HistoryEntryId::Live(f3.summary.id));
    assert_eq!(
        s2.referer_for(crate::HistoryEntryId::Live(f4.summary.id)),
        Some("https://delta.example.invalid/v1/start")
    );
    store
        .connection
        .authorizer(None::<fn(AuthContext<'_>) -> Authorization>);

    // Delete f1 via live proxy admin API -> incremental delete removes only f1.
    store.delete_live_proxy_flows(&[f1.summary.id]).unwrap();
    store.connection.authorizer(Some(|context: AuthContext<'_>| {
        if matches!(
            context.action,
            AuthAction::Read {
                table_name: "site_map_entries",
                ..
            }
        ) {
            Authorization::Deny
        } else {
            Authorization::Allow
        }
    }));
    let s3 = store
        .target_site_map_snapshot(&crate::TargetScope::default(), &SiteMapQuery::default(), &[])
        .unwrap();
    assert_eq!(s3.total_items, 3);
    assert!(
        !s3.items
            .iter()
            .any(|row| row.id() == crate::HistoryEntryId::Live(f1.summary.id))
    );
    store
        .connection
        .authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
}

#[test]
fn site_map_explicit_entry_delta_skips_flow_scan_and_extracts_headers_lightweight() {
    let mut store = crate::store::ProjectStore::create(None).unwrap();
    let cancel = tokio_util::sync::CancellationToken::new();
    let f1 = live_flow(
        "https://explicit.example.invalid:443/base",
        "GET",
        Some(200),
        TrafficSource::Proxy,
        FlowState::Complete,
    );
    store.put(&f1).unwrap();
    let s1 = store
        .target_site_map_snapshot(&crate::TargetScope::default(), &SiteMapQuery::default(), &[])
        .unwrap();
    assert_eq!(s1.total_items, 1);

    // Add explicit draft with Referer header and a second draft with no Referer/Location.
    let owner_with_ref = crate::Uuid::new_v4();
    let draft_with_ref = crate::Draft {
        revision: 1,
        target: "https://explicit.example.invalid:443".into(),
        raw: b"GET /child HTTP/1.1\r\nHost: explicit.example.invalid\r\nReferer: https://explicit.example.invalid/base\r\n\r\n".to_vec(),
        version: HttpVersion::Http11,
    };
    let detail_with_ref = SiteMapEntryDetail::from_draft(
        owner_with_ref,
        TrafficSource::Repeater,
        &draft_with_ref,
        None,
    )
    .unwrap();
    let receipt_ref = store
        .add_site_map_entry(
            0,
            &format!("draft:Repeater:{owner_with_ref}"),
            crate::HistoryRow::Live(detail_with_ref.record.summary.clone()),
            detail_with_ref,
            true,
            &cancel,
        )
        .unwrap();

    let owner_plain = crate::Uuid::new_v4();
    let draft_plain = crate::Draft {
        revision: 1,
        target: "https://explicit.example.invalid:443".into(),
        raw: b"POST /plain HTTP/1.1\r\nHost: explicit.example.invalid\r\nContent-Length: 4\r\n\r\nbody".to_vec(),
        version: HttpVersion::Http11,
    };
    let detail_plain = SiteMapEntryDetail::from_draft(
        owner_plain,
        TrafficSource::Repeater,
        &draft_plain,
        None,
    )
    .unwrap();
    store
        .add_site_map_entry(
            0,
            &format!("draft:Repeater:{owner_plain}"),
            crate::HistoryRow::Live(detail_plain.record.summary.clone()),
            detail_plain,
            true,
            &cancel,
        )
        .unwrap();

    // Deny ALL reads to flows & messages -> explicit_dirty reloads ONLY site_map_entries!
    store.connection.authorizer(Some(|context: AuthContext<'_>| {
        if matches!(
            context.action,
            AuthAction::Read {
                table_name: "flows" | "messages",
                ..
            }
        ) {
            Authorization::Deny
        } else {
            Authorization::Allow
        }
    }));
    let s2 = store
        .target_site_map_snapshot(&crate::TargetScope::default(), &SiteMapQuery::default(), &[])
        .unwrap();
    assert_eq!(s2.total_items, 3);
    assert_eq!(
        s2.referer_for(crate::HistoryEntryId::Live(receipt_ref.entry_id)),
        Some("https://explicit.example.invalid/base")
    );
    store
        .connection
        .authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
}

#[test]
fn site_map_raw_sqlite_tamper_invalidates_cache_even_after_subsequent_legitimate_write() {
    let mut store = crate::store::ProjectStore::create(None).unwrap();
    let f1 = live_flow(
        "https://tamper.example.invalid:443/ok",
        "GET",
        Some(200),
        TrafficSource::Proxy,
        FlowState::Complete,
    );
    store.put(&f1).unwrap();
    let s1 = store
        .target_site_map_snapshot(&crate::TargetScope::default(), &SiteMapQuery::default(), &[])
        .unwrap();
    assert_eq!(s1.total_items, 1);

    // Raw SQLite tamper outside ProjectStore methods mutates `flows` without updating tracker.
    store
        .connection
        .execute(
            "UPDATE flows SET url = 'https://tamper.example.invalid:443/forged' WHERE id = ?1",
            [f1.summary.id.to_string()],
        )
        .unwrap();

    // A subsequent legitimate unrelated write must NOT re-sync accounted_tc or mask the tamper.
    let mut ws = store.metadata().workspace().unwrap();
    ws.revision += 1;
    store.save_workspace(&ws).unwrap();

    let err = store
        .target_site_map_snapshot(&crate::TargetScope::default(), &SiteMapQuery::default(), &[])
        .unwrap_err();
    assert!(
        err.to_string().contains("摘要与表列或归属不一致"),
        "unexpected error: {err}"
    );
}
