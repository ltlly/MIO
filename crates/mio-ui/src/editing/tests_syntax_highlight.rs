use std::ops::Range;

use gpui_kit::HighlightStyle;
use gpui_kit::base::input::HighlightStyleResolver;
use gpui_kit::test::TestWindowExt;
use gpui_kit::{
    AppContext, Bounds, Point, Render, Styled, TestAppContext, TestSupportExt, Window,
    WindowBounds, WindowOptions, div, px, size,
};

use super::syntax_highlight::{
    HttpSyntaxHighlighter, MAX_HIGHLIGHT_BYTES, TokenKind, tokenize_http,
};
use super::*;

struct NoResolver;
impl HighlightStyleResolver for NoResolver {
    fn style(&self, _: &str) -> Option<HighlightStyle> {
        None
    }
}

fn assert_valid_non_overlapping_runs(
    text: &str,
    query: Range<usize>,
    runs: &[(Range<usize>, HighlightStyle)],
) {
    let mut cursor = query.start;
    for (range, _) in runs {
        assert!(
            range.start < range.end,
            "empty range {range:?} in {query:?}"
        );
        assert_eq!(range.start, cursor, "gap or overlap at {range:?}");
        assert!(text.is_char_boundary(range.start), "bad start {range:?}");
        assert!(text.is_char_boundary(range.end), "bad end {range:?}");
        cursor = range.end;
    }
    assert_eq!(cursor, query.end, "runs did not cover full query {query:?}");
}

#[test]
fn http_request_json_body_and_payload_markers_produce_valid_utf8_runs() {
    let msg = concat!(
        "POST /api/v1/中文?uid=§42§&role=admin#frag HTTP/1.1\r\n",
        "Host: example.com\r\n",
        "Authorization: Bearer secret-§tok§\r\n",
        "Content-Type: application/json; charset=utf-8\r\n",
        "\r\n",
        "{\"姓名\":\"张三\",\"age\":28,\"active\":true,\"extra\":null}\n",
    );
    let tokens = tokenize_http(msg);
    assert!(
        tokens
            .iter()
            .any(|(r, k)| *k == TokenKind::Method && &msg[r.clone()] == "POST")
    );
    assert!(
        tokens
            .iter()
            .any(|(r, k)| *k == TokenKind::HeaderName && &msg[r.clone()] == "uid")
    );
    assert!(
        tokens
            .iter()
            .any(|(r, k)| *k == TokenKind::PayloadMarker && &msg[r.clone()] == "§42§")
    );
    assert!(
        tokens.iter().any(
            |(r, k)| *k == TokenKind::SensitiveHeaderValue && msg[r.clone()].contains("Bearer")
        )
    );
    assert!(
        tokens
            .iter()
            .any(|(r, k)| *k == TokenKind::JsonKey && &msg[r.clone()] == "\"姓名\"")
    );
    assert!(
        tokens
            .iter()
            .any(|(r, k)| *k == TokenKind::JsonString && &msg[r.clone()] == "\"张三\"")
    );
    assert!(
        tokens
            .iter()
            .any(|(r, k)| *k == TokenKind::JsonNumber && &msg[r.clone()] == "28")
    );
    assert!(
        tokens
            .iter()
            .any(|(r, k)| *k == TokenKind::JsonKeyword && &msg[r.clone()] == "true")
    );
    assert_eq!(TokenKind::Method.style(false).color, Some(rgb(0x141414).into()));
    assert_eq!(TokenKind::HeaderName.style(false).color, Some(rgb(0x030075).into()));
    assert_eq!(TokenKind::QueryValue.style(false).color, Some(rgb(0xa31616).into()));
    assert_eq!(TokenKind::JsonKey.style(false).color, Some(rgb(0x030075).into()));
    assert_eq!(TokenKind::JsonString.style(false).color, Some(rgb(0x008000).into()));
    assert_eq!(TokenKind::JsonNumber.style(false).color, Some(rgb(0x0000ff).into()));
    assert_eq!(
        TokenKind::NonPrintableBadge.style(false).color,
        Some(rgb(0x2b2b2b).into())
    );
    assert_eq!(
        TokenKind::NonPrintableBadge.style(false).background_color,
        Some(rgb(0xe1e0e0).into())
    );
    assert_eq!(
        TokenKind::NonPrintableBadge.style(true).color,
        Some(rgb(0xd4d4d4).into())
    );
    assert_eq!(
        TokenKind::NonPrintableBadge.style(true).background_color,
        Some(rgb(0x3c3f41).into())
    );

    let (np_preview, np_badges) = super::codec::format_non_printable_preview_with_badges(
        b"GET / HTTP/1.1\r\nHost: example.com\r\nX-Lit:  \\r   \\n \r\n\r\n",
    );
    let np_tokens = super::syntax_highlight::tokenize_http_with_badges(&np_preview, &np_badges);
    let badge_texts: Vec<&str> = np_tokens
        .iter()
        .filter(|(_, k)| *k == TokenKind::NonPrintableBadge)
        .map(|(r, _)| &np_preview[r.clone()])
        .collect();
    assert_eq!(
        badge_texts,
        vec![
            " \\r ", " \\n ", " \\r ", " \\n ", " \\r ", " \\n ", " \\r ", " \\n "
        ]
    );
    let raw_with_literal_badges =
        "GET / HTTP/1.1\r\nHost: example.com\r\nX-Lit:  \\r   \\n \r\n\r\na=1 \\r   \\n ";
    let raw_tokens = tokenize_http(raw_with_literal_badges);
    assert!(
        raw_tokens
            .iter()
            .all(|(_, k)| *k != TokenKind::NonPrintableBadge),
        "plain Raw mode must never highlight literal \\r or \\n strings as NonPrintableBadge"
    );

    let mut hl = HttpSyntaxHighlighter::default();
    hl.parse_str(msg);
    let light = hl.styles_for_mode(&(0..msg.len()), false);
    let dark = hl.styles_for_mode(&(0..msg.len()), true);
    assert_valid_non_overlapping_runs(msg, 0..msg.len(), &light);
    assert_valid_non_overlapping_runs(msg, 0..msg.len(), &dark);
    assert_ne!(light[0].1.color, dark[0].1.color);
}

