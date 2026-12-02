use std::{
    collections::BTreeSet,
    fs,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

use mio_plugin_api::{
    Header, HttpRequest, HttpVersion, ProjectKey, TrafficSource, Uuid,
    protocol::{ChannelIdentity, HeaderDto, HookAction, HttpHookCall, HttpHookResult, Permission},
};
use mio_plugin_sdk::protocol::{RequestTransformCall, RequestTransformResult};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    sync::mpsc,
};
use tokio_util::sync::CancellationToken;

use super::*;

#[cfg(windows)]
const NATIVE_MAGIC: [u8; 4] = [b'M', b'Z', 0, 0];
#[cfg(not(windows))]
const NATIVE_MAGIC: [u8; 4] = [0xcf, 0xfa, 0xed, 0xfe];

struct BlockingReader(tokio::io::DuplexStream, tokio::runtime::Handle);

impl std::io::Read for BlockingReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        use tokio::io::AsyncReadExt;
        self.1.block_on(self.0.read(buf))
    }
}

struct BlockingWriter(tokio::io::DuplexStream, tokio::runtime::Handle);

impl std::io::Write for BlockingWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        use tokio::io::AsyncWriteExt;
        self.1.block_on(self.0.write(buf))
    }

    fn flush(&mut self) -> std::io::Result<()> {
        use tokio::io::AsyncWriteExt;
        self.1.block_on(self.0.flush())
    }
}

struct LabTransformPlugin {
    id: String,
    http_hook_calls: Arc<AtomicUsize>,
    transform_calls: Arc<AtomicUsize>,
    implement_transform: bool,
}

impl mio_plugin_sdk::MioPlugin for LabTransformPlugin {
    fn id(&self) -> &str {
        &self.id
    }

    fn version(&self) -> &str {
        "1.0.0"
    }

    fn on_http_hook(
        &mut self,
        _ctx: &mut dyn mio_plugin_sdk::HostClient,
        call: HttpHookCall,
    ) -> Result<HttpHookResult, String> {
        if call.response_stage {
            return Ok(HttpHookResult {
                action: HookAction::Pass as i32,
                request: None,
                response: None,
            });
        }
        self.http_hook_calls.fetch_add(1, Ordering::SeqCst);
        let mut req = call.request.ok_or("missing request")?;
        req.headers.push(HeaderDto {
            name: "X-Hook-Applied".into(),
            value: b"yes".to_vec(),
        });
        Ok(HttpHookResult {
            action: HookAction::Modify as i32,
            request: Some(req),
            response: None,
        })
    }

    fn on_request_transform(
        &mut self,
        _ctx: &mut dyn mio_plugin_sdk::HostClient,
        call: RequestTransformCall,
    ) -> Result<RequestTransformResult, String> {
        if !self.implement_transform {
            return Err("plugin does not support request transforms".into());
        }
        self.transform_calls.fetch_add(1, Ordering::SeqCst);
        let mut req = call.request.ok_or("missing request")?;
        match call.transform_id.as_str() {
            "" | "rewrite" => {
                let tag = if call.config.is_empty() {
                    "default".to_owned()
                } else {
                    serde_json::from_str::<serde_json::Value>(&call.config)
                        .ok()
                        .and_then(|v| v.get("tag").and_then(|t| t.as_str()).map(str::to_owned))
                        .unwrap_or_else(|| call.config.clone())
                };
                req.headers.retain(|h| !h.name.eq_ignore_ascii_case("x-lab-tag"));
                req.headers.push(HeaderDto {
                    name: "X-Lab-Tag".into(),
                    value: tag.as_bytes().to_vec(),
                });
                req.headers.push(HeaderDto {
                    name: "X-Lab-Op".into(),
                    value: if call.transform_id.is_empty() {
                        b"default".to_vec()
                    } else {
                        call.transform_id.as_bytes().to_vec()
                    },
                });
                if req.method == "POST" {
                    req.body = format!("transformed:{tag}").into_bytes();
                }
                Ok(RequestTransformResult {
                    modified: true,
                    request: Some(req),
                    status_message: "transformed".into(),
                    log_line: "ok".into(),
                })
            }
            "full_shape" => {
                req.method = "PUT".into();
                req.url = "https://updated.example.invalid/v2/items?mode=signed".into();
                req.headers.push(HeaderDto {
                    name: "X-Shape".into(),
                    value: b"updated".to_vec(),
                });
                req.body = b"new-payload".to_vec();
                Ok(RequestTransformResult {
                    modified: true,
                    request: Some(req),
                    status_message: "shape updated".into(),
                    log_line: "shape".into(),
                })
            }
            "noop" => Ok(RequestTransformResult {
                modified: false,
                request: None,
                status_message: "unchanged".into(),
                log_line: "noop".into(),
            }),
            "fail" => Err("simulated transform failure".into()),
            "bad_url" => {
                req.url = "not-a-valid-url".into();
                Ok(RequestTransformResult {
                    modified: true,
                    request: Some(req),
                    status_message: String::new(),
                    log_line: String::new(),
                })
            }
            "sleep" => {
                std::thread::sleep(Duration::from_millis(450));
                Ok(RequestTransformResult {
                    modified: false,
                    request: None,
                    status_message: "slow".into(),
                    log_line: String::new(),
                })
            }
            other => Err(format!("unknown transform_id: {other}")),
        }
    }
}

