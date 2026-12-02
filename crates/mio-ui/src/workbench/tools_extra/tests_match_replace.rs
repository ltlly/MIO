use gpui_kit::TestAppContext;
use gpui_kit::test::TestWindowExt;

use super::*;
use crate::workbench::tests::settings::{acknowledge, saved};
use crate::workbench::tests::{drain, fixture, tab};

#[gpui_kit::test]
fn match_and_replace_two_sections_collapsible_editors_and_ws_rules_work(
    cx: &mut TestAppContext,
) {
    let mut f = fixture(cx, vec![tab("MatchReplace")], 64);
    drain(&mut f.commands);

    cx.update_window(f.window, |_, window, cx| {
        window.click("tool-proxy", cx);
        window.click("proxy-match-replace", cx);
        window.render_frame(cx);

        assert!(window.find("mr-http-heading").visible());
        assert!(window.find("mr-ws-heading").visible());
        assert!(window.find("proxy-http-mr-in-scope-only").visible());
        assert!(window.find("proxy-ws-mr-in-scope-only").visible());
        assert!(window.find("mr-side-add").visible());
        assert!(window.find("ws-mr-add").visible());
        assert!(window.try_find("mr-target-select").is_none());
        assert!(window.try_find("ws-mr-direction-select").is_none());
        assert_eq!(window.find("mr-edit").disabled(), Some(true));
        assert_eq!(window.find("mr-remove").disabled(), Some(true));
        assert_eq!(window.find("ws-mr-edit").disabled(), Some(true));
        assert_eq!(window.find("ws-mr-remove").disabled(), Some(true));

        window.click("proxy-http-mr-in-scope-only", cx);
    })
    .unwrap();
    cx.run_until_parked();
    let ws = saved(&mut f.commands);
    assert!(ws.proxy_messages.match_replace_in_scope_only);
    acknowledge(&f, ws, cx);

    cx.update_window(f.window, |_, window, cx| {
        window.render_frame(cx);
        window.click("proxy-ws-mr-in-scope-only", cx);
    })
    .unwrap();
    cx.run_until_parked();
    let ws = saved(&mut f.commands);
    assert!(ws.proxy_messages.ws_match_replace_in_scope_only);
    acknowledge(&f, ws, cx);

    // Open HTTP popup editor via Add, submit, verify dialog closes cleanly without stale inline state
    cx.update_window(f.window, |_, window, cx| {
        window.render_frame(cx);
        window.click("mr-side-add", cx);
    })
    .unwrap();
    cx.run_until_parked();
    let mr_dialog = *cx.windows().iter().find(|&&w| w != f.window).unwrap();
    cx.update_window(mr_dialog, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.find("mr-type-select").visible());
        window.click("mr-match-input", cx);
        window.input("User-Agent: old", cx);
        window.click("mr-replace-input", cx);
        window.input("User-Agent: mio", cx);
        window.click("mr-comment-input", cx);
        window.input("swap ua", cx);
        window.click("mr-submit", cx);
    })
    .unwrap();
    cx.run_until_parked();
    let ws = saved(&mut f.commands);
    assert_eq!(ws.match_and_replace_rules.len(), 1);
    assert_eq!(ws.match_and_replace_rules[0].match_pattern, "User-Agent: old");
    assert_eq!(ws.match_and_replace_rules[0].replace_with, "User-Agent: mio");
    assert_eq!(ws.match_and_replace_rules[0].comment, "swap ua");
    acknowledge(&f, ws, cx);
    assert_eq!(cx.windows().len(), 1);

    cx.update_window(f.window, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("mr-target-select").is_none());
        assert!(window.find(("mr-row", 0usize)).visible());
        window.click(("mr-toggle", 0usize), cx);
    })
    .unwrap();
    cx.run_until_parked();
    let ws = saved(&mut f.commands);
    assert!(!ws.match_and_replace_rules[0].enabled);
    acknowledge(&f, ws, cx);

    // Add two WebSocket match-and-replace rules, reorder, toggle, and remove
    cx.update_window(f.window, |_, window, cx| {
        window.render_frame(cx);
        window.click("ws-mr-add", cx);
        window.render_frame(cx);
        assert!(window.find("ws-mr-direction-select").visible());
        window.click("ws-mr-match-input", cx);
        window.input("token=([0-9]+)", cx);
        window.click("ws-mr-replace-input", cx);
        window.input("token=masked", cx);
        window.click("ws-mr-comment-input", cx);
        window.input("mask token", cx);
        window.click("ws-mr-regex-toggle", cx);
        window.click("ws-mr-submit", cx);
    })
    .unwrap();
    cx.run_until_parked();
    let ws = saved(&mut f.commands);
    assert_eq!(ws.match_and_replace_rules.len(), 1);
    let ws_rules = &ws.ws_match_and_replace_rules;
    assert_eq!(ws_rules.len(), 1);
    assert!(ws_rules[0].is_regex);
    assert_eq!(ws_rules[0].comment, "mask token");
    acknowledge(&f, ws, cx);

    cx.update_window(f.window, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("ws-mr-direction-select").is_none());
        window.click("ws-mr-add", cx);
        window.render_frame(cx);
        window.click("ws-mr-match-input", cx);
        window.input("ping", cx);
        window.click("ws-mr-replace-input", cx);
        window.input("pong", cx);
        window.click("ws-mr-submit", cx);
    })
    .unwrap();
    cx.run_until_parked();
    let ws = saved(&mut f.commands);
    assert_eq!(ws.ws_match_and_replace_rules.len(), 2);
    acknowledge(&f, ws, cx);

    cx.update_window(f.window, |_, window, cx| {
        window.render_frame(cx);
        window.click(("ws-mr-row", 1usize), cx);
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(f.window, |_, window, cx| {
        window.render_frame(cx);
        assert_eq!(window.find("ws-mr-up").disabled(), None);
        window.click("ws-mr-up", cx);
    })
    .unwrap();
    cx.run_until_parked();
    let ws = saved(&mut f.commands);
    assert_eq!(ws.ws_match_and_replace_rules[0].match_pattern, "ping");
    acknowledge(&f, ws, cx);

    cx.update_window(f.window, |_, window, cx| {
        window.render_frame(cx);
        window.click(("ws-mr-toggle", 0usize), cx);
    })
    .unwrap();
    cx.run_until_parked();
    let ws = saved(&mut f.commands);
    assert!(!ws.ws_match_and_replace_rules[0].enabled);
    acknowledge(&f, ws, cx);

    cx.update_window(f.window, |_, window, cx| {
        window.render_frame(cx);
        window.click(("ws-mr-row", 0usize), cx);
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(f.window, |_, window, cx| {
        window.render_frame(cx);
        window.click("ws-mr-remove", cx);
    })
    .unwrap();
    cx.run_until_parked();
    let ws = saved(&mut f.commands);
    let ws_rules = &ws.ws_match_and_replace_rules;
    assert_eq!(ws_rules.len(), 1);
    assert_eq!(ws_rules[0].match_pattern, "token=([0-9]+)");
    acknowledge(&f, ws, cx);
}

#[gpui_kit::test]
fn http_match_replace_editor_test_button_uses_workbench_hub_and_handles_errors(
    cx: &mut TestAppContext,
) {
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

    let mut f = fixture(cx, vec![tab("MatchReplace")], 64);
    drain(&mut f.commands);
    f.view.update(cx, |view, _| {
        view.project = Some(rt_project);
        view.request_transforms = core_client.request_transforms;
    });

    cx.update_window(f.window, |_, window, cx| {
        window.click("tool-proxy", cx);
        window.click("proxy-match-replace", cx);
        window.render_frame(cx);
        window.click("mr-side-add", cx);
    })
    .unwrap();
    cx.run_until_parked();

    let mr_dialog = *cx
        .windows()
        .iter()
        .find(|&&w| w != f.window)
        .expect("HTTP match/replace dialog must open");

    let editor_entity = cx
        .update_window(mr_dialog, |root, window, cx| {
            window.render_frame(cx);
            window.click("mr-mode-script", cx);
            window.render_frame(cx);
            root.downcast::<gpui_kit::base::Root>()
                .unwrap()
                .read(cx)
                .view()
                .clone()
                .downcast::<HttpMatchReplaceEditor>()
                .unwrap()
        })
        .unwrap();
    cx.run_until_parked();

    // 1. Standard RequestScript runs asynchronously via background executor and updates test_modified.
    cx.update_window(mr_dialog, |_, window, cx| {
        editor_entity.update(cx, |editor, cx| {
            editor.script.update(cx, |state, cx| {
                state.set_value(
                    r#"request.headers["X-Lab-Preview"] = "ok"; request"#,
                    window,
                    cx,
                );
            });
        });
        window.render_frame(cx);
        window.click("mr-test-btn", cx);
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(mr_dialog, |_, window, cx| {
        window.render_frame(cx);
        let editor = editor_entity.read(cx);
        assert!(!editor.testing);
        assert!(editor.error.is_none(), "unexpected error: {:?}", editor.error);
        let modified = editor.test_modified.read(cx).value();
        assert!(
            modified.contains("X-Lab-Preview: ok"),
            "modified preview missing header: {modified}"
        );
        assert_eq!(window.find("mr-test-btn").disabled(), None);
    })
    .unwrap();

    // 2. RequestScript with pluginTransform uses Workbench's PluginRequestTransformHub (not offline error).
    cx.update_window(mr_dialog, |_, window, cx| {
        editor_entity.update(cx, |editor, cx| {
            editor.script.update(cx, |state, cx| {
                state.set_value(r#"request.pluginTransform("lab.missing", "")"#, window, cx);
            });
        });
        window.render_frame(cx);
        window.click("mr-test-btn", cx);
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(mr_dialog, |_, window, cx| {
        window.render_frame(cx);
        let editor = editor_entity.read(cx);
        assert!(!editor.testing);
        assert!(editor.test_modified.read(cx).value().is_empty());
        let err = editor
            .error
            .as_deref()
            .expect("missing plugin must surface hub error");
        assert!(
            err.contains("未找到已启用的请求变换插件：lab.missing"),
            "expected hub route error instead of offline error, got: {err}"
        );
        assert!(
            !err.contains("无可用插件运行时"),
            "test button must not fall back to offline missing-runtime path: {err}"
        );
        assert!(window.find("mr-error").visible());
    })
    .unwrap();

    // 3. ResponseScript rejects pluginTransform even when Workbench hub is present.
    cx.update_window(mr_dialog, |_, window, cx| {
        editor_entity.update(cx, |editor, cx| {
            editor.rule.item_type = MatchReplaceTarget::ResponseScript;
            editor.restore_test(window, cx);
            editor.script.update(cx, |state, cx| {
                state.set_value(r#"request.pluginTransform("lab.missing", "")"#, window, cx);
            });
        });
        window.render_frame(cx);
        window.click("mr-test-btn", cx);
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(mr_dialog, |_, window, cx| {
        window.render_frame(cx);
        let editor = editor_entity.read(cx);
        assert!(!editor.testing);
        let err = editor
            .error
            .as_deref()
            .expect("response script must reject pluginTransform");
        assert!(
            err.contains("不支持插件请求变换"),
            "unexpected response script error: {err}"
        );
    })
    .unwrap();

    // 4. Without Workbench hub, RequestScript pluginTransform reports missing plugin runtime.
    f.view.update(cx, |view, _| {
        view.request_transforms = None;
    });
    cx.update_window(mr_dialog, |_, window, cx| {
        editor_entity.update(cx, |editor, cx| {
            editor.rule.item_type = MatchReplaceTarget::RequestScript;
            editor.restore_test(window, cx);
            editor.script.update(cx, |state, cx| {
                state.set_value(r#"request.pluginTransform("lab.missing", "")"#, window, cx);
            });
        });
        window.render_frame(cx);
        window.click("mr-test-btn", cx);
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(mr_dialog, |_, window, cx| {
        window.render_frame(cx);
        let editor = editor_entity.read(cx);
        assert!(!editor.testing);
        let err = editor
            .error
            .as_deref()
            .expect("offline hub=None must report missing runtime");
        assert!(
            err.contains("无可用插件运行时"),
            "unexpected offline error: {err}"
        );
    })
    .unwrap();

    // 5. An invalidated Workbench WeakEntity produces a clear error instead of failing silently.
    let invalidated_owner = WeakEntity::new_invalid();
    cx.update_window(mr_dialog, |_, _, cx| {
        let err = HttpMatchReplaceEditor::resolve_test_runtime(&invalidated_owner, rt_project, cx)
            .expect_err("invalidated Workbench must not resolve a test runtime");
        assert_eq!(err, "工作台已关闭；无法测试规则。");
    })
    .unwrap();
    runtime.shutdown().unwrap();
}
