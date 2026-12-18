use std::{collections::HashMap, path::Path, path::PathBuf};

use anyhow::{Context, Result, bail, ensure};

use base64::{Engine as _, engine::general_purpose::STANDARD as B64_STANDARD};

use super::{
    AiIpcCall, AiIpcEnvelope, AiIpcFlowDetail, AiIpcPayload, AiIpcPendingItem,
    AiIpcRepeaterTabSummary, AiIpcRequest, IpcRepeaterCompletion, IpcRepeaterOutcome,
    MAX_CONCURRENT_IPC_CLIENTS,
};
use crate::{
    Command, Decision, Event, FlowId, FlowRecord, FlowState, FlowSummary, Header, HttpRequest,
    HttpVersion, InterceptStage, ProvenanceActor, SessionTool, SlimSaveOptions, TabId,
    TrafficSource, WorkTab, Workspace, authority,
    ca_preset::{builtin_ca_preset_infos, resolve_ca_preset},
    detect_request_line_version, parse_repeater_request, request_to_raw, response_to_raw,
    service::{
        State,
        core_repeater_send::{
            RepeaterSendRuntimeConfig, apply_repeater_protocol_options,
            apply_repeater_session_rules, pending_repeater_flow_record, spawn_unpack_response,
        },
    },
};

impl State {
    pub(in crate::service) async fn stop_ipc_jobs(&mut self) {
        self.ai_ipc.job_cancel.cancel();
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
        while !self.ai_ipc.jobs.is_empty() {
            match tokio::time::timeout_at(deadline, self.ai_ipc.jobs.join_next()).await {
                Ok(Some(done)) => {
                    if let Ok(done) = done {
                        let _ = done
                            .reply
                            .send(AiIpcEnvelope::err("服务正在停止或切换项目，请求已取消"));
                    }
                }
                Ok(None) => break,
                Err(_) => {
                    self.ai_ipc.jobs.abort_all();
                    while self.ai_ipc.jobs.join_next().await.is_some() {}
                    break;
                }
            }
        }
        self.ai_ipc.job_cancel = self.cancel.child_token();
    }

    pub(in crate::service) async fn accept_ai_ipc_call(&mut self, call: AiIpcCall) {
        if let AiIpcRequest::RepeaterSend {
            tab_id,
            flow_id,
            flow_number,
            use_original,
            target,
            raw_request,
            add_headers,
            remove_headers,
            override_body,
            override_body_base64,
            insecure,
        } = call.request
        {
            let reply = call.reply;
            if let Err(error) = self.spawn_ipc_repeater_send(
                reply,
                tab_id,
                flow_id,
                flow_number,
                use_original,
                target,
                raw_request,
                add_headers,
                remove_headers,
                override_body,
                override_body_base64,
                insecure,
            ) {
                let (reply, err) = error;
                let _ = reply.send(AiIpcEnvelope::err(format!("{err:#}")));
            }
            return;
        }
        let response = self.handle_ai_ipc(call.request).await;
        let _ = call.reply.send(response);
    }

    pub(in crate::service) fn complete_ipc_repeater(
        &mut self,
        done: std::result::Result<IpcRepeaterCompletion, tokio::task::JoinError>,
    ) {
        let Ok(done) = done else {
            return;
        };
        if done.project != self.project {
            let _ = done
                .reply
                .send(AiIpcEnvelope::err("项目已切换，IPC Repeater 请求已取消"));
            return;
        }
        match done.outcome {
            Ok(IpcRepeaterOutcome {
                initial_pending,
                mutated_pending,
                received,
                record,
                original_request,
                original_response,
                provenance,
            }) => {
                let saved = if let Some(initial) = &initial_pending {
                    self.persist(initial)
                        .and_then(|()| match &mutated_pending {
                            Some(mutated) => self.persist(mutated),
                            None => Ok(()),
                        })
                        .and_then(|()| self.persist_repeater_completion(received.as_ref(), &record))
                } else {
                    self.persist_repeater_completion(received.as_ref(), &record)
                };
                if let Err(error) = saved {
                    let _ = done
                        .reply
                        .send(AiIpcEnvelope::err(format!("保存 Repeater 请求记录失败：{error:#}")));
                    return;
                }
                if let Some(tab_id) = done.tab_id
                    && self.unsaved_count() == 0
                    && let Ok(mut workspace) = self.store.metadata().workspace()
                    && let Some(tab) = workspace.tabs.iter_mut().find(|t| t.id == tab_id)
                {
                    tab.last_flow = Some(record.summary.id);
                    tab.archive_response = None;
                    workspace.active = Some(tab_id);
                    workspace.active_websocket_tab = None;
                    workspace.revision = workspace.revision.saturating_add(1);
                    if self.store.metadata_mut().save_workspace(&workspace).is_ok() {
                        self.ai_ipc
                            .repeater_revisions
                            .insert((tab_id, workspace.revision));
                        self.queue_repeater_event(Event::WorkspaceChanged {
                            project: self.project,
                            workspace,
                        });
                    }
                }
                if let Some(event) = self.audit_inspect_live_flow(&record) {
                    self.queue_repeater_event(Event::Audit(event));
                }
                self.spawn_plugin_passive_checks(&record);
                if !self.storage.history_dirty {
                    self.storage.history_dirty = true;
                    self.queue_repeater_event(Event::HistoryChanged {
                        project: self.project,
                    });
                }
                self.refresh_project_disk_bytes_throttled();
                let recovery = self.latest_recovery_summaries();
                let number = self
                    .store
                    .flows()
                    .flow_number_for(record.summary.id, &recovery)
                    .ok()
                    .flatten();
                let request_raw_text =
                    Some(String::from_utf8_lossy(&request_to_raw(&record.request)).into_owned());
                let response_raw_text = record.response.as_ref().map(|r| {
                    let raw = response_to_raw(r);
                    let display = crate::decompress_http_message_for_display(&raw).unwrap_or(raw);
                    String::from_utf8_lossy(&display).into_owned()
                });
                let _ = done
                    .reply
                    .send(AiIpcEnvelope::ok(AiIpcPayload::FlowsGet(Box::new(
                        AiIpcFlowDetail {
                            number,
                            tab_id: done.tab_id,
                            summary: record.summary,
                            request_raw_text,
                            response_raw_text,
                            request: record.request,
                            response: record.response,
                            original_request,
                            original_response,
                            provenance,
                        },
                    ))));
            }
            Err(error) => {
                let _ = done.reply.send(AiIpcEnvelope::err(format!("{error:#}")));
            }
        }
    }