fn write_manifest(dir: &Path, id: &str, perms: &[&str], contribs: &[&str]) {
    fs::create_dir_all(dir).unwrap();
    let entry = dir.join("lab-worker");
    fs::write(&entry, NATIVE_MAGIC).unwrap();
    #[cfg(unix)]
    fs::set_permissions(&entry, fs::Permissions::from_mode(0o755)).unwrap();
    let manifest = serde_json::json!({
        "id": id,
        "version": "1.0.0",
        "api_version": 1,
        "engine": "native",
        "entry": "lab-worker",
        "permissions": perms,
        "contributions": contribs,
    });
    fs::write(
        dir.join("manifest.json"),
        serde_json::to_vec(&manifest).unwrap(),
    )
    .unwrap();
}

async fn attach_plugin(
    state: &mut State,
    dir: &Path,
    id: &str,
    manifest_perms: &[&str],
    granted_perms: Vec<Permission>,
    contribs: &[&str],
    implement_transform: bool,
) -> (
    Uuid,
    Arc<AtomicUsize>,
    Arc<AtomicUsize>,
    std::thread::JoinHandle<()>,
) {
    write_manifest(dir, id, manifest_perms, contribs);
    let package = VerifiedPackage::read(dir).unwrap();
    let identity = ChannelIdentity {
        instance_id: Uuid::new_v4(),
        project: state.project,
    };
    let (host_tx, worker_rx) = tokio::io::duplex(64 * 1024);
    let (worker_tx, host_rx) = tokio::io::duplex(64 * 1024);
    let rt_handle = tokio::runtime::Handle::current();
    let http_calls = Arc::new(AtomicUsize::new(0));
    let transform_calls = Arc::new(AtomicUsize::new(0));
    let plugin_http = Arc::clone(&http_calls);
    let plugin_tx = Arc::clone(&transform_calls);
    let plugin_id = id.to_owned();
    let thread = std::thread::spawn(move || {
        let mut plugin = LabTransformPlugin {
            id: plugin_id,
            http_hook_calls: plugin_http,
            transform_calls: plugin_tx,
            implement_transform,
        };
        let _ = mio_plugin_sdk::run_with_io(
            BlockingReader(worker_rx, rt_handle.clone()),
            BlockingWriter(worker_tx, rt_handle),
            &mut plugin,
        );
    });
    let grants_set: BTreeSet<Permission> = granted_perms.iter().copied().collect();
    let (worker, service_rx) = crate::plugins::spawn_test_duplex_supervisor(
        identity,
        package.manifest.clone(),
        grants_set,
        host_tx,
        host_rx,
    )
    .await
    .unwrap();
    let panel = worker.initial_panel.clone();
    let info = LoadedPlugin {
        identity,
        directory: package.directory.clone(),
        manifest: package.manifest.clone(),
        grants: granted_perms,
        tab_id: None,
    };
    let manifest_modified = package.manifest_modified;
    let manifest_size = package.manifest_bytes.len() as u64;
    let entry_modified = package.modified;
    let entry_size = package.executable_size;
    state.plugins.instances.insert(
        identity.instance_id,
        Instance {
            worker,
            services: service_rx,
            package,
            manifest_modified,
            manifest_size,
            entry_modified,
            entry_size,
            auto_reload: false,
            hook_filter: PluginHookFilter::default(),
            hook_counters: Arc::new(PluginHookCounters::default()),
            info,
            panel,
            resources: HashMap::new(),
        },
    );
    state.plugins.order.push(identity.instance_id);
    state.sync_proxy_plugin_hooks();
    (identity.instance_id, http_calls, transform_calls, thread)
}

