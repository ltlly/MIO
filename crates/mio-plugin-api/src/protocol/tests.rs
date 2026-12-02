use std::{io, time::Duration};

use prost::Message;

use crate::{
    Header, HttpRequest, HttpResponse, HttpVersion, ProjectKey, Uuid, panel::Empty,
};

use super::*;

#[test]
fn oversized_prefix_fails_before_reading_or_allocating_payload() {
    for length in [0, MAX_FRAME_BYTES as u32 + 1, u32::MAX] {
        let mut reader = io::Cursor::new(length.to_be_bytes());
        assert_eq!(
            read_frame(&mut reader).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(reader.position(), 4);
    }
    assert!(decode_frame(&[0xff]).is_err());
}

#[test]
fn binary_http_dto_round_trip_keeps_duplicates_and_trailers() {
    let request = HttpRequest {
        method: "POST".into(),
        url: "https://localhost/".into(),
        version: HttpVersion::Http2,
        headers: vec![
            Header {
                name: "x-test".into(),
                value: b"first".to_vec(),
            },
            Header {
                name: "x-test".into(),
                value: vec![0xff],
            },
        ],
        body: vec![0, 0xff],
        trailers: vec![Header {
            name: "x-trailer".into(),
            value: vec![0xfe],
        }],
    };
    let wire = RequestDto::from(request.clone()).encode_to_vec();
    let decoded: HttpRequest = RequestDto::decode(wire.as_slice())
        .unwrap()
        .try_into()
        .unwrap();
    assert_eq!(decoded, request);
}

#[test]
fn outgoing_http_payload_limits_are_checked_before_writing_a_frame() {
    let identity = ChannelIdentity {
        instance_id: Uuid::new_v4(),
        project: ProjectKey {
            id: Uuid::new_v4(),
            generation: 1,
        },
    };
    let request = RequestDto {
        method: "POST".into(),
        url: "http://127.0.0.1/".into(),
        version: HttpVersionDto::Http11 as i32,
        body: vec![0; MAX_INLINE_BODY + 1],
        ..Default::default()
    };
    let bodies = [
        envelope::Body::OpenRequest(OpenRequest {
            resource_id: Uuid::new_v4().as_bytes().to_vec(),
            message_revision: 1,
            read_only: false,
            request: Some(request),
        }),
        envelope::Body::HostResult(HostResult {
            outcome: Some(host_result::Outcome::Response(ResponseDto {
                status: 200,
                version: HttpVersionDto::Http11 as i32,
                body: vec![0; MAX_INLINE_BODY + 1],
                ..Default::default()
            })),
        }),
    ];
    for body in bodies {
        let envelope = Envelope::new(identity, 1, 1, body, Duration::from_secs(5));
        assert!(envelope.encoded_len() < MAX_FRAME_BYTES);
        assert!(
            envelope.validate().is_err(),
            "frame length alone does not enforce inline payload limits"
        );
    }
}

#[test]
fn envelope_checks_forgery_generation_and_replay() {
    let identity = ChannelIdentity {
        instance_id: Uuid::new_v4(),
        project: ProjectKey {
            id: Uuid::new_v4(),
            generation: 4,
        },
    };
    let e = Envelope::new(
        identity,
        1,
        0,
        envelope::Body::Shutdown(Empty {}),
        Duration::from_secs(1),
    );
    let frame = encode_frame(&e).unwrap();
    let decoded = read_frame(&mut frame.as_slice()).unwrap();
    decoded.check_channel(identity, 0).unwrap();
    assert!(decoded.check_channel(identity, 1).is_err());
    let mut forged = decoded;
    forged.project_generation += 1;
    assert!(forged.check_channel(identity, 0).is_err());
    forged.instance_id = Uuid::new_v4().as_bytes().to_vec();
    assert!(forged.check_channel(identity, 0).is_err());
}

#[test]
fn v13_preferences_response_editor_and_context_menu_frames_validate_limits() {
    assert_eq!(PROTOCOL_MINOR, 8);
    let identity = ChannelIdentity {
        instance_id: Uuid::new_v4(),
        project: ProjectKey {
            id: Uuid::new_v4(),
            generation: 2,
        },
    };
    let pref_set = HostCall {
        operation: Some(host_call::Operation::PreferencesSet(StorageEntry {
            key: "theme".into(),
            value: b"dark".to_vec(),
        })),
        parent_request_id: 9,
    };
    let decoded_call = HostCall::decode_bytes(&pref_set.encode_to_vec()).unwrap();
    assert_eq!(decoded_call, pref_set);

    let req = RequestDto {
        method: "GET".into(),
        url: "http://127.0.0.1/ctx".into(),
        version: HttpVersionDto::Http11 as i32,
        ..Default::default()
    };
    let resp = ResponseDto {
        status: 200,
        version: HttpVersionDto::Http11 as i32,
        body: b"ok".to_vec(),
        ..Default::default()
    };
    let open_resp = Envelope::new(
        identity,
        1,
        1,
        envelope::Body::OpenResponse(OpenResponse {
            resource_id: Uuid::new_v4().as_bytes().to_vec(),
            message_revision: 1,
            read_only: true,
            response: Some(resp.clone()),
        }),
        Duration::from_secs(1),
    );
    open_resp.validate().unwrap();

    let mut bad_ctx = Envelope::new(
        identity,
        2,
        1,
        envelope::Body::ContextMenuCall(ContextMenuCall {
            source: SourceDto::Repeater as i32,
            action_id: "default".into(),
            selection_start: 10,
            selection_end: 5,
            selected_bytes: vec![],
            request: Some(req),
            response: Some(resp),
        }),
        Duration::from_secs(1),
    );
    assert!(bad_ctx.validate().is_err());
    if let Some(envelope::Body::ContextMenuCall(call)) = &mut bad_ctx.body {
        call.selection_end = 10;
    }
    bad_ctx.validate().unwrap();
    bad_ctx.minor = 2;
    assert!(bad_ctx.validate().is_err());
}

#[test]
fn passive_check_frames_validate_fields_and_round_trip() {
    let identity = ChannelIdentity {
        instance_id: Uuid::new_v4(),
        project: ProjectKey {
            id: Uuid::new_v4(),
            generation: 1,
        },
    };
    let flow_id = Uuid::new_v4().as_bytes().to_vec();
    let req = HttpRequestDto {
        method: "GET".into(),
        url: "http://127.0.0.1/check".into(),
        version: HttpVersionDto::Http11 as i32,
        ..Default::default()
    };
    let resp = HttpResponseDto {
        status: 200,
        version: HttpVersionDto::Http11 as i32,
        body: b"PLUGIN_VULN_MARKER".to_vec(),
        ..Default::default()
    };
    let call_env = Envelope::new(
        identity,
        1,
        1,
        envelope::Body::PassiveCheckCall(PassiveCheckCall {
            flow_id,
            url: req.url.clone(),
            request: Some(req),
            response: Some(resp),
        }),
        Duration::from_secs(1),
    );
    let raw_call = encode_frame(&call_env).unwrap();
    assert_eq!(read_frame(&mut raw_call.as_slice()).unwrap(), call_env);

    let mut res_env = Envelope::new(
        identity,
        2,
        1,
        envelope::Body::PassiveCheckResult(PassiveCheckResult {
            findings: vec![PluginFindingDto {
                title: "插件被动检查告警".into(),
                detail: "检测到测试标记".into(),
                remediation: "移除调试标记".into(),
                severity: FindingSeverity::Medium as i32,
                confidence: FindingConfidence::Firm as i32,
                parameter: "body".into(),
                evidence: "PLUGIN_VULN_MARKER".into(),
            }],
            log_line: "passive hit".into(),
        }),
        Duration::from_secs(1),
    );
    res_env.validate().unwrap();
    if let Some(envelope::Body::PassiveCheckResult(res)) = &mut res_env.body {
        res.findings[0].severity = 999;
    }
    assert!(res_env.validate().is_err());
    if let Some(envelope::Body::PassiveCheckResult(res)) = &mut res_env.body {
        res.findings[0].severity = FindingSeverity::Medium as i32;
        res.findings[0].title.clear();
    }
    assert!(res_env.validate().is_err());
}

#[test]
fn context_menu_result_replace_request_validates_bounds_and_round_trips() {
    let identity = ChannelIdentity {
        instance_id: Uuid::new_v4(),
        project: ProjectKey {
            id: Uuid::new_v4(),
            generation: 1,
        },
    };
    let mut env = Envelope::new(
        identity,
        3,
        1,
        envelope::Body::ContextMenuResult(ContextMenuResult {
            status_message: "已原地替换请求".into(),
            log_line: "context_menu replace_request".into(),
            open_repeater: None,
            replace_request: Some(b"GET /replaced HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n".to_vec()),
        }),
        Duration::from_secs(1),
    );
    let raw = encode_frame(&env).unwrap();
    assert_eq!(read_frame(&mut raw.as_slice()).unwrap(), env);
    if let Some(envelope::Body::ContextMenuResult(res)) = &mut env.body {
        res.replace_request = Some(vec![b'x'; MAX_INLINE_BODY + 1]);
    }
    assert!(env.validate().is_err());
}

#[test]
fn active_check_frames_validate_fields_and_round_trip() {
    let identity = ChannelIdentity {
        instance_id: Uuid::new_v4(),
        project: ProjectKey {
            id: Uuid::new_v4(),
            generation: 1,
        },
    };
    let req = HttpRequestDto {
        method: "GET".into(),
        url: "http://127.0.0.1/active?q=test".into(),
        version: HttpVersionDto::Http11 as i32,
        ..Default::default()
    };
    let resp = HttpResponseDto {
        status: 200,
        version: HttpVersionDto::Http11 as i32,
        body: b"ok".to_vec(),
        ..Default::default()
    };
    let mut call_env = Envelope::new(
        identity,
        1,
        1,
        envelope::Body::ActiveCheckCall(ActiveCheckCall {
            flow_id: Uuid::new_v4().as_bytes().to_vec(),
            base_request: Some(req),
            base_response: Some(resp),
            parameter_name: "q".into(),
            parameter_value: "PLUGIN_ACTIVE_PROBE".into(),
        }),
        Duration::from_secs(1),
    );
    let raw_call = encode_frame(&call_env).unwrap();
    assert_eq!(read_frame(&mut raw_call.as_slice()).unwrap(), call_env);
    if let Some(envelope::Body::ActiveCheckCall(call)) = &mut call_env.body {
        call.flow_id.clear();
    }
    assert!(call_env.validate().is_err());

    let mut res_env = Envelope::new(
        identity,
        2,
        1,
        envelope::Body::ActiveCheckResult(ActiveCheckResult {
            findings: vec![PluginFindingDto {
                title: "插件主动检查告警".into(),
                detail: "主动探测参数注入命中".into(),
                remediation: "对输入参数做严格校验".into(),
                severity: FindingSeverity::High as i32,
                confidence: FindingConfidence::Firm as i32,
                parameter: "q".into(),
                evidence: "PLUGIN_ACTIVE_PROBE".into(),
            }],
        }),
        Duration::from_secs(1),
    );
    let raw_res = encode_frame(&res_env).unwrap();
    assert_eq!(read_frame(&mut raw_res.as_slice()).unwrap(), res_env);
    if let Some(envelope::Body::ActiveCheckResult(res)) = &mut res_env.body {
        res.findings[0].confidence = 999;
    }
    assert!(res_env.validate().is_err());
}

#[test]
fn v14_plugin_host_calls_and_results_roundtrip_and_validate() {
    let identity = ChannelIdentity {
        instance_id: Uuid::new_v4(),
        project: ProjectKey {
            id: Uuid::new_v4(),
            generation: 1,
        },
    };
    let flow_id = Uuid::new_v4();
    let req = RequestDto {
        method: "POST".into(),
        url: "https://example.com/api".into(),
        version: HttpVersionDto::Http11 as i32,
        ..Default::default()
    };
    let ops = [
        host_call::Operation::ScopeCheck("https://example.com/api".into()),
        host_call::Operation::ScopeUpdate(ScopeUpdateDto {
            url_prefix: "https://example.com/".into(),
            exclude: false,
            include_subdomains: true,
        }),
        host_call::Operation::QuerySiteMap(SiteMapQueryDto {
            prefix: "https://example.com".into(),
            in_scope_only: true,
            offset: 0,
            limit: 10,
        }),
        host_call::Operation::ReadAnnotations(flow_id.as_bytes().to_vec()),
        host_call::Operation::UpdateAnnotations(UpdateAnnotationsDto {
            flow_id: flow_id.as_bytes().to_vec(),
            notes: Some("verified".into()),
            highlight_color: Some(1),
        }),
        host_call::Operation::OpenOrganiser(OpenOrganiserDto {
            request: Some(req.clone()),
            response: None,
            notes: "triage".into(),
            highlight_color: Some(2),
        }),
        host_call::Operation::SubmitAuditIssue(SubmitAuditIssueDto {
            flow_id: flow_id.as_bytes().to_vec(),
            url: req.url.clone(),
            finding: Some(PluginFindingDto {
                title: "Issue".into(),
                detail: "Detail".into(),
                remediation: "Fix".into(),
                severity: FindingSeverity::High as i32,
                confidence: FindingConfidence::Certain as i32,
                parameter: "id".into(),
                evidence: "poc".into(),
            }),
        }),
        host_call::Operation::CollaboratorGenerate(CollaboratorGenerateDto {
            label: "ssrf".into(),
        }),
        host_call::Operation::CollaboratorPoll(CollaboratorPollDto {
            token_filter: "tok".into(),
            limit: 16,
        }),
    ];
    for op in ops {
        let call = HostCall {
            operation: Some(op.clone()),
            parent_request_id: 0,
        };
        let decoded = HostCall::decode_bytes(&call.encode_to_vec()).unwrap();
        assert_eq!(decoded, call);
    }

    let outcomes = [
        host_result::Outcome::ScopeStatus(ScopeStatusDto { in_scope: true }),
        host_result::Outcome::SiteMap(SiteMapPageDto {
            offset: 0,
            total: 1,
            rows: vec![SiteMapRowDto {
                id: flow_id.as_bytes().to_vec(),
                method: "POST".into(),
                url: "https://example.com/api".into(),
                status: Some(200),
                response_bytes: 12,
                in_scope: true,
                notes_preview: "note".into(),
                highlight_color: 1,
            }],
        }),
        host_result::Outcome::Annotations(AnnotationsDto {
            flow_id: flow_id.as_bytes().to_vec(),
            notes: "note".into(),
            highlight_color: 1,
            notes_revision: 1,
            highlight_revision: 1,
        }),
        host_result::Outcome::CollaboratorPayload(CollaboratorPayloadDto {
            token: "tok123".into(),
            label: "ssrf".into(),
            http_callback_url: "http://127.0.0.1:9000/tok123".into(),
            dns_qname: "tok123.oast.local".into(),
            created_unix_ms: 1_700_000_000_000,
        }),
        host_result::Outcome::CollaboratorInteractions(CollaboratorInteractionsDto {
            interactions: vec![CollaboratorInteractionDto {
                id: Uuid::new_v4().as_bytes().to_vec(),
                token: "tok123".into(),
                protocol: "http".into(),
                peer_addr: "127.0.0.1:12345".into(),
                summary: "GET /tok123".into(),
                raw_request: b"GET /tok123 HTTP/1.1\r\n\r\n".to_vec(),
                observed_unix_ms: 1_700_000_001_000,
            }],
        }),
    ];
    for (idx, outcome) in outcomes.into_iter().enumerate() {
        let res = HostResult {
            outcome: Some(outcome),
        };
        res.validate().unwrap();
        let env = Envelope::new(
            identity,
            (idx + 1) as u64,
            1,
            envelope::Body::HostResult(res),
            Duration::from_secs(1),
        );
        let raw = encode_frame(&env).unwrap();
        assert_eq!(read_frame(&mut raw.as_slice()).unwrap(), env);
    }

    let bad_color = HostResult {
        outcome: Some(host_result::Outcome::Annotations(AnnotationsDto {
            flow_id: flow_id.as_bytes().to_vec(),
            notes: String::new(),
            highlight_color: 10,
            notes_revision: 0,
            highlight_revision: 0,
        })),
    };
    assert!(bad_color.validate().is_err());
}

#[test]
fn v15_panel_multiplexing_envelope_and_register_wire_compatibility() {
    let identity = ChannelIdentity {
        instance_id: Uuid::new_v4(),
        project: ProjectKey {
            id: Uuid::new_v4(),
            generation: 1,
        },
    };
    let panel_two = Envelope::new(
        identity,
        1,
        3,
        envelope::Body::Ack(Empty {}),
        Duration::from_secs(1),
    )
    .with_panel_id(2);
    panel_two.validate().unwrap();
    let encoded = encode_frame(&panel_two).unwrap();
    let decoded = read_frame(&mut encoded.as_slice()).unwrap();
    assert_eq!(decoded.panel_id, 2);

    let bad_zero = Envelope::new(
        identity,
        2,
        1,
        envelope::Body::Ack(Empty {}),
        Duration::from_secs(1),
    )
    .with_panel_id(0);
    assert!(bad_zero.validate().is_err());

    let reg = Register {
        plugin_id: "lab.multiplex".into(),
        plugin_version: "1.0.0".into(),
        required_components: vec![Component::Text as i32],
        panel: Some(PanelSnapshot {
            revision: 1,
            title: "Lab".into(),
            root: Some(crate::panel::Node::new(
                1,
                "Lab",
                crate::panel::node::Kind::Text(crate::panel::Text {
                    text: "ok".into(),
                    tone: 0,
                }),
            )),
        }),
        supports_panel_multiplexing: true,
        supports_large_body: false,
    };
    let reg_bytes = reg.encode_to_vec();
    let decoded_reg = Register::decode(reg_bytes.as_slice()).unwrap();
    assert!(decoded_reg.supports_panel_multiplexing);

    let legacy_reg = Register {
        supports_panel_multiplexing: false,
        ..reg
    };
    let legacy_decoded = Register::decode(legacy_reg.encode_to_vec().as_slice()).unwrap();
    assert!(!legacy_decoded.supports_panel_multiplexing);
}

#[test]
fn handshake_strictly_requires_current_protocol_minor() {
    let identity = ChannelIdentity {
        instance_id: Uuid::new_v4(),
        project: ProjectKey {
            id: Uuid::new_v4(),
            generation: 1,
        },
    };
    let dur = Duration::from_secs(5);
    let reg = Register {
        plugin_id: "lab.strict".into(),
        plugin_version: "1.0.0".into(),
        required_components: vec![Component::Text as i32],
        panel: Some(PanelSnapshot {
            revision: 1,
            title: "Lab".into(),
            root: Some(crate::panel::Node::new(
                1,
                "Lab",
                crate::panel::node::Kind::Text(crate::panel::Text {
                    text: "ok".into(),
                    tone: 0,
                }),
            )),
        }),
        supports_panel_multiplexing: true,
        supports_large_body: false,
    };

    // 1. Current PROTOCOL_MINOR handshake succeeds and allows receiving expired frames in sequence.
    let hello = Envelope::new(
        identity,
        1,
        0,
        envelope::Body::Hello(Hello {
            max_frame_bytes: MAX_FRAME_BYTES as u32,
            max_operation_ms: 5000,
            granted_permissions: vec![],
            host_minor: PROTOCOL_MINOR,
        }),
        dur,
    );
    let mut ready = Envelope::new(identity, 2, 1, envelope::Body::Ready(Empty {}), dur);
    ready.in_reply_to = 1;
    let mut host_to_worker = encode_frame(&hello).unwrap();
    host_to_worker.extend(encode_frame(&ready).unwrap());
    let mut expired_in = Envelope::new(identity, 3, 1, envelope::Body::Shutdown(Empty {}), dur);
    expired_in.deadline_unix_ms = 1;
    let valid_next = Envelope::new(identity, 4, 1, envelope::Body::Shutdown(Empty {}), dur);
    host_to_worker.extend(encode_frame(&expired_in).unwrap());
    host_to_worker.extend(encode_frame(&valid_next).unwrap());
    let mut worker_out = Vec::new();
    let mut session = WorkerSession::accept(
        std::io::Cursor::new(host_to_worker),
        &mut worker_out,
        reg.clone(),
    )
    .unwrap();
    assert_eq!(session.negotiated_minor(), PROTOCOL_MINOR);
    let r1 = session.receive().unwrap();
    assert!(r1.is_expired());
    assert_eq!(r1.request_id, 3);
    let r2 = session.receive().unwrap();
    assert!(!r2.is_expired());
    assert_eq!(r2.request_id, 4);
    drop(session);
    let sent_reg = read_frame(&mut std::io::Cursor::new(worker_out)).unwrap();
    assert_eq!(sent_reg.minor, PROTOCOL_MINOR);

    // 2. Older minor version envelopes are rejected during validation and handshake.
    let stale_minor = Envelope::new(
        identity,
        1,
        0,
        envelope::Body::Hello(Hello {
            max_frame_bytes: MAX_FRAME_BYTES as u32,
            max_operation_ms: 5000,
            granted_permissions: vec![],
            host_minor: PROTOCOL_MINOR - 1,
        }),
        dur,
    )
    .with_minor(PROTOCOL_MINOR - 1);
    assert!(stale_minor.validate().is_err());

    let bad_host_minor = Envelope::new(
        identity,
        1,
        0,
        envelope::Body::Hello(Hello {
            max_frame_bytes: MAX_FRAME_BYTES as u32,
            max_operation_ms: 5000,
            granted_permissions: vec![],
            host_minor: PROTOCOL_MINOR - 1,
        }),
        dur,
    );
    let mut bad_out = Vec::new();
    assert!(
        WorkerSession::accept(
            std::io::Cursor::new(encode_frame(&bad_host_minor).unwrap()),
            &mut bad_out,
            reg,
        )
        .is_err()
    );
}

#[test]
fn legacy_v15_compat_minor_allows_core_frames_and_rejects_v16_check_and_audit_frames() {
    let identity = ChannelIdentity {
        instance_id: Uuid::new_v4(),
        project: ProjectKey {
            id: Uuid::new_v4(),
            generation: 1,
        },
    };
    let dur = Duration::from_secs(5);
    let hello = Envelope::new(
        identity,
        1,
        0,
        envelope::Body::Hello(Hello {
            max_frame_bytes: MAX_FRAME_BYTES as u32,
            max_operation_ms: 5000,
            granted_permissions: vec![Permission::TrafficRead as i32],
            host_minor: LEGACY_COMPAT_MINOR,
        }),
        dur,
    )
    .with_minor(LEGACY_COMPAT_MINOR);
    let wire = encode_frame_for_minor(&hello, LEGACY_COMPAT_MINOR).unwrap();
    let decoded = decode_frame_for_minor(&wire[4..], LEGACY_COMPAT_MINOR).unwrap();
    assert_eq!(decoded.minor, LEGACY_COMPAT_MINOR);

    let hook = Envelope::new(
        identity,
        2,
        1,
        envelope::Body::HttpHookCall(HttpHookCall {
            plugin_id: "lab.compat".into(),
            flow_id: Uuid::new_v4().as_bytes().to_vec(),
            source: SourceDto::Proxy as i32,
            response_stage: false,
            response_head_only: false,
            request: Some(HttpRequestDto {
                method: "GET".into(),
                url: "https://example.invalid/".into(),
                version: HttpVersionDto::Http11 as i32,
                ..Default::default()
            }),
            response: None,
        }),
        dur,
    )
    .with_minor(LEGACY_COMPAT_MINOR);
    hook.check_channel_header_for_minor(identity, 0, LEGACY_COMPAT_MINOR)
        .unwrap();

    let passive = Envelope::new(
        identity,
        3,
        1,
        envelope::Body::PassiveCheckCall(PassiveCheckCall {
            flow_id: Uuid::new_v4().as_bytes().to_vec(),
            url: "https://example.invalid/".into(),
            request: Some(HttpRequestDto {
                method: "GET".into(),
                url: "https://example.invalid/".into(),
                version: HttpVersionDto::Http11 as i32,
                ..Default::default()
            }),
            response: Some(HttpResponseDto {
                status: 200,
                version: HttpVersionDto::Http11 as i32,
                ..Default::default()
            }),
        }),
        dur,
    )
    .with_minor(LEGACY_COMPAT_MINOR);
    assert!(passive.validate_for_minor(LEGACY_COMPAT_MINOR).is_err());

    let submit_audit = Envelope::new(
        identity,
        4,
        1,
        envelope::Body::HostCall(HostCall {
            parent_request_id: 0,
            operation: Some(host_call::Operation::SubmitAuditIssue(SubmitAuditIssueDto {
                flow_id: Uuid::new_v4().as_bytes().to_vec(),
                url: "https://example.invalid/".into(),
                finding: Some(PluginFindingDto {
                    title: "T".into(),
                    severity: FindingSeverity::Low as i32,
                    confidence: FindingConfidence::Firm as i32,
                    ..Default::default()
                }),
            })),
        }),
        dur,
    )
    .with_minor(LEGACY_COMPAT_MINOR);
    assert!(submit_audit.validate_for_minor(LEGACY_COMPAT_MINOR).is_err());
}

#[test]
fn try_into_wire_body_rejects_oversized_body_and_combined_frame_overflow() {
    let base_req = HttpRequestDto {
        method: "POST".into(),
        url: "http://127.0.0.1/upload".into(),
        version: HttpVersionDto::Http11 as i32,
        ..Default::default()
    };
    let oversized_resp = HttpHookCall {
        flow_id: Uuid::new_v4().as_bytes().to_vec(),
        source: SourceDto::Proxy as i32,
        plugin_id: String::new(),
        response_stage: true,
        response_head_only: false,
        request: Some(base_req.clone()),
        response: Some(HttpResponseDto {
            status: 200,
            version: HttpVersionDto::Http11 as i32,
            body: vec![0; MAX_INLINE_BODY + 1],
            ..Default::default()
        }),
    };
    assert!(
        try_into_wire_body(envelope::Body::HttpHookCall(oversized_resp), PROTOCOL_MINOR).is_err()
    );

    let combined_overflow = HttpHookCall {
        flow_id: Uuid::new_v4().as_bytes().to_vec(),
        source: SourceDto::Proxy as i32,
        plugin_id: String::new(),
        response_stage: true,
        response_head_only: false,
        request: Some(HttpRequestDto {
            body: vec![b'a'; MAX_INLINE_BODY],
            ..base_req.clone()
        }),
        response: Some(HttpResponseDto {
            status: 200,
            version: HttpVersionDto::Http11 as i32,
            body: vec![b'b'; MAX_INLINE_BODY],
            ..Default::default()
        }),
    };
    assert!(
        try_into_wire_body(
            envelope::Body::HttpHookCall(combined_overflow),
            PROTOCOL_MINOR
        )
        .is_err()
    );

    let normal = HttpHookCall {
        flow_id: Uuid::new_v4().as_bytes().to_vec(),
        source: SourceDto::Proxy as i32,
        plugin_id: String::new(),
        response_stage: false,
        response_head_only: false,
        request: Some(base_req),
        response: None,
    };
    assert!(matches!(
        try_into_wire_body(envelope::Body::HttpHookCall(normal), PROTOCOL_MINOR),
        Ok(envelope::Body::HttpHookCall(_))
    ));
}

#[test]
fn v17_body_omitted_validation_and_helpers_round_trip() {
    use std::io::Read as _;

    let identity = ChannelIdentity {
        instance_id: Uuid::new_v4(),
        project: ProjectKey {
            id: Uuid::new_v4(),
            generation: 1,
        },
    };
    let dur = Duration::from_secs(5);
    let spill_root =
        std::env::temp_dir().join(format!("mio-proto-v17-test-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&spill_root).unwrap();
    let req_spill = spill_root.join("req-body.bin");
    let big_body = vec![b'A'; MAX_INLINE_BODY + 4096];
    std::fs::write(&req_spill, &big_body).unwrap();

    let req = HttpRequestDto {
        method: "POST".into(),
        url: "http://127.0.0.1/upload".into(),
        version: HttpVersionDto::Http11 as i32,
        body: Vec::new(),
        body_omitted: true,
        original_body_len: big_body.len() as u64,
        body_file_path: req_spill.to_str().unwrap().to_owned(),
        ..Default::default()
    };
    assert_eq!(req.read_body_bytes().unwrap().as_ref(), big_body.as_slice());
    let mut streamed = Vec::new();
    req.open_body_reader()
        .unwrap()
        .read_to_end(&mut streamed)
        .unwrap();
    assert_eq!(streamed, big_body);
    assert!(HttpRequest::try_from(req.clone()).is_err());

    let mut bad_both = req.clone();
    bad_both.body = b"inline".to_vec();
    assert!(bad_both.validate().is_err());

    let mut bad_meta = req.clone();
    bad_meta.body_omitted = false;
    assert!(bad_meta.validate().is_err());

    let mut resp = HttpResponseDto {
        status: 200,
        version: HttpVersionDto::Http11 as i32,
        body: Vec::new(),
        body_omitted: true,
        original_body_len: big_body.len() as u64,
        body_file_path: req_spill.to_str().unwrap().to_owned(),
        ..Default::default()
    };
    assert!(HttpResponse::try_from(resp.clone()).is_err());

    // Writing a modified large body spills into a sibling file cleanly.
    let updated_body = vec![b'B'; MAX_INLINE_BODY + 8192];
    resp.set_body_or_spill(updated_body.clone()).unwrap();
    assert!(resp.body_omitted);
    assert!(resp.body.is_empty());
    assert_eq!(resp.read_body_bytes().unwrap().as_ref(), updated_body.as_slice());

    let call = HttpHookCall {
        flow_id: Uuid::new_v4().as_bytes().to_vec(),
        source: SourceDto::Proxy as i32,
        plugin_id: String::new(),
        response_stage: true,
        response_head_only: false,
        request: Some(req.clone()),
        response: Some(resp.clone()),
    };
    let env = Envelope::new(identity, 1, 1, envelope::Body::HttpHookCall(call), dur);
    env.validate().unwrap();
    let framed = encode_frame(&env).unwrap();
    assert_eq!(read_frame(&mut framed.as_slice()).unwrap(), env);
    assert!(env.validate_for_minor(V16_COMPAT_MINOR).is_err());
    assert!(env.validate_for_minor(LEGACY_COMPAT_MINOR).is_err());

    let resolved = req.try_into_with_resolved_body(Some(big_body.clone())).unwrap();
    assert_eq!(resolved.body, big_body);

    // WebSocket large payload helper round-trips.
    let ws_call = WebSocketHookCall {
        flow_id: Uuid::new_v4().as_bytes().to_vec(),
        message_id: Uuid::new_v4().as_bytes().to_vec(),
        url: "ws://127.0.0.1/socket".into(),
        client_to_server: true,
        is_binary: true,
        payload: Vec::new(),
        payload_omitted: true,
        original_payload_len: big_body.len() as u64,
        payload_file_path: req_spill.to_str().unwrap().to_owned(),
    };
    assert_eq!(
        ws_call.read_payload_bytes().unwrap().as_ref(),
        big_body.as_slice()
    );
    let ws_mod = WebSocketHookResult::with_modified_payload_from(
        HookAction::Modify,
        &ws_call,
        updated_body.clone(),
    )
    .unwrap();
    assert!(ws_mod.payload_omitted);
    assert_eq!(
        std::fs::read(&ws_mod.payload_file_path).unwrap(),
        updated_body
    );

    let _ = std::fs::remove_dir_all(&spill_root);
}

#[test]
fn v16_compat_minor_allows_audit_checks_and_rejects_v17_large_body_fields() {
    let identity = ChannelIdentity {
        instance_id: Uuid::new_v4(),
        project: ProjectKey {
            id: Uuid::new_v4(),
            generation: 1,
        },
    };
    let dur = Duration::from_secs(5);
    let passive = Envelope::new(
        identity,
        1,
        1,
        envelope::Body::PassiveCheckCall(PassiveCheckCall {
            flow_id: Uuid::new_v4().as_bytes().to_vec(),
            url: "https://example.invalid/".into(),
            request: Some(HttpRequestDto {
                method: "GET".into(),
                url: "https://example.invalid/".into(),
                version: HttpVersionDto::Http11 as i32,
                ..Default::default()
            }),
            response: Some(HttpResponseDto {
                status: 200,
                version: HttpVersionDto::Http11 as i32,
                ..Default::default()
            }),
        }),
        dur,
    )
    .with_minor(V16_COMPAT_MINOR);
    passive.validate_for_minor(V16_COMPAT_MINOR).unwrap();

    let v17_register = Envelope::new(
        identity,
        2,
        1,
        envelope::Body::Register(Register {
            plugin_id: "lab.v17".into(),
            plugin_version: "1.7.0".into(),
            required_components: vec![],
            panel: None,
            supports_panel_multiplexing: false,
            supports_large_body: true,
        }),
        dur,
    )
    .with_minor(V16_COMPAT_MINOR);
    assert!(v17_register.validate_for_minor(V16_COMPAT_MINOR).is_err());
}

#[test]
fn v18_request_transform_frames_validate_limits_and_v17_compat_preserves_large_body() {
    assert_eq!(PROTOCOL_MINOR, 8);
    assert_eq!(V17_COMPAT_MINOR, 7);
    assert_eq!(V16_COMPAT_MINOR, 6);
    assert_eq!(LEGACY_COMPAT_MINOR, 5);

    let identity = ChannelIdentity {
        instance_id: Uuid::new_v4(),
        project: ProjectKey {
            id: Uuid::new_v4(),
            generation: 1,
        },
    };
    let dur = Duration::from_secs(5);
    let base_req = RequestDto {
        method: "POST".into(),
        url: "https://api.example.invalid/v1/transform".into(),
        version: HttpVersionDto::Http11 as i32,
        headers: vec![HeaderDto {
            name: "Content-Type".into(),
            value: b"application/json".to_vec(),
        }],
        body: br#"{"k":"v"}"#.to_vec(),
        ..Default::default()
    };

    // 1. Valid v1.8 call with empty transform_id (plugin default) and config round-trips cleanly.
    let call_env = Envelope::new(
        identity,
        1,
        1,
        envelope::Body::RequestTransformCall(RequestTransformCall {
            source: SourceDto::Proxy as i32,
            transform_id: String::new(),
            config: r#"{"mode":"default"}"#.into(),
            request: Some(base_req.clone()),
        }),
        dur,
    );
    let raw = encode_frame(&call_env).unwrap();
    assert_eq!(read_frame(&mut raw.as_slice()).unwrap(), call_env);

    // 2. Transform ID up to 256B and config up to 16 KiB succeed; +1 fails.
    let mut max_call = call_env.clone();
    if let Some(envelope::Body::RequestTransformCall(call)) = &mut max_call.body {
        call.transform_id = "a".repeat(256);
        call.config = "c".repeat(16 * 1024);
    }
    max_call.validate().unwrap();
    let mut over_id = max_call.clone();
    if let Some(envelope::Body::RequestTransformCall(call)) = &mut over_id.body {
        call.transform_id.push('x');
    }
    assert!(over_id.validate().is_err());
    let mut over_cfg = max_call;
    if let Some(envelope::Body::RequestTransformCall(call)) = &mut over_cfg.body {
        call.config.push('x');
    }
    assert!(over_cfg.validate().is_err());

    // 3. External spill bodies are rejected on both RequestTransformCall and RequestTransformResult.
    let mut spilled_req = base_req.clone();
    spilled_req.body.clear();
    spilled_req.body_omitted = true;
    spilled_req.original_body_len = (MAX_INLINE_BODY + 16) as u64;
    spilled_req.body_file_path = "/tmp/spill.bin".into();
    let spilled_call = Envelope::new(
        identity,
        2,
        1,
        envelope::Body::RequestTransformCall(RequestTransformCall {
            source: SourceDto::Proxy as i32,
            transform_id: "default".into(),
            config: String::new(),
            request: Some(spilled_req.clone()),
        }),
        dur,
    );
    assert!(spilled_call.validate().is_err());

    // 4. RequestTransformResult validation: unmodified vs modified vs text limits vs spill.
    let unmodified = Envelope::new(
        identity,
        3,
        1,
        envelope::Body::RequestTransformResult(RequestTransformResult {
            modified: false,
            request: None,
            status_message: "skipped".into(),
            log_line: "ok".into(),
        }),
        dur,
    );
    unmodified.validate().unwrap();

    let unmodified_with_req = Envelope::new(
        identity,
        4,
        1,
        envelope::Body::RequestTransformResult(RequestTransformResult {
            modified: false,
            request: Some(base_req.clone()),
            status_message: String::new(),
            log_line: String::new(),
        }),
        dur,
    );
    assert!(unmodified_with_req.validate().is_err());

    let modified_without_req = Envelope::new(
        identity,
        5,
        1,
        envelope::Body::RequestTransformResult(RequestTransformResult {
            modified: true,
            request: None,
            status_message: String::new(),
            log_line: String::new(),
        }),
        dur,
    );
    assert!(modified_without_req.validate().is_err());

    let modified_with_spill = Envelope::new(
        identity,
        6,
        1,
        envelope::Body::RequestTransformResult(RequestTransformResult {
            modified: true,
            request: Some(spilled_req.clone()),
            status_message: String::new(),
            log_line: String::new(),
        }),
        dur,
    );
    assert!(modified_with_spill.validate().is_err());

    let over_status = Envelope::new(
        identity,
        7,
        1,
        envelope::Body::RequestTransformResult(RequestTransformResult {
            modified: false,
            request: None,
            status_message: "s".repeat(4097),
            log_line: String::new(),
        }),
        dur,
    );
    assert!(over_status.validate().is_err());

    let valid_res = Envelope::new(
        identity,
        8,
        1,
        envelope::Body::RequestTransformResult(RequestTransformResult {
            modified: true,
            request: Some(base_req),
            status_message: "updated".into(),
            log_line: "transformed".into(),
        }),
        dur,
    );
    let raw_res = encode_frame(&valid_res).unwrap();
    assert_eq!(read_frame(&mut raw_res.as_slice()).unwrap(), valid_res);

    // 5. RequestTransformCall/Result rejected on v1.7, v1.6, v1.5.
    for older in [V17_COMPAT_MINOR, V16_COMPAT_MINOR, LEGACY_COMPAT_MINOR] {
        assert!(call_env.clone().with_minor(older).validate_for_minor(older).is_err());
        assert!(valid_res.clone().with_minor(older).validate_for_minor(older).is_err());
    }

    // 6. V17_COMPAT_MINOR = 7 MUST continue allowing supports_large_body & body_omitted spill!
    let v17_register = Envelope::new(
        identity,
        9,
        1,
        envelope::Body::Register(Register {
            plugin_id: "lab.v17".into(),
            plugin_version: "1.7.0".into(),
            required_components: vec![],
            panel: None,
            supports_panel_multiplexing: false,
            supports_large_body: true,
        }),
        dur,
    )
    .with_minor(V17_COMPAT_MINOR);
    v17_register.validate_for_minor(V17_COMPAT_MINOR).unwrap();

    let v17_spill_hook = Envelope::new(
        identity,
        10,
        1,
        envelope::Body::HttpHookCall(HttpHookCall {
            flow_id: Uuid::new_v4().as_bytes().to_vec(),
            source: SourceDto::Proxy as i32,
            plugin_id: String::new(),
            response_stage: false,
            response_head_only: false,
            request: Some(spilled_req),
            response: None,
        }),
        dur,
    )
    .with_minor(V17_COMPAT_MINOR);
    v17_spill_hook.validate_for_minor(V17_COMPAT_MINOR).unwrap();
}
