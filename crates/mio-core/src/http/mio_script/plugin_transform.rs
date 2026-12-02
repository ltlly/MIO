use std::{
    cell::{Cell, RefCell},
    collections::VecDeque,
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex, mpsc as std_mpsc},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use mio_plugin_api::{Header, HttpRequest, ProjectKey, TrafficSource, Uuid, protocol};
use rhai::{ImmutableString, Map};
use sha2::{Digest, Sha256};
use tokio::sync::mpsc as tokio_mpsc;
use tokio_util::sync::CancellationToken;
use url::Url;

use super::super::{MAX_BODY, MAX_HEAD, is_chunked, token, valid_header_value_bytes};

pub(crate) const REQUEST_TRANSFORM_TIMEOUT: Duration = Duration::from_secs(5);
const REQUEST_TRANSFORM_QUEUE_CAPACITY: usize = 64;
const MAX_TRANSFORM_SNAPSHOTS: usize = 64;
const MAX_PLUGIN_ID_BYTES: usize = 128;
const MAX_TRANSFORM_ID_BYTES: usize = 256;
const MAX_TRANSFORM_CONFIG_BYTES: usize = 16 * 1024;
const MAX_TRANSFORM_TEXT_BYTES: usize = 4096;

pub(crate) struct TransformInvocation {
    pub project: ProjectKey,
    pub plugin_id: String,
    pub source: TrafficSource,
    pub transform_id: String,
    pub config: String,
    pub request: HttpRequest,
    pub cancel: CancellationToken,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TransformOutcome {
    pub request: HttpRequest,
    pub modified: bool,
}

pub(crate) type TransformDispatchFn = Arc<
    dyn Fn(TransformInvocation) -> Pin<Box<dyn Future<Output = Result<TransformOutcome>> + Send>>
        + Send
        + Sync,
>;

pub(crate) type ProxyDedupMarkFn = Arc<dyn Fn(Uuid, &str, [u8; 32]) + Send + Sync>;

struct BridgeJob {
    invocation: TransformInvocation,
    timeout: Duration,
    deadline_bounded: bool,
    reply: std_mpsc::SyncSender<Result<TransformOutcome>>,
}

struct LazyTransformBridge {
    dispatch: TransformDispatchFn,
    bridge_cancel: CancellationToken,
    sender: Mutex<Option<tokio_mpsc::Sender<BridgeJob>>>,
}

impl LazyTransformBridge {
    fn new(runtime_cancel: CancellationToken, dispatch: TransformDispatchFn) -> Self {
        Self {
            dispatch,
            bridge_cancel: runtime_cancel.child_token(),
            sender: Mutex::new(None),
        }
    }

    fn sender(&self) -> Result<tokio_mpsc::Sender<BridgeJob>> {
        if self.bridge_cancel.is_cancelled() {
            bail!("插件请求变换服务已停止");
        }
        let mut guard = self
            .sender
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.bridge_cancel.is_cancelled() {
            bail!("插件请求变换服务已停止");
        }
        if let Some(existing) = guard.as_ref()
            && !existing.is_closed()
        {
            return Ok(existing.clone());
        }
        let (tx, rx) = tokio_mpsc::channel(REQUEST_TRANSFORM_QUEUE_CAPACITY);
        let dispatch = Arc::clone(&self.dispatch);
        let bridge_cancel = self.bridge_cancel.clone();
        thread::Builder::new()
            .name("mio-request-transform".into())
            .spawn(move || run_transform_bridge(rx, dispatch, bridge_cancel))
            .context("无法启动插件请求变换后台线程")?;
        *guard = Some(tx.clone());
        Ok(tx)
    }

    fn shutdown(&self) {
        self.bridge_cancel.cancel();
        let mut guard = self
            .sender
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard = None;
    }
}

fn timeout_error_message(deadline_bounded: bool) -> &'static str {
    if deadline_bounded {
        "插件请求变换已超过请求截止时间，已阻断请求"
    } else {
        "插件请求变换超过 5 秒，已阻断请求"
    }
}