#[test]
fn real_ext_pretty_request_and_response_multiline_headers_and_json_highlight_accurately() {
    let raw_req = concat!(
        "POST /api/dispatchService?appkey=10000001&v=6.5&appVersion=1.0.27.801&cv=1 HTTP/1.1\r\n",
        "Host: api.example.test\r\n",
        "Accept: */*\r\n",
        "Content-Length: 333\r\n",
        "Content-Type: application/x-www-form-urlencoded\r\n",
        "Accept-Encoding: gzip, deflate, br\r\n",
        "Connection: keep-alive\r\n\r\n",
        "domain=api.example.test cdn.example.test&appName=com.example.demoapp&netType=UNKNOWN&sign=a%2Bb%2Fc%3D",
    );
    let pretty_req = mio_core::format_pretty_message(raw_req.as_bytes()).unwrap();
    assert!(pretty_req.ends_with("\n\ndomain=api.example.test cdn.example.test&appName=com.example.demoapp&netType=UNKNOWN&sign=a%2Bb%2Fc%3D"));
    let req_tokens = tokenize_http(&pretty_req);
    assert!(
        req_tokens
            .iter()
            .any(|(r, k)| *k == TokenKind::Method && &pretty_req[r.clone()] == "POST")
    );
    assert!(
        req_tokens
            .iter()
            .any(|(r, k)| *k == TokenKind::HeaderName && &pretty_req[r.clone()] == "appkey")
    );
    assert!(
        req_tokens
            .iter()
            .any(|(r, k)| *k == TokenKind::QueryValue && &pretty_req[r.clone()] == "10000001")
    );
    assert!(
        req_tokens
            .iter()
            .any(|(r, k)| *k == TokenKind::HeaderName && &pretty_req[r.clone()] == "Content-Type")
    );
    assert!(
        req_tokens
            .iter()
            .any(|(r, k)| *k == TokenKind::HeaderName && &pretty_req[r.clone()] == "domain")
    );
    assert!(
        req_tokens
            .iter()
            .any(|(r, k)| *k == TokenKind::QueryValue && &pretty_req[r.clone()] == "api.example.test")
    );
    let body_offset = pretty_req.find("\n\ndomain=").unwrap() + 2;
    let space_offset = body_offset + "domain=api.example.test".len();
    assert!(
        req_tokens
            .iter()
            .all(|(r, _)| r.end <= space_offset),
        "unencoded whitespace in form body must stop form-urlencoded highlighting: {:?}",
        req_tokens
            .iter()
            .filter(|(r, _)| r.end > space_offset)
            .map(|(r, k)| (&pretty_req[r.clone()], k))
            .collect::<Vec<_>>()
    );

    let encoded_json_req = concat!(
        "POST /gw/demo.intention.gateway/1.0/ HTTP/1.1\r\n",
        "Host: gateway.example.test\r\n",
        "Content-Type: application/x-www-form-urlencoded; charset=utf-8\r\n\r\n",
        "foo=bar%2B1&data=%7B%22data%22%3A%22%7B%5C%22contextCompress%5C%22%3A%5C%22iOS%7Cno%7Cno%5C%22%7D%22%2C%22intention%22%3A%22%22%7D",
    );
    let ej_tokens = tokenize_http(encoded_json_req);
    let ej_body_offset = encoded_json_req.find("\r\n\r\n").unwrap() + 4;
    let body_tokens: Vec<(&str, TokenKind)> = ej_tokens
        .iter()
        .filter(|(r, _)| r.start >= ej_body_offset)
        .map(|(r, k)| (&encoded_json_req[r.clone()], *k))
        .collect();
    assert_eq!(
        body_tokens,
        vec![
            ("foo", TokenKind::HeaderName),
            ("=", TokenKind::QueryPunct),
            ("bar%2B1", TokenKind::QueryValue),
            ("&", TokenKind::QueryPunct),
            ("data", TokenKind::HeaderName),
            ("=", TokenKind::QueryPunct),
            (
                "%7B%22data%22%3A%22%7B%5C%22contextCompress%5C%22%3A%5C%22iOS%7Cno%7Cno%5C%22%7D%22%2C%22intention%22%3A%22%22%7D",
                TokenKind::QueryValue
            ),
        ]
    );

    let raw_resp = concat!(
        "HTTP/2 200 OK\r\n",
        "Date: Tue, 17 Nov 2026 12:17:54 GMT\r\n",
        "Content-Type: application/json\r\n",
        "Content-Length: 49\r\n",
        "Access-Control-Allow-Methods: GET, POST, PUT, DELETE, OPTIONS, PATCH\r\n",
        "Strict-Transport-Security: max-age=0\r\n\r\n",
        "{\"api\":\"demo.search.upload\",\"data\":{\"count\":2,\"ok\":true},\"ret\":[\"SUCCESS::ok\"],\"v\":\"1.0\"}",
    );
    let pretty_resp = mio_core::format_pretty_message(raw_resp.as_bytes()).unwrap();
    assert!(pretty_resp.contains("\n  \"api\": \"demo.search.upload\",\n"));
    let resp_tokens = tokenize_http(&pretty_resp);
    assert!(
        resp_tokens
            .iter()
            .any(|(r, k)| *k == TokenKind::Status2xx && &pretty_resp[r.clone()] == "200 OK")
    );
    assert!(resp_tokens.iter().any(|(r, k)| {
        *k == TokenKind::HeaderName
            && &pretty_resp[r.clone()] == "Access-Control-Allow-Methods"
    }));
    assert!(
        resp_tokens
            .iter()
            .any(|(r, k)| *k == TokenKind::JsonKey && &pretty_resp[r.clone()] == "\"api\"")
    );
    assert!(
        resp_tokens
            .iter()
            .any(|(r, k)| *k == TokenKind::JsonKey && &pretty_resp[r.clone()] == "\"ret\"")
    );
    assert!(resp_tokens.iter().any(|(r, k)| {
        *k == TokenKind::JsonString && &pretty_resp[r.clone()] == "\"SUCCESS::ok\""
    }));
    assert!(
        resp_tokens
            .iter()
            .any(|(r, k)| *k == TokenKind::JsonNumber && &pretty_resp[r.clone()] == "2")
    );
    assert!(
        resp_tokens
            .iter()
            .any(|(r, k)| *k == TokenKind::JsonKeyword && &pretty_resp[r.clone()] == "true")
    );

    let mut hl = HttpSyntaxHighlighter::default();
    hl.parse_str(&pretty_resp);
    let header_body_boundary = pretty_resp.find("\n\n").unwrap();
    let cross_range = (header_body_boundary - 24)..(header_body_boundary + 48);
    let cross_runs = hl.styles_for_mode(&cross_range, false);
    assert_valid_non_overlapping_runs(&pretty_resp, cross_range, &cross_runs);
    assert!(
        cross_runs
            .iter()
            .any(|(_, s)| s.color == Some(rgb(0x030075).into())),
        "cross-line header/body query must include Pretty JSON key color #030075"
    );

    let base64_json_resp = concat!(
        "HTTP/1.1 200 OK\r\n",
        "Content-Type: application/json; charset=utf-8\r\n\r\n",
        "eyJjb2RlIjowLCJtZXNzYWdlIjoidHJ1ZSIsImNvdW50IjoxMjM0NX0=",
    );
    let b64_body_offset = base64_json_resp.find("\r\n\r\n").unwrap() + 4;
    let b64_tokens = tokenize_http(base64_json_resp);
    assert!(
        b64_tokens.iter().all(|(r, _)| r.end <= b64_body_offset),
        "Base64 body with application/json header must remain plain text without JSON tokens: {b64_tokens:?}"
    );

    for (scalar_body, expected_kind) in [
        ("true", TokenKind::JsonKeyword),
        ("false", TokenKind::JsonKeyword),
        ("null", TokenKind::JsonKeyword),
        ("42", TokenKind::JsonNumber),
        ("\"ok\"", TokenKind::JsonString),
    ] {
        let scalar_resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\r\n{scalar_body}"
        );
        let scalar_tokens = tokenize_http(&scalar_resp);
        assert!(
            scalar_tokens
                .iter()
                .any(|(r, k)| *k == expected_kind && &scalar_resp[r.clone()] == scalar_body),
            "valid JSON scalar {scalar_body} must highlight as {expected_kind:?}: {scalar_tokens:?}"
        );
    }
}

#[test]
fn event_stream_body_highlights_sse_fields_and_embedded_json() {
    let sse_raw = concat!(
        "HTTP/2 200\r\n",
        "content-type: text/event-stream\r\n\r\n",
        "id: 1\n",
        "event: resp\n",
        "data: {\"seq\":1,\"ok\":true}\n\n",
    );
    let tokens = tokenize_http(sse_raw);
    assert!(
        tokens
            .iter()
            .any(|(r, k)| *k == TokenKind::HeaderName && &sse_raw[r.clone()] == "event")
    );
    assert!(
        tokens
            .iter()
            .any(|(r, k)| *k == TokenKind::HeaderName && &sse_raw[r.clone()] == "data")
    );
    assert!(
        tokens
            .iter()
            .any(|(r, k)| *k == TokenKind::JsonKey && &sse_raw[r.clone()] == "\"seq\"")
    );
    assert!(
        tokens
            .iter()
            .any(|(r, k)| *k == TokenKind::JsonKeyword && &sse_raw[r.clone()] == "true")
    );
}
#[test]
fn http_response_html_form_and_cap_respect_char_boundaries() {
    let html_resp = concat!(
        "HTTP/2 404 Not Found\r\n",
        "Set-Cookie: sid=abc123; HttpOnly\r\n",
        "Content-Type: text/html\r\n",
        "\r\n",
        "<!-- 注释 --><div class=\"warn\" data-msg='错误'>未找到</div>",
    );
    let tokens = tokenize_http(html_resp);
    assert!(
        tokens
            .iter()
            .any(|(r, k)| *k == TokenKind::Status4xx && html_resp[r.clone()].starts_with("404"))
    );
    assert!(
        tokens
            .iter()
            .any(|(r, k)| *k == TokenKind::XmlTag && &html_resp[r.clone()] == "div")
    );
    assert!(
        tokens
            .iter()
            .any(|(r, k)| *k == TokenKind::XmlAttrName && &html_resp[r.clone()] == "class")
    );
    assert!(
        tokens
            .iter()
            .any(|(r, k)| *k == TokenKind::XmlString && &html_resp[r.clone()] == "\"warn\"")
    );

    let mut hl = HttpSyntaxHighlighter::default();
    hl.parse_str(html_resp);
    let sub = 11..html_resp.len() - 6;
    let runs = hl.styles_for_mode(&sub, false);
    assert_valid_non_overlapping_runs(html_resp, sub, &runs);

    // Multi-byte UTF-8 straddling MAX_HIGHLIGHT_BYTES must never split a character.
    let mut huge = String::from("GET / HTTP/1.1\r\n\r\n");
    while huge.len() < MAX_HIGHLIGHT_BYTES - 1 {
        huge.push('a');
    }
    huge.push_str("中文尾部内容");
    assert!(huge.len() > MAX_HIGHLIGHT_BYTES);
    hl.parse_str(&huge);
    let capped = hl.styles_for_mode(&(0..huge.len()), true);
    assert_valid_non_overlapping_runs(&huge, 0..huge.len(), &capped);
    let _ = gpui_kit::base::input::InputHighlighter::styles(&hl, &(0..huge.len()), &NoResolver);
}