fn sample_record(url: &str) -> FlowRecord {
    let request = HttpRequest {
        method: "POST".into(),
        url: url.into(),
        version: HttpVersion::Http11,
        headers: vec![
            Header {
                name: "Host".into(),
                value: b"api.example.invalid".to_vec(),
            },
            Header {
                name: "Content-Length".into(),
                value: b"5".to_vec(),
            },
        ],
        body: b"hello".to_vec(),
        trailers: Vec::new(),
    };
    FlowRecord {
        summary: FlowSummary {
            id: Uuid::new_v4(),
            revision: 1,
            source: TrafficSource::Proxy,
            method: request.method.clone(),
            url: request.url.clone(),
            status: None,
            state: FlowState::Pending,
            request_bytes: request.body.len() as u64,
            response_bytes: 0,
            started_unix_ms: 0,
            elapsed_ms: 0,
        },
        request,
        response: None,
    }
}

#[tokio::test]
async fn request_transform_script_apis_errors_isolation_and_disabled_flags() {
    // Runs on a single-threaded current_thread runtime to prove the transform bridge never
    // deadlocks the Tokio reactor when invoked from synchronous Rhai scripts via spawn_blocking.
    let temp = tempfile::tempdir().unwrap();
    let (events, _rx) = mpsc::channel(128);
    let mut state = State::new(events, CancellationToken::new()).unwrap();

    let (ok_inst, _ok_http, ok_calls, ok_thread) = attach_plugin(
        &mut state,
        &temp.path().join("ok"),
        "lab.transform",
        &["traffic.modify"],
        vec![Permission::TrafficModify],
        &["suite_panel", "request_transform"],
        true,
    )
    .await;
    let (_no_contrib_inst, _, _, no_contrib_thread) = attach_plugin(
        &mut state,
        &temp.path().join("no_contrib"),
        "lab.no_contrib",
        &["traffic.modify"],
        vec![Permission::TrafficModify],
        &["suite_panel", "http_hook"],
        true,
    )
    .await;
    let (_no_perm_inst, _, _, no_perm_thread) = attach_plugin(
        &mut state,
        &temp.path().join("no_perm"),
        "lab.no_perm",
        &["traffic.modify"],
        vec![],
        &["suite_panel", "request_transform"],
        true,
    )
    .await;
    let (_unimpl_inst, _, _, unimpl_thread) = attach_plugin(
        &mut state,
        &temp.path().join("unimpl"),
        "lab.unimpl",
        &["traffic.modify"],
        vec![Permission::TrafficModify],
        &["suite_panel", "request_transform"],
        false,
    )
    .await;

    let transformer = state.request_transform_resolver();

    // 1. Free function (default empty transform_id) + method styles + all 10 request map fields + Content-Length sync.
    let mut rec_free = sample_record("https://api.example.invalid/v1/echo");
    let tx = transformer.clone();
    let changed = tokio::task::spawn_blocking(move || {
        let changed = crate::execute_http_match_replace_script_with_transformer(
            r#"plugin_transform("lab.transform", request)"#,
            &mut rec_free,
            false,
            Some(&tx),
            None,
        )?;
        Ok::<_, anyhow::Error>((changed, rec_free))
    })
    .await
    .unwrap()
    .unwrap();
    assert!(changed.0);
    assert_eq!(changed.1.request.body, b"transformed:default");
    assert!(changed.1.request.headers.iter().any(|h| {
        h.name.eq_ignore_ascii_case("content-length") && h.value == b"19"
    }));
    assert!(changed.1.request.headers.iter().any(|h| {
        h.name.eq_ignore_ascii_case("x-lab-op") && h.value == b"default"
    }));

    // 2. Method-style pluginTransform updates all fields in-place and preserves subsequent script edits.
    let mut rec_method = sample_record("https://api.example.invalid/v1/shape");
    let tx = transformer.clone();
    let shaped = tokio::task::spawn_blocking(move || {
        let changed = crate::execute_http_match_replace_script_with_transformer(
            r#"
            request.pluginTransform("lab.transform", "full_shape");
            if request.method != "PUT" || request.host != "updated.example.invalid" || request.path != "/v2/items" || request.query != "mode=signed" || request.path_with_query != "/v2/items?mode=signed" || !request.raw.contains("X-Shape: updated") {
                throw "request map fields not synced in place";
            }
            request.setHeader("X-After-Transform", "preserved");
            "#,
            &mut rec_method,
            false,
            Some(&tx),
            None,
        )?;
        Ok::<_, anyhow::Error>((changed, rec_method))
    })
    .await
    .unwrap()
    .unwrap();
    assert!(shaped.0);
    assert_eq!(shaped.1.request.method, "PUT");
    assert_eq!(
        shaped.1.request.url,
        "https://updated.example.invalid/v2/items?mode=signed"
    );
    assert_eq!(shaped.1.request.body, b"new-payload");
    assert!(shaped.1.request.headers.iter().any(|h| {
        h.name.eq_ignore_ascii_case("x-after-transform") && h.value == b"preserved"
    }));
    assert!(shaped.1.request.headers.iter().any(|h| {
        h.name.eq_ignore_ascii_case("content-length") && h.value == b"11"
    }));

    // 3. Unmodified (modified = false) returns original request untouched.
    let mut rec_noop = sample_record("https://api.example.invalid/v1/noop");
    let original_noop = rec_noop.request.clone();
    let tx = transformer.clone();
    let noop_res = tokio::task::spawn_blocking(move || {
        let changed = crate::execute_http_match_replace_script_with_transformer(
            r#"request.plugin_transform("lab.transform", "noop", #{ tag: "ignored" });"#,
            &mut rec_noop,
            false,
            Some(&tx),
            None,
        )?;
        Ok::<_, anyhow::Error>((changed, rec_noop))
    })
    .await
    .unwrap()
    .unwrap();
    assert!(!noop_res.0);
    assert_eq!(noop_res.1.request, original_noop);

    // 4. Repeater Custom Action with live transformer.
    let base_req = sample_record("https://api.example.invalid/v1/repeater").request;
    let tx = transformer.clone();
    let custom_out = tokio::task::spawn_blocking(move || {
        crate::eval_custom_action_with_transformer(
            r#"
            request.pluginTransform("lab.transform", "rewrite", #{ tag: "repeater" });
            print("done:" + request.headerValue("X-Lab-Tag"));
            "#,
            &base_req,
            None,
            Some(&tx),
            None,
        )
    })
    .await
    .unwrap()
    .unwrap();
    assert_eq!(custom_out.output, "done:repeater");
    let updated_rep = custom_out.updated_request.expect("request mutated");
    assert_eq!(updated_rep.body, b"transformed:repeater");

    // 5. Fail-Closed error cases: unknown, missing contrib, missing permission, unimplemented,
    // plugin Err, illegal URL return, cancellation, and deadline timeout.
    for (script, expected_substr) in [
        (r#"request.pluginTransform("lab.missing")"#, "未找到"),
        (r#"request.pluginTransform("lab.no_contrib")"#, "request_transform"),
        (r#"request.pluginTransform("lab.no_perm")"#, "traffic.modify"),
        (r#"request.pluginTransform("lab.unimpl")"#, "request transforms"),
        (r#"request.pluginTransform("lab.transform", "fail")"#, "simulated transform failure"),
        (r#"request.pluginTransform("lab.transform", "bad_url")"#, "无效"),
    ] {
        let mut rec = sample_record("https://api.example.invalid/v1/err");
        let tx = transformer.clone();
        let script_owned = script.to_owned();
        let err = tokio::task::spawn_blocking(move || {
            crate::execute_http_match_replace_script_with_transformer(
                &script_owned,
                &mut rec,
                false,
                Some(&tx),
                None,
            )
            .unwrap_err()
            .to_string()
        })
        .await
        .unwrap();
        assert!(
            err.contains(expected_substr),
            "script `{script}` expected `{expected_substr}`, got `{err}`"
        );
    }

    // Cancellation fails closed.
    let cancel = CancellationToken::new();
    cancel.cancel();
    let mut rec_cancel = sample_record("https://api.example.invalid/v1/cancel");
    let tx = transformer.clone();
    let cancel_err = tokio::task::spawn_blocking(move || {
        crate::execute_http_match_replace_script_with_transformer(
            r#"request.pluginTransform("lab.transform", "rewrite")"#,
            &mut rec_cancel,
            false,
            Some(&tx),
            Some(&cancel),
        )
        .unwrap_err()
        .to_string()
    })
    .await
    .unwrap();
    assert!(cancel_err.contains("取消"), "{cancel_err}");

    // Deadline timeout fails closed on slow worker.
    let mut rec_slow = sample_record("https://api.example.invalid/v1/slow");
    let tx = transformer.clone();
    let slow_err = tokio::task::spawn_blocking(move || {
        let ctx = crate::http::mio_script::ScriptTransformContext {
            transformer: Some(&tx),
            source: TrafficSource::Proxy,
            cancel: None,
            deadline: Some(std::time::Instant::now() + Duration::from_millis(80)),
        };
        crate::http::mio_script::execute_http_match_replace_script_with_context(
            r#"request.pluginTransform("lab.transform", "sleep")"#,
            &mut rec_slow,
            false,
            Some(ctx),
        )
        .unwrap_err()
        .to_string()
    })
    .await
    .unwrap();
    assert!(
        slow_err.contains("截止时间") && !slow_err.contains("5 秒"),
        "unexpected deadline timeout error: {slow_err}"
    );

    // 6. extensions_disabled = true blocks request transforms immediately.
    state.extensions_disabled = true;
    state.sync_request_transform_routes();
    let mut rec_disabled = sample_record("https://api.example.invalid/v1/disabled");
    let tx = transformer.clone();
    let disabled_err = tokio::task::spawn_blocking(move || {
        crate::execute_http_match_replace_script_with_transformer(
            r#"request.pluginTransform("lab.transform")"#,
            &mut rec_disabled,
            false,
            Some(&tx),
            None,
        )
        .unwrap_err()
        .to_string()
    })
    .await
    .unwrap();
    assert!(disabled_err.contains("Disable extensions"), "{disabled_err}");
    state.extensions_disabled = false;
    state.sync_request_transform_routes();

    // 7. Project isolation: transformer bound to a different ProjectKey is rejected.
    let stale_project = ProjectKey {
        id: Uuid::new_v4(),
        generation: 99,
    };
    let stale_tx = state.request_transform_hub().for_project(stale_project);
    let mut rec_iso = sample_record("https://api.example.invalid/v1/iso");
    let iso_err = tokio::task::spawn_blocking(move || {
        crate::execute_http_match_replace_script_with_transformer(
            r#"request.pluginTransform("lab.transform")"#,
            &mut rec_iso,
            false,
            Some(&stale_tx),
            None,
        )
        .unwrap_err()
        .to_string()
    })
    .await
    .unwrap();
    assert!(iso_err.contains("项目已切换"), "{iso_err}");

    // 8. Disabling/unloading target plugin removes it from routing immediately.
    let _ = state.take_plugin_family(ok_inst, "test disable");
    let mut rec_unloaded = sample_record("https://api.example.invalid/v1/unloaded");
    let tx = transformer.clone();
    let unloaded_err = tokio::task::spawn_blocking(move || {
        crate::execute_http_match_replace_script_with_transformer(
            r#"request.pluginTransform("lab.transform")"#,
            &mut rec_unloaded,
            false,
            Some(&tx),
            None,
        )
        .unwrap_err()
        .to_string()
    })
    .await
    .unwrap();
    assert!(unloaded_err.contains("未找到"), "{unloaded_err}");
    assert!(ok_calls.load(Ordering::SeqCst) >= 4);

    state.stop_plugins().await.unwrap();
    state.plugins.transform_hub.shutdown();
    for handle in [ok_thread, no_contrib_thread, no_perm_thread, unimpl_thread] {
        let _ = handle.join();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn proxy_match_replace_request_script_transforms_dedups_http_hook_and_fails_closed() {
    let temp = tempfile::tempdir().unwrap();
    let (events, _rx) = mpsc::channel(128);
    let mut state = State::new(events, CancellationToken::new()).unwrap();

    // Plugin declares BOTH request_transform AND http_hook.
    let (_inst, http_hook_calls, transform_calls, worker_thread) = attach_plugin(
        &mut state,
        &temp.path().join("dual"),
        "lab.dual",
        &["traffic.read", "traffic.modify"],
        vec![Permission::TrafficRead, Permission::TrafficModify],
        &["suite_panel", "http_hook", "request_transform"],
        true,
    )
    .await;

    // Spin up a loopback origin that expects 3 successful requests (/transform, /noop,
    // /probe_ignored; the 4th /fail fails closed in Proxy and must NEVER reach the origin).
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin_addr = listener.local_addr().unwrap();
    let origin_received = Arc::new(AtomicUsize::new(0));
    let origin_counter = Arc::clone(&origin_received);
    let origin_task = tokio::spawn(async move {
        let mut seen = Vec::new();
        for _ in 0..3 {
            let (mut sock, _) = listener.accept().await.unwrap();
            origin_counter.fetch_add(1, Ordering::SeqCst);
            let mut buf = vec![0u8; 4096];
            let n = sock.read(&mut buf).await.unwrap();
            buf.truncate(n);
            seen.push(buf);
            sock.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
            )
            .await
            .unwrap();
        }
        seen
    });

    let rules = vec![MatchAndReplaceRule {
        id: Uuid::new_v4(),
        enabled: true,
        item_type: MatchReplaceTarget::RequestScript,
        filter_script: r#"
            if request.path == "/transform" {
                request.pluginTransform("lab.dual", "rewrite", #{ tag: "e2e" });
            } else if request.path == "/noop" {
                request.pluginTransform("lab.dual", "noop");
            } else if request.path == "/probe_ignored" {
                let _discarded = plugin_transform("lab.dual", request, "rewrite", #{ tag: "ignored" });
            } else if request.path == "/fail" {
                request.pluginTransform("lab.dual", "fail");
            }
            request
        "#
        .into(),
        ..Default::default()
    }];
    let flow_transform = crate::http::build_flow_transform_with_scope_and_provenance(
        rules,
        ProxyMessageSettings::default(),
        TargetScope::default(),
        Some(state.storage.provenance.clone()),
        Some(state.request_transform_resolver()),
    )
    .unwrap();
    let (async_flow_hook, _) = state.build_proxy_plugin_hooks();

    let authority = state.authority().await.unwrap();
    let mut cfg = mio_proxy::ProxyConfig::new(authority);
    cfg.network.listen = "127.0.0.1:0".parse().unwrap();
    cfg.hooks.flow_transform = flow_transform;
    cfg.hooks.async_flow_hook = async_flow_hook;
    let (proxy_tx, _proxy_rx) = mpsc::channel(64);
    let mut proxy = mio_proxy::start(cfg, state.project, proxy_tx).await.unwrap();
    let proxy_addr = proxy.address();

    let send_raw = |raw: String| async move {
        let mut sock = tokio::net::TcpStream::connect(proxy_addr).await.unwrap();
        sock.write_all(raw.as_bytes()).await.unwrap();
        let mut resp = Vec::new();
        sock.read_to_end(&mut resp).await.unwrap();
        resp
    };

    // 1. /transform: RequestScript transforms via lab.dual (modified=true) -> same-plugin http_hook
    // MUST be skipped so X-Hook-Applied is absent and http_hook_calls stays 0.
    let resp1 = send_raw(format!(
        "POST http://{origin_addr}/transform HTTP/1.1\r\nHost: {origin_addr}\r\nContent-Length: 4\r\nConnection: close\r\n\r\norig"
    ))
    .await;
    assert!(resp1.starts_with(b"HTTP/1.1 200"));
    assert_eq!(transform_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        http_hook_calls.load(Ordering::SeqCst),
        0,
        "same plugin http_hook must not double-trigger after modifying request_transform"
    );

    // 2. /noop: RequestScript calls lab.dual("noop") returning modified=false -> http_hook STILL runs!
    let resp2 = send_raw(format!(
        "GET http://{origin_addr}/noop HTTP/1.1\r\nHost: {origin_addr}\r\nConnection: close\r\n\r\n"
    ))
    .await;
    assert!(resp2.starts_with(b"HTTP/1.1 200"));
    assert_eq!(transform_calls.load(Ordering::SeqCst), 2);
    assert_eq!(
        http_hook_calls.load(Ordering::SeqCst),
        1,
        "unmodified request_transform must not suppress http_hook"
    );

    // 3. /probe_ignored: script calls plugin_transform on a copy and discards it ->
    // request is not modified by script, so same-plugin http_hook MUST STILL run!
    let resp_ignored = send_raw(format!(
        "POST http://{origin_addr}/probe_ignored HTTP/1.1\r\nHost: {origin_addr}\r\nContent-Length: 4\r\nConnection: close\r\n\r\norig"
    ))
    .await;
    assert!(resp_ignored.starts_with(b"HTTP/1.1 200"));
    assert_eq!(transform_calls.load(Ordering::SeqCst), 3);
    assert_eq!(
        http_hook_calls.load(Ordering::SeqCst),
        2,
        "discarded plugin_transform result must not suppress http_hook"
    );

    // 4. /fail: plugin returns Err -> Fail-Closed! Proxy rejects request, origin NEVER receives it.
    let resp3 = send_raw(format!(
        "POST http://{origin_addr}/fail HTTP/1.1\r\nHost: {origin_addr}\r\nContent-Length: 4\r\nConnection: close\r\n\r\norig"
    ))
    .await;
    assert!(
        !resp3.starts_with(b"HTTP/1.1 200"),
        "failed request_transform must block proxy forwarding, got: {}",
        String::from_utf8_lossy(&resp3)
    );
    assert_eq!(origin_received.load(Ordering::SeqCst), 3);

    // 5. Fingerprint guard: if Proxy rejects a transformed request and reverts to original,
    // dedup entry does not match original fingerprint so http_hook is not erroneously skipped.
    let mut orig_req = sample_record("https://api.example.invalid/v1/revert").request;
    let orig_fp = crate::http::mio_script::plugin_transform::request_fingerprint(&orig_req);
    orig_req.body = b"mutated".to_vec();
    let mutated_fp = crate::http::mio_script::plugin_transform::request_fingerprint(&orig_req);
    let revert_flow_id = Uuid::new_v4();
    state
        .plugins
        .transform_dedup
        .mark_modified(revert_flow_id, "lab.dual", mutated_fp);
    assert!(
        !state
            .plugins
            .transform_dedup
            .take_modified_if_matches(revert_flow_id, "lab.dual", orig_fp),
        "reverted original request must not match transformed dedup fingerprint"
    );

    let captured = tokio::time::timeout(Duration::from_secs(5), origin_task)
        .await
        .unwrap()
        .unwrap();
    let req1_str = String::from_utf8_lossy(&captured[0]);
    assert!(req1_str.contains("X-Lab-Tag: e2e") || req1_str.contains("x-lab-tag: e2e"), "{req1_str}");
    assert!(req1_str.contains("transformed:e2e"), "{req1_str}");
    assert!(
        !req1_str.to_ascii_lowercase().contains("x-hook-applied"),
        "deduplicated http_hook header must not appear: {req1_str}"
    );
    let req2_str = String::from_utf8_lossy(&captured[1]);
    assert!(
        req2_str.to_ascii_lowercase().contains("x-hook-applied: yes"),
        "http_hook should run on unmodified noop flow: {req2_str}"
    );
    let req3_str = String::from_utf8_lossy(&captured[2]);
    assert!(
        req3_str.to_ascii_lowercase().contains("x-hook-applied: yes")
            && !req3_str.to_ascii_lowercase().contains("x-lab-tag"),
        "http_hook should run and discarded transform header must not appear: {req3_str}"
    );

    proxy.stop().await.unwrap();
    state.stop_plugins().await.unwrap();
    state.plugins.transform_hub.shutdown();
    let _ = worker_thread.join();
}