fn run_transform_bridge(
    mut rx: tokio_mpsc::Receiver<BridgeJob>,
    dispatch: TransformDispatchFn,
    bridge_cancel: CancellationToken,
) {
    let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        return;
    };
    runtime.block_on(async move {
        let mut tasks = tokio::task::JoinSet::new();
        loop {
            tokio::select! {
                biased;
                _ = bridge_cancel.cancelled() => break,
                Some(_) = tasks.join_next(), if !tasks.is_empty() => {}
                maybe_job = rx.recv(), if tasks.len() < REQUEST_TRANSFORM_QUEUE_CAPACITY => {
                    let Some(job) = maybe_job else {
                        break;
                    };
                    let dispatch = Arc::clone(&dispatch);
                    let rt_cancel = bridge_cancel.clone();
                    tasks.spawn(async move {
                        let call_cancel = job.invocation.cancel.clone();
                        let timeout = job.timeout;
                        let deadline_bounded = job.deadline_bounded;
                        let result = tokio::select! {
                            biased;
                            _ = rt_cancel.cancelled() => {
                                call_cancel.cancel();
                                Err(anyhow::anyhow!("插件请求变换服务已停止"))
                            }
                            _ = call_cancel.cancelled() => {
                                Err(anyhow::anyhow!("插件请求变换已取消，已阻断请求"))
                            }
                            outcome = tokio::time::timeout(timeout, (dispatch)(job.invocation)) => {
                                match outcome {
                                    Ok(inner) => inner,
                                    Err(_) => {
                                        call_cancel.cancel();
                                        Err(anyhow::anyhow!(timeout_error_message(deadline_bounded)))
                                    }
                                }
                            }
                        };
                        let _ = job.reply.send(result);
                    });
                }
            }
        }
        tasks.abort_all();
        while tasks.join_next().await.is_some() {}
    });
}

/// Runtime-owned hub that spawns project-bound [`PluginRequestTransformer`] handles.
#[derive(Clone)]
pub struct PluginRequestTransformHub {
    bridge: Arc<LazyTransformBridge>,
    mark_proxy_dedup: Option<ProxyDedupMarkFn>,
}

impl std::fmt::Debug for PluginRequestTransformHub {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PluginRequestTransformHub")
            .finish_non_exhaustive()
    }
}

impl PluginRequestTransformHub {
    #[cfg(test)]
    pub(crate) fn new(runtime_cancel: CancellationToken, dispatch: TransformDispatchFn) -> Self {
        Self {
            bridge: Arc::new(LazyTransformBridge::new(runtime_cancel, dispatch)),
            mark_proxy_dedup: None,
        }
    }

    pub(crate) fn with_dedup_hook(
        runtime_cancel: CancellationToken,
        dispatch: TransformDispatchFn,
        mark_proxy_dedup: ProxyDedupMarkFn,
    ) -> Self {
        Self {
            bridge: Arc::new(LazyTransformBridge::new(runtime_cancel, dispatch)),
            mark_proxy_dedup: Some(mark_proxy_dedup),
        }
    }

    pub fn for_project(&self, project: ProjectKey) -> PluginRequestTransformer {
        PluginRequestTransformer {
            project,
            hub: self.clone(),
        }
    }

    pub(crate) fn shutdown(&self) {
        self.bridge.shutdown();
    }
}

/// Project-bound handle allowing synchronous MioScript evaluations to invoke `request_transform`
/// plugins without blocking Tokio reactor worker threads.
#[derive(Clone)]
pub struct PluginRequestTransformer {
    project: ProjectKey,
    hub: PluginRequestTransformHub,
}

impl std::fmt::Debug for PluginRequestTransformer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PluginRequestTransformer")
            .field("project", &self.project)
            .finish_non_exhaustive()
    }
}

impl PluginRequestTransformer {
    pub fn project(&self) -> ProjectKey {
        self.project
    }

    pub(crate) fn mark_proxy_transform_applied(
        &self,
        flow_id: Uuid,
        plugin_id: &str,
        request_fingerprint: [u8; 32],
    ) {
        if let Some(mark) = &self.hub.mark_proxy_dedup {
            mark(flow_id, plugin_id, request_fingerprint);
        }
    }
}

pub(crate) fn request_fingerprint(request: &HttpRequest) -> [u8; 32] {
    let mut hasher = Sha256::new();
    let feed = |hasher: &mut Sha256, bytes: &[u8]| {
        hasher.update((bytes.len() as u64).to_be_bytes());
        hasher.update(bytes);
    };
    feed(&mut hasher, request.method.as_bytes());
    feed(&mut hasher, request.url.as_bytes());
    feed(&mut hasher, request.version.as_str().as_bytes());
    hasher.update((request.headers.len() as u64).to_be_bytes());
    for h in &request.headers {
        feed(&mut hasher, h.name.as_bytes());
        feed(&mut hasher, &h.value);
    }
    feed(&mut hasher, &request.body);
    hasher.update((request.trailers.len() as u64).to_be_bytes());
    for t in &request.trailers {
        feed(&mut hasher, t.name.as_bytes());
        feed(&mut hasher, &t.value);
    }
    hasher.finalize().into()
}