struct SelectionProbe(MessageEditor);

impl Render for SelectionProbe {
    fn render(
        &mut self,
        _: &mut Window,
        _: &mut gpui_kit::Context<Self>,
    ) -> impl gpui_kit::IntoElement {
        div().size_full()
    }
}

#[gpui_kit::test]
fn selection_seq_and_selected_bytes_track_raw_pretty_and_hex(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let (window, probe) = cx.update(|cx| {
        gpui_kit::open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds {
                    origin: Point::default(),
                    size: size(px(640.), px(480.)),
                })),
                ..Default::default()
            },
            cx,
            |window, cx| cx.new(|cx| SelectionProbe(MessageEditor::new(window, cx))),
        )
        .unwrap()
    });
    cx.update_window(window, |_, window, cx| {
        probe.update(cx, |probe, cx| {
            assert_eq!(probe.0.raw.read(cx).language_name().as_ref(), "http");
            assert_eq!(probe.0.raw.read(cx).language_name().as_ref(), "http");
            assert_eq!(probe.0.hex.read(cx).language_name().as_ref(), "plaintext");
            assert_eq!(probe.0.selection_seq(), 0);
            assert!(probe.0.selected_bytes(cx).is_none());
            probe
                .0
                .load(b"POST / HTTP/1.1\r\n\r\n{\"a\":1}", window, cx);
            probe
                .0
                .raw
                .update(cx, |s, cx| s.set_selected_range(0..4, cx));
        });
    })
    .unwrap();
    cx.run_until_parked();
    let seq1 = cx.read(|cx| {
        let editor = &probe.read(cx).0;
        assert_eq!(editor.selected_bytes(cx), Some((b"POST".to_vec(), true)));
        editor.selection_seq()
    });
    assert!(seq1 > 0);

    cx.update_window(window, |_, window, cx| {
        probe.update(cx, |probe, cx| {
            probe.0.switch(MessageView::Hex, window, cx).unwrap();
            probe
                .0
                .hex
                .update(cx, |s, cx| s.set_selected_range(0..5, cx));
        });
    })
    .unwrap();
    cx.run_until_parked();
    cx.read(|cx| {
        let editor = &probe.read(cx).0;
        assert!(editor.selection_seq() > seq1);
        assert_eq!(editor.selected_bytes(cx), Some((b"PO".to_vec(), false)));
    });
}

struct LayoutProbe(MessageEditor);

impl Render for LayoutProbe {
    fn render(
        &mut self,
        _: &mut Window,
        _: &mut gpui_kit::Context<Self>,
    ) -> impl gpui_kit::IntoElement {
        div()
            .id("editor-pane")
            .test_support()
            .size_full()
            .child(message_editor(&self.0).size_full())
    }
}

#[gpui_kit::test]
fn message_editor_gutter_and_line_height_match_ext_and_scale_with_settings(
    cx: &mut TestAppContext,
) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });
    let (window, probe) = cx.update(|cx| {
        gpui_kit::open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds {
                    origin: Point::default(),
                    size: size(px(450.), px(497.)),
                })),
                ..Default::default()
            },
            cx,
            |window, cx| {
                cx.new(|cx| {
                    let mut editor = MessageEditor::new(window, cx);
                    editor.load(b"GET / HTTP/1.1\r\nHost: example.com\r\n\r\n", window, cx);
                    editor.state().update(cx, |state, cx| state.set_selected_range(0..0, cx));
                    LayoutProbe(editor)
                })
            },
        )
        .unwrap()
    });
    let mut vcx = gpui_kit::VisualTestContext::from_window(window, cx);
    let pane_bounds = vcx.update(|window, cx| {
        window.render_frame(cx);
        window.find("editor-pane").bounds()
    });
    vcx.read(|cx| {
        let state = probe.read(cx).0.state().read(cx);
        let input_bounds = state.input_bounds();
        assert_eq!(input_bounds.origin, gpui_kit::point(pane_bounds.origin.x, pane_bounds.origin.y + px(2.)));
        assert_eq!(input_bounds.size, size(pane_bounds.size.width, pane_bounds.size.height - px(2.)));
        assert_eq!(state.line_number_width(), Some(px(23.)));
        let line_height = state.line_height().expect("editor must lay out");
        assert!((line_height.as_f32() - 17.5).abs() < 0.01, "{line_height:?}");
        let caret = state
            .prepaint_caret_geometry()
            .expect("caret geometry must be stashed");
        assert_eq!(caret.cursor_bounds().left(), pane_bounds.left() + px(29.));
        assert_eq!(
            caret.cursor_bounds().top() - input_bounds.top(),
            (line_height - caret.cursor_bounds().size.height) / 2.,
        );
    });

    vcx.update(|window, cx| {
        let many_lines = "X-Header: v\r\n".repeat(120);
        probe.update(cx, |probe, cx| {
            probe.0.load(many_lines.as_bytes(), window, cx);
        });
        window.draw(cx).clear(cx);
    });
    vcx.read(|cx| {
        let state = probe.read(cx).0.state().read(cx);
        let width_3_digits = state.line_number_width().expect("gutter width");
        assert!(
            width_3_digits > px(23.),
            "3-digit gutter must grow beyond 23px: {width_3_digits:?}"
        );
    });

    vcx.update(|window, cx| {
        let display = mio_core::UserDisplaySettings {
            scale_factor_percent: 125,
            ..Default::default()
        };
        let editor_settings = mio_core::UserMessageEditorSettings {
            font_size_px: 16,
            ..Default::default()
        };
        crate::theme::apply_user_display(&display, &editor_settings, cx);
        probe.update(cx, |probe, cx| {
            probe.0.load(b"GET / HTTP/1.1\r\n", window, cx);
        });
        window.draw(cx).clear(cx);
    });
    vcx.read(|cx| {
        let state = probe.read(cx).0.state().read(cx);
        let scaled_line_height = state.line_height().expect("scaled line height");
        let expected = 20.0 * crate::theme::EDITOR_LINE_HEIGHT;
        assert!(
            (scaled_line_height.as_f32() - expected).abs() < 0.05,
            "expected {expected}, got {scaled_line_height:?}"
        );
        assert!(
            state.line_number_width().expect("scaled gutter width") > px(23.),
            "larger font and scale must widen the gutter"
        );
    });
    vcx.update(|_, cx| crate::theme::init(cx));
}

