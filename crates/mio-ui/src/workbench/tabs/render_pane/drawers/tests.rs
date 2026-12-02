use super::*;
use crate::workbench::tests::{drain, fixture, tab};
use gpui_kit::TestAppContext;
use gpui_kit::test::TestWindowExt;
use mio_core::{Header, HttpRequest, HttpResponse, HttpVersion};

#[test]
fn all_custom_action_presets_execute_cleanly_against_sample_http_exchange() {
    let req = HttpRequest {
        method: "POST".into(),
        url: "https://app.example/api/v1/account?id=7".into(),
        version: HttpVersion::Http11,
        headers: vec![
            Header {
                name: "Host".into(),
                value: b"app.example".to_vec(),
            },
            Header {
                name: "Cookie".into(),
                value: b"sid=abc; jwt=eyJhbGciOiJIUzI1NiJ9.eyJ1c2VyIjoiYWxpY2UifQ.sig".to_vec(),
            },
            Header {
                name: "Authorization".into(),
                value: b"Bearer eyJhbGciOiJIUzI1NiJ9.eyJyb2xlIjoiYWRtaW4ifQ.sig".to_vec(),
            },
            Header {
                name: "If-None-Match".into(),
                value: b"\"v1\"".to_vec(),
            },
            Header {
                name: "Sec-Fetch-Site".into(),
                value: b"same-origin".to_vec(),
            },
            Header {
                name: "Content-Type".into(),
                value: b"application/json".to_vec(),
            },
        ],
        body: br#"{"ok":true}"#.to_vec(),
        trailers: Vec::new(),
    };
    let resp = HttpResponse {
        version: HttpVersion::Http11,
        status: 200,
        reason_phrase: Some(b"OK".to_vec()),
        headers: vec![
            Header {
                name: "Content-Type".into(),
                value: b"text/html".to_vec(),
            },
            Header {
                name: "Location".into(),
                value: b"https://app.example/next".to_vec(),
            },
            Header {
                name: "Set-Cookie".into(),
                value: b"prefs=1; Path=/; HttpOnly".to_vec(),
            },
            Header {
                name: "Access-Control-Allow-Origin".into(),
                value: b"*".to_vec(),
            },
        ],
        body: br#"<a href="/admin">Admin</a><script src="https://cdn.example/app.js"></script>{"api_key":"demo_secret_token"}"#.to_vec(),
        trailers: Vec::new(),
    };

    for preset in CUSTOM_ACTION_PRESETS {
        mio_core::validate_filter_script(preset.script)
            .unwrap_or_else(|e| panic!("preset {} invalid syntax: {e}", preset.label));
        let outcome =
            mio_core::eval_custom_action_with_mutation(preset.script, &req, Some(&resp))
                .unwrap_or_else(|e| panic!("preset {} failed: {e}", preset.label));
        assert!(
            !outcome.output.trim().is_empty(),
            "preset {} should produce output",
            preset.label
        );
        match preset.category {
            CustomActionCategory::MutateRequest => {
                assert!(
                    outcome.updated_request.is_some(),
                    "mutating preset {} should modify request",
                    preset.label
                );
            }
            CustomActionCategory::Inspect => {
                assert!(
                    outcome.updated_request.is_none(),
                    "inspect preset {} must not mutate request",
                    preset.label
                );
            }
        }
    }
}