#[derive(Clone)]
pub(crate) struct ScriptTransformContext<'a> {
    pub transformer: Option<&'a PluginRequestTransformer>,
    pub source: TrafficSource,
    pub cancel: Option<&'a CancellationToken>,
    pub deadline: Option<Instant>,
}

#[derive(Clone)]
pub(super) struct TransformSnapshot {
    pub raw: String,
    pub request: HttpRequest,
    pub modified_plugins: Vec<String>,
}

pub(super) struct ActiveTransformContext {
    pub transformer: Option<PluginRequestTransformer>,
    pub source: TrafficSource,
    pub deadline: Option<Instant>,
    pub allow_plugin_transform: bool,
    pub initial_request: Option<HttpRequest>,
    pub initial_raw: Option<String>,
    pub snapshots: VecDeque<TransformSnapshot>,
}

impl ActiveTransformContext {
    pub(super) fn disabled(source: TrafficSource) -> Self {
        Self {
            transformer: None,
            source,
            deadline: None,
            allow_plugin_transform: false,
            initial_request: None,
            initial_raw: None,
            snapshots: VecDeque::new(),
        }
    }

    pub(super) fn resolve_for_map<'a>(
        &'a self,
        map: &Map,
    ) -> (Option<&'a HttpRequest>, Option<&'a str>, Vec<String>) {
        if let Some(raw_val) = map.get("raw")
            && let Some(raw) = raw_val.clone().try_cast::<ImmutableString>()
        {
            if let Some(snap) = self.snapshots.iter().rev().find(|s| s.raw == raw.as_str()) {
                return (
                    Some(&snap.request),
                    Some(snap.raw.as_str()),
                    snap.modified_plugins.clone(),
                );
            }
            if self.initial_raw.as_deref() == Some(raw.as_str()) {
                return (
                    self.initial_request.as_ref(),
                    self.initial_raw.as_deref(),
                    Vec::new(),
                );
            }
            return (self.initial_request.as_ref(), None, Vec::new());
        }
        (self.initial_request.as_ref(), None, Vec::new())
    }

    pub(super) fn record_snapshot(
        &mut self,
        raw: String,
        request: HttpRequest,
        modified_plugins: Vec<String>,
    ) {
        self.snapshots.retain(|existing| existing.raw != raw);
        while self.snapshots.len() >= MAX_TRANSFORM_SNAPSHOTS {
            self.snapshots.pop_front();
        }
        self.snapshots.push_back(TransformSnapshot {
            raw,
            request,
            modified_plugins,
        });
    }
}

thread_local! {
    static ACTIVE_TRANSFORM_CONTEXT: RefCell<Option<ActiveTransformContext>> =
        const { RefCell::new(None) };
    static ACTIVE_TRANSFORM_DEPTH: Cell<usize> = const { Cell::new(0) };
}

pub(super) struct ActiveTransformGuard {
    previous: Option<ActiveTransformContext>,
    finished: bool,
}

impl ActiveTransformGuard {
    pub(super) fn enter(context: ActiveTransformContext) -> Self {
        let previous =
            ACTIVE_TRANSFORM_CONTEXT.with(|cell| cell.borrow_mut().replace(context));
        Self {
            previous,
            finished: false,
        }
    }

    pub(super) fn finish(mut self) -> Option<ActiveTransformContext> {
        self.finished = true;
        ACTIVE_TRANSFORM_CONTEXT
            .with(|cell| std::mem::replace(&mut *cell.borrow_mut(), self.previous.take()))
    }
}

impl Drop for ActiveTransformGuard {
    fn drop(&mut self) {
        if !self.finished {
            ACTIVE_TRANSFORM_CONTEXT.with(|cell| {
                *cell.borrow_mut() = self.previous.take();
            });
        }
    }
}

struct ReentrancyGuard;

impl ReentrancyGuard {
    fn try_enter() -> Result<Self> {
        ACTIVE_TRANSFORM_DEPTH.with(|depth| {
            let current = depth.get();
            ensure!(current == 0, "检测到递归调用插件请求变换，已阻断请求");
            depth.set(current + 1);
            Ok(Self)
        })
    }
}