#[gpui_kit::test]
fn http_request_start_line_wraps_at_query_ampersand_in_ext_viewport_and_updates_on_edits(
    cx: &mut TestAppContext,
) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });
    let raw_req = concat!(
        "POST /api/dispatchService?appkey=10000001&v=6.5&appVersion=1.0.27.801&cv=1 HTTP/1.1\r\n",
        "Host: api.example.test\r\n",
        "Accept: */*\r\n",
        "Content-Length: 339\r\n",
        "Content-Type: application/x-www-form-urlencoded\r\n",
        "Accept-Encoding: gzip, deflate, br\r\n",
        "Connection: keep-alive\r\n\r\n",
        "domain=api.example.test cdn.example.test&appName=com.example.demoapp&netType=UNKNOWN",
    );
    let (window, probe) = cx.update(|cx| {
        gpui_kit::open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds {
                    origin: Point::default(),
                    size: size(px(450.), px(497.)),
                })),
                ..Default::default()
            },
            cx,
            |window, cx| {
                cx.new(|cx| {
                    let mut editor = MessageEditor::new(window, cx);
                    editor.load(raw_req.as_bytes(), window, cx);
                    LayoutProbe(editor)
                })
            },
        )
        .unwrap()
    });
    let mut vcx = gpui_kit::VisualTestContext::from_window(window, cx);
    vcx.update(|window, cx| window.draw(cx).clear(cx));

    let expected_first_visual = "POST /api/dispatchService?appkey=10000001&v=6.5&";
    let expected_second_visual_start = expected_first_visual.len();
    vcx.read(|cx| {
        let state = probe.read(cx).0.state().read(cx);
        let line_height = state.line_height().expect("line height");
        let before_break = state
            .range_to_bounds(&(expected_second_visual_start - 1..expected_second_visual_start))
            .expect("ampersand at end of first visual row must be laid out");
        let after_break = state
            .range_to_bounds(&(expected_second_visual_start..expected_second_visual_start + 1))
            .expect("appVersion at start of second visual row must be laid out");
        let first_row_start = state
            .range_to_bounds(&(0..1))
            .expect("POST at start of first visual row must be laid out");
        assert_eq!(first_row_start.origin.x, px(29.));
        assert!(
            (after_break.origin.x - first_row_start.origin.x).abs() < px(0.5),
            "continuation row must start at the same left edge as row 1 without hanging indent: row1={first_row_start:?}, row2={after_break:?}"
        );
        assert!(
            (after_break.origin.y - before_break.origin.y - line_height).abs() < px(0.5),
            "request start line must wrap right after '&v=6.5&' onto visual row 2: before={before_break:?}, after={after_break:?}"
        );
        let host_offset = state.value().find("Host: api.example.test").unwrap();
        let host_bounds = state
            .range_to_bounds(&(host_offset..host_offset + 4))
            .expect("Host header on buffer line 2 must sit on visual row 3");
        assert!(
            (host_bounds.origin.y - before_break.origin.y - line_height * 2.).abs() < px(0.5),
            "request start line must occupy exactly 2 visual rows before Host header: host={host_bounds:?}, row1={before_break:?}"
        );
    });

    vcx.update(|window, cx| {
        probe.update(cx, |probe, cx| {
            probe.0.toggle_non_printable(window, cx).unwrap();
            probe.0.toggle_hide_headers(window, cx).unwrap();
        });
        window.draw(cx).clear(cx);
    });
    vcx.read(|cx| {
        let state = probe.read(cx).0.state().read(cx);
        let line_height = state.line_height().expect("line height");
        let before_break = state
            .range_to_bounds(&(expected_second_visual_start - 1..expected_second_visual_start))
            .expect("ampersand in non-printable + hide-headers preview");
        let after_break = state
            .range_to_bounds(&(expected_second_visual_start..expected_second_visual_start + 1))
            .expect("appVersion in non-printable + hide-headers preview");
        assert!(
            (after_break.origin.y - before_break.origin.y - line_height).abs() < px(0.5),
            "non-printable + hide-headers preview must wrap at the same '&v=6.5&' boundary"
        );
    });

    vcx.update(|window, cx| {
        probe.update(cx, |probe, cx| {
            probe.0.toggle_hide_headers(window, cx).unwrap();
            probe.0.toggle_non_printable(window, cx).unwrap();
            probe.0.switch(MessageView::Raw, window, cx).unwrap();
            probe.0.raw.update(cx, |state, cx| {
                state.set_highlighter("plaintext", cx);
            });
        });
        window.draw(cx).clear(cx);
    });
    vcx.read(|cx| {
        let state = probe.read(cx).0.state().read(cx);
        let line_height = state.line_height().expect("line height");
        let q_end = "POST /api/dispatchService?".len();
        let q_bounds = state.range_to_bounds(&(q_end - 1..q_end)).unwrap();
        let after_q_bounds = state.range_to_bounds(&(q_end..q_end + 1)).unwrap();
        assert!(
            (after_q_bounds.origin.y - q_bounds.origin.y - line_height).abs() < px(0.5),
            "switching language to plaintext must clear HTTP extra wrap boundaries and revert to standard '?' break"
        );
    });

    vcx.update(|window, cx| {
        let indented_long = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\r\n{{\n    \"token\": \"{}\"\n}}",
            "eyJ0eXAiOiJKV1QiLCJhbGciOiJIUzI1NiJ9.".repeat(3)
        );
        probe.update(cx, |probe, cx| {
            probe.0.raw.update(cx, |state, cx| {
                state.set_highlighter_factory(syntax_highlight::http_highlighter_factory(), cx);
                state.set_scroll_beyond_last_line(Some(0), window, cx);
            });
            probe.0.load(indented_long.as_bytes(), window, cx);
        });
        let paint = window.draw(cx);
        let scale = window.scale_factor();
        let state = probe.read(cx).0.state().read(cx);
        let input_bounds = state.input_bounds();
        let gutter_width = state.line_number_width().unwrap();
        let line_height = state.line_height().unwrap();
        let text = state.value();
        let token_line_start = text.find("  \"token\":").unwrap();
        let line_start_bounds = state
            .range_to_bounds(&(token_line_start..token_line_start + 1))
            .unwrap();
        let token_line_end = token_line_start + text[token_line_start..].find('\n').unwrap();
        let (continuation_ix, continuation_first_bounds) = (token_line_start + 1..token_line_end)
            .find_map(|ix| {
                let b = state.range_to_bounds(&(ix..ix + 1))?;
                (b.origin.y > line_start_bounds.origin.y + px(1.)).then_some((ix, b))
            })
            .expect("indented JSON line must soft-wrap onto a continuation row");
        assert!(
            (continuation_first_bounds.origin.x - line_start_bounds.origin.x).abs() < px(0.5),
            "WrappingIndent::None must align continuation row with column 0 instead of hanging indent: start={line_start_bounds:?}, cont={continuation_first_bounds:?}"
        );
        let active_bg: gpui_kit::Background = rgb(0xf0f0f0).into();
        let track_bg: gpui_kit::Background = rgb(0xf7f7f7).into();
        let thumb_bg: gpui_kit::Background = rgb(0xc8c8c8).into();
        let border_bg: gpui_kit::Background = rgb(0xdfdfdf).into();
        let quads: Vec<_> = window
            .painted_quads()
            .into_iter()
            .map(|q| (q.bounds.map(|v| px(v.0 / scale)), q.background))
            .collect();
        assert!(
            quads.iter().all(|(b, bg)| {
                *bg != active_bg
                    || ((b.origin.x - (input_bounds.origin.x + gutter_width + px(2.))).abs() < px(0.5)
                        && (b.size.height - line_height).abs() < px(0.5))
            }),
            "active line background must start at x=25pt (gutter+2pt) and cover only the first visual row height"
        );
        assert!(
            quads.iter().any(|(b, bg)| {
                *bg == border_bg
                    && (b.origin.x - px(22.)).abs() < px(0.5)
                    && (b.size.width - px(1.)).abs() < px(0.5)
            }),
            "gutter right border must sit at x=22..23pt"
        );
        assert!(
            quads.iter().any(|(b, bg)| {
                *bg == track_bg
                    && (b.size.width - px(10.)).abs() < px(0.5)
                    && (b.right() - input_bounds.right()).abs() < px(0.5)
            }),
            "10px vertical scrollbar track must stay visible even when short content does not overflow"
        );
        assert!(
            !quads.iter().any(|(b, bg)| {
                *bg == thumb_bg && (b.size.width - px(6.)).abs() < px(0.5)
            }),
            "short non-overflowing message must not paint a fake scrollbar thumb"
        );
        paint.clear(cx);

        probe.update(cx, |probe, cx| {
            probe
                .0
                .state()
                .update(cx, |state, cx| {
                    state.set_selected_range(continuation_ix..continuation_ix, cx);
                });
        });
        let paint = window.draw(cx);
        let quads: Vec<_> = window
            .painted_quads()
            .into_iter()
            .map(|q| (q.bounds.map(|v| px(v.0 / scale)), q.background))
            .collect();
        let active_quad = quads
            .iter()
            .find_map(|(b, bg)| (*bg == active_bg).then_some(*b))
            .expect("active line quad must be painted on wrapped continuation row");
        assert!(
            (active_quad.origin.y - continuation_first_bounds.origin.y).abs() < px(0.5)
                && (active_quad.size.height - line_height).abs() < px(0.5),
            "moving caret onto wrapped continuation row must move active-line highlight to that visual row: active={active_quad:?}, cont={continuation_first_bounds:?}"
        );
        paint.clear(cx);

        let long_msg = format!(
            "HTTP/1.1 200 OK\r\n{}",
            (0..60)
                .map(|i| format!("X-Header-{i}: value-{i}\r\n"))
                .collect::<String>()
        );
        probe.update(cx, |probe, cx| {
            probe.0.load(long_msg.as_bytes(), window, cx);
        });
        let paint = window.draw(cx);
        let quads: Vec<_> = window
            .painted_quads()
            .into_iter()
            .map(|q| (q.bounds.map(|v| px(v.0 / scale)), q.background))
            .collect();
        assert!(
            quads.iter().any(|(b, bg)| {
                *bg == thumb_bg
                    && (b.size.width - px(6.)).abs() < px(0.5)
                    && (b.right() - (input_bounds.right() - px(2.))).abs() < px(1.)
            }),
            "overflowing message must paint a 6px scrollbar thumb inside the 10px track"
        );
        paint.clear(cx);

        probe.update(cx, |probe, cx| {
            probe.0.state().update(cx, |state, cx| {
                state.set_scroll_offset(gpui_kit::point(px(0.), px(-10_000.)), cx);
            });
        });
        window.draw(cx).clear(cx);
        window.draw(cx).clear(cx);
        let max_scroll_y = probe.read(cx).0.state().read(cx).scroll_offset().y;
        let total_visual_rows = probe.read(cx).0.state().read(cx).display_map().wrap_row_count();
        let expected_max_scroll_y =
            -(total_visual_rows as f32 * line_height.as_f32() - input_bounds.size.height.as_f32());
        assert!(
            (max_scroll_y.as_f32() - expected_max_scroll_y).abs() < 1.0,
            "scroll_beyond_last_line(Some(0)) must clamp max vertical scroll to exact content-viewport difference: got={max_scroll_y:?}, expected={expected_max_scroll_y}"
        );
    });
}

