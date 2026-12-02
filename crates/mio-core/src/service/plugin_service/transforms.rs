use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex, RwLock},
};

use anyhow::{Context, Result, bail, ensure};
use mio_plugin_api::{
    ProjectKey, TrafficSource,
    protocol::{self, ChannelIdentity, Permission},
};
use tokio_util::sync::CancellationToken;

use super::*;
use crate::http::mio_script::plugin_transform::{
    PluginRequestTransformHub, PluginRequestTransformer, TransformInvocation, TransformOutcome,
    validate_transform_result,
};

const MAX_PROXY_DEDUP_ENTRIES: usize = 4096;

#[derive(Clone)]
struct TransformTarget {
    identity: ChannelIdentity,
    handle: crate::plugins::PluginHandle,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TransformPluginStatus {
    Ready,
    MissingContribution,
    MissingPermission,
    UnsupportedProtocol(u32),
}

pub(super) struct RequestTransformRoutes {
    project: ProjectKey,
    extensions_disabled: bool,
    quiesced: bool,
    targets: HashMap<String, TransformTarget>,
    diagnostics: HashMap<String, TransformPluginStatus>,
}

impl RequestTransformRoutes {
    fn new(project: ProjectKey) -> Self {
        Self {
            project,
            extensions_disabled: false,
            quiesced: false,
            targets: HashMap::new(),
            diagnostics: HashMap::new(),
        }
    }
}

#[derive(Default)]
struct DedupInner {
    order: VecDeque<(FlowId, String)>,
    entries: HashMap<(FlowId, String), [u8; 32]>,
}

/// Host-side per-flow coordination ensuring a plugin that already modified a Proxy request via
/// script `plugin_transform` does not redundantly re-run its own request-stage `http_hook` on the
/// same flow.
#[derive(Clone, Default)]
pub(super) struct ProxyTransformDedup {
    inner: Arc<Mutex<DedupInner>>,
}

impl ProxyTransformDedup {
    pub(super) fn mark_modified(
        &self,
        flow_id: FlowId,
        plugin_id: &str,
        request_fingerprint: [u8; 32],
    ) {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let key = (flow_id, plugin_id.to_owned());
        let is_new = guard.entries.insert(key.clone(), request_fingerprint).is_none();
        if is_new {
            guard.order.push_back(key);
            while guard.order.len() > MAX_PROXY_DEDUP_ENTRIES {
                if let Some(evicted) = guard.order.pop_front() {
                    guard.entries.remove(&evicted);
                }
            }
        }
    }

    pub(super) fn take_modified_if_matches(
        &self,
        flow_id: FlowId,
        plugin_id: &str,
        request_fingerprint: [u8; 32],
    ) -> bool {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let key = (flow_id, plugin_id.to_owned());
        guard.entries.remove(&key) == Some(request_fingerprint)
    }