impl Drop for ReentrancyGuard {
    fn drop(&mut self) {
        ACTIVE_TRANSFORM_DEPTH.with(|depth| {
            depth.set(depth.get().saturating_sub(1));
        });
    }
}

pub(super) fn with_active_transform_context<R>(
    f: impl FnOnce(Option<&mut ActiveTransformContext>) -> R,
) -> R {
    ACTIVE_TRANSFORM_CONTEXT.with(|cell| {
        let mut borrow = cell.borrow_mut();
        f(borrow.as_mut())
    })
}

pub(crate) fn transform_request_sync_with_context(
    transformer: Option<&PluginRequestTransformer>,
    plugin_id: &str,
    request: &HttpRequest,
    source: TrafficSource,
    transform_id: &str,
    config: &str,
    deadline: Option<Instant>,
) -> Result<TransformOutcome> {
    let _reentrancy = ReentrancyGuard::try_enter()?;
    validate_transform_inputs(plugin_id, transform_id, config)?;
    ensure!(
        !matches!(source, TrafficSource::Plugin(_)),
        "禁止在插件流量中递归调用请求变换，已阻断请求"
    );
    ensure!(
        request_plugin_depth(request) == 0,
        "检测到递归请求变换调用，已阻断请求"
    );
    let transformer = transformer.context("当前无可用插件运行时，无法执行插件请求变换")?;
    let cancel = super::engine::active_cancel();
    ensure!(!cancel.is_cancelled(), "插件请求变换已取消，已阻断请求");
    let (timeout, deadline_bounded) = match deadline {
        Some(dl) => {
            let Some(remaining) = dl.checked_duration_since(Instant::now()) else {
                bail!("插件请求变换已超过请求截止时间，已阻断请求");
            };
            if remaining.is_zero() {
                bail!("插件请求变换已超过请求截止时间，已阻断请求");
            }
            if remaining < REQUEST_TRANSFORM_TIMEOUT {
                (remaining, true)
            } else {
                (REQUEST_TRANSFORM_TIMEOUT, false)
            }
        }
        None => (REQUEST_TRANSFORM_TIMEOUT, false),
    };
    let sender = transformer.hub.bridge.sender()?;
    let (reply, receiver) = std_mpsc::sync_channel(1);
    let call_cancel = cancel.child_token();
    sender
        .try_send(BridgeJob {
            invocation: TransformInvocation {
                project: transformer.project,
                plugin_id: plugin_id.to_owned(),
                source,
                transform_id: transform_id.to_owned(),
                config: config.to_owned(),
                request: request.clone(),
                cancel: call_cancel.clone(),
            },
            timeout,
            deadline_bounded,
            reply,
        })
        .map_err(|error| match error {
            tokio_mpsc::error::TrySendError::Full(_) => anyhow::anyhow!("请求变换队列已满"),
            tokio_mpsc::error::TrySendError::Closed(_) => anyhow::anyhow!("插件变换服务已停止"),
        })?;
    let wait_budget = timeout.saturating_add(Duration::from_millis(50));
    match receiver.recv_timeout(wait_budget) {
        Ok(result) => result,
        Err(std_mpsc::RecvTimeoutError::Timeout) => {
            call_cancel.cancel();
            bail!("{}", timeout_error_message(deadline_bounded))
        }
        Err(std_mpsc::RecvTimeoutError::Disconnected) => {
            call_cancel.cancel();
            bail!("插件请求变换未完成，已阻断请求")
        }
    }
}

/// Synchronously invokes a loaded `request_transform` plugin on `request` using `transformer`.
pub fn transform_request_sync(
    transformer: Option<&PluginRequestTransformer>,
    plugin_id: &str,
    request: &HttpRequest,
    source: TrafficSource,
    transform_id: &str,
    config: &str,
) -> Result<HttpRequest> {
    transform_request_sync_with_context(
        transformer,
        plugin_id,
        request,
        source,
        transform_id,
        config,
        None,
    )
    .map(|outcome| outcome.request)
}

pub(crate) fn validate_transform_inputs(
    plugin_id: &str,
    transform_id: &str,
    config: &str,
) -> Result<()> {
    ensure!(
        !plugin_id.is_empty()
            && plugin_id.len() <= MAX_PLUGIN_ID_BYTES
            && plugin_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-')),
        "插件 ID 无效"
    );
    ensure!(
        transform_id.len() <= MAX_TRANSFORM_ID_BYTES,
        "变换 ID 超过 256 字节上限"
    );
    ensure!(
        config.len() <= MAX_TRANSFORM_CONFIG_BYTES,
        "变换配置超过 16 KiB 上限"
    );
    Ok(())
}

