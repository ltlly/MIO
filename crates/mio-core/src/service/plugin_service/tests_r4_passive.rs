use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::{
    tests_r4::{drain_until_plugin_op, write_native_package},
    *,
};

#[tokio::test]
async fn plugin_send_increments_depth_header_and_passive_findings_persist_to_audit() {
    let origin = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin_addr = origin.local_addr().unwrap();
    let seen_task = tokio::spawn(async move {
        let mut headers = Vec::new();
        for _ in 0..2 {
            let (mut sock, _) = origin.accept().await.unwrap();
            let mut buf = vec![0u8; 2048];
            let n = sock.read(&mut buf).await.unwrap();
            headers.push(String::from_utf8_lossy(&buf[..n]).into_owned());
            sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                .await
                .unwrap();
        }
        headers
    });

    let dir = tempfile::tempdir().unwrap();
    write_native_package(
        dir.path(),
        "lab.net",
        "0.1.0",
        &["network.send", "traffic.read"],
        &["suite_panel"],
    );
    let (tx, mut rx) = mpsc::channel(128);
    let mut state = State::new(tx, CancellationToken::new()).unwrap();
    let insp_op = Uuid::new_v4();
    state
        .plugin_command(
            state.project,
            insp_op,
            PluginAction::Inspect {
                directory: dir.path().to_owned(),
            },
        )
        .await
        .unwrap();
    let PluginOutcome::Inspected(insp) = drain_until_plugin_op(&mut state, &mut rx, insp_op)
        .await
        .unwrap()
    else {
        panic!("inspect");
    };
    let load_op = Uuid::new_v4();
    state
        .plugin_command(
            state.project,
            load_op,
            PluginAction::Load {
                inspection_id: insp.id,
                native_trusted: true,
                grants: vec![Permission::NetworkSend, Permission::TrafficRead],
                replace_instance: None,
            },
        )
        .await
        .unwrap();
    let PluginOutcome::Loaded { info, .. } = drain_until_plugin_op(&mut state, &mut rx, load_op)
        .await
        .unwrap()
    else {
        panic!("load");
    };

    for (req_id, initial_headers) in [
        (1u64, vec![]),
        (
            2u64,
            vec![Header {
                name: "X-Mio-Plugin-Depth".into(),
                value: b"1".to_vec(),
            }],
        ),
    ] {
        let (reply, reply_rx) = oneshot::channel();
        state
            .plugin_service(ServiceRequest {
                identity: info.identity,
                plugin_id: info.manifest.id.clone(),
                panel_id: protocol::PANEL_ID,
                request_id: req_id,
                deadline: tokio::time::Instant::now() + Duration::from_secs(5),
                operation: ServiceOperation::NetworkSend {
                    request: HttpRequest {
                        method: "GET".into(),
                        url: format!("http://{origin_addr}/d{req_id}"),
                        version: HttpVersion::Http11,
                        headers: initial_headers,
                        body: vec![],
                        trailers: vec![],
                    },
                },
                cancel: CancellationToken::new(),
                reply,
            })
            .await;
        loop {
            let sig = state.plugins.next_signal().await;
            let done = matches!(sig, Signal::Network(k, _) if k.1 == req_id);
            state.plugin_signal(sig).await;
            if done {
                break;
            }
        }
        assert!(reply_rx.await.unwrap().is_ok());
    }
    let captured = seen_task.await.unwrap();
    assert!(
        captured[0]
            .to_ascii_lowercase()
            .contains("x-mio-plugin-depth: 1")
    );
    assert!(
        captured[1]
            .to_ascii_lowercase()
            .contains("x-mio-plugin-depth: 2")
    );

    let flow_id = Uuid::new_v4();
    let resp = HttpResponse {
        status: 200,
        version: HttpVersion::Http11,
        reason_phrase: None,
        headers: vec![],
        body: b"body PLUGIN_VULN_MARKER end".to_vec(),
        trailers: vec![],
    };
    state
        .finish_passive_checked(
            state.project,
            flow_id,
            "http://127.0.0.1/vuln".into(),
            std::sync::Arc::new(resp),
            vec![protocol::PluginFindingDto {
                title: "插件被动发现".into(),
                detail: "详情".into(),
                remediation: "修复".into(),
                severity: protocol::FindingSeverity::High as i32,
                confidence: protocol::FindingConfidence::Certain as i32,
                parameter: "body".into(),
                evidence: "PLUGIN_VULN_MARKER".into(),
            }],
        )
        .await;
    let audit_snap = state.store.read_audit_state().unwrap();
    assert_eq!(audit_snap.findings.len(), 1);
    assert_eq!(audit_snap.findings[0].issue_id, "0x00900100");
    assert_eq!(audit_snap.findings[0].flow_id, Some(flow_id));
    assert!(!audit_snap.findings[0].response_highlights.is_empty());
    let mut saw_audit_event = false;
    while let Ok(ev) = rx.try_recv() {
        if let Event::Audit(AuditEvent::State {
            result: Ok(snap), ..
        }) = ev
            && snap.findings.len() == 1
        {
            saw_audit_event = true;
        }
    }
    assert!(saw_audit_event);
    state.stop_plugins().await.unwrap();
}

