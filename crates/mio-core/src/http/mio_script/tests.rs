use mio_plugin_api::{
    FlowRecord, FlowState, FlowSummary, Header, HttpRequest, HttpResponse, HttpVersion,
    TrafficSource, Uuid,
};
use tokio_util::sync::CancellationToken;

use super::engine::{BoundedLruCache, MIO_SCRIPT_AST_CACHE_LIMIT, ast_cache_contains, shared_engine_build_count};
use super::highlight::ScriptRequirements;
use super::*;
use crate::codec_util;

#[cfg(test)]
mod keyword_range_tests {
    use super::*;

    #[test]
    fn script_keyword_ranges_lexes_keywords_and_skips_strings_comments_and_unicode_crlf() {
        assert!(script_keyword_ranges("").is_empty());
        let simple = "return true;";
        let slices: Vec<&str> = script_keyword_ranges(simple)
            .into_iter()
            .map(|r| &simple[r])
            .collect();
        assert_eq!(slices, vec!["return", "true"]);

        let complex = concat!(
            "// comment with return true false\r\n",
            "/* block /* nested return */ false */\r\n",
            "let 备注 = \"return true\";\r\n",
            "let tpl = `prefix return ${if true { false } else { true }} suffix return`;\r\n",
            "if !false { return true; } else { return ("
        );
        let ranges = script_keyword_ranges(complex);
        let matched: Vec<&str> = ranges.iter().map(|r| &complex[r.clone()]).collect();
        assert_eq!(
            matched,
            vec![
                "let", "let", "if", "true", "false", "else", "true", "if", "false", "return",
                "true", "else", "return"
            ]
        );
        for w in ranges.windows(2) {
            assert!(w[0].end <= w[1].start);
        }
    }

    #[test]
    fn script_keyword_ranges_skips_raw_strings_char_literals_and_nested_template_maps() {
        let script = concat!(
            "let r = ##\"return #\"true\"# false\"##;\n",
            "let ch = '\\'';\n",
            "let 备注return = 1;\n",
            "let msg = `a ${let m = #{ k: if true { 1 } else { 2 } }; m} return`;\n",
            "return false;"
        );
        let ranges = script_keyword_ranges(script);
        let matched: Vec<&str> = ranges.iter().map(|r| &script[r.clone()]).collect();
        assert_eq!(
            matched,
            vec!["let", "let", "let", "let", "let", "if", "true", "else", "return", "false"]
        );
    }
}

#[cfg(test)]
mod custom_action_mutation_tests {
    use super::*;

    fn sample_request() -> HttpRequest {
        HttpRequest {
            method: "GET".into(),
            url: "https://api.example.invalid/v1/profile?tab=info&debug=1".into(),
            version: HttpVersion::Http11,
            headers: vec![
                Header {
                    name: "Host".into(),
                    value: b"api.example.invalid".to_vec(),
                },
                Header {
                    name: "Cookie".into(),
                    value: b"session=secret123; theme=dark".to_vec(),
                },
                Header {
                    name: "Authorization".into(),
                    value: b"Bearer eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiJ1c2VyMSJ9.sig".to_vec(),
                },
                Header {
                    name: "If-None-Match".into(),
                    value: b"\"etag-1\"".to_vec(),
                },
            ],
            body: Vec::new(),
            trailers: Vec::new(),
        }
    }

    #[test]
    fn custom_action_strips_all_cookies_and_returns_updated_request() {
        let req = sample_request();
        let outcome = eval_custom_action_with_mutation(
            r#"
            remove_all_cookies(request);
            print("removed");
            "#,
            &req,
            None,
        )
        .unwrap();
        assert_eq!(outcome.output, "removed");
        let updated = outcome
            .updated_request
            .expect("Cookie removal must produce updated_request");
        assert!(
            !updated
                .headers
                .iter()
                .any(|h| h.name.eq_ignore_ascii_case("cookie"))
        );
        assert!(
            updated
                .headers
                .iter()
                .any(|h| h.name.eq_ignore_ascii_case("authorization"))
        );
    }

    #[test]
    fn custom_action_cookie_header_and_query_helpers_roundtrip_cleanly() {
        let req = sample_request();
        let outcome = eval_custom_action_with_mutation(
            r#"
            request.removeCookie("session");
            request.setCookie("role", "guest");
            request.removeHeaders(["Authorization", "If-None-Match"]);
            request.removeQueryParam("debug");
            request.setQueryParam("_cb", "42");
            print(base64url_decode(base64url_encode("hello+world/=")));
            "#,
            &req,
            None,
        )
        .unwrap();
        assert_eq!(outcome.output, "hello+world/=");
        let updated = outcome.updated_request.unwrap();
        let cookie_val = updated
            .headers
            .iter()
            .find(|h| h.name.eq_ignore_ascii_case("cookie"))
            .map(|h| String::from_utf8_lossy(&h.value).into_owned());
        assert_eq!(cookie_val.as_deref(), Some("theme=dark; role=guest"));
        assert!(
            !updated
                .headers
                .iter()
                .any(|h| h.name.eq_ignore_ascii_case("authorization")
                    || h.name.eq_ignore_ascii_case("if-none-match"))
        );
        assert_eq!(
            updated.url,
            "https://api.example.invalid/v1/profile?tab=info&_cb=42"
        );
    }

    #[test]
    fn readonly_custom_action_leaves_updated_request_none() {
        let req = sample_request();
        let outcome = eval_custom_action_with_mutation(
            r#"print(request.method + " " + request.url);"#,
            &req,
            None,
        )
        .unwrap();
        assert_eq!(
            outcome.output,
            "GET https://api.example.invalid/v1/profile?tab=info&debug=1"
        );
        assert_eq!(outcome.updated_request, None);
    }

    #[test]
    fn script_module_imports_are_disabled() {
        let req = sample_request();
        let err = eval_custom_action_with_mutation(
            r#"import "foo" as f; print("unreachable");"#,
            &req,
            None,
        )
        .unwrap_err()
        .to_string();
        assert!(!err.is_empty());
    }
}

#[cfg(test)]
mod expanded_security_helpers_tests {
    use super::*;