#[test]
fn syntax_highlighter_large_256kib_http_json_under_latency_budget() {
    let mut doc = String::from(
        "POST /api/v2/batch?dry_run=false&limit=500 HTTP/1.1\r\nHost: api.example.com\r\nAuthorization: Bearer secret-token\r\nContent-Type: application/json\r\n\r\n{\"items\":[",
    );
    while doc.len() < 260 * 1024 {
        doc.push_str(
            "{\"id\":12345,\"name\":\"item\",\"active\":true,\"tags\":[\"alpha\",\"beta\"]},",
        );
    }
    doc.push_str("]}");
    let t0 = std::time::Instant::now();
    let mut hl = HttpSyntaxHighlighter::default();
    hl.parse_str(&doc);
    let spans = hl.styles_for_mode(&(0..8192), true);
    let elapsed = t0.elapsed();
    assert!(!spans.is_empty());
    assert!(
        elapsed < std::time::Duration::from_millis(250),
        "256 KiB HTTP+JSON highlight took {elapsed:?}"
    );

    let (np_doc, np_badges) = super::codec::format_non_printable_preview_with_badges(doc.as_bytes());
    let mut np_hl = HttpSyntaxHighlighter::with_badges(np_badges);
    np_hl.parse_str(&np_doc);
    let np_runs = np_hl.styles_for_mode(&(0..np_doc.len()), false);
    assert_valid_non_overlapping_runs(&np_doc, 0..np_doc.len(), &np_runs);
}

#[test]
fn streaming_json_highlighter_highlights_truncated_and_oversized_pretty_json() {
    let truncated_http = concat!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json;charset=UTF-8\r\n\r\n",
        "{\n  \"api\": \"demo.endpoint\",\n  \"items\": [\n    {\n      \"id\": 42,\n      \"ok\": true,\n      \"tail\": \"unterminated"
    );
    let mut trunc_hl = HttpSyntaxHighlighter::default();
    trunc_hl.parse_str(truncated_http);
    let trunc_tokens = tokenize_http(truncated_http);
    assert!(trunc_tokens.iter().any(|(r, k)| *k == TokenKind::JsonKey && &truncated_http[r.clone()] == "\"api\""));
    assert!(trunc_tokens.iter().any(|(r, k)| *k == TokenKind::JsonString && &truncated_http[r.clone()] == "\"demo.endpoint\""));
    assert!(trunc_tokens.iter().any(|(r, k)| *k == TokenKind::JsonNumber && &truncated_http[r.clone()] == "42"));
    assert!(trunc_tokens.iter().any(|(r, k)| *k == TokenKind::JsonKeyword && &truncated_http[r.clone()] == "true"));
    let trunc_runs = trunc_hl.styles_for_mode(&(0..truncated_http.len()), false);
    assert_valid_non_overlapping_runs(truncated_http, 0..truncated_http.len(), &trunc_runs);

    let mut oversized = String::from(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json;charset=UTF-8\r\n\r\n{\n  \"items\": [\n",
    );
    while oversized.len() < MAX_HIGHLIGHT_BYTES + 4096 {
        oversized.push_str("    {\"id\": 123, \"name\": \"entry\", \"active\": false},\n");
    }
    oversized.push_str("    {\"id\": 999, \"name\": \"last\"}\n  ]\n}");
    assert!(oversized.len() > MAX_HIGHLIGHT_BYTES);
    let mut big_hl = HttpSyntaxHighlighter::default();
    big_hl.parse_str(&oversized);
    let body_start = oversized.find("\r\n\r\n").unwrap() + 4;
    let body_runs = big_hl.styles_for_mode(&(body_start..body_start + 512), false);
    assert!(
        body_runs.iter().any(|(_, s)| s.color == TokenKind::JsonKey.style(false).color),
        "oversized pretty JSON exceeding MAX_HIGHLIGHT_BYTES must still highlight JSON keys within capped prefix"
    );
    assert!(
        body_runs.iter().any(|(_, s)| s.color == TokenKind::JsonNumber.style(false).color),
        "oversized pretty JSON exceeding MAX_HIGHLIGHT_BYTES must still highlight JSON numbers within capped prefix"
    );
    assert_valid_non_overlapping_runs(&oversized, 0..MAX_HIGHLIGHT_BYTES.min(oversized.len()), &big_hl.styles_for_mode(&(0..MAX_HIGHLIGHT_BYTES), false));

    // Lazy tail highlighting: viewport beyond MAX_HIGHLIGHT_BYTES still highlights JSON keys & numbers.
    let tail_start = MAX_HIGHLIGHT_BYTES + 128;
    let tail_end = oversized.len();
    let tail_runs = big_hl.styles_for_mode(&(tail_start..tail_end), false);
    assert!(
        tail_runs.iter().any(|(_, s)| s.color == TokenKind::JsonKey.style(false).color),
        "tail viewport beyond MAX_HIGHLIGHT_BYTES must still highlight JSON keys lazily"
    );
    assert!(
        tail_runs.iter().any(|(_, s)| s.color == TokenKind::JsonNumber.style(false).color),
        "tail viewport beyond MAX_HIGHLIGHT_BYTES must still highlight JSON numbers lazily"
    );
    assert_valid_non_overlapping_runs(&oversized, tail_start..tail_end, &tail_runs);
}

#[test]
fn mega_single_line_json_beyond_256kib_still_highlights_validly() {
    let mut single_line = String::from(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\r\n{\"rows\":[",
    );
    while single_line.len() < 320 * 1024 {
        single_line.push_str("{\"id\":7,\"name\":\"row\"},");
    }
    single_line.push_str("{\"id\":8,\"name\":\"tail\"}]}");
    let mut hl = HttpSyntaxHighlighter::default();
    hl.parse_str(&single_line);
    let body_line_start = single_line.find("{\"rows\"").unwrap();
    let query = body_line_start..single_line.len().min(body_line_start + 256 * 1024);
    let runs = hl.styles_for_mode(&query, false);
    assert!(
        runs.iter().any(|(_, s)| s.color == TokenKind::JsonKey.style(false).color),
        "single-line JSON exceeding 256 KiB must still receive JSON highlighting"
    );
    assert_valid_non_overlapping_runs(&single_line, query, &runs);
}

#[gpui_kit::test]
fn hex_grid_fills_pane_and_renders_multiple_rows_and_ascii_columns(cx: &mut TestAppContext) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });
    let mut payload = b"HTTP/1.1 200 OK\r\nDate: Fri, 20 Nov 2026 00:00:00 GMT\r\n\r\n".to_vec();
    payload.resize(169_509, b'A');
    let (window, probe) = cx.update(|cx| {
        gpui_kit::open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds {
                    origin: Point::default(),
                    size: size(px(620.), px(500.)),
                })),
                ..Default::default()
            },
            cx,
            |window, cx| {
                cx.new(|cx| {
                    let mut editor = MessageEditor::new(window, cx);
                    editor.load(&payload, window, cx);
                    editor.switch(MessageView::Hex, window, cx).unwrap();
                    LayoutProbe(editor)
                })
            },
        )
        .unwrap()
    });
    cx.run_until_parked();
    let hex_id = cx.read(|cx| probe.read(cx).0.hex.entity_id());
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        let pane_bounds = window.find("editor-pane").bounds();
        let grid_bounds = window.find(("hex-grid-view", hex_id)).bounds();
        assert!(
            grid_bounds.size.height > px(400.),
            "HexGridView must fill the editor pane instead of collapsing: pane={pane_bounds:?}, grid={grid_bounds:?}"
        );
        for row_ix in 0..=10usize {
            assert!(
                window.find(("hex-grid-row", row_ix)).visible(),
                "expected hex grid row {row_ix} to be laid out visibly"
            );
        }
        assert!(window.find(("hex-row-offset", 0usize)).visible());
        assert!(window.find(("hex-byte-cell", 0usize)).visible());
        assert!(window.find(("hex-ascii-cell", 0usize)).visible());
        let last_ascii = window.find(("hex-ascii-cell", 15usize)).bounds();
        assert!(
            last_ascii.right() <= pane_bounds.right(),
            "ASCII (0..F) column must fit inside the pane: last_ascii={last_ascii:?}, pane={pane_bounds:?}"
        );
    })
    .unwrap();
}