#[tokio::test]
async fn passive_check_filters_before_serialization_and_empty_findings_short_circuit() {
    let dir = tempfile::tempdir().unwrap();
    write_native_package(
        dir.path(),
        "lab.passive.filter",
        "0.1.0",
        &["traffic.read"],
        &["passive_check"],
    );
    let (tx, mut rx) = mpsc::channel(128);
    let mut state = State::new(tx, CancellationToken::new()).unwrap();
    let insp_op = Uuid::new_v4();
    state
        .plugin_command(
            state.project,
            insp_op,
            PluginAction::Inspect {
                directory: dir.path().to_owned(),
            },
        )
        .await
        .unwrap();
    let PluginOutcome::Inspected(insp) = drain_until_plugin_op(&mut state, &mut rx, insp_op)
        .await
        .unwrap()
    else {
        panic!("inspect");
    };
    let load_op = Uuid::new_v4();
    state
        .plugin_command(
            state.project,
            load_op,
            PluginAction::Load {
                inspection_id: insp.id,
                native_trusted: true,
                grants: vec![Permission::TrafficRead],
                replace_instance: None,
            },
        )
        .await
        .unwrap();
    let PluginOutcome::Loaded { info, .. } = drain_until_plugin_op(&mut state, &mut rx, load_op)
        .await
        .unwrap()
    else {
        panic!("load");
    };
    state
        .plugin_command(
            state.project,
            Uuid::new_v4(),
            PluginAction::SetHookFilter {
                instance_id: info.identity.instance_id,
                filter: PluginHookFilter {
                    path_allowlist: vec!["/only-this-path".into()],
                    ..Default::default()
                },
            },
        )
        .await
        .unwrap();

    let mut audit_state = state.store.read_audit_state().unwrap();
    audit_state.live_passive_enabled = true;
    audit_state.live_passive_suite_scope_only = false;
    state
        .store
        .audit_mut()
        .write_state(&audit_state, &CancellationToken::new())
        .unwrap();

    let flow_id = Uuid::new_v4();
    let record = FlowRecord {
        summary: FlowSummary {
            id: flow_id,
            revision: 1,
            source: TrafficSource::Proxy,
            method: "POST".into(),
            url: "http://127.0.0.1/filtered-out".into(),
            status: Some(200),
            state: FlowState::Complete,
            request_bytes: (protocol::MAX_INLINE_BODY + 1024) as u64,
            response_bytes: (protocol::MAX_INLINE_BODY + 1024) as u64,
            started_unix_ms: 0,
            elapsed_ms: 1,
        },
        request: HttpRequest {
            method: "POST".into(),
            url: "http://127.0.0.1/filtered-out".into(),
            version: HttpVersion::Http11,
            headers: vec![],
            body: vec![b'A'; protocol::MAX_INLINE_BODY + 1024],
            trailers: vec![],
        },
        response: Some(HttpResponse {
            status: 200,
            version: HttpVersion::Http11,
            reason_phrase: None,
            headers: vec![],
            body: vec![b'B'; protocol::MAX_INLINE_BODY + 1024],
            trailers: vec![],
        }),
    };
    state
        .persist_capture_with_metrics(
            &record,
            None,
            None,
            &mio_proxy::CapturedFlowMetrics::default(),
        )
        .unwrap();

    state.spawn_plugin_passive_checks(&record);
    let snap = state.plugins.instances[&info.identity.instance_id]
        .hook_counters
        .snapshot();
    assert_eq!(snap.filtered_skipped, 1);
    assert_eq!(snap.invoked, 0);
    assert_eq!(snap.oversized_bypassed, 0);
    assert!(state.plugins.operations.is_empty());

    // Empty findings DTO list short-circuits cleanly without serializing response bytes.
    let empty_findings = super::passive::convert_plugin_findings_for_phase(
        flow_id,
        &record.request.url,
        record.response.as_ref().unwrap(),
        Vec::new(),
        AuditPhase::Passive,
        super::passive::PLUGIN_PASSIVE_ISSUE_ID,
    );
    assert!(empty_findings.is_empty());

    state.stop_plugins().await.unwrap();
}