    fn json_post_request() -> HttpRequest {
        let body = br#"{"user":{"role":"guest","tags":["read"]},"active":true}"#.to_vec();
        HttpRequest {
            method: "POST".into(),
            url: "https://api.example.invalid/v1/users".into(),
            version: HttpVersion::Http11,
            headers: vec![
                Header {
                    name: "Host".into(),
                    value: b"api.example.invalid".to_vec(),
                },
                Header {
                    name: "Content-Type".into(),
                    value: b"application/json".to_vec(),
                },
                Header {
                    name: "Cookie".into(),
                    value: b"sid=abc123; prefs=compact".to_vec(),
                },
                Header {
                    name: "Authorization".into(),
                    value: b"Bearer eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiJ1c2VyMSIsInJvbGUiOiJhZG1pbiJ9.sig_ok".to_vec(),
                },
                Header {
                    name: "Content-Length".into(),
                    value: body.len().to_string().into_bytes(),
                },
            ],
            body,
            trailers: Vec::new(),
        }
    }

    #[test]
    fn json_helpers_parse_query_stringify_and_mutate_request_body() {
        let req = json_post_request();
        let outcome = eval_custom_action_with_mutation(
            r#"
            let obj = json_parse(request.body);
            let tag0 = json_get(request.body, "user.tags.0");
            let missing = utilities.jsonGet(request.body, "user.missing.0");
            let compact = utilities.jsonStringify(obj);
            let pretty = utilities.jsonStringifyPretty(#{ ok: true });
            request.setJsonField("user.role", "admin");
            request.setJsonField("meta.source", "mio");
            request.setJsonField("user.tags.0", "write");
            print(obj.user.role + "|" + tag0 + "|" + (missing == ()) + "|" + compact.contains("guest") + "|" + pretty.contains("\n"));
            "#,
            &req,
            None,
        )
        .unwrap();
        assert_eq!(outcome.output, "guest|read|true|true|true");
        let updated = outcome.updated_request.expect("JSON mutation updates body");
        let parsed: serde_json::Value = serde_json::from_slice(&updated.body).unwrap();
        assert_eq!(parsed["user"]["role"], "admin");
        assert_eq!(parsed["user"]["tags"][0], "write");
        assert_eq!(parsed["meta"]["source"], "mio");
        let cl = updated
            .headers
            .iter()
            .find(|h| h.name.eq_ignore_ascii_case("content-length"))
            .map(|h| String::from_utf8_lossy(&h.value).into_owned());
        assert_eq!(cl.as_deref(), Some(updated.body.len().to_string().as_str()));
    }

    #[test]
    fn hex_and_html_encode_decode_work_and_validate() {
        let req = json_post_request();
        let outcome = eval_custom_action_with_mutation(
            r#"
            let hx = hex_encode("Hi!");
            let dec = hex_decode("48 69 21");
            let ent = html_encode("<a href=\"x\">'&'</a>");
            let plain = utilities.htmlDecode(ent + " &#65; &#x42; &apos; &unknown;");
            print(hx + "|" + dec + "|" + utilities.hexEncode("A") + "|" + utilities.hexDecode("41") + "|" + plain);
            "#,
            &req,
            None,
        )
        .unwrap();
        assert_eq!(
            outcome.output,
            "486921|Hi!|41|A|<a href=\"x\">'&'</a> A B ' &unknown;"
        );
        assert_eq!(outcome.updated_request, None);

        assert!(eval_custom_action_with_mutation(r#"hex_decode("abc");"#, &req, None).is_err());
        assert!(eval_custom_action_with_mutation(r#"hex_decode("zz");"#, &req, None).is_err());
    }

    #[test]
    fn hmac_sha256_matches_rfc4231_and_long_key_consistency() {
        let req = json_post_request();
        let outcome = eval_custom_action_with_mutation(
            r#"
            let rfc = hmac_sha256_hex("Jefe", "what do ya want for nothing?");
            let b64 = utilities.hmacSha256Base64("Jefe", "what do ya want for nothing?");
            let b64u = utilities.hmacSha256Base64Url("Jefe", "what do ya want for nothing?");
            let long_key = "k0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
            let long_hex = utilities.hmacSha256Hex(long_key, "payload");
            let long_b64 = hmac_sha256_base64(long_key, "payload");
            print(rfc + "|" + b64 + "|" + b64u + "|" + long_hex.len() + "|" + (long_b64 == hmac_sha256_base64(long_key, "payload")));
            "#,
            &req,
            None,
        )
        .unwrap();
        let expected_b64 = codec_util::base64_encode(&[
            0x5b, 0xdc, 0xc1, 0x46, 0xbf, 0x60, 0x75, 0x4e, 0x6a, 0x04, 0x24, 0x26, 0x08, 0x95,
            0x75, 0xc7, 0x5a, 0x00, 0x3f, 0x08, 0x9d, 0x27, 0x39, 0x83, 0x9d, 0xec, 0x58, 0xb9,
            0x64, 0xec, 0x38, 0x43,
        ]);
        let expected_b64u = codec_util::base64url_encode(&[
            0x5b, 0xdc, 0xc1, 0x46, 0xbf, 0x60, 0x75, 0x4e, 0x6a, 0x04, 0x24, 0x26, 0x08, 0x95,
            0x75, 0xc7, 0x5a, 0x00, 0x3f, 0x08, 0x9d, 0x27, 0x39, 0x83, 0x9d, 0xec, 0x58, 0xb9,
            0x64, 0xec, 0x38, 0x43,
        ]);
        assert_eq!(
            outcome.output,
            format!(
                "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843|{expected_b64}|{expected_b64u}|64|true"
            )
        );
    }

    #[test]
    fn jwt_decode_handles_bearer_and_raw_tokens() {
        let req = json_post_request();
        let outcome = eval_custom_action_with_mutation(
            r#"
            let auth = request.headerValue("Authorization");
            let decoded = jwt_decode(auth);
            let raw_tok = auth.sub_string(7);
            let decoded2 = utilities.jwtDecode(raw_tok);
            print(decoded.header.alg + "|" + decoded.payload.sub + "|" + decoded.signature + "|" + decoded2.payload.role + "|" + decoded.raw_payload.contains("user1"));
            "#,
            &req,
            None,
        )
        .unwrap();
        assert_eq!(outcome.output, "HS256|user1|sig_ok|admin|true");
        assert!(
            eval_custom_action_with_mutation(r#"jwt_decode("bad.token");"#, &req, None).is_err()
        );
    }

    #[test]
    fn cookie_and_form_helpers_read_and_mutate_request() {
        let mut req = json_post_request();
        req.headers
            .retain(|h| !h.name.eq_ignore_ascii_case("content-type"));
        req.headers.push(Header {
            name: "Content-Type".into(),
            value: b"application/x-www-form-urlencoded".to_vec(),
        });
        req.body = b"user=alice&role=user&debug=1".to_vec();

        let outcome = eval_custom_action_with_mutation(
            r#"
            let cookies = request.parseCookies();
            let before_role = request.formParam("role");
            request.setFormParam("role", "admin");
            request.setFormParam("next", "/dash");
            request.removeFormParam("debug");
            print(cookies.sid + "|" + cookies.prefs + "|" + before_role);
            "#,
            &req,
            None,
        )
        .unwrap();
        assert_eq!(outcome.output, "abc123|compact|user");
        let updated = outcome
            .updated_request
            .expect("form mutation updates request");
        assert_eq!(
            String::from_utf8_lossy(&updated.body),
            "user=alice&role=admin&next=%2Fdash"
        );
        let cl = updated
            .headers
            .iter()
            .find(|h| h.name.eq_ignore_ascii_case("content-length"))
            .map(|h| String::from_utf8_lossy(&h.value).into_owned());
        assert_eq!(cl.as_deref(), Some(updated.body.len().to_string().as_str()));
    }
}

#[cfg(test)]
mod refactor_guarantees_tests {
    use super::*;

    fn neutral_request() -> HttpRequest {
        HttpRequest {
            method: "GET".into(),
            url: "https://api.example.invalid/v1/items?page=1".into(),
            version: HttpVersion::Http11,
            headers: vec![
                Header {
                    name: "Host".into(),
                    value: b"api.example.invalid".to_vec(),
                },
                Header {
                    name: "X-Tag".into(),
                    value: b"one".to_vec(),
                },
                Header {
                    name: "X-Tag".into(),
                    value: b"two".to_vec(),
                },
            ],
            body: Vec::new(),
            trailers: Vec::new(),
        }
    }

    fn neutral_response() -> HttpResponse {
        HttpResponse {
            version: HttpVersion::Http11,
            status: 200,
            reason_phrase: Some(b"OK".to_vec()),
            headers: vec![
                Header {
                    name: "Content-Type".into(),
                    value: b"application/json".to_vec(),
                },
                Header {
                    name: "Set-Cookie".into(),
                    value: b"sid=a1; Path=/".to_vec(),
                },
                Header {
                    name: "Set-Cookie".into(),
                    value: b"prefs=b2; HttpOnly".to_vec(),
                },
            ],
            body: br#"{"ok":true}"#.to_vec(),
            trailers: Vec::new(),
        }
    }

    #[test]
    fn utilities_methods_are_scoped_to_script_utilities_and_rejected_on_maps() {
        let req = neutral_request();
        let outcome = eval_custom_action_with_mutation(
            r#"print(type_of(utilities) + "|" + utilities.sha256Hex("abc"));"#,
            &req,
            None,
        )
        .unwrap();
        assert_eq!(
            outcome.output,
            "Utilities|ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );

        let filter_ok = eval_http_filter_script_input(
            r#"utilities.sha256Hex("abc") == "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad""#,
            &FilterScriptInput {
                method: "GET",
                url: "https://api.example.invalid/v1/items",
                status: Some(200),
                length: 11,
                request_raw: None,
                response_raw: None,
                notes: "",
                highlight: HighlightFilterState::Boolean(false),
                listener_port: Some(8080),
                in_scope: true,
                cancel: None,
            },
        )
        .unwrap();
        assert!(filter_ok);

        assert!(eval_custom_action_with_mutation(r#"#{}.sha256Hex("abc");"#, &req, None).is_err());
        assert!(
            eval_custom_action_with_mutation(r#"request.sha256Hex("abc");"#, &req, None).is_err()
        );
        assert!(
            eval_custom_action_with_mutation(r#"#{}.base64Encode("abc");"#, &req, None).is_err()
        );
    }

    #[test]
    fn header_literally_named_headers_works_without_container_confusion() {
        let mut req = neutral_request();
        req.headers.push(Header {
            name: "headers".into(),
            value: b"literal-val".to_vec(),
        });

        let raw_req = b"GET /v1/items?page=1 HTTP/1.1\r\nHost: api.example.invalid\r\nheaders: literal-val\r\n\r\n";
        let matched = eval_http_filter_script_input(
            r#"
                header_value(request, "headers") == "literal-val"
                    && request.headerValue("headers") == "literal-val"
                    && request.hasHeader("headers")
                    && request.headers["headers"] == "literal-val"
                    && header_value(request.headers, "headers") == "literal-val"
            "#,
            &FilterScriptInput {
                method: "GET",
                url: "https://api.example.invalid/v1/items?page=1",
                status: Some(200),
                length: 0,
                request_raw: Some(raw_req),
                response_raw: None,
                notes: "",
                highlight: HighlightFilterState::Boolean(false),
                listener_port: None,
                in_scope: false,
                cancel: None,
            },
        )
        .unwrap();
        assert!(matched);

        let updated_outcome = eval_custom_action_with_mutation(
            r#"
            let plain = #{ headers: "plain-val", Host: "api.example.invalid" };
            let plain_before = header_value(plain, "headers");
            set_header(plain, "headers", "plain-updated");
            let plain_after = header_value(plain, "headers");
            remove_header(plain, "headers");
            request.set_header("headers", "updated-val");
            print(plain_before + "|" + plain_after + "|" + has_header(plain, "headers"));
            "#,
            &req,
            None,
        )
        .unwrap();
        assert_eq!(updated_outcome.output, "plain-val|plain-updated|false");
        let updated = updated_outcome.updated_request.unwrap();
        assert!(updated.headers.iter().any(|h| {
            h.name.eq_ignore_ascii_case("headers") && h.value == b"updated-val"
        }));
        assert!(updated.headers.iter().any(|h| {
            h.name.eq_ignore_ascii_case("host") && h.value == b"api.example.invalid"
        }));

        let removed_outcome = eval_custom_action_with_mutation(
            r#"request.remove_header("headers");"#,
            &req,
            None,
        )
        .unwrap();
        let removed_req = removed_outcome.updated_request.unwrap();
        assert!(
            !removed_req
                .headers
                .iter()
                .any(|h| h.name.eq_ignore_ascii_case("headers"))
        );
        assert!(
            removed_req
                .headers
                .iter()
                .any(|h| h.name.eq_ignore_ascii_case("host"))
        );

        assert!(
            eval_custom_action_with_mutation(
                r#"let bad = #{ headers: 42 }; header_value(bad, "Host");"#,
                &req,
                None,
            )
            .is_err()
        );
    }

    #[test]
    fn duplicate_headers_such_as_multiple_set_cookie_are_preserved() {
        let req = neutral_request();
        let resp = neutral_response();
        let mut record = FlowRecord {
            summary: FlowSummary {
                id: Uuid::nil(),
                revision: 1,
                source: TrafficSource::Proxy,
                method: req.method.clone(),
                url: req.url.clone(),
                status: Some(resp.status),
                state: FlowState::Complete,
                request_bytes: req.body.len() as u64,
                response_bytes: resp.body.len() as u64,
                started_unix_ms: 0,
                elapsed_ms: 1,
            },
            request: req.clone(),
            response: Some(resp.clone()),
        };

        let changed = execute_http_match_replace_script(
            r#"
            response.headers["X-Frame-Options"] = "DENY";
            add_header(response, "Set-Cookie", "extra=c3; Secure");
            response
            "#,
            &mut record,
            true,
        )
        .unwrap();
        assert!(changed);
        let cookies: Vec<String> = record
            .response
            .as_ref()
            .unwrap()
            .headers
            .iter()
            .filter(|h| h.name.eq_ignore_ascii_case("set-cookie"))
            .map(|h| String::from_utf8_lossy(&h.value).into_owned())
            .collect();
        assert_eq!(
            cookies,
            vec!["sid=a1; Path=/", "prefs=b2; HttpOnly", "extra=c3; Secure"]
        );
        assert!(record.response.as_ref().unwrap().headers.iter().any(|h| {
            h.name.eq_ignore_ascii_case("x-frame-options") && h.value == b"DENY"
        }));

        let raw_resp =
            b"HTTP/1.1 200 OK\r\nSet-Cookie: sid=a1; Path=/\r\nSet-Cookie: prefs=b2; HttpOnly\r\n\r\nok";
        let filter_ok = eval_http_filter_script_input(
            r#"
                let vals = response.headerValues("Set-Cookie");
                vals.len() == 2 && vals[0] == "sid=a1; Path=/" && vals[1] == "prefs=b2; HttpOnly"
            "#,
            &FilterScriptInput {
                method: "GET",
                url: "https://api.example.invalid/v1/items",
                status: Some(200),
                length: 2,
                request_raw: None,
                response_raw: Some(raw_resp),
                notes: "",
                highlight: HighlightFilterState::Boolean(false),
                listener_port: None,
                in_scope: false,
                cancel: None,
            },
        )
        .unwrap();
        assert!(filter_ok);

        let req_outcome = eval_custom_action_with_mutation(
            r#"request.set_header("X-Extra", "yes");"#,
            &req,
            None,
        )
        .unwrap();
        let tags: Vec<String> = req_outcome
            .updated_request
            .unwrap()
            .headers
            .iter()
            .filter(|h| h.name.eq_ignore_ascii_case("x-tag"))
            .map(|h| String::from_utf8_lossy(&h.value).into_owned())
            .collect();
        assert_eq!(tags, vec!["one", "two"]);
    }

    #[test]
    fn custom_action_reuses_shared_engine_and_isolates_print_capture() {
        let req = neutral_request();

        assert!(
            eval_http_filter_script_input(
                r#"request.method == "GET""#,
                &FilterScriptInput {
                    method: "GET",
                    url: "https://api.example.invalid/v1/items",
                    status: Some(200),
                    length: 0,
                    request_raw: None,
                    response_raw: None,
                    notes: "",
                    highlight: HighlightFilterState::Boolean(false),
                    listener_port: None,
                    in_scope: false,
                    cancel: None,
                },
            )
            .unwrap()
        );
        let builds_after_filter = shared_engine_build_count();
        assert_eq!(builds_after_filter, 1);

        let first =
            eval_custom_action_with_mutation(r#"print("first-line");"#, &req, None).unwrap();
        assert_eq!(first.output, "first-line");

        assert!(
            eval_custom_action_with_mutation(
                r#"print("leaked-before-error"); throw "boom";"#,
                &req,
                None,
            )
            .is_err()
        );

        let second =
            eval_custom_action_with_mutation(r#"print("second-line");"#, &req, None).unwrap();
        assert_eq!(second.output, "second-line");
        assert_eq!(shared_engine_build_count(), 1);
    }

    #[test]
    fn bounded_lru_evicts_least_recently_used_entry_only() {
        let mut cache = BoundedLruCache::new(3);
        cache.insert("a".to_owned(), 1);
        cache.insert("b".to_owned(), 2);
        cache.insert("c".to_owned(), 3);
        assert_eq!(cache.get("a"), Some(1));
        cache.insert("d".to_owned(), 4);

        assert_eq!(cache.len(), 3);
        assert!(cache.contains_key("a"));
        assert!(!cache.contains_key("b"));
        assert!(cache.contains_key("c"));
        assert!(cache.contains_key("d"));

        let first_script = "request.method == \"GET\" && 0 == 0";
        validate_filter_script(first_script).unwrap();
        for idx in 1..=MIO_SCRIPT_AST_CACHE_LIMIT {
            if idx == 2 {
                let _ = validate_filter_script(first_script);
            }
            let script = format!("request.method == \"GET\" && {idx} == {idx}");
            validate_filter_script(&script).unwrap();
        }
        assert!(ast_cache_contains(first_script));
        let evicted_second = "request.method == \"GET\" && 1 == 1";
        assert!(!ast_cache_contains(evicted_second));
    }

    #[test]
    fn cancel_hook_reports_generic_script_cancelled_message() {
        let pre_cancelled = CancellationToken::new();
        pre_cancelled.cancel();
        let err = eval_http_filter_script_input(
            "true",
            &FilterScriptInput {
                method: "GET",
                url: "https://api.example.invalid/",
                status: Some(200),
                length: 0,
                request_raw: None,
                response_raw: None,
                notes: "",
                highlight: HighlightFilterState::Boolean(false),
                listener_port: None,
                in_scope: false,
                cancel: Some(&pre_cancelled),
            },
        )
        .unwrap_err()
        .to_string();
        assert_eq!(err, "脚本执行已取消");

        let mid_cancel = CancellationToken::new();
        mid_cancel.cancel();
        let compiled = super::engine::compile_cached("let i = 0; while i < 1000 { i += 1; } true").unwrap();
        let mut scope = rhai::Scope::new();
        let raw_err = super::engine::with_shared_engine(|engine| {
            let _guard = super::engine::ActiveCancelGuard::set(Some(mid_cancel));
            engine
                .eval_ast_with_scope::<bool>(&mut scope, compiled.ast.as_ref())
                .unwrap_err()
        });
        let formatted = super::engine::format_eval_error(raw_err, "脚本失败").to_string();
        assert_eq!(formatted, "脚本执行已取消");
        assert!(!formatted.contains("HTTP 历史查询已取消"));
    }

    #[test]
    fn script_requirements_skip_raw_unless_needed() {
        assert_eq!(
            ScriptRequirements::analyze(
                r#"request.method == "POST" && response.status == 200 && response.body.contains("secret")"#
            ),
            ScriptRequirements {
                needs_raw: false,
                needs_search_text: false,
                needs_request_response: false,
            }
        );
        assert_eq!(
            ScriptRequirements::analyze(r#"request.raw.contains("POST")"#),
            ScriptRequirements {
                needs_raw: true,
                needs_search_text: false,
                needs_request_response: false,
            }
        );
        assert_eq!(
            ScriptRequirements::analyze(r#"requestResponse.contains("hello", false)"#),
            ScriptRequirements {
                needs_raw: true,
                needs_search_text: true,
                needs_request_response: true,
            }
        );
        assert_eq!(
            ScriptRequirements::analyze(r#"regex_matches(search_text, "token")"#),
            ScriptRequirements {
                needs_raw: true,
                needs_search_text: true,
                needs_request_response: false,
            }
        );
    }

    #[test]
    fn plugin_transform_offline_context_and_input_validation_fail_closed() {
        let req = neutral_request();
        let resp = neutral_response();
        let mut record = FlowRecord {
            summary: FlowSummary {
                id: Uuid::new_v4(),
                revision: 1,
                source: TrafficSource::Proxy,
                method: req.method.clone(),
                url: req.url.clone(),
                status: Some(resp.status),
                state: FlowState::Complete,
                request_bytes: req.body.len() as u64,
                response_bytes: resp.body.len() as u64,
                started_unix_ms: 0,
                elapsed_ms: 1,
            },
            request: req.clone(),
            response: Some(resp.clone()),
        };

        // 1. Offline RequestScript and test_match_and_replace_rule report clear missing-runtime error.
        let offline_err = execute_http_match_replace_script(
            r#"request.pluginTransform("lab.signer", "")"#,
            &mut record,
            false,
        )
        .unwrap_err()
        .to_string();
        assert!(
            offline_err.contains("无可用插件运行时"),
            "unexpected offline error: {offline_err}"
        );

        let rule = crate::MatchAndReplaceRule {
            id: Uuid::new_v4(),
            enabled: true,
            item_type: crate::MatchReplaceTarget::RequestScript,
            filter_script: r#"plugin_transform("lab.signer", request)"#.into(),
            ..Default::default()
        };
        let raw_req = crate::request_to_raw(&req);
        let test_err = crate::test_match_and_replace_rule(&rule, &raw_req, false)
            .unwrap_err()
            .to_string();
        assert!(
            test_err.contains("无可用插件运行时"),
            "unexpected test_match_and_replace_rule error: {test_err}"
        );

        let action_err = eval_custom_action_with_mutation(
            r#"request.plugin_transform("lab.signer", "op", #{ key: "val" })"#,
            &req,
            None,
        )
        .unwrap_err()
        .to_string();
        assert!(
            action_err.contains("无可用插件运行时"),
            "unexpected custom action offline error: {action_err}"
        );

        // 2. Non-request script contexts reject plugin_transform.
        let resp_err = execute_http_match_replace_script(
            r#"request.pluginTransform("lab.signer", "")"#,
            &mut record,
            true,
        )
        .unwrap_err()
        .to_string();
        assert!(resp_err.contains("不支持插件请求变换"), "{resp_err}");

        let filter_err = eval_http_filter_script_input(
            r#"request.pluginTransform("lab.signer"); true"#,
            &FilterScriptInput {
                method: "GET",
                url: "https://api.example.invalid/v1/items",
                status: Some(200),
                length: 0,
                request_raw: None,
                response_raw: None,
                notes: "",
                highlight: HighlightFilterState::Boolean(false),
                listener_port: None,
                in_scope: false,
                cancel: None,
            },
        )
        .unwrap_err()
        .to_string();
        assert!(filter_err.contains("不支持插件请求变换"), "{filter_err}");

        let scan_err = eval_custom_scan_check_script(
            r#"request.pluginTransform("lab.signer"); false"#,
            &req,
            &resp,
        )
        .unwrap_err()
        .to_string();
        assert!(scan_err.contains("不支持插件请求变换"), "{scan_err}");

        // 3. Input type & boundary checks.
        for bad_script in [
            r#"request.pluginTransform("")"#,
            r#"request.pluginTransform("bad/plugin")"#,
            r#"request.pluginTransform("lab.signer", "x".repeat(257))"#,
            r#"request.pluginTransform("lab.signer", "", 12345)"#,
            r#"request.pluginTransform("lab.signer", "", "c".repeat(16 * 1024 + 1))"#,
            r#"plugin_transform("lab.signer", #{})"#,
            r#"plugin_transform(123, request)"#,
            r#"request.pluginTransform("lab.signer", 123)"#,
        ] {
            let mut rec = record.clone();
            assert!(
                execute_http_match_replace_script(bad_script, &mut rec, false).is_err(),
                "expected error for script: {bad_script}"
            );
        }

        // 4. Anti-recursion header & Plugin traffic source fail closed.
        let mut recursive_rec = record.clone();
        recursive_rec.request.headers.push(Header {
            name: "x-mio-plugin-depth".into(),
            value: b"1".to_vec(),
        });
        let depth_err = execute_http_match_replace_script(
            r#"request.pluginTransform("lab.signer")"#,
            &mut recursive_rec,
            false,
        )
        .unwrap_err()
        .to_string();
        assert!(depth_err.contains("递归"), "{depth_err}");

        let mut plugin_src_rec = record.clone();
        plugin_src_rec.summary.source = TrafficSource::Plugin("lab.other".into());
        let src_err = execute_http_match_replace_script(
            r#"request.pluginTransform("lab.signer")"#,
            &mut plugin_src_rec,
            false,
        )
        .unwrap_err()
        .to_string();
        assert!(src_err.contains("递归"), "{src_err}");

        // 5. Result validation rejects external spill, inconsistent modified flags, and syncs Content-Length.
        let mut spilled_dto: mio_plugin_api::protocol::RequestDto = req.clone().into();
        spilled_dto.body.clear();
        spilled_dto.body_omitted = true;
        spilled_dto.original_body_len = 1024;
        spilled_dto.body_file_path = "/tmp/spill.bin".into();
        assert!(
            super::plugin_transform::validate_transform_result(
                &req,
                mio_plugin_api::protocol::RequestTransformResult {
                    modified: true,
                    request: Some(spilled_dto),
                    status_message: String::new(),
                    log_line: String::new(),
                },
            )
            .is_err()
        );
        assert!(
            super::plugin_transform::validate_transform_result(
                &req,
                mio_plugin_api::protocol::RequestTransformResult {
                    modified: false,
                    request: Some(req.clone().into()),
                    status_message: String::new(),
                    log_line: String::new(),
                },
            )
            .is_err()
        );
        let mut updated_req = req.clone();
        updated_req.body = b"updated-body-123".to_vec();
        let (validated, was_mod) = super::plugin_transform::validate_transform_result(
            &req,
            mio_plugin_api::protocol::RequestTransformResult {
                modified: true,
                request: Some(updated_req.into()),
                status_message: "ok".into(),
                log_line: String::new(),
            },
        )
        .unwrap();
        assert!(was_mod);
        assert!(validated.headers.iter().any(|h| {
            h.name.eq_ignore_ascii_case("content-length") && h.value == b"16"
        }));
    }

    #[test]
    fn test_match_and_replace_rule_with_transformer_uses_hub_and_enforces_guardrails() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        let project = mio_plugin_api::ProjectKey {
            id: Uuid::new_v4(),
            generation: 1,
        };
        let runtime_cancel = CancellationToken::new();
        let dispatch_calls = Arc::new(AtomicUsize::new(0));
        let dedup_marks = Arc::new(AtomicUsize::new(0));
        let calls_ref = Arc::clone(&dispatch_calls);
        let dedup_ref = Arc::clone(&dedup_marks);
        let hub = super::plugin_transform::PluginRequestTransformHub::with_dedup_hook(
            runtime_cancel.clone(),
            Arc::new(move |invocation| {
                let calls = Arc::clone(&calls_ref);
                Box::pin(async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    assert_eq!(invocation.project, project);
                    assert_eq!(invocation.source, TrafficSource::Proxy);
                    match invocation.plugin_id.as_str() {
                        "lab.signer" => {
                            let tag = serde_json::from_str::<serde_json::Value>(&invocation.config)
                                .ok()
                                .and_then(|v| {
                                    v.get("tag").and_then(|t| t.as_str()).map(str::to_owned)
                                })
                                .unwrap_or_else(|| "default".to_owned());
                            let mut req = invocation.request;
                            req.headers
                                .retain(|h| !h.name.eq_ignore_ascii_case("x-lab-preview"));
                            req.headers.push(Header {
                                name: "X-Lab-Preview".into(),
                                value: format!("{}:{tag}", invocation.transform_id).into_bytes(),
                            });
                            req.body = format!("signed:{tag}").into_bytes();
                            let body_len = req.body.len().to_string().into_bytes();
                            req.headers
                                .retain(|h| !h.name.eq_ignore_ascii_case("content-length"));
                            req.headers.push(Header {
                                name: "Content-Length".into(),
                                value: body_len,
                            });
                            Ok(super::plugin_transform::TransformOutcome {
                                request: req,
                                modified: true,
                            })
                        }
                        "lab.fail" => Err(anyhow::anyhow!("mock plugin transform failed")),
                        "lab.slow" => {
                            invocation.cancel.cancelled().await;
                            Err(anyhow::anyhow!("mock plugin cancelled"))
                        }
                        other => Err(anyhow::anyhow!("unknown mock plugin: {other}")),
                    }
                })
            }),
            Arc::new(move |_, _, _| {
                dedup_ref.fetch_add(1, Ordering::SeqCst);
            }),
        );
        let transformer = hub.for_project(project);
        let req = neutral_request();
        let raw_req = crate::request_to_raw(&req);
        let resp = neutral_response();
        let raw_resp = crate::response_to_raw(&resp);

        // 1. RequestScript succeeds via transformer hub and updates headers/body/Content-Length.
        let sign_rule = crate::MatchAndReplaceRule {
            id: Uuid::new_v4(),
            enabled: true,
            item_type: crate::MatchReplaceTarget::RequestScript,
            filter_script: r#"request.pluginTransform("lab.signer", "rewrite", #{ tag: "demo" })"#
                .into(),
            ..Default::default()
        };
        let call_cancel = CancellationToken::new();
        let preview = crate::test_match_and_replace_rule_with_transformer(
            &sign_rule,
            &raw_req,
            false,
            Some(&transformer),
            Some(&call_cancel),
        )
        .unwrap();
        let preview_str = String::from_utf8(preview).unwrap();
        assert!(
            preview_str.contains("X-Lab-Preview: rewrite:demo\r\n"),
            "preview missing transformed header: {preview_str}"
        );
        assert!(
            preview_str.contains("Content-Length: 11\r\n"),
            "preview missing updated Content-Length: {preview_str}"
        );
        assert!(
            preview_str.ends_with("\r\n\r\nsigned:demo"),
            "preview missing transformed body: {preview_str}"
        );
        assert_eq!(dispatch_calls.load(Ordering::SeqCst), 1);

        // 2. Offline old entry and transformer=None still report missing plugin runtime.
        let offline_err = crate::test_match_and_replace_rule(&sign_rule, &raw_req, false)
            .unwrap_err()
            .to_string();
        assert!(
            offline_err.contains("无可用插件运行时"),
            "unexpected offline error: {offline_err}"
        );
        let none_err = crate::test_match_and_replace_rule_with_transformer(
            &sign_rule,
            &raw_req,
            false,
            None,
            None,
        )
        .unwrap_err()
        .to_string();
        assert!(
            none_err.contains("无可用插件运行时"),
            "unexpected transformer=None error: {none_err}"
        );

        // 3. ResponseScript still forbids pluginTransform even when a transformer is passed,
        //    while normal response scripts continue to work.
        let resp_transform_rule = crate::MatchAndReplaceRule {
            id: Uuid::new_v4(),
            enabled: true,
            item_type: crate::MatchReplaceTarget::ResponseScript,
            filter_script: r#"request.pluginTransform("lab.signer", "rewrite")"#.into(),
            ..Default::default()
        };
        let resp_err = crate::test_match_and_replace_rule_with_transformer(
            &resp_transform_rule,
            &raw_resp,
            true,
            Some(&transformer),
            Some(&call_cancel),
        )
        .unwrap_err()
        .to_string();
        assert!(
            resp_err.contains("不支持插件请求变换"),
            "unexpected response script transform error: {resp_err}"
        );
        let resp_ok_rule = crate::MatchAndReplaceRule {
            id: Uuid::new_v4(),
            enabled: true,
            item_type: crate::MatchReplaceTarget::ResponseScript,
            filter_script: r#"response.headers["X-Lab-Resp"] = "ok"; response"#.into(),
            ..Default::default()
        };
        let resp_preview = crate::test_match_and_replace_rule_with_transformer(
            &resp_ok_rule,
            &raw_resp,
            true,
            Some(&transformer),
            Some(&call_cancel),
        )
        .unwrap();
        let resp_preview_str = String::from_utf8(resp_preview).unwrap();
        assert!(
            resp_preview_str.contains("X-Lab-Resp: ok\r\n"),
            "unexpected response preview: {resp_preview_str}"
        );

        // 4. Plugin error propagates cleanly.
        let fail_rule = crate::MatchAndReplaceRule {
            id: Uuid::new_v4(),
            enabled: true,
            item_type: crate::MatchReplaceTarget::RequestScript,
            filter_script: r#"request.pluginTransform("lab.fail", "")"#.into(),
            ..Default::default()
        };
        let fail_err = crate::test_match_and_replace_rule_with_transformer(
            &fail_rule,
            &raw_req,
            false,
            Some(&transformer),
            Some(&call_cancel),
        )
        .unwrap_err()
        .to_string();
        assert!(
            fail_err.contains("mock plugin transform failed"),
            "unexpected plugin error: {fail_err}"
        );

        // 5. Pre-cancelled and mid-flight cancelled tokens abort cleanly.
        let pre_cancelled = CancellationToken::new();
        pre_cancelled.cancel();
        let pre_err = crate::test_match_and_replace_rule_with_transformer(
            &sign_rule,
            &raw_req,
            false,
            Some(&transformer),
            Some(&pre_cancelled),
        )
        .unwrap_err()
        .to_string();
        assert!(
            pre_err.contains("已取消"),
            "unexpected pre-cancel error: {pre_err}"
        );

        let slow_rule = crate::MatchAndReplaceRule {
            id: Uuid::new_v4(),
            enabled: true,
            item_type: crate::MatchReplaceTarget::RequestScript,
            filter_script: r#"request.pluginTransform("lab.slow", "")"#.into(),
            ..Default::default()
        };
        let mid_cancel = CancellationToken::new();
        let trigger = mid_cancel.clone();
        let canceller = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(30));
            trigger.cancel();
        });
        let started = std::time::Instant::now();
        let slow_err = crate::test_match_and_replace_rule_with_transformer(
            &slow_rule,
            &raw_req,
            false,
            Some(&transformer),
            Some(&mid_cancel),
        )
        .unwrap_err()
        .to_string();
        canceller.join().unwrap();
        assert!(
            slow_err.contains("已取消"),
            "unexpected mid-flight cancel error: {slow_err}"
        );
        assert!(
            started.elapsed() < std::time::Duration::from_secs(2),
            "cancellation waited too long: {:?}",
            started.elapsed()
        );

        assert_eq!(
            dedup_marks.load(Ordering::SeqCst),
            0,
            "rule preview must never mark live proxy dedup"
        );
        runtime_cancel.cancel();
        hub.shutdown();
    }

    #[test]
    fn plugin_transform_guard_nesting_shutdown_copy_isolation_loop_and_deadline_work() {
        use std::{
            collections::VecDeque,
            sync::{
                Arc,
                atomic::{AtomicUsize, Ordering},
            },
            time::{Duration, Instant},
        };

        // 1. Nested ActiveTransformGuard::finish() must NOT erase restored outer context.
        let outer_guard = super::plugin_transform::ActiveTransformGuard::enter(
            super::plugin_transform::ActiveTransformContext {
                transformer: None,
                source: TrafficSource::Proxy,
                deadline: None,
                allow_plugin_transform: true,
                initial_request: Some(neutral_request()),
                initial_raw: None,
                snapshots: VecDeque::new(),
            },
        );
        {
            let inner_guard = super::plugin_transform::ActiveTransformGuard::enter(
                super::plugin_transform::ActiveTransformContext::disabled(TrafficSource::Scanner),
            );
            let inner_ctx = inner_guard.finish().expect("inner context existed");
            assert!(!inner_ctx.allow_plugin_transform);
        }
        let outer_still_present = super::plugin_transform::with_active_transform_context(|ctx| {
            ctx.as_ref().is_some_and(|c| c.allow_plugin_transform)
        });
        assert!(
            outer_still_present,
            "inner finish()+Drop must preserve restored outer ActiveTransformContext"
        );
        let _ = outer_guard.finish();

        // 2. Copy isolation (free-function probe must not pollute base_request or drop local path edits),
        //    >32 chained transforms + trailing header edit, deadline timeout wording, and permanent shutdown.
        let project = mio_plugin_api::ProjectKey {
            id: Uuid::new_v4(),
            generation: 1,
        };
        let runtime_cancel = CancellationToken::new();
        let dispatch_calls = Arc::new(AtomicUsize::new(0));
        let calls_ref = Arc::clone(&dispatch_calls);
        let hub = super::plugin_transform::PluginRequestTransformHub::new(
            runtime_cancel.clone(),
            Arc::new(move |invocation| {
                let calls = Arc::clone(&calls_ref);
                Box::pin(async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    let mut req = invocation.request;
                    match invocation.plugin_id.as_str() {
                        "lab.alt" => {
                            req.url = "https://other.example.invalid/alt".into();
                            req.body = b"alt-body".to_vec();
                            req.trailers.push(Header {
                                name: "X-Alt-Trailer".into(),
                                value: b"leaked".to_vec(),
                            });
                            Ok(super::plugin_transform::TransformOutcome {
                                request: req,
                                modified: true,
                            })
                        }
                        "lab.step" => {
                            req.headers
                                .retain(|h| !h.name.eq_ignore_ascii_case("x-step"));
                            req.headers.push(Header {
                                name: "X-Step".into(),
                                value: invocation.transform_id.into_bytes(),
                            });
                            Ok(super::plugin_transform::TransformOutcome {
                                request: req,
                                modified: true,
                            })
                        }
                        "lab.hang" => {
                            invocation.cancel.cancelled().await;
                            Err(anyhow::anyhow!("cancelled"))
                        }
                        other => Err(anyhow::anyhow!("unknown mock plugin: {other}")),
                    }
                })
            }),
        );
        let transformer = hub.for_project(project);

        // 2a. Match & Replace: calling plugin_transform on a copy and ignoring it must not pollute
        //     original request trailers/body or break `request.path = "/local-edit"`.
        let mut req = neutral_request();
        req.trailers.push(Header {
            name: "X-Orig-Trailer".into(),
            value: b"keep".to_vec(),
        });
        let mut record = FlowRecord {
            summary: FlowSummary {
                id: Uuid::new_v4(),
                revision: 1,
                source: TrafficSource::Proxy,
                method: req.method.clone(),
                url: req.url.clone(),
                status: None,
                state: FlowState::Pending,
                request_bytes: req.body.len() as u64,
                response_bytes: 0,
                started_unix_ms: 0,
                elapsed_ms: 0,
            },
            request: req.clone(),
            response: None,
        };
        let (changed, applied_plugins) = execute_http_match_replace_script_detailed(
            r#"
            let probe = request;
            let _alt = plugin_transform("lab.alt", probe);
            request.path = "/local-edit";
            request
            "#,
            &mut record,
            false,
            Some(ScriptTransformContext {
                transformer: Some(&transformer),
                source: TrafficSource::Proxy,
                cancel: None,
                deadline: None,
            }),
        )
        .unwrap();
        assert!(changed);
        assert!(
            applied_plugins.is_empty(),
            "ignored free-function copy transform must not mark plugin as applied: {applied_plugins:?}"
        );
        assert_eq!(
            record.request.url, "https://api.example.invalid/local-edit?page=1",
            "local path edit must not be dropped by copy transform"
        );
        assert_eq!(record.request.body, req.body);
        assert_eq!(record.request.trailers, req.trailers);

        // 2b. Custom action: ignored copy transform leaves updated_request as None.
        let action_out = eval_custom_action_with_transformer(
            r#"let _alt = plugin_transform("lab.alt", request); "peek""#,
            &req,
            None,
            Some(&transformer),
            None,
        )
        .unwrap();
        assert_eq!(action_out.output, "peek");
        assert!(
            action_out.updated_request.is_none(),
            "ignored free-function transform must not produce updated_request"
        );

        // 2c. >32 chained transforms followed by structured header edit preserves trailing edits.
        let mut loop_rec = FlowRecord {
            summary: record.summary.clone(),
            request: req.clone(),
            response: None,
        };
        let (loop_changed, loop_plugins) = execute_http_match_replace_script_detailed(
            r#"
            for i in 0..40 {
                request.pluginTransform("lab.step", i.to_string());
            }
            request.setHeader("X-After-Loop", "kept");
            request
            "#,
            &mut loop_rec,
            false,
            Some(ScriptTransformContext {
                transformer: Some(&transformer),
                source: TrafficSource::Proxy,
                cancel: None,
                deadline: None,
            }),
        )
        .unwrap();
        assert!(loop_changed);
        assert_eq!(loop_plugins, vec!["lab.step".to_owned()]);
        assert!(loop_rec.request.headers.iter().any(|h| {
            h.name.eq_ignore_ascii_case("x-step") && h.value == b"39"
        }));
        assert!(loop_rec.request.headers.iter().any(|h| {
            h.name.eq_ignore_ascii_case("x-after-loop") && h.value == b"kept"
        }));

        // 2d. Deadline shorter than 5s reports deadline wording, not "5 秒".
        let mut dl_rec = FlowRecord {
            summary: record.summary.clone(),
            request: req.clone(),
            response: None,
        };
        let dl_err = execute_http_match_replace_script_with_context(
            r#"request.pluginTransform("lab.hang")"#,
            &mut dl_rec,
            false,
            Some(ScriptTransformContext {
                transformer: Some(&transformer),
                source: TrafficSource::Proxy,
                cancel: None,
                deadline: Some(Instant::now() + Duration::from_millis(60)),
            }),
        )
        .unwrap_err()
        .to_string();
        assert!(
            dl_err.contains("截止时间") && !dl_err.contains("5 秒"),
            "deadline-bounded timeout should mention deadline, got: {dl_err}"
        );

        // 2e. hub.shutdown() permanently closes bridge even if runtime_cancel is NOT cancelled.
        let calls_before_shutdown = dispatch_calls.load(Ordering::SeqCst);
        hub.shutdown();
        let after_shutdown_err = transform_request_sync(
            Some(&transformer),
            "lab.step",
            &req,
            TrafficSource::Proxy,
            "after",
            "",
        )
        .unwrap_err()
        .to_string();
        assert!(
            after_shutdown_err.contains("已停止"),
            "shutdown hub must reject new calls without respawning: {after_shutdown_err}"
        );
        assert_eq!(dispatch_calls.load(Ordering::SeqCst), calls_before_shutdown);
        runtime_cancel.cancel();
    }
}