    pub(in crate::service) async fn handle_ai_ipc(&mut self, req: AiIpcRequest) -> AiIpcEnvelope {
        match self.dispatch_ai_ipc(req).await {
            Ok(payload) => AiIpcEnvelope::ok(payload),
            Err(error) => AiIpcEnvelope::err(format!("{error:#}")),
        }
    }

    async fn dispatch_ai_ipc(&mut self, req: AiIpcRequest) -> Result<AiIpcPayload> {
        match req {
            AiIpcRequest::Status => self.ipc_status(),
            AiIpcRequest::FlowsList {
                offset,
                limit,
                filter,
                method,
                status,
                hide_connect,
                host,
                source,
                state,
                order,
            } => self.ipc_flows_list(
                offset,
                limit,
                &filter,
                method.as_deref(),
                status,
                hide_connect,
                host.as_deref(),
                source.as_deref(),
                state.as_deref(),
                order.as_deref(),
            ),
            AiIpcRequest::FlowsGet {
                flow_id,
                flow_number,
            } => self.ipc_flows_get(flow_id, flow_number),
            AiIpcRequest::RepeaterList => self.ipc_repeater_list(),
            AiIpcRequest::RepeaterOpen {
                flow_id,
                flow_number,
                use_original,
                target,
                raw_request,
                title,
                blank,
            } => {
                self.ipc_repeater_open(
                    flow_id,
                    flow_number,
                    use_original,
                    target,
                    raw_request,
                    title,
                    blank,
                )
                .await
            }
            AiIpcRequest::RepeaterRename { tab_id, title } => {
                self.ipc_repeater_rename(tab_id, title).await
            }
            AiIpcRequest::RepeaterClose { tab_id } => self.ipc_repeater_close(tab_id).await,
            AiIpcRequest::RepeaterSend { .. } => {
                unreachable!("RepeaterSend is already handled in accept_ai_ipc_call")
            }
            AiIpcRequest::SlimSave { path, options } => self.ipc_slim_save(&path, options).await,
            AiIpcRequest::ExportCa { path, pem } => self.ipc_export_ca(&path, pem).await,
            AiIpcRequest::CaPresets => self.ipc_ca_presets(),
            AiIpcRequest::CaPresetUse { preset_id } => self.ipc_ca_preset_use(&preset_id).await,
            AiIpcRequest::ProxyStart { bind_address } => self.ipc_proxy_start(bind_address).await,
            AiIpcRequest::ProxyStop => self.ipc_proxy_stop().await,
            AiIpcRequest::ProxyIntercept {
                requests,
                responses,
            } => self.ipc_proxy_intercept(requests, responses).await,
            AiIpcRequest::ProxyPending => Ok(self.ipc_proxy_pending()),
            AiIpcRequest::ProxyDecide {
                flow_id,
                revision,
                drop_flow,
                add_headers,
                remove_headers,
                override_body,
                override_status,
            } => {
                self.ipc_proxy_decide(
                    flow_id,
                    revision,
                    drop_flow,
                    add_headers,
                    remove_headers,
                    override_body,
                    override_status,
                )
                .await
            }
            AiIpcRequest::WorkspaceGet => {
                let ws = self.store.metadata().workspace()?;
                Ok(AiIpcPayload::WorkspaceState {
                    workspace: serde_json::to_value(&ws)?,
                })
            }
            AiIpcRequest::WorkspacePatch { workspace_json } => {
                let workspace: Workspace =
                    serde_json::from_str(&workspace_json).context("解析工作区 JSON 失败")?;
                ensure!(
                    !self.quiesced,
                    "项目正在切换或静默保存，暂无法修改工作区配置"
                );
                let current = self.store.metadata().workspace()?;
                let expected = current
                    .revision
                    .checked_add(1)
                    .context("工作区 revision 已达上限")?;
                ensure!(
                    workspace.revision == expected,
                    "工作区 revision 冲突：当前服务端 revision={}，提交的 revision={}，请将 workspace.revision 递增为 {} 后重试（先执行 workspace get 获取最新配置）",
                    current.revision,
                    workspace.revision,
                    expected
                );
                self.apply_save_workspace(self.project, workspace).await?;
                let saved = self.store.metadata().workspace()?;
                Ok(AiIpcPayload::WorkspaceState {
                    workspace: serde_json::to_value(&saved)?,
                })
            }
            AiIpcRequest::WebSocketList { limit } => self.ipc_websocket_list(limit),
            AiIpcRequest::Shutdown => self.ipc_shutdown(),
        }
    }

    fn latest_recovery_summaries(&self) -> HashMap<FlowId, FlowSummary> {
        let mut map = HashMap::new();
        for capture in &self.storage.recovery {
            map.insert(capture.record.summary.id, capture.record.summary.clone());
        }
        map
    }