    pub(super) fn clear(&self) {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.order.clear();
        guard.entries.clear();
    }
}

pub(super) fn create_transform_state(
    project: ProjectKey,
    runtime_cancel: CancellationToken,
) -> (
    Arc<RwLock<RequestTransformRoutes>>,
    ProxyTransformDedup,
    PluginRequestTransformHub,
) {
    let routes = Arc::new(RwLock::new(RequestTransformRoutes::new(project)));
    let dedup = ProxyTransformDedup::default();
    let dispatch_routes = Arc::clone(&routes);
    let mark_dedup = dedup.clone();
    let hub = PluginRequestTransformHub::with_dedup_hook(
        runtime_cancel,
        Arc::new(move |invocation| {
            let routes = Arc::clone(&dispatch_routes);
            Box::pin(dispatch_request_transform(routes, invocation))
        }),
        Arc::new(move |flow_id, plugin_id, fingerprint| {
            mark_dedup.mark_modified(flow_id, plugin_id, fingerprint);
        }),
    );
    (routes, dedup, hub)
}

async fn dispatch_request_transform(
    routes: Arc<RwLock<RequestTransformRoutes>>,
    invocation: TransformInvocation,
) -> Result<TransformOutcome> {
    ensure!(
        !matches!(invocation.source, TrafficSource::Plugin(_)),
        "禁止在插件流量中递归调用请求变换，已阻断请求"
    );
    ensure!(
        hooks::plugin_hook_depth(&invocation.request) == 0,
        "检测到递归请求变换调用，已阻断请求"
    );
    let target = {
        let guard = routes
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        ensure!(
            guard.project == invocation.project,
            "项目已切换或关闭，插件请求变换不可用"
        );
        ensure!(!guard.quiesced, "项目正在切换或关闭，插件请求变换已阻断");
        ensure!(
            !guard.extensions_disabled,
            "当前项目已禁用扩展（Disable extensions），无法执行插件请求变换"
        );
        if let Some(target) = guard.targets.get(&invocation.plugin_id) {
            ensure!(
                target.identity.project == invocation.project,
                "插件实例不属于当前项目，已阻断请求变换"
            );
            ensure!(
                target.handle.protocol_minor() >= protocol::PROTOCOL_MINOR,
                "插件 {} 协议版本不支持请求变换（需要 v1.{}）",
                invocation.plugin_id,
                protocol::PROTOCOL_MINOR
            );
            target.clone()
        } else {
            match guard.diagnostics.get(&invocation.plugin_id).copied() {
                Some(TransformPluginStatus::MissingContribution) => {
                    bail!("插件 {} 未声明 request_transform 贡献", invocation.plugin_id)
                }
                Some(TransformPluginStatus::MissingPermission) => {
                    bail!("插件 {} 未获授 traffic.modify 权限", invocation.plugin_id)
                }
                Some(TransformPluginStatus::UnsupportedProtocol(minor)) => {
                    bail!(
                        "插件 {} 协议版本 v1.{minor} 不支持请求变换（需要 v1.{}）",
                        invocation.plugin_id,
                        protocol::PROTOCOL_MINOR
                    )
                }
                Some(TransformPluginStatus::Ready) | None => {
                    bail!("未找到已启用的请求变换插件：{}", invocation.plugin_id)
                }
            }
        }
    };

    ensure!(
        invocation.request.body.len() <= protocol::MAX_INLINE_BODY,
        "请求正文超过插件请求变换 512 KiB 内联限额，已阻断请求"
    );
    let req_dto: protocol::RequestDto = invocation.request.clone().into();
    req_dto
        .validate_for_minor(protocol::PROTOCOL_MINOR)
        .map_err(anyhow::Error::msg)
        .context("待变换请求超过插件协议限额")?;
    let source_dto = match invocation.source {
        TrafficSource::Proxy => protocol::SourceDto::Proxy,
        TrafficSource::Repeater => protocol::SourceDto::Repeater,
        TrafficSource::Intruder => protocol::SourceDto::Intruder,
        TrafficSource::Scanner => protocol::SourceDto::Scanner,
        TrafficSource::Plugin(_) => protocol::SourceDto::Plugin,
    };
    let wire_body = protocol::try_into_wire_body(
        protocol::envelope::Body::RequestTransformCall(protocol::RequestTransformCall {
            source: source_dto as i32,
            transform_id: invocation.transform_id,
            config: invocation.config,
            request: Some(req_dto),
        }),
        protocol::PROTOCOL_MINOR,
    )
    .map_err(anyhow::Error::msg)
    .context("请求变换帧超过 1 MiB 协议限额")?;
    let protocol::envelope::Body::RequestTransformCall(call) = wire_body else {
        unreachable!("validated body keeps variant");
    };

    let result = target
        .handle
        .call_request_transform(call, invocation.cancel)
        .await
        .map_err(|err| anyhow::anyhow!("插件 {} 请求变换失败：{err:#}", invocation.plugin_id))?;
    let (updated, modified) = validate_transform_result(&invocation.request, result)?;
    Ok(TransformOutcome {
        request: updated,
        modified,
    })
}

impl State {
    pub(in crate::service) fn sync_request_transform_routes(&self) {
        let mut guard = self
            .plugins
            .transform_routes
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let project_changed = guard.project != self.project;
        guard.project = self.project;
        guard.extensions_disabled = self.extensions_disabled;
        guard.quiesced = self.quiesced;
        guard.targets.clear();
        guard.diagnostics.clear();
        if project_changed || self.extensions_disabled || self.quiesced || self.plugins.stopping {
            self.plugins.transform_dedup.clear();
        }
        if self.extensions_disabled || self.quiesced || self.plugins.stopping {
            return;
        }
        for inst in self.ordered_suite_plugins() {
            if inst.info.identity.project != self.project {
                continue;
            }
            let plugin_id = inst.info.manifest.id.clone();
            let has_contrib = inst
                .info
                .manifest
                .contributions
                .iter()
                .any(|c| c == "request_transform");
            if !has_contrib {
                guard
                    .diagnostics
                    .insert(plugin_id, TransformPluginStatus::MissingContribution);
                continue;
            }
            let has_perm = inst.info.grants.contains(&Permission::TrafficModify);
            if !has_perm {
                guard
                    .diagnostics
                    .insert(plugin_id, TransformPluginStatus::MissingPermission);
                continue;
            }
            let handle = inst.worker.handle();
            let minor = handle.protocol_minor();
            if minor < protocol::PROTOCOL_MINOR {
                guard
                    .diagnostics
                    .insert(plugin_id, TransformPluginStatus::UnsupportedProtocol(minor));
                continue;
            }
            guard.targets.insert(
                plugin_id.clone(),
                TransformTarget {
                    identity: inst.info.identity,
                    handle,
                },
            );
            guard
                .diagnostics
                .insert(plugin_id, TransformPluginStatus::Ready);
        }
    }

    pub(in crate::service) fn request_transform_resolver(&self) -> PluginRequestTransformer {
        self.plugins.transform_hub.for_project(self.project)
    }

    pub(in crate::service) fn request_transform_hub(&self) -> PluginRequestTransformHub {
        self.plugins.transform_hub.clone()
    }
}