#[gpui_kit::test]
fn repeater_custom_actions_sidebar_strips_cookie_and_persists_saved_scripts(
    cx: &mut TestAppContext,
) {
    struct ResetPath;
    impl Drop for ResetPath {
        fn drop(&mut self) {
            TEST_CUSTOM_ACTIONS_PATH.with(|cell| *cell.borrow_mut() = None);
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let lib_path = dir
        .path()
        .canonicalize()
        .unwrap()
        .join("repeater-custom-actions.json");
    TEST_CUSTOM_ACTIONS_PATH.with(|cell| *cell.borrow_mut() = Some(lib_path.clone()));
    let _reset = ResetPath;

    let mut wt = tab("CustomActions");
    wt.draft.target = "https://target.example".into();
    wt.draft.raw = b"GET /profile HTTP/1.1\r\nHost: target.example\r\nCookie: sid=xyz; role=user\r\nUser-Agent: Test\r\n\r\n".to_vec();
    let tab_id = wt.id;

    let mut f = fixture(cx, vec![wt], 64);
    drain(&mut f.commands);

    f.window
        .update(cx, |_, window, cx| {
            f.view.update(cx, |view, cx| {
                view.tool = Tool::Repeater;
                view.repeater_custom_actions_open = true;
                view.sync_tab_editors(window, cx);
            });
            window.render_frame(cx);
            assert!(window.find("repeater-custom-actions-sidebar").visible());
            window.click("repeater-custom-action-preset-remove-cookie-run", cx);
        })
        .unwrap();
    cx.run_until_parked();

    f.window
        .update(cx, |_, window, cx| {
            window.render_frame(cx);
            let view = f.view.read(cx);
            let editors = &view.tab_editors[&tab_id];
            let raw = String::from_utf8(editors.request.bytes_lossless(cx)).unwrap();
            assert!(
                !raw.to_ascii_lowercase().contains("cookie:"),
                "Cookie header should be removed from active Repeater draft, got:\n{raw}"
            );
            assert!(raw.contains("User-Agent: Test"));
            assert!(editors.dirty);

            window.click("repeater-custom-action-new", cx);
        })
        .unwrap();
    cx.run_until_parked();

    f.window
        .update(cx, |_, window, cx| {
            window.render_frame(cx);
            window.click("repeater-custom-action-name", cx);
            window.input("添加调试头", cx);
            window.click("repeater-custom-action-save", cx);
        })
        .unwrap();
    cx.run_until_parked();

    f.window
        .update(cx, |_, window, cx| {
            window.render_frame(cx);
            let saved = read_custom_action_library_from_path(&lib_path).unwrap();
            assert_eq!(saved.len(), 1);
            assert_eq!(saved[0].name, "添加调试头");
            assert!(window.find("repeater-custom-actions-saved-list").visible());
            window.click("repeater-custom-action-saved-run-0", cx);
        })
        .unwrap();
    cx.run_until_parked();

    f.window
        .update(cx, |_, window, cx| {
            window.render_frame(cx);
            let view = f.view.read(cx);
            let raw = String::from_utf8(view.tab_editors[&tab_id].request.bytes_lossless(cx))
                .unwrap();
            assert!(
                raw.contains("X-Custom-Test: mio"),
                "custom saved script should mutate active request, got:\n{raw}"
            );
            window.click("repeater-custom-action-saved-del-0", cx);
        })
        .unwrap();
    cx.run_until_parked();

    assert!(
        read_custom_action_library_from_path(&lib_path)
            .unwrap()
            .is_empty()
    );
}

#[gpui_kit::test]
fn repeater_custom_action_runs_async_with_hub_and_guards_stale_mutations(
    cx: &mut TestAppContext,
) {
    struct ResetPath;
    impl Drop for ResetPath {
        fn drop(&mut self) {
            TEST_CUSTOM_ACTIONS_PATH.with(|cell| *cell.borrow_mut() = None);
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let lib_path = dir
        .path()
        .canonicalize()
        .unwrap()
        .join("repeater-custom-actions.json");
    save_custom_action_to_path(
        Some(&lib_path),
        &[],
        "调用缺失插件",
        r#"request.pluginTransform("lab.missing", "")"#,
    )
    .unwrap();
    TEST_CUSTOM_ACTIONS_PATH.with(|cell| *cell.borrow_mut() = Some(lib_path));
    let _reset = ResetPath;

    let (runtime, mut core_client) = mio_core::Runtime::start().unwrap();
    let rt_project = loop {
        match core_client
            .events
            .blocking_recv()
            .expect("isolated runtime must emit ProjectOpened")
        {
            mio_core::Event::ProjectOpened { project, .. } => break project,
            _ => continue,
        }
    };

    let mut wt = tab("AsyncCustomActions");
    wt.draft.target = "https://api.example.invalid".into();
    wt.draft.raw = b"GET /items HTTP/1.1\r\nHost: api.example.invalid\r\n\r\n".to_vec();
    let tab_id = wt.id;

    let mut f = fixture(cx, vec![wt], 64);
    drain(&mut f.commands);
    f.view.update(cx, |view, _| {
        view.project = Some(rt_project);
        view.request_transforms = core_client.request_transforms;
        view.tool = Tool::Repeater;
        view.repeater_custom_actions_open = true;
    });

    // 1. Run a saved script calling pluginTransform asynchronously through Workbench's live hub.
    f.window
        .update(cx, |_, window, cx| {
            f.view.update(cx, |view, cx| {
                view.sync_tab_editors(window, cx);
            });
            window.render_frame(cx);
            assert!(window.find("repeater-custom-actions-sidebar").visible());
            assert!(window.find("repeater-custom-actions-saved-list").visible());
            window.click("repeater-custom-action-saved-run-0", cx);
        })
        .unwrap();
    cx.run_until_parked();

    f.window
        .update(cx, |_, window, cx| {
            window.render_frame(cx);
            let error_el = window.find("repeater-custom-action-error");
            assert!(error_el.visible());
            let err = error_el
                .label()
                .expect("missing plugin must surface hub error text");
            assert!(
                err.contains("未找到已启用的请求变换插件：lab.missing"),
                "expected live hub error instead of offline error, got: {err}"
            );
            assert_eq!(window.find("repeater-custom-action-run").disabled(), None);
        })
        .unwrap();

    // 2. apply_custom_action_outcome rejects stale mutations after draft edit or project switch.
    let updated_req = mio_core::HttpRequest {
        method: "GET".into(),
        url: "https://api.example.invalid/mutated".into(),
        version: HttpVersion::Http11,
        headers: vec![mio_core::Header {
            name: "Host".into(),
            value: b"api.example.invalid".to_vec(),
        }],
        body: Vec::new(),
        trailers: Vec::new(),
    };
    f.window
        .update(cx, |_, window, cx| {
            f.view.update(cx, |view, cx| {
                let stale_draft_err = view
                    .apply_custom_action_outcome(
                        Some(rt_project),
                        tab_id,
                        b"GET /different-before-edit HTTP/1.1\r\nHost: api.example.invalid\r\n\r\n",
                        "https://api.example.invalid",
                        mio_core::CustomActionOutcome {
                            output: "ok".into(),
                            updated_request: Some(updated_req.clone()),
                        },
                        window,
                        cx,
                    )
                    .unwrap_err();
                assert!(
                    stale_draft_err.contains("草稿在脚本执行期间已修改"),
                    "unexpected stale draft error: {stale_draft_err}"
                );

                let wrong_project = ProjectKey {
                    id: Uuid::new_v4(),
                    generation: rt_project.generation + 1,
                };
                let stale_project_err = view
                    .apply_custom_action_outcome(
                        Some(wrong_project),
                        tab_id,
                        b"GET /items HTTP/1.1\r\nHost: api.example.invalid\r\n\r\n",
                        "https://api.example.invalid",
                        mio_core::CustomActionOutcome {
                            output: "ok".into(),
                            updated_request: Some(updated_req.clone()),
                        },
                        window,
                        cx,
                    )
                    .unwrap_err();
                assert!(
                    stale_project_err.contains("项目已切换"),
                    "unexpected stale project error: {stale_project_err}"
                );
            });
        })
        .unwrap();

    runtime.shutdown().unwrap();
}