    fn ipc_status(&mut self) -> Result<AiIpcPayload> {
        let mut total_flows = self.store.flows().flow_count()?;
        let recovery = self.latest_recovery_summaries();
        for &id in recovery.keys() {
            if !self.store.flows().has_flow(id)? {
                total_flows = total_flows.saturating_add(1);
            }
        }
        let project_disk_bytes = match self.store.total_bytes() {
            Ok(bytes) => {
                self.storage.project_disk_bytes = bytes;
                self.storage.last_disk_refresh = Some(std::time::Instant::now());
                if self.events.capacity() > 4 {
                    let _ = self.events.try_send(Event::ProjectDiskUsage {
                        project: self.project,
                        bytes,
                    });
                }
                bytes
            }
            Err(_) => self.storage.project_disk_bytes,
        };
        let proxy_address = self.proxy.primary_address().map(|addr| addr.to_string());
        Ok(AiIpcPayload::Status {
            project_id: self.project.id,
            project_generation: self.project.generation,
            proxy_address,
            intercept_requests: self.proxy.intercept_requests,
            intercept_responses: self.proxy.intercept_responses,
            total_flows,
            project_disk_bytes,
            process_memory_bytes: crate::current_process_memory_bytes(),
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn ipc_flows_list(
        &self,
        offset: usize,
        limit: usize,
        filter: &str,
        method: Option<&str>,
        status: Option<u16>,
        hide_connect: bool,
        host: Option<&str>,
        source: Option<&str>,
        state: Option<&str>,
        order: Option<&str>,
    ) -> Result<AiIpcPayload> {
        let clamped_limit = limit.clamp(1, 500);
        let recovery = self.latest_recovery_summaries();
        let (total, flows) = self.store.flows().query_ai_flows(
            offset,
            clamped_limit,
            filter,
            method,
            status,
            hide_connect,
            host,
            source,
            state,
            order,
            &recovery,
        )?;
        Ok(AiIpcPayload::FlowsList { total, flows })
    }

    fn resolve_ipc_flow_id(
        &self,
        flow_id: Option<FlowId>,
        flow_number: Option<u64>,
    ) -> Result<FlowId> {
        match (flow_id, flow_number) {
            (Some(id), None) => Ok(id),
            (None, Some(num)) => {
                ensure!(num > 0, "流量序号必须为正整数（从 1 开始）");
                let recovery = self.latest_recovery_summaries();
                self.store
                    .flows()
                    .resolve_flow_by_number(num, &recovery)?
                    .with_context(|| format!("未找到序号为 #{num} 的流量"))
            }
            (Some(_), Some(_)) => bail!("不能同时指定 flow_id 与 flow_number"),
            (None, None) => bail!("必须指定流量 UUID 或正整数序号"),
        }
    }

    fn ipc_flows_get(
        &self,
        flow_id: Option<FlowId>,
        flow_number: Option<u64>,
    ) -> Result<AiIpcPayload> {
        let resolved_id = self.resolve_ipc_flow_id(flow_id, flow_number)?;
        let record = self.read_flow(resolved_id)?;
        let original = self.original_flow(resolved_id)?;
        let recovery = self.latest_recovery_summaries();
        let number = self
            .store
            .flows()
            .flow_number_for(resolved_id, &recovery)?;
        let request_raw_text =
            Some(String::from_utf8_lossy(&request_to_raw(&record.request)).into_owned());
        let response_raw_text = record.response.as_ref().map(|r| {
            let raw = response_to_raw(r);
            let display = crate::decompress_http_message_for_display(&raw).unwrap_or(raw);
            String::from_utf8_lossy(&display).into_owned()
        });
        Ok(AiIpcPayload::FlowsGet(Box::new(AiIpcFlowDetail {
            number,
            tab_id: None,
            summary: record.summary,
            request_raw_text,
            response_raw_text,
            request: record.request,
            response: record.response,
            original_request: original.request,
            original_response: original.response,
            provenance: original.provenance,
        })))
    }

    fn ipc_repeater_list(&self) -> Result<AiIpcPayload> {
        let workspace = self.store.metadata().workspace()?;
        let active_tab_id = workspace.active;
        let repeater_tabs = workspace
            .tabs
            .iter()
            .map(|tab| AiIpcRepeaterTabSummary {
                tab_id: tab.id,
                title: tab.title.clone(),
                target: tab.draft.target.clone(),
                active: active_tab_id == Some(tab.id),
                last_flow: tab.last_flow,
            })
            .collect();
        Ok(AiIpcPayload::RepeaterList {
            repeater_tabs,
            active_tab_id,
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn ipc_repeater_open(
        &mut self,
        flow_id: Option<FlowId>,
        flow_number: Option<u64>,
        use_original: bool,
        target: Option<String>,
        raw_request: Option<String>,
        title: Option<String>,
        blank: bool,
    ) -> Result<AiIpcPayload> {
        self.require_saved()?;
        ensure!(
            !self.quiesced,
            "项目正在切换或静默保存，暂无法打开 Repeater 标签"
        );
        let resolved_flow_id = if flow_id.is_some() || flow_number.is_some() {
            ensure!(!blank, "不能同时指定 --blank 与来源流量");
            Some(self.resolve_ipc_flow_id(flow_id, flow_number)?)
        } else {
            None
        };
        let request = if blank
            || (resolved_flow_id.is_none()
                && target.as_deref().map(str::trim).is_none_or(str::is_empty)
                && raw_request.is_none())
        {
            None
        } else {
            Some(resolve_repeater_open_request(
                self,
                resolved_flow_id,
                use_original,
                target.as_deref(),
                raw_request.as_deref(),
            )?)
        };
        let mut workspace = self.store.metadata().workspace()?;
        let resolved_title = match title.map(|t| t.trim().to_owned()).filter(|t| !t.is_empty()) {
            Some(custom) => custom,
            None => match &request {
                Some(req) => next_repeater_tab_title(&workspace, req),
                None => next_blank_repeater_tab_title(&workspace),
            },
        };
        let tab = WorkTab::from_request(request.as_ref(), resolved_title);
        let next_rev = workspace.revision.saturating_add(1);
        workspace.revision = next_rev;
        workspace.active = Some(tab.id);
        workspace.active_websocket_tab = None;
        workspace.tabs.push(tab.clone());
        workspace.validate()?;
        self.store.metadata_mut().save_workspace(&workspace)?;
        self.ai_ipc.repeater_revisions.insert((tab.id, next_rev));
        self.plugin_workspace_changed(&workspace).await;
        self.refresh_project_disk_bytes();
        let persisted_workspace = Some(workspace);
        let tab_id = tab.id;
        let tab_title = tab.title.clone();
        let tab_target = tab.draft.target.clone();
        if let Some(workspace) = persisted_workspace {
            self.emit(Event::WorkspaceChanged {
                project: self.project,
                workspace,
            })
            .await;
        }
        self.emit(Event::RepeaterOpened {
            project: self.project,
            tab,
        })
        .await;
        Ok(AiIpcPayload::RepeaterOpen {
            tab_id,
            title: tab_title,
            target: tab_target,
        })
    }

    async fn ipc_repeater_rename(&mut self, tab_id: TabId, title: String) -> Result<AiIpcPayload> {
        self.require_saved()?;
        ensure!(
            !self.quiesced,
            "项目正在切换或静默保存，暂无法重命名 Repeater 标签"
        );
        let trimmed = title.trim().to_owned();
        ensure!(!trimmed.is_empty(), "Repeater 标签标题不能为空");
        ensure!(trimmed.len() <= 128, "Repeater 标签标题不能超过 128 字节");
        let mut workspace = self.store.metadata().workspace()?;
        let tab = workspace
            .tabs
            .iter_mut()
            .find(|t| t.id == tab_id)
            .with_context(|| format!("未找到 Repeater 标签 {tab_id}"))?;
        tab.title.clone_from(&trimmed);
        workspace.revision = workspace.revision.saturating_add(1);
        self.apply_save_workspace(self.project, workspace).await?;
        Ok(AiIpcPayload::RepeaterRenamed {
            renamed_tab_id: tab_id,
            title: trimmed,
        })
    }

    async fn ipc_repeater_close(&mut self, tab_id: TabId) -> Result<AiIpcPayload> {
        self.require_saved()?;
        ensure!(
            !self.quiesced,
            "项目正在切换或静默保存，暂无法关闭 Repeater 标签"
        );
        let mut workspace = self.store.metadata().workspace()?;
        let pos = workspace
            .tabs
            .iter()
            .position(|t| t.id == tab_id)
            .with_context(|| format!("未找到 Repeater 标签 {tab_id}"))?;
        let removed = workspace.tabs.remove(pos);
        workspace.closed.push(removed);
        if workspace.closed.len() > 64 {
            let excess = workspace.closed.len() - 64;
            workspace.closed.drain(..excess);
        }
        if workspace.active == Some(tab_id) {
            workspace.active = workspace
                .tabs
                .get(pos)
                .or_else(|| pos.checked_sub(1).and_then(|i| workspace.tabs.get(i)))
                .map(|t| t.id);
        }
        let active_tab_id = workspace.active;
        workspace.revision = workspace.revision.saturating_add(1);
        self.apply_save_workspace(self.project, workspace).await?;
        Ok(AiIpcPayload::RepeaterClosed {
            closed_tab_id: tab_id,
            active_tab_id,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_ipc_repeater_send(
        &mut self,
        reply: tokio::sync::oneshot::Sender<AiIpcEnvelope>,
        tab_id: Option<TabId>,
        flow_id: Option<FlowId>,
        flow_number: Option<u64>,
        use_original: bool,
        target: Option<String>,
        raw_request: Option<String>,
        add_headers: Vec<(String, String)>,
        remove_headers: Vec<String>,
        override_body: Option<String>,
        override_body_base64: Option<String>,
        insecure: bool,
    ) -> std::result::Result<(), (tokio::sync::oneshot::Sender<AiIpcEnvelope>, anyhow::Error)> {
        let prepared = (|| -> Result<_> {
            self.require_saved()?;
            ensure!(
                !self.quiesced,
                "项目正在切换或静默保存，暂无法执行 Repeater 发送"
            );
            ensure!(
                self.ai_ipc.jobs.len() < MAX_CONCURRENT_IPC_CLIENTS,
                "并发 IPC Repeater 请求已达上限"
            );
            ensure!(
                override_body.is_none() || override_body_base64.is_none(),
                "不能同时指定 override_body 与 override_body_base64"
            );
            let override_body_bytes = match (override_body, override_body_base64) {
                (Some(text), None) => Some(text.into_bytes()),
                (None, Some(b64)) => Some(
                    B64_STANDARD
                        .decode(b64.trim())
                        .context("解析 override_body_base64 失败")?,
                ),
                (None, None) => None,
                (Some(_), Some(_)) => unreachable!(),
            };
            let workspace = self.store.metadata().workspace_arc()?;
            let mut request = if let Some(tid) = tab_id {
                ensure!(
                    flow_id.is_none()
                        && flow_number.is_none()
                        && target.is_none()
                        && raw_request.is_none(),
                    "不能同时指定 tab_id 与 flow/target/raw_request"
                );
                let tab = workspace
                    .tabs
                    .iter()
                    .find(|t| t.id == tid)
                    .with_context(|| format!("未找到 Repeater 标签 {tid}"))?;
                let target_origin = tab.draft.target.trim();
                ensure!(
                    !target_origin.is_empty(),
                    "Repeater 标签 {tid} 尚未配置目标 origin，请先设置目标地址后再发送"
                );
                let normalized_raw = ensure_header_terminator(&tab.draft.raw);
                let version =
                    detect_request_line_version(&normalized_raw).unwrap_or(tab.draft.version);
                parse_repeater_request(&normalized_raw, target_origin, version, true)
                    .context("解析 Repeater 标签草稿失败")?
            } else {
                let resolved_flow_id = if flow_id.is_some() || flow_number.is_some() {
                    Some(self.resolve_ipc_flow_id(flow_id, flow_number)?)
                } else {
                    None
                };
                resolve_repeater_open_request(
                    self,
                    resolved_flow_id,
                    use_original,
                    target.as_deref(),
                    raw_request.as_deref(),
                )?
            };
            let base_request = request.clone();
            apply_header_and_body_overrides(
                &mut request.headers,
                &mut request.body,
                remove_headers,
                add_headers,
                override_body_bytes,
            )?;
            let settings = workspace.repeater_settings.clone();
            let runtime_cfg = self.build_repeater_send_runtime_config(
                &workspace,
                &settings,
                300,
                insecure,
                false,
                false,
            )?;
            let started_unix_ms = crate::codec_util::now_unix_ms();
            let hook_scope = workspace.scope.clone();
            Ok((
                base_request,
                request,
                settings,
                runtime_cfg,
                started_unix_ms,
                hook_scope,
            ))
        })();
        let (base_request, request, settings, runtime_cfg, started_unix_ms, hook_scope) =
            match prepared {
                Ok(val) => val,
                Err(err) => return Err((reply, err)),
            };
        let project = self.project;
        let sessions = self.sessions.runtime.clone();
        let provenance = self.storage.provenance.clone();
        let session_hooks = self.strict_session_action_hook_entries();
        let http_hooks = self.tool_http_hook_entries();
        let plugin_events = self.events.clone();
        self.ai_ipc.refresh_cancel_if_idle(&self.cancel);
        let cancel = self.ai_ipc.job_cancel.child_token();
        self.ai_ipc.jobs.spawn(async move {
            let outcome = execute_ipc_repeater_send(
                base_request,
                request,
                settings,
                runtime_cfg,
                started_unix_ms,
                sessions,
                provenance,
                session_hooks,
                http_hooks,
                hook_scope,
                plugin_events,
                cancel,
            )
            .await;
            IpcRepeaterCompletion {
                project,
                tab_id,
                reply,
                outcome,
            }
        });
        Ok(())
    }

    async fn ipc_slim_save(
        &mut self,
        path: &str,
        options: Option<SlimSaveOptions>,
    ) -> Result<AiIpcPayload> {
        let trimmed = path.trim();
        ensure!(!trimmed.is_empty(), "瘦身保存目标路径不能为空");
        let dest = PathBuf::from(trimmed);
        ensure!(
            self.store.path.as_deref() != Some(dest.as_path())
                && !self
                    .project_lock
                    .as_ref()
                    .is_some_and(|lock| lock.matches_path(&dest)),
            "瘦身另存为必须选择新的目标路径，不会原地覆盖当前项目"
        );
        let opts = options.unwrap_or_default();
        let pending_prov = self.storage.provenance.snapshot_all();
        let _slim_lock = crate::service::project_lock::acquire_active_project_lock(&dest)?;
        let report = self.store.slim_save_as(
            Path::new(&dest),
            &opts,
            self.storage.recovery.make_contiguous(),
            self.storage.websocket_recovery.make_contiguous(),
            &self.intruder.recovery,
            &pending_prov,
            &self.cancel,
        )?;
        self.emit(Event::ProjectSlimSaved {
            project: self.project,
            path: dest,
            result: Ok(report.clone()),
        })
        .await;
        Ok(AiIpcPayload::SlimSave { report })
    }

    async fn ipc_export_ca(&mut self, path: &str, pem: Option<bool>) -> Result<AiIpcPayload> {
        let trimmed = path.trim();
        ensure!(!trimmed.is_empty(), "导出 CA 目标路径不能为空");
        let dest = PathBuf::from(trimmed);
        let use_pem = pem.unwrap_or_else(|| {
            dest.extension().is_some_and(|ext| {
                ext.eq_ignore_ascii_case("pem") || ext.eq_ignore_ascii_case("crt")
            })
        });
        let ca = self.authority().await?;
        let der = ca.certificate_der();
        let subject = mio_proxy::UpstreamTls::certificate_display_name(&der)
            .unwrap_or_else(|_| "MIO local CA".into());
        let bytes = if use_pem {
            ca.certificate_pem().into_bytes()
        } else {
            der
        };
        let output = dest.clone();
        tokio::task::spawn_blocking(move || authority::export(&bytes, &output)).await??;
        self.emit(Event::CaExported { path: dest.clone() }).await;
        Ok(AiIpcPayload::CaExported {
            ca_path: dest.to_string_lossy().into_owned(),
            ca_format: if use_pem { "pem".into() } else { "der".into() },
            ca_subject: subject,
        })
    }

    fn ipc_ca_presets(&self) -> Result<AiIpcPayload> {
        Ok(AiIpcPayload::CaPresets {
            presets: builtin_ca_preset_infos(),
        })
    }

    async fn ipc_ca_preset_use(&mut self, preset_id: &str) -> Result<AiIpcPayload> {
        let trimmed = preset_id.trim();
        if trimmed.eq_ignore_ascii_case("auto") {
            let local_ca = self.local_authority().await?;
            self.set_preferred_ca_preset(None).await;
            let (primary, fallbacks) = self.build_authority_pool_from_local(local_ca.clone()).await?;
            for proxy in self.proxy.handles() {
                proxy.set_authority_pool(primary.clone(), fallbacks.clone());
            }
            let der = local_ca.certificate_der();
            let fingerprint = authority::fingerprint_sha256(&der);
            self.emit(Event::CaRegenerated {
                fingerprint: fingerprint.clone(),
            })
            .await;
            let subject = mio_proxy::UpstreamTls::certificate_display_name(&der)
                .unwrap_or_else(|_| "MIO local CA".into());
            return Ok(AiIpcPayload::CaPresetApplied {
                preset_id: "auto".into(),
                ca_fingerprint: fingerprint,
                ca_subject: subject,
            });
        }
        let preset = resolve_ca_preset(trimmed)?;
        let local_ca = self.local_authority().await?;
        self.set_preferred_ca_preset(Some(preset)).await;
        let (primary, fallbacks) = self.build_authority_pool_from_local(local_ca).await?;
        for proxy in self.proxy.handles() {
            proxy.set_authority_pool(primary.clone(), fallbacks.clone());
        }
        let der = primary.certificate_der();
        let fingerprint = authority::fingerprint_sha256(&der);
        self.emit(Event::CaRegenerated {
            fingerprint: fingerprint.clone(),
        })
        .await;
        let subject = mio_proxy::UpstreamTls::certificate_display_name(&der)
            .unwrap_or_else(|_| preset.display_name.to_string());
        Ok(AiIpcPayload::CaPresetApplied {
            preset_id: preset.id.to_string(),
            ca_fingerprint: fingerprint,
            ca_subject: subject,
        })
    }

    async fn ipc_proxy_start(&mut self, bind_address: Option<String>) -> Result<AiIpcPayload> {
        self.check_project(self.project)?;
        self.require_saved()?;
        ensure!(!self.quiesced, "正在保存并切换项目；监听未启动");
        let explicit_override: Option<std::net::SocketAddr> =
            match bind_address.as_deref().map(str::trim) {
                Some(addr) if !addr.is_empty() => Some(
                    addr.parse()
                        .context("无效的监听 SocketAddr（例如 127.0.0.1:8080）")?,
                ),
                _ => None,
            };
        let listen = explicit_override
            .unwrap_or_else(|| "127.0.0.1:8080".parse().expect("valid default loopback"));
        let prev_listeners = self.proxy.active_listeners();
        if let Some(addr) = explicit_override
            && addr.port() != 0
            && !prev_listeners
                .iter()
                .any(|(_, held)| crate::proxy_listener_addrs_overlap(*held, addr))
        {
            let locks_dir = crate::service::listener_lock::resolve_listener_locks_dir(
                self.preferences_path.as_deref(),
            );
            let test_lock = crate::service::listener_lock::acquire_listener_lock(
                locks_dir.as_deref(),
                addr,
            )?;
            drop(test_lock);
        }
        if self.proxy.is_running() {
            self.stop_proxy().await?;
        }
        if let Err(err) = self
            .start_proxy_with_override(self.project, listen, explicit_override)
            .await
        {
            if let Some((_, prev_addr)) = prev_listeners.first().copied() {
                let rollback_override = (prev_listeners.len() == 1).then_some(prev_addr);
                let _ = self
                    .start_proxy_with_override(self.project, prev_addr, rollback_override)
                    .await;
                self.proxy_state().await;
            }
            return Err(err);
        }
        Ok(AiIpcPayload::ProxyControl {
            proxy_running: self.proxy.primary.is_some(),
            proxy_address: self.proxy.primary_address().map(|addr| addr.to_string()),
            intercept_requests: self.proxy.intercept_requests,
            intercept_responses: self.proxy.intercept_responses,
        })
    }

    async fn ipc_proxy_stop(&mut self) -> Result<AiIpcPayload> {
        self.command_proxy_intercept(Command::StopProxy {
            project: self.project,
        })
        .await?;
        Ok(AiIpcPayload::ProxyControl {
            proxy_running: self.proxy.primary.is_some(),
            proxy_address: self.proxy.primary_address().map(|addr| addr.to_string()),
            intercept_requests: self.proxy.intercept_requests,
            intercept_responses: self.proxy.intercept_responses,
        })
    }

    async fn ipc_proxy_intercept(
        &mut self,
        requests: Option<bool>,
        responses: Option<bool>,
    ) -> Result<AiIpcPayload> {
        if requests.is_some() || responses.is_some() {
            let reqs = requests.unwrap_or(self.proxy.intercept_requests);
            let resps = responses.unwrap_or(self.proxy.intercept_responses);
            if resps
                && !self.quiesced
                && self.unsaved_count() == 0
                && let Ok(mut workspace) = self.store.metadata().workspace()
                && !workspace.proxy_interception.response.enabled
            {
                // Default workspace ships with response interception ruleset disabled and a
                // narrow `Content-Type ~= text` rule. When enabling response interception via
                // CLI/IPC on untouched defaults, enable the response ruleset and clear the
                // default narrow rule so ordinary HTTP responses enter `proxy pending`.
                let default_resp = crate::ProxyInterceptionSettings::default().response;
                let untouched_default = workspace.proxy_interception.response == default_resp;
                workspace.proxy_interception.response.enabled = true;
                if untouched_default {
                    for rule in &mut workspace.proxy_interception.response.rules {
                        rule.enabled = false;
                    }
                }
                workspace.revision = workspace.revision.saturating_add(1);
                self.apply_save_workspace(self.project, workspace).await?;
            }
            self.command_proxy_intercept(Command::SetIntercept {
                project: self.project,
                requests: reqs,
                responses: resps,
            })
            .await?;
        }
        Ok(AiIpcPayload::ProxyControl {
            proxy_running: self.proxy.primary.is_some(),
            proxy_address: self.proxy.primary_address().map(|addr| addr.to_string()),
            intercept_requests: self.proxy.intercept_requests,
            intercept_responses: self.proxy.intercept_responses,
        })
    }

    fn ipc_proxy_pending(&self) -> AiIpcPayload {
        let mut items: Vec<AiIpcPendingItem> = self
            .proxy
            .pending
            .iter()
            .filter(|(_, p)| !p.reply.is_closed())
            .map(|(&flow_id, p)| AiIpcPendingItem {
                flow_id,
                revision: p.revision,
                stage: match p.stage {
                    InterceptStage::Request => "request".into(),
                    InterceptStage::Response => "response".into(),
                },
                response_head_only: p.response_head_only,
                method: p.intercepted_request.method.clone(),
                url: p.intercepted_request.url.clone(),
                status: p.intercepted_response.as_ref().map(|r| r.status),
            })
            .collect();
        items.sort_by_key(|i| i.flow_id);
        AiIpcPayload::ProxyPending {
            pending_items: items,
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn ipc_proxy_decide(
        &mut self,
        flow_id: FlowId,
        revision: u64,
        drop_flow: bool,
        add_headers: Vec<(String, String)>,
        remove_headers: Vec<String>,
        override_body: Option<String>,
        override_status: Option<u16>,
    ) -> Result<AiIpcPayload> {
        let decision = if drop_flow {
            Decision::Drop
        } else {
            let pending = self
                .proxy
                .pending
                .get(&flow_id)
                .context("拦截流量不存在或已结束")?;
            match pending.stage {
                InterceptStage::Request => {
                    let mut req = pending.intercepted_request.clone();
                    apply_header_and_body_overrides(
                        &mut req.headers,
                        &mut req.body,
                        remove_headers,
                        add_headers,
                        override_body.map(String::into_bytes),
                    )?;
                    Decision::ForwardRequest(req)
                }
                InterceptStage::Response => {
                    if pending.response_head_only && override_body.is_some() {
                        bail!("SSE 响应尚在流式接收，不能修改响应正文");
                    }
                    let mut resp = pending
                        .intercepted_response
                        .clone()
                        .context("响应阶段缺少被拦截响应报文")?;
                    if let Some(code) = override_status {
                        if pending.response_head_only {
                            ensure!(
                                (200..=599).contains(&code),
                                "SSE 响应状态码必须在 200..=599 之间"
                            );
                        } else {
                            ensure!(
                                (100..=599).contains(&code),
                                "HTTP 响应状态码必须在 100..=599 之间"
                            );
                        }
                        resp.status = code;
                    }
                    apply_header_and_body_overrides(
                        &mut resp.headers,
                        &mut resp.body,
                        remove_headers,
                        add_headers,
                        override_body.map(String::into_bytes),
                    )?;
                    Decision::ForwardResponse(resp)
                }
            }
        };
        self.command_proxy_intercept(Command::Decide {
            project: self.project,
            flow_id,
            revision,
            decision,
        })
        .await?;
        Ok(AiIpcPayload::ProxyDecided {
            decided_flow_id: flow_id,
            dropped: drop_flow,
        })
    }

    fn ipc_websocket_list(&self, limit: usize) -> Result<AiIpcPayload> {
        let (mut total, mut messages) = self.store.websocket().list_messages(limit)?;
        for cap in self.storage.websocket_recovery.iter().rev() {
            if !messages.iter().any(|m| m.id == cap.record.id) {
                total = total.saturating_add(1);
                if messages.len() < limit.clamp(1, 500) {
                    messages.insert(0, cap.record.as_ref().clone());
                }
            }
        }
        let ws_messages_text = messages
            .iter()
            .map(|m| String::from_utf8_lossy(&m.payload).into_owned())
            .collect();
        Ok(AiIpcPayload::WebSocketList {
            ws_total: total,
            ws_messages: messages,
            ws_messages_text,
        })
    }

    fn ipc_shutdown(&mut self) -> Result<AiIpcPayload> {
        self.cancel.cancel();
        Ok(AiIpcPayload::Shutdown {
            shutting_down: true,
        })
    }
}

fn resolve_repeater_open_request(
    state: &State,
    flow_id: Option<FlowId>,
    use_original: bool,
    target: Option<&str>,
    raw_request: Option<&str>,
) -> Result<HttpRequest> {
    match (flow_id, target, raw_request) {
        (Some(id), None, None) => {
            let record = state.read_flow(id)?;
            if use_original && let Some(orig_req) = state.original_flow(id)?.request {
                Ok(orig_req)
            } else {
                Ok(record.request)
            }
        }
        (None, Some(origin), Some(raw)) => {
            let origin = origin.trim();
            ensure!(!origin.is_empty(), "Repeater 目标 origin 不能为空");
            let normalized_raw = ensure_header_terminator(raw.as_bytes());
            let version =
                detect_request_line_version(&normalized_raw).unwrap_or(HttpVersion::Http11);
            parse_repeater_request(&normalized_raw, origin, version, true)
                .context("解析自定义 HTTP 请求报文失败")
        }
        (None, Some(origin), None) => {
            let origin = origin.trim();
            ensure!(!origin.is_empty(), "Repeater 目标 origin 不能为空");
            let parsed = url::Url::parse(origin)
                .context("无效的目标 URL/origin（例如 http://127.0.0.1:8080 或 https://example.invalid/path）")?;
            let host = parsed.host_str().context("目标 URL 缺少主机名")?;
            let host_header = match parsed.port() {
                Some(port) => format!("{host}:{port}"),
                None => host.to_owned(),
            };
            let mut path_and_query = parsed.path().to_owned();
            if path_and_query.is_empty() {
                path_and_query.push('/');
            }
            if let Some(q) = parsed.query() {
                path_and_query.push('?');
                path_and_query.push_str(q);
            }
            let origin_only = format!("{}://{host_header}", parsed.scheme());
            let raw_template =
                format!("GET {path_and_query} HTTP/1.1\r\nHost: {host_header}\r\n\r\n");
            parse_repeater_request(
                raw_template.as_bytes(),
                &origin_only,
                HttpVersion::Http11,
                true,
            )
            .context("构造默认模板 HTTP 请求失败")
        }
        (Some(_), Some(_), _) | (Some(_), _, Some(_)) => {
            bail!("不能同时指定 flow_id 与自定义 target/raw_request")
        }
        _ => bail!("必须指定来源流量（--flow）、已有标签（--tab）或目标地址（--target）"),
    }
}

fn ensure_header_terminator(raw: &[u8]) -> Vec<u8> {
    if raw.windows(4).any(|w| w == b"\r\n\r\n") || raw.windows(2).any(|w| w == b"\n\n") {
        return raw.to_vec();
    }
    let mut out = raw.to_vec();
    if out.ends_with(b"\r\n") {
        out.extend_from_slice(b"\r\n");
    } else if out.ends_with(b"\n") {
        out.push(b'\n');
    } else {
        out.extend_from_slice(b"\r\n\r\n");
    }
    out
}

fn next_repeater_tab_title(workspace: &Workspace, request: &HttpRequest) -> String {
    let mut number = 1usize;
    while workspace
        .tabs
        .iter()
        .chain(&workspace.closed)
        .any(|existing| {
            existing.title == number.to_string()
                || existing.title.starts_with(&format!("{number}: "))
        })
    {
        number += 1;
    }
    let path = concise_request_path(&request.url);
    format!("{number}: {path}")
}

fn next_blank_repeater_tab_title(workspace: &Workspace) -> String {
    let mut number = 1usize;
    while workspace
        .tabs
        .iter()
        .chain(&workspace.closed)
        .any(|existing| {
            existing.title == number.to_string()
                || existing.title.starts_with(&format!("{number}: "))
        })
    {
        number += 1;
    }
    format!("{number}")
}

fn concise_request_path(url: &str) -> String {
    let trimmed = url.trim();
    let raw_path = if let Some((_, tail)) = trimmed.split_once("://") {
        match tail.find(['/', '?', '#']) {
            Some(idx) if tail.as_bytes()[idx] == b'/' => &tail[idx..],
            _ => "/",
        }
    } else if trimmed.starts_with('/') {
        trimmed
    } else {
        "/"
    };
    let without_query = raw_path.split(['?', '#']).next().unwrap_or("/").trim();
    let clean = if without_query.is_empty() {
        "/"
    } else {
        without_query
    };
    if clean.chars().count() <= 28 {
        clean.to_owned()
    } else {
        let head: String = clean.chars().take(27).collect();
        format!("{head}…")
    }
}

fn apply_header_and_body_overrides(
    headers: &mut Vec<Header>,
    body: &mut Vec<u8>,
    remove_headers: Vec<String>,
    add_headers: Vec<(String, String)>,
    override_body: Option<Vec<u8>>,
) -> Result<()> {
    for name in &remove_headers {
        ensure!(
            crate::http::token(name.as_bytes()),
            "HTTP 头部名称格式无效：{name}"
        );
    }
    for (name, value) in &add_headers {
        ensure!(
            crate::http::token(name.as_bytes()),
            "HTTP 头部名称格式无效：{name}"
        );
        ensure!(
            crate::http::valid_header_value_bytes(value.as_bytes()),
            "HTTP 头部值包含非法控制字符：{name}"
        );
    }
    for name in remove_headers {
        headers.retain(|h| !h.name.eq_ignore_ascii_case(&name));
    }
    for (name, value) in add_headers {
        headers.retain(|h| !h.name.eq_ignore_ascii_case(&name));
        headers.push(Header {
            name,
            value: value.into_bytes(),
        });
    }
    if let Some(bytes) = override_body {
        ensure!(
            bytes.len() <= crate::http::MAX_BODY,
            "覆盖报文正文超过 16 MiB 上限"
        );
        headers.retain(|h| {
            !h.name.eq_ignore_ascii_case("content-length")
                && !h.name.eq_ignore_ascii_case("transfer-encoding")
        });
        headers.push(Header {
            name: "Content-Length".into(),
            value: bytes.len().to_string().into_bytes(),
        });
        *body = bytes;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn execute_ipc_repeater_send(
    original_request: HttpRequest,
    mut request: HttpRequest,
    settings: crate::RepeaterSettings,
    runtime_cfg: RepeaterSendRuntimeConfig,
    started_unix_ms: i64,
    sessions: crate::sessions::SessionRuntime,
    provenance: crate::ProvenanceTracker,
    session_hooks: Vec<crate::service::plugin_service::hooks::PreSendPluginHook>,
    http_hooks: Vec<crate::service::plugin_service::hooks::PreSendPluginHook>,
    hook_scope: crate::TargetScope,
    plugin_events: tokio::sync::mpsc::Sender<Event>,
    cancel: tokio_util::sync::CancellationToken,
) -> Result<IpcRepeaterOutcome> {
    let run_id = crate::Uuid::new_v4();
    if request != original_request {
        provenance.record_request(
            run_id,
            &original_request,
            ProvenanceActor::CliRepeaterOverride,
            &request,
        );
    }
    let req_version = request.version;
    apply_repeater_protocol_options(
        run_id,
        &original_request,
        &mut request,
        &settings,
        req_version,
        &provenance,
    );
    let mut record = pending_repeater_flow_record(run_id, request, started_unix_ms);
    let started = std::time::Instant::now();
    let deadline = started + runtime_cfg.request_timeout;
    let initial_send_config = runtime_cfg.build_send_config(
        Some(&record.request.url),
        runtime_cfg.request_timeout,
        Some(record.request.version),
    );
    if apply_repeater_session_rules(
        &sessions,
        SessionTool::MioAi,
        &provenance,
        run_id,
        &original_request,
        &mut record,
        &settings,
        None,
        true,
        &initial_send_config,
        &cancel,
        deadline,
        started,
    )
    .await
    .is_none()
    {
        provenance.remove(run_id);
        let msg = match &record.summary.state {
            FlowState::Failed(reason) => reason.clone(),
            _ => "Session 规则或宏前置请求失败，已拒绝裸发请求".into(),
        };
        bail!(msg);
    }
    if !session_hooks.is_empty() || !http_hooks.is_empty() {
        let mut current = record.request.clone();
        match crate::service::plugin_service::hooks::run_pre_send_plugin_hooks_configured(
            &session_hooks,
            &http_hooks,
            Some(&hook_scope),
            Some(&plugin_events),
            run_id,
            mio_plugin_api::protocol::SourceDto::Repeater,
            &mut current,
            Some((&provenance, &original_request)),
            deadline,
            &cancel,
        )
        .await
        {
            crate::service::plugin_service::hooks::PreSendHookOutcome::Proceed { .. } => {
                settings.apply_protocol_options(&mut current, req_version);
                crate::service::plugin_service::hooks::sync_flow_request(&mut record, current);
            }
            crate::service::plugin_service::hooks::PreSendHookOutcome::Dropped => {
                provenance.remove(run_id);
                bail!("插件请求钩子已丢弃该请求，未发送");
            }
            crate::service::plugin_service::hooks::PreSendHookOutcome::Failed(message) => {
                provenance.remove(run_id);
                bail!(message);
            }
        }
    }
    let remaining = deadline
        .saturating_duration_since(std::time::Instant::now())
        .max(std::time::Duration::from_millis(1));
    let send_config = runtime_cfg.build_send_config(
        Some(&record.request.url),
        remaining,
        Some(record.request.version),
    );
    let response =
        match mio_proxy::send(record.request.clone(), send_config.clone(), cancel.clone())
            .await
            .context("Repeater 发送请求失败")
        {
            Ok(resp) => resp,
            Err(err) => {
                provenance.remove(run_id);
                return Err(err);
            }
        };
    sessions.observe_response(SessionTool::MioAi, &record.request.url, &response);
    let original_response = response.clone();
    let unpacked = if settings.unpack_compressed_responses {
        spawn_unpack_response(
            response.clone(),
            record.request.method.clone(),
            send_config.limits.max_body_bytes,
            cancel.clone(),
            deadline,
        )
        .await
        .ok()
        .and_then(Result::ok)
        .flatten()
        .filter(|u| u != &original_response)
    } else {
        None
    };
    let elapsed_ms = started.elapsed().as_millis().min(u64::MAX as u128) as u64;
    let request_mutated = record.request != original_request;
    let initial_pending = request_mutated.then(|| {
        pending_repeater_flow_record(run_id, original_request.clone(), started_unix_ms)
    });
    let mutated_pending = request_mutated.then(|| {
        let mut mutated =
            pending_repeater_flow_record(run_id, record.request.clone(), started_unix_ms);
        mutated.summary.revision = 2;
        mutated
    });
    let base_rev = if request_mutated { 3 } else { 1 };
    let response_unpacked = unpacked.is_some();
    let (received, final_response, final_rev) = if let Some(unpacked_resp) = unpacked {
        provenance.record_response(
            run_id,
            &original_response,
            ProvenanceActor::UnpackCompressed,
            &unpacked_resp,
        );
        let recv_record = FlowRecord {
            summary: FlowSummary {
                id: run_id,
                revision: base_rev,
                source: TrafficSource::Repeater,
                method: record.request.method.clone(),
                url: record.request.url.clone(),
                status: Some(original_response.status),
                state: FlowState::Complete,
                request_bytes: record.request.body.len() as u64,
                response_bytes: original_response.body.len() as u64,
                started_unix_ms,
                elapsed_ms,
            },
            request: record.request.clone(),
            response: Some(original_response.clone()),
        };
        (Some(recv_record), unpacked_resp, base_rev + 1)
    } else {
        (None, response, base_rev)
    };
    record.summary.status = Some(final_response.status);
    record.summary.response_bytes = final_response.body.len() as u64;
    record.summary.state = FlowState::Complete;
    record.summary.revision = final_rev;
    record.summary.elapsed_ms = elapsed_ms;
    record.response = Some(final_response);
    let flow_provenance = provenance.get(run_id).unwrap_or_default();
    Ok(IpcRepeaterOutcome {
        initial_pending,
        mutated_pending,
        received,
        record,
        original_request: request_mutated.then_some(original_request),
        original_response: response_unpacked.then_some(original_response),
        provenance: flow_provenance,
    })
}