#[test]
fn html_doctype_and_unicode_tags_past_eager_cap_highlight_without_panic() {
    let dark = false;
    let mut raw = String::from("HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\n\r\n");
    while raw.len() < super::syntax_highlight::MAX_HIGHLIGHT_BYTES + 16_384 {
        raw.push_str("<div class=\"n\">中文字段内容</div>\n");
    }
    let tail_start = raw.len();
    raw.push_str("<!DOCTYPE html><中文标签><!dOcTyPe><div id=\"tail\">完成</div>");
    let tail_end = raw.len();
    let mut hl = HttpSyntaxHighlighter::default();
    hl.parse_str(&raw);
    let runs = hl.styles_for_mode(&(tail_start..tail_end), dark);
    assert!(
        !runs.is_empty(),
        "tail HTML runs past eager cap must render without panicking on UTF-8 boundaries"
    );
    assert_valid_non_overlapping_runs(&raw, tail_start..tail_end, &runs);
}

#[test]
fn oversized_single_line_json_long_string_crossing_eager_cap_highlights_tail_tokens() {
    // Case 1: Single-line >4MiB JSON whose string value spans across MAX_HIGHLIGHT_BYTES
    // with >8KiB of plain 'a' on both sides (zero newlines/commas/braces in 2KiB lookback).
    let header = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\r\n{\"blob\":\"";
    let mut raw = String::with_capacity(MAX_HIGHLIGHT_BYTES + 32 * 1024);
    raw.push_str(header);
    while raw.len() < MAX_HIGHLIGHT_BYTES + 8192 {
        raw.push('a');
    }
    let tail_json = "\",\"next\":123,\"ok\":true}";
    raw.push_str(tail_json);

    let mut hl = HttpSyntaxHighlighter::default();
    hl.parse_str(&raw);

    let query_start = MAX_HIGHLIGHT_BYTES + 4096;
    let query_end = raw.len();
    let runs = hl.styles_for_mode(&(query_start..query_end), false);
    assert_valid_non_overlapping_runs(&raw, query_start..query_end, &runs);

    let find_slice_color = |needle: &str, expected: TokenKind| {
        let offset = raw[query_start..].find(needle).unwrap() + query_start;
        let span = offset..offset + needle.len();
        assert!(
            runs.iter().any(|(r, style)| r.start <= span.start
                && r.end >= span.end
                && style.color == expected.style(false).color),
            "expected {needle:?} ({span:?}) to have color for {expected:?}, runs={:?}",
            runs.iter()
                .map(|(r, s)| (r.clone(), &raw[r.clone()], s.color))
                .collect::<Vec<_>>()
        );
    };

    find_slice_color("aaaa", TokenKind::JsonString);
    find_slice_color("\"next\"", TokenKind::JsonKey);
    find_slice_color("123", TokenKind::JsonNumber);
    find_slice_color("\"ok\"", TokenKind::JsonKey);
    find_slice_color("true", TokenKind::JsonKeyword);

    // Case 2: Escaped quote `\"` straddling exact MAX_HIGHLIGHT_BYTES boundary (`\` before cap, `"` at cap).
    let mut esc_raw = String::with_capacity(MAX_HIGHLIGHT_BYTES + 32 * 1024);
    esc_raw.push_str(header);
    while esc_raw.len() < MAX_HIGHLIGHT_BYTES - 1 {
        esc_raw.push('x');
    }
    esc_raw.push('\\');
    assert_eq!(esc_raw.len(), MAX_HIGHLIGHT_BYTES);
    esc_raw.push('"');
    for _ in 0..8192 {
        esc_raw.push('y');
    }
    esc_raw.push_str("\",\"after_escape\":456,\"flag\":false}");

    let mut esc_hl = HttpSyntaxHighlighter::default();
    esc_hl.parse_str(&esc_raw);
    let esc_start = MAX_HIGHLIGHT_BYTES + 4096;
    let esc_end = esc_raw.len();
    let esc_runs = esc_hl.styles_for_mode(&(esc_start..esc_end), false);
    assert_valid_non_overlapping_runs(&esc_raw, esc_start..esc_end, &esc_runs);

    let assert_esc_token = |needle: &str, expected: TokenKind| {
        let offset = esc_raw[esc_start..].find(needle).unwrap() + esc_start;
        let span = offset..offset + needle.len();
        assert!(
            esc_runs.iter().any(|(r, style)| r.start <= span.start
                && r.end >= span.end
                && style.color == expected.style(false).color),
            "escaped boundary failed for {needle:?} as {expected:?}"
        );
    };
    assert_esc_token("yyyy", TokenKind::JsonString);
    assert_esc_token("\"after_escape\"", TokenKind::JsonKey);
    assert_esc_token("456", TokenKind::JsonNumber);
    assert_esc_token("\"flag\"", TokenKind::JsonKey);
    assert_esc_token("false", TokenKind::JsonKeyword);
}

#[test]
fn oversized_json_payload_markers_keep_global_pairing_across_lazy_window() {
    let header = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\r\n{\"blob\":\"";
    let mut raw = String::with_capacity(MAX_HIGHLIGHT_BYTES + 32 * 1024);
    raw.push_str(header);
    while raw.len() < MAX_HIGHLIGHT_BYTES - 4 {
        raw.push('a');
    }
    raw.push_str("§cross§");
    assert!(raw.len() > MAX_HIGHLIGHT_BYTES);
    for _ in 0..8192 {
        raw.push('b');
    }
    let marker1_start = raw.len();
    raw.push_str("§one§ ordinary §two§");
    raw.push_str("\",\"next\":123}");

    let mut hl = HttpSyntaxHighlighter::default();
    hl.parse_str(&raw);

    let payload_color = TokenKind::PayloadMarker.style(false).color;
    let json_str_color = TokenKind::JsonString.style(false).color;
    let json_key_color = TokenKind::JsonKey.style(false).color;
    let json_num_color = TokenKind::JsonNumber.style(false).color;

    // Straddling `§cross§` marker across MAX_HIGHLIGHT_BYTES is highlighted as PayloadMarker on BOTH sides!
    let cross_eager = hl.styles_for_mode(&(MAX_HIGHLIGHT_BYTES - 4..MAX_HIGHLIGHT_BYTES), false);
    assert!(cross_eager.iter().all(|(_, s)| s.color == payload_color));
    let cross_tail = hl.styles_for_mode(&(MAX_HIGHLIGHT_BYTES..MAX_HIGHLIGHT_BYTES + 5), false);
    assert!(cross_tail.iter().all(|(_, s)| s.color == payload_color));

    // Start query strictly inside `one` (past the opening `§` of `§one§`):
    // `ne§` MUST be PayloadMarker, `ordinary` MUST be JsonString (NOT PayloadMarker), `§two§` MUST be PayloadMarker!
    let query_start = marker1_start + "§o".len();
    let query_end = raw.len();
    let runs = hl.styles_for_mode(&(query_start..query_end), false);
    assert_valid_non_overlapping_runs(&raw, query_start..query_end, &runs);

    let assert_color = |needle: &str, expected_color| {
        let offset = raw[query_start..].find(needle).unwrap() + query_start;
        let span = offset..offset + needle.len();
        assert!(
            runs.iter().any(|(r, style)| r.start <= span.start
                && r.end >= span.end
                && style.color == expected_color),
            "expected {needle:?} ({span:?}) to have color {expected_color:?}, got {:?}",
            runs.iter()
                .map(|(r, s)| (r.clone(), &raw[r.clone()], s.color))
                .collect::<Vec<_>>()
        );
    };

    assert_color("ne§", payload_color);
    assert_color("ordinary", json_str_color);
    assert_color("§two§", payload_color);
    assert_color("\"next\"", json_key_color);
    assert_color("123", json_num_color);
}

fn apply_string_edit(
    doc: &mut String,
    range: Range<usize>,
    replacement: &str,
) -> (gpui_kit::base::input::InputEdit, gpui_kit::base::input::Rope) {
    let start_byte = range.start;
    let old_end_byte = range.end;
    let new_end_byte = start_byte + replacement.len();
    doc.replace_range(range, replacement);
    let zero = gpui_kit::base::input::Point::new(0, 0);
    let edit = gpui_kit::base::input::InputEdit {
        start_byte,
        old_end_byte,
        new_end_byte,
        start_position: zero,
        old_end_position: zero,
        new_end_position: zero,
    };
    (edit, gpui_kit::base::input::Rope::from(doc.as_str()))
}

fn assert_highlighter_parity(doc: &str, incremental: &HttpSyntaxHighlighter, label: &str) {
    let mut fresh = HttpSyntaxHighlighter::default();
    fresh.parse_str(doc);
    assert_eq!(
        incremental.tokens_snapshot(),
        fresh.tokens_snapshot(),
        "eager tokens diverged from fresh parse_str after {label}"
    );
    let head_end = doc.len().min(4096);
    if head_end > 0 {
        let head_end = doc.floor_char_boundary(head_end);
        assert_eq!(
            incremental.styles_for_mode(&(0..head_end), false),
            fresh.styles_for_mode(&(0..head_end), false),
            "head styles diverged after {label}"
        );
    }
    if doc.len() > MAX_HIGHLIGHT_BYTES {
        let tail_start = doc.floor_char_boundary(MAX_HIGHLIGHT_BYTES + 64.min(doc.len() - MAX_HIGHLIGHT_BYTES));
        let tail_end = doc.floor_char_boundary((tail_start + 4096).min(doc.len()));
        if tail_start < tail_end {
            assert_eq!(
                incremental.styles_for_mode(&(tail_start..tail_end), false),
                fresh.styles_for_mode(&(tail_start..tail_end), false),
                "tail styles diverged after {label}"
            );
        }
    }
}

#[test]
fn syntax_highlighter_incremental_json_mid_body_and_header_edits_match_full_parse() {
    let header = "POST /api/v1/items?a=1&b=2 HTTP/1.1\r\nHost: example.invalid\r\nContent-Type: application/json\r\n\r\n";
    let mut doc = String::with_capacity(256 * 1024);
    doc.push_str(header);
    doc.push_str("{\"items\":[");
    for i in 0..4200usize {
        if i > 0 {
            doc.push(',');
        }
        doc.push_str(&format!(
            "{{\"id\":{i},\"name\":\"item_{i:04}\",\"ok\":true,\"flag\":null}}"
        ));
    }
    doc.push_str("]}");
    assert!(doc.len() > 192 * 1024, "need multiple 64 KiB JSON checkpoints");

    let mut hl = HttpSyntaxHighlighter::default();
    hl.parse_str(&doc);
    assert_eq!(hl.update_stats(), (1, 0));

    // 1. Mid-body JSON number/string edit after multiple 64 KiB checkpoints -> incremental Case B!
    let target = "\"item_2800\"";
    let pos = doc.find(target).unwrap();
    let (edit, rope) = apply_string_edit(&mut doc, pos..pos + target.len(), "\"edited_item_2800\"");
    hl.apply_edit_for_test(Some(edit), &rope);
    assert_eq!(hl.update_stats(), (1, 1), "mid-body JSON edit must use incremental path");
    assert_highlighter_parity(&doc, &hl, "mid-body JSON string edit");

    // 2. Second edit near end of JSON body (insert new object field).
    let end_pos = doc.len() - 2;
    let (edit, rope) = apply_string_edit(&mut doc, end_pos..end_pos, ",{\"id\":9999,\"ok\":false}");
    hl.apply_edit_for_test(Some(edit), &rope);
    assert_eq!(hl.update_stats(), (1, 2), "tail-append JSON edit must use incremental path");
    assert_highlighter_parity(&doc, &hl, "JSON object append");

    // 3. Delete a JSON key/value pair mid-body.
    let del_target = ",\"flag\":null";
    let del_pos = doc.rfind(del_target).unwrap();
    let (edit, rope) = apply_string_edit(&mut doc, del_pos..del_pos + del_target.len(), "");
    hl.apply_edit_for_test(Some(edit), &rope);
    assert_eq!(hl.update_stats(), (1, 3), "mid-body JSON deletion must use incremental path");
    assert_highlighter_parity(&doc, &hl, "JSON field delete");

    // 4. Insert paired `§payload§` marker inside JSON body -> exact parity!
    let marker_pos = doc.find("\"edited_item_2800\"").unwrap() + 1;
    let (edit, rope) = apply_string_edit(&mut doc, marker_pos..marker_pos, "§pay§");
    hl.apply_edit_for_test(Some(edit), &rope);
    assert_eq!(hl.update_stats(), (1, 4), "in-checkpoint § pair insert must stay incremental");
    assert_highlighter_parity(&doc, &hl, "JSON § marker insert");

    // 5. Remove one `§` so it becomes unpaired -> exact parity!
    let sym_pos = doc.find("§pay§").unwrap();
    let (edit, rope) = apply_string_edit(&mut doc, sym_pos..sym_pos + "§".len(), "");
    hl.apply_edit_for_test(Some(edit), &rope);
    assert_highlighter_parity(&doc, &hl, "JSON § unpair");

    // 6. Header edit (touches < body_offset) -> falls back to full parse with exact parity!
    let host_pos = doc.find("example.invalid").unwrap();
    let (edit, rope) = apply_string_edit(&mut doc, host_pos..host_pos + 7, "testing");
    hl.apply_edit_for_test(Some(edit), &rope);
    assert_eq!(hl.update_stats().0, 2, "header edit must trigger full parse");
    assert_highlighter_parity(&doc, &hl, "header edit");

    // 7. Plain-text body incremental Case C + format-switch safety check.
    let mut plain = String::from(
        "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\n\r\nhello world\nline two payload",
    );
    let mut plain_hl = HttpSyntaxHighlighter::default();
    plain_hl.parse_str(&plain);
    assert_eq!(plain_hl.update_stats(), (1, 0));
    let tail_pos = plain.find("payload").unwrap();
    let (edit, rope) = apply_string_edit(&mut plain, tail_pos..tail_pos + 7, "updated_plain");
    plain_hl.apply_edit_for_test(Some(edit), &rope);
    assert_eq!(plain_hl.update_stats(), (1, 1), "plain body edit past prefix must be incremental");
    assert_highlighter_parity(&plain, &plain_hl, "plain body edit");

    // Single-word body turning into form-urlencoded must fall back to full parse!
    let mut form_switch = String::from("POST /submit HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\nhello");
    let mut switch_hl = HttpSyntaxHighlighter::default();
    switch_hl.parse_str(&form_switch);
    let eof = form_switch.len();
    let (edit, rope) = apply_string_edit(&mut form_switch, eof..eof, "=world");
    switch_hl.apply_edit_for_test(Some(edit), &rope);
    assert_eq!(switch_hl.update_stats().0, 2, "plain->form switch must full-reparse");
    assert_highlighter_parity(&form_switch, &switch_hl, "plain to form switch");
}

#[test]
fn syntax_highlighter_post_4mib_tail_edits_and_tail_window_cache_hits() {
    let header = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\r\n{\"rows\":[";
    let mut doc = String::with_capacity(MAX_HIGHLIGHT_BYTES + 200 * 1024);
    doc.push_str(header);
    let mut idx = 0usize;
    while doc.len() < MAX_HIGHLIGHT_BYTES + 160 * 1024 {
        if idx > 0 {
            doc.push(',');
        }
        doc.push_str(&format!("{{\"id\":{idx},\"k\":\"val_{idx}\",\"ok\":true}}"));
        idx += 1;
    }
    doc.push_str("]}");
    assert!(doc.len() > MAX_HIGHLIGHT_BYTES + 128 * 1024);

    let mut hl = HttpSyntaxHighlighter::default();
    hl.parse_str(&doc);
    assert_eq!(hl.update_stats(), (1, 0));

    // 1. Lazy-tail window cache: first query misses and caches a >=64 KiB window;
    // repeated and sub-range queries hit the cache without re-lexing!
    let q1_start = MAX_HIGHLIGHT_BYTES + 4096;
    let q1_end = q1_start + 2048;
    let runs_first = hl.styles_for_mode(&(q1_start..q1_end), false);
    assert_eq!(hl.tail_cache_stats(), (0, 1));
    assert_valid_non_overlapping_runs(&doc, q1_start..q1_end, &runs_first);

    let runs_second = hl.styles_for_mode(&(q1_start..q1_end), false);
    assert_eq!(runs_second, runs_first);
    assert_eq!(hl.tail_cache_stats(), (1, 1), "identical tail query must hit cache");

    let sub_start = q1_start + 512;
    let sub_end = q1_start + 16_384;
    let runs_sub = hl.styles_for_mode(&(sub_start..sub_end), false);
    assert_eq!(hl.tail_cache_stats(), (2, 1), "nearby sub-range within cached 64 KiB window must hit cache");
    assert_valid_non_overlapping_runs(&doc, sub_start..sub_end, &runs_sub);

    // 2. Post-4MiB tail edit (Case A): zero re-lexing of first 4 MiB, invalidates tail cache,
    // and keeps exact parity with fresh parse_str!
    let edit_pos = doc.len() - 4;
    let (edit, rope) = apply_string_edit(&mut doc, edit_pos..edit_pos, ",{\"id\":999999,\"tail\":\"patched\",\"ok\":false}");
    hl.apply_edit_for_test(Some(edit), &rope);
    assert_eq!(hl.update_stats(), (1, 1), "post-4MiB tail edit must take incremental Case A");
    assert_highlighter_parity(&doc, &hl, "post-4MiB tail edit");

    // Verify tail cache was invalidated by update() (miss count increments on fresh tail query).
    let (hits_before, misses_before) = hl.tail_cache_stats();
    let tail_q = (doc.len() - 128)..doc.len();
    let tail_runs = hl.styles_for_mode(&tail_q, false);
    assert_valid_non_overlapping_runs(&doc, tail_q.clone(), &tail_runs);
    assert_eq!(hl.tail_cache_stats(), (hits_before, misses_before + 1));
    let tail_runs_cached = hl.styles_for_mode(&tail_q, false);
    assert_eq!(tail_runs_cached, tail_runs);
    assert_eq!(hl.tail_cache_stats(), (hits_before + 1, misses_before + 1));

    // 3. Insert `§tail§` marker past 4 MiB without touching eager region -> stays Case A!
    let marker_pos = doc.len() - 20;
    let (edit, rope) = apply_string_edit(&mut doc, marker_pos..marker_pos, "§tail§");
    hl.apply_edit_for_test(Some(edit), &rope);
    assert_eq!(hl.update_stats(), (1, 2), "post-4MiB paired § edit must stay Case A");
    assert_highlighter_parity(&doc, &hl, "post-4MiB § marker edit");

    // 4. Edit inside eager JSON region (~3.9 MiB) on >4 MiB doc -> Case B updates both eager tokens and tail state!
    let eager_edit_pos = doc[3_900_000..MAX_HIGHLIGHT_BYTES].find("\"ok\":true").unwrap() + 3_900_000;
    let (edit, rope) = apply_string_edit(&mut doc, eager_edit_pos..eager_edit_pos + 9, "\"ok\":false");
    hl.apply_edit_for_test(Some(edit), &rope);
    assert_eq!(hl.update_stats(), (1, 3), "3.9 MiB JSON edit on >4 MiB doc must use Case B");
    assert_highlighter_parity(&doc, &hl, "3.9 MiB JSON edit on >4 MiB doc");
}

#[gpui_kit::test]
fn hex_grid_incremental_rope_patch_parity_search_and_undo_redo(cx: &mut TestAppContext) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::theme::init(cx);
    });
    let initial: Vec<u8> = (0..40u8).collect();
    let (window, probe) = cx.update(|cx| {
        gpui_kit::open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds {
                    origin: Point::default(),
                    size: size(px(800.), px(600.)),
                })),
                ..Default::default()
            },
            cx,
            |window, cx| {
                cx.new(|cx| {
                    let mut editor = MessageEditor::new(window, cx);
                    editor.load(&initial, window, cx);
                    editor.switch(MessageView::Hex, window, cx).unwrap();
                    LayoutProbe(editor)
                })
            },
        )
        .unwrap()
    });
    cx.run_until_parked();

    let assert_rope_synced = |editor: &MessageEditor, cx: &gpui_kit::App, step: &str| {
        let grid = editor.hex_grid().unwrap();
        let bytes = grid.read(cx).bytes().clone();
        let rope_val = editor.hex.read(cx).value().to_string();
        assert_eq!(
            rope_val,
            hex_encode(&bytes),
            "shadow Rope diverged from hex_encode(&wire_bytes) after {step}"
        );
    };

    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        let grid = probe.read(cx).0.hex_grid().unwrap();

        // Activate search so we also verify search matcher invalidation/sync on incremental patches!
        probe.update(cx, |p, cx| {
            p.0.search
                .update(cx, |s, cx| s.set_value("10 11 12", window, cx));
            p.0.update_search(None, window, cx).unwrap();
            assert_eq!(p.0.search_match_count(cx), 1);
        });

        let mut prev_rev = probe.read(cx).0.hex.read(cx).document_revision();

        // 1. Same-length overwrite across 16-byte row boundary (bytes 14..18).
        grid.update(cx, |g, cx| {
            g.replace_byte_range(14..18, &[0xDE, 0xAD, 0xBE, 0xEF], window, cx);
        });
        let rev = probe.read(cx).0.hex.read(cx).document_revision();
        assert!(rev > prev_rev, "document_revision must increment on incremental patch");
        prev_rev = rev;
        assert_rope_synced(&probe.read(cx).0, cx, "cross-row overwrite");
        assert_eq!(probe.read(cx).0.search_match_count(cx), 0, "search matcher must drop overwritten match");

        // 2. Insert 1 byte at start (shifts multi-line newlines).
        grid.update(cx, |g, cx| {
            g.replace_byte_range(0..0, &[0xAA], window, cx);
        });
        assert!(probe.read(cx).0.hex.read(cx).document_revision() > prev_rev);
        prev_rev = probe.read(cx).0.hex.read(cx).document_revision();
        assert_rope_synced(&probe.read(cx).0, cx, "insert at start");

        // 3. Insert 16 bytes in middle (16-byte aligned shift).
        grid.update(cx, |g, cx| {
            g.replace_byte_range(16..16, &[0x55; 16], window, cx);
        });
        assert!(probe.read(cx).0.hex.read(cx).document_revision() > prev_rev);
        prev_rev = probe.read(cx).0.hex.read(cx).document_revision();
        assert_rope_synced(&probe.read(cx).0, cx, "insert 16 bytes mid");

        // 4. Append at end (crossing row boundary).
        let cur_len = grid.read(cx).bytes().len();
        grid.update(cx, |g, cx| {
            g.replace_byte_range(cur_len..cur_len, &[0xFE, 0xED, 0xFA, 0xCE], window, cx);
        });
        assert!(probe.read(cx).0.hex.read(cx).document_revision() > prev_rev);
        assert_rope_synced(&probe.read(cx).0, cx, "append at end");

        // 5. Delete at start, middle, and end.
        grid.update(cx, |g, cx| {
            g.replace_byte_range(0..1, &[], window, cx);
        });
        assert_rope_synced(&probe.read(cx).0, cx, "delete at start");
        grid.update(cx, |g, cx| {
            g.replace_byte_range(15..31, &[], window, cx);
        });
        assert_rope_synced(&probe.read(cx).0, cx, "delete 16 bytes mid");
        let cur_len = grid.read(cx).bytes().len();
        grid.update(cx, |g, cx| {
            g.replace_byte_range((cur_len - 4)..cur_len, &[], window, cx);
        });
        assert_rope_synced(&probe.read(cx).0, cx, "delete at end");

        // 6. Undo all the way back to initial buffer -> search match "10 11 12" returns!
        for step in 0..7 {
            grid.update(cx, |g, cx| g.undo(window, cx));
            assert_rope_synced(&probe.read(cx).0, cx, &format!("undo step {step}"));
        }
        assert_eq!(*grid.read(cx).bytes(), initial);
        assert_eq!(
            probe.read(cx).0.search_match_count(cx),
            1,
            "search matcher must recover match after undo"
        );

        // 7. Redo forward and verify parity at every step.
        for step in 0..7 {
            grid.update(cx, |g, cx| g.redo(window, cx));
            assert_rope_synced(&probe.read(cx).0, cx, &format!("redo step {step}"));
        }

        // 8. Full delete -> empty -> insert from empty -> verify parity.
        let cur_len = grid.read(cx).bytes().len();
        grid.update(cx, |g, cx| {
            g.replace_byte_range(0..cur_len, &[], window, cx);
        });
        assert_rope_synced(&probe.read(cx).0, cx, "full delete to empty");
        grid.update(cx, |g, cx| {
            g.replace_byte_range(0..0, &[0x10, 0x11, 0x12], window, cx);
        });
        assert_rope_synced(&probe.read(cx).0, cx, "insert into empty");
        assert_eq!(probe.read(cx).0.search_match_count(cx), 1);

        // 9. Defensive fallback: externally inject non-canonical same-length hex (" 101112" len 7 vs "10 11 12" len 8,
        // and " 1011" len 5 == expected_hex_text_len(2)), then edit -> must cleanly re-canonicalize!
        let hex_entity = probe.read(cx).0.hex.clone();
        hex_entity.update(cx, |state, cx| {
            state.replace_all(" 1011", window, cx);
        });
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(window, |_, window, cx| {
        let grid = probe.read(cx).0.hex_grid().unwrap();
        assert_eq!(*grid.read(cx).bytes(), vec![0x10, 0x11]);
        grid.update(cx, |g, cx| {
            g.replace_byte_range(1..2, &[0x22], window, cx);
        });
        assert_rope_synced(&probe.read(cx).0, cx, "fallback canonicalize after non-canonical external edit");
        assert_eq!(*grid.read(cx).bytes(), vec![0x10, 0x22]);
    })
    .unwrap();
}