fn request_plugin_depth(request: &HttpRequest) -> u8 {
    let mut max_depth = 0u8;
    for header in &request.headers {
        if !header.name.eq_ignore_ascii_case("x-mio-plugin-depth") {
            continue;
        }
        let Some(parsed) = std::str::from_utf8(&header.value)
            .ok()
            .and_then(|raw| raw.trim().parse::<u8>().ok())
        else {
            return u8::MAX;
        };
        max_depth = max_depth.max(parsed);
    }
    max_depth
}

pub(crate) fn validate_transform_result(
    original: &HttpRequest,
    result: protocol::RequestTransformResult,
) -> Result<(HttpRequest, bool)> {
    ensure!(
        result.status_message.len() <= MAX_TRANSFORM_TEXT_BYTES
            && result.log_line.len() <= MAX_TRANSFORM_TEXT_BYTES,
        "插件请求变换返回文本超限"
    );
    if !result.modified {
        ensure!(result.request.is_none(), "未修改的请求变换不得返回请求");
        return Ok((original.clone(), false));
    }
    let req_dto = result
        .request
        .context("插件请求变换声明修改但未返回请求")?;
    req_dto
        .validate_for_minor(protocol::PROTOCOL_MINOR)
        .map_err(anyhow::Error::msg)
        .context("插件返回无效请求")?;
    ensure!(
        !req_dto.body_omitted
            && req_dto.body_file_path.is_empty()
            && req_dto.original_body_len == 0,
        "请求变换不支持外部正文"
    );
    let mut request = HttpRequest::try_from(req_dto)
        .map_err(anyhow::Error::msg)
        .context("插件返回无效请求")?;
    validate_transformed_http_request(&request)?;
    sync_content_length(&mut request.headers, request.body.len());
    Ok((request, true))
}

fn validate_transformed_http_request(request: &HttpRequest) -> Result<()> {
    ensure!(
        !request.method.is_empty()
            && request.method.len() <= 32
            && token(request.method.as_bytes()),
        "插件返回无效 HTTP 请求方法"
    );
    ensure!(
        !request.url.is_empty()
            && request.url.len() <= 16 * 1024
            && !request
                .url
                .chars()
                .any(|c| c.is_control() || c.is_whitespace()),
        "插件返回无效 HTTP 请求 URL"
    );
    let parsed = Url::parse(&request.url).context("插件返回无效 HTTP 请求 URL")?;
    ensure!(
        matches!(parsed.scheme(), "http" | "https")
            && parsed.host_str().is_some()
            && parsed.username().is_empty()
            && parsed.password().is_none()
            && parsed.fragment().is_none(),
        "插件返回无效 HTTP 请求 URL"
    );
    ensure!(request.body.len() <= MAX_BODY, "插件返回请求正文超限");
    let mut head_bytes = 0usize;
    for header in &request.headers {
        ensure!(
            token(header.name.as_bytes()) && valid_header_value_bytes(&header.value),
            "插件返回无效 HTTP 请求头"
        );
        head_bytes = head_bytes
            .saturating_add(header.name.len())
            .saturating_add(header.value.len())
            .saturating_add(4);
    }
    ensure!(
        request.headers.len() <= 512 && head_bytes <= MAX_HEAD,
        "插件返回 HTTP 请求头超过限额"
    );
    for trailer in &request.trailers {
        ensure!(
            token(trailer.name.as_bytes()) && valid_header_value_bytes(&trailer.value),
            "插件返回无效 HTTP 请求 Trailer"
        );
    }
    Ok(())
}

pub(crate) fn sync_content_length(headers: &mut Vec<Header>, body_len: usize) {
    if is_chunked(headers) {
        return;
    }
    let mut present = false;
    headers.retain_mut(|header| {
        if !header.name.eq_ignore_ascii_case("content-length") {
            return true;
        }
        if present {
            return false;
        }
        present = true;
        header.value = body_len.to_string().into_bytes();
        true
    });
    if !present && body_len > 0 {
        headers.push(Header {
            name: "Content-Length".into(),
            value: body_len.to_string().into_bytes(),
        });
    }
}
