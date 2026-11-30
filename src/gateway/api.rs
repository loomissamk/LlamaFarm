//! REST API handlers for the web dashboard.
//!
//! All `/api/*` routes require bearer token authentication (PairingGuard).

use super::{build_gateway_runtime_snapshot_with_federation, client_key_from_request, AppState};
use crate::channels::DiscordChannel;
use crate::config::schema::{OllamaModelPlacementConfig, OllamaWorkerConfig};
use crate::config::FederationRole;
use crate::federation::peer_registry::{
    FederationCapabilities, FederationLoadedModel, FederationLocalNodeSummary,
    FederationNodeCapacity, FederationPeersResponse, FederationRuntimeFacts,
};
use crate::federation::remote_subagent::{
    FederationTaskAccepted, FederationTaskEvent, FederationTaskManager, FederationTaskRequest,
    FEDERATION_AUTH_HEADER, FEDERATION_TASK_ID_HEADER,
};
use crate::security::pairing::constant_time_eq;
use axum::{
    body::{Body, Bytes},
    extract::{ConnectInfo, Path, Query, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{
        sse::{Event, KeepAlive, Sse},
        IntoResponse, Json, Response,
    },
};
use chrono::{DateTime, Utc};
use futures_util::stream;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    convert::Infallible,
    net::SocketAddr,
    path::{Component, Path as FsPath, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const MASKED_SECRET: &str = "***MASKED***";
const WORKSPACE_EDITOR_FILES: &[&str] = &["AGENTS.md"];
const GOD_CONFIG_PRESET_FILE: &str = "config.template.toml";
const SAFE_CONFIG_PRESET_FILE: &str = "config.preset.safe.toml";
const GOD_WORKSPACE_AGENTS_PRESET_FILE: &str = "workspace.preset.god.AGENTS.md";
const SAFE_WORKSPACE_AGENTS_PRESET_FILE: &str = "workspace.preset.safe.AGENTS.md";
static DISCORD_RESTART_REQUIRED: AtomicBool = AtomicBool::new(false);

// ── Bearer token auth extractor ─────────────────────────────────

/// Extract and validate bearer token from Authorization header.
fn extract_bearer_token(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|auth| auth.strip_prefix("Bearer "))
}

/// Verify bearer token against PairingGuard. Returns error response if unauthorized.
pub(crate) fn require_auth(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<(), (StatusCode, Json<serde_json::Value>)> {
    if !state.pairing.require_pairing() {
        return Ok(());
    }

    let token = extract_bearer_token(headers).unwrap_or("");
    if state.pairing.is_authenticated(token) {
        Ok(())
    } else {
        Err((
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({
                "error": "Unauthorized — pair first via POST /pair, then send Authorization: Bearer <token>"
            })),
        ))
    }
}

fn federation_disabled_response() -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(serde_json::json!({
            "error": "Federation is disabled on this node"
        })),
    )
        .into_response()
}

fn require_federation_peer_auth(
    state: &AppState,
    headers: &HeaderMap,
    peer_addr: SocketAddr,
) -> Result<(), Response> {
    if state.federation.is_none() {
        return Err(federation_disabled_response());
    }

    let client = client_key_from_request(Some(peer_addr), headers, state.trust_forwarded_headers);
    if !crate::tools::url_validation::is_private_or_local_host(&client) {
        return Err((
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({
                "error": "Federation peer API only accepts trusted local/LAN callers"
            })),
        )
            .into_response());
    }

    let expected_token = std::env::var("LLAMAFARM_FEDERATION_TOKEN")
        .unwrap_or_default()
        .trim()
        .to_string();
    if expected_token.is_empty() {
        return Ok(());
    }

    let provided_token = headers
        .get(FEDERATION_AUTH_HEADER)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    if constant_time_eq(&expected_token, provided_token.trim()) {
        Ok(())
    } else {
        Err((
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({
                "error": "Federation peer authentication failed"
            })),
        )
            .into_response())
    }
}

async fn build_federation_peers_response(state: &AppState) -> FederationPeersResponse {
    let config = state.config.lock().clone();
    let mut response = if let Some(federation) = &state.federation {
        let mut response = federation.peers_response();
        let runtime = state.runtime_snapshot();
        response.local_node.gateway_host = runtime.effective_gateway_host.clone();
        response
    } else {
        FederationPeersResponse {
            enabled: false,
            configured_enabled: config.federation.enabled,
            local_node: FederationLocalNodeSummary {
                node_id: config.federation.node_name.clone(),
                display_name: config.federation.node_name,
                api_port: state.runtime_snapshot().effective_gateway_port,
                role: config.federation.default_role,
                allow_remote_subagents: config.federation.allow_remote_subagents,
                discovery_mode: config.federation.discovery_mode,
                service_name: config.federation.service_name,
                gateway_host: state.runtime_snapshot().effective_gateway_host.clone(),
            },
            local_capabilities: None,
            peers: Vec::new(),
        }
    };
    response.configured_enabled = config.federation.enabled;
    response.local_capabilities = Some(build_local_capabilities(state).await);
    response
}

fn parse_memory_category(raw: &str) -> crate::memory::MemoryCategory {
    match raw {
        "core" => crate::memory::MemoryCategory::Core,
        "daily" => crate::memory::MemoryCategory::Daily,
        "conversation" => crate::memory::MemoryCategory::Conversation,
        other => crate::memory::MemoryCategory::Custom(other.to_string()),
    }
}

fn parse_cron_schedule(
    schedule_kind: Option<&str>,
    schedule: Option<&str>,
    run_at: Option<&str>,
    every_ms: Option<u64>,
    timezone: Option<&str>,
) -> Result<crate::cron::Schedule, String> {
    let parsed = match schedule_kind
        .unwrap_or("cron")
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "cron" => {
            let expr = schedule
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .ok_or_else(|| "schedule is required for cron jobs".to_string())?;
            Ok(crate::cron::Schedule::Cron {
                expr: expr.to_string(),
                tz: timezone
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(str::to_string),
            })
        }
        "at" => {
            let raw = run_at
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .ok_or_else(|| "run_at is required for one-time jobs".to_string())?;
            let at = chrono::DateTime::parse_from_rfc3339(raw)
                .map_err(|error| format!("run_at must be RFC3339: {error}"))?
                .with_timezone(&Utc);
            Ok(crate::cron::Schedule::At { at })
        }
        "every" => {
            let every_ms =
                every_ms.ok_or_else(|| "every_ms is required for interval jobs".to_string())?;
            if every_ms == 0 {
                return Err("every_ms must be greater than 0".to_string());
            }
            Ok(crate::cron::Schedule::Every { every_ms })
        }
        other => Err(format!(
            "unsupported schedule_kind '{other}' (expected cron, at, or every)"
        )),
    }?;

    crate::cron::validate_schedule(&parsed, Utc::now()).map_err(|error| error.to_string())?;
    Ok(parsed)
}

fn cron_job_json(job: &crate::cron::CronJob) -> serde_json::Value {
    serde_json::json!({
        "id": job.id,
        "name": job.name,
        "command": job.command,
        "expression": job.expression,
        "schedule": job.schedule,
        "next_run": job.next_run.to_rfc3339(),
        "last_run": job.last_run.map(|t| t.to_rfc3339()),
        "last_status": job.last_status,
        "last_output": job.last_output,
        "enabled": job.enabled,
    })
}

fn federation_event_is_terminal(event: &FederationTaskEvent) -> bool {
    matches!(event.event_type.as_str(), "done" | "error")
}

fn serialize_federation_sse_event(event: &FederationTaskEvent) -> Result<Event, Infallible> {
    Ok(
        Event::default().data(serde_json::to_string(event).unwrap_or_else(|_| {
            serde_json::json!({
                "type": "error",
                "task_id": event.task_id,
                "timestamp": Utc::now().to_rfc3339(),
                "message": "Failed to serialize federation event",
            })
            .to_string()
        })),
    )
}

fn build_federation_user_prompt(request: &FederationTaskRequest) -> String {
    let prompt = request.prompt.trim();
    let context = request
        .context
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let requester = request
        .requester_name
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .or_else(|| {
            request
                .requester_node_id
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
        })
        .unwrap_or("federation-peer");

    match context {
        Some(context) => {
            format!("[Requester]\n{requester}\n\n[Context]\n{context}\n\n[Task]\n{prompt}")
        }
        None => format!("[Requester]\n{requester}\n\n[Task]\n{prompt}"),
    }
}

fn split_federation_tool_progress_payload(raw: &str) -> (&str, Option<&str>) {
    let trimmed = raw.trim_end();
    match trimmed.split_once('\n') {
        Some((header, output)) => (header.trim(), Some(output)),
        None => (trimmed.trim(), None),
    }
}

fn parse_federation_tool_completion_payload(raw: &str) -> Option<(String, Option<u64>)> {
    let trimmed = raw.trim();
    let (name_part, duration_part) = trimmed.rsplit_once(" (")?;
    let duration_part = duration_part.strip_suffix(')')?;
    let secs = duration_part.strip_suffix('s')?.parse::<u64>().ok();
    Some((name_part.trim().to_string(), secs))
}

fn federation_event_from_delta(task_id: &str, delta: &str) -> Option<FederationTaskEvent> {
    if delta == crate::agent::loop_::DRAFT_CLEAR_SENTINEL {
        return None;
    }

    if let Some(metrics) = crate::agent::loop_::parse_inference_metrics_delta(delta) {
        return Some(FederationTaskEvent {
            event_type: "metrics".to_string(),
            task_id: task_id.to_string(),
            timestamp: Utc::now().to_rfc3339(),
            content: None,
            full_response: None,
            name: None,
            args: None,
            success: None,
            duration_secs: None,
            output: None,
            message: None,
            metrics: serde_json::to_value(metrics).ok(),
        });
    }

    if let Some(progress) = delta.strip_prefix(crate::agent::loop_::DRAFT_PROGRESS_SENTINEL) {
        let progress = progress.trim();
        if let Some(rest) = progress.strip_prefix("⏳ ") {
            let rest = rest.trim();
            if rest.is_empty() {
                return None;
            }
            let (name, hint) = match rest.split_once(": ") {
                Some((name, hint)) => (
                    name.trim().to_string(),
                    (!hint.trim().is_empty()).then(|| hint.trim().to_string()),
                ),
                None => (rest.to_string(), None),
            };
            return Some(FederationTaskEvent {
                event_type: "tool_call".to_string(),
                task_id: task_id.to_string(),
                timestamp: Utc::now().to_rfc3339(),
                content: None,
                full_response: None,
                name: Some(name),
                args: Some(serde_json::json!({ "hint": hint })),
                success: None,
                duration_secs: None,
                output: None,
                message: None,
                metrics: None,
            });
        }

        if let Some(rest) = progress.strip_prefix("✅ ") {
            let (header, output) = split_federation_tool_progress_payload(rest);
            if let Some((name, duration_secs)) = parse_federation_tool_completion_payload(header) {
                return Some(FederationTaskEvent {
                    event_type: "tool_result".to_string(),
                    task_id: task_id.to_string(),
                    timestamp: Utc::now().to_rfc3339(),
                    content: None,
                    full_response: None,
                    name: Some(name),
                    args: None,
                    success: Some(true),
                    duration_secs,
                    output: Some(output.unwrap_or("(no output)").to_string()),
                    message: None,
                    metrics: None,
                });
            }
        }

        if let Some(rest) = progress.strip_prefix("❌ ") {
            let (header, output) = split_federation_tool_progress_payload(rest);
            if let Some((name, duration_secs)) = parse_federation_tool_completion_payload(header) {
                return Some(FederationTaskEvent {
                    event_type: "tool_result".to_string(),
                    task_id: task_id.to_string(),
                    timestamp: Utc::now().to_rfc3339(),
                    content: None,
                    full_response: None,
                    name: Some(name),
                    args: None,
                    success: Some(false),
                    duration_secs,
                    output: Some(output.unwrap_or("(no output)").to_string()),
                    message: None,
                    metrics: None,
                });
            }
        }

        return None;
    }

    (!delta.is_empty()).then(|| FederationTaskEvent {
        event_type: "chunk".to_string(),
        task_id: task_id.to_string(),
        timestamp: Utc::now().to_rfc3339(),
        content: Some(delta.to_string()),
        full_response: None,
        name: None,
        args: None,
        success: None,
        duration_secs: None,
        output: None,
        message: None,
        metrics: None,
    })
}

const LOCAL_CAPABILITIES_CACHE_TTL: Duration = Duration::from_secs(15);

async fn build_local_capabilities(state: &AppState) -> FederationCapabilities {
    let runtime = state.runtime_snapshot();
    let mut cache = runtime.local_capabilities_cache.lock().await;
    if let Some((refreshed_at, capabilities)) = cache.as_ref() {
        if refreshed_at.elapsed() < LOCAL_CAPABILITIES_CACHE_TTL {
            return capabilities.clone();
        }
    }

    let capabilities = build_local_capabilities_uncached(state, &runtime).await;
    *cache = Some((Instant::now(), capabilities.clone()));
    capabilities
}

async fn build_local_capabilities_uncached(
    state: &AppState,
    runtime: &super::GatewayRuntimeSnapshot,
) -> FederationCapabilities {
    let config = state.config.lock().clone();
    let local = state.federation.as_ref().map_or_else(
        || FederationLocalNodeSummary {
            node_id: config.federation.node_name.clone(),
            display_name: config.federation.node_name.clone(),
            api_port: runtime.effective_gateway_port,
            role: config.federation.default_role,
            allow_remote_subagents: config.federation.allow_remote_subagents,
            discovery_mode: config.federation.discovery_mode,
            service_name: config.federation.service_name.clone(),
            gateway_host: runtime.effective_gateway_host.clone(),
        },
        |federation| federation.local_node_summary(),
    );
    let ollama = fetch_ollama_dashboard_info(&config).await;
    let mut installed_models = ollama.installed_models.clone();
    if installed_models.is_empty() {
        installed_models.push(runtime.model.clone());
    }
    installed_models.sort();
    installed_models.dedup();
    let loaded_models = ollama
        .loaded_model_details
        .iter()
        .map(|model| FederationLoadedModel {
            name: model.name.clone(),
            size_bytes: model.size,
            size_vram_bytes: model.size_vram,
            context_length: model.context_length,
            expires_at: model.expires_at.clone(),
        })
        .collect::<Vec<_>>();
    let capacity = node_capacity(&config.workspace_dir, &loaded_models).await;
    let gateway_restart_required = config.gateway.host != runtime.effective_gateway_host
        || config.gateway.port != runtime.effective_gateway_port;

    FederationCapabilities {
        node_id: local.node_id,
        display_name: local.display_name,
        app_version: env!("CARGO_PKG_VERSION").to_string(),
        build_commit: build_commit(),
        build_time: build_time(),
        provider: Some(runtime.provider_name.clone()),
        model: runtime.model.clone(),
        installed_models,
        loaded_models,
        active_model_loaded: ollama.active_model_loaded,
        capacity,
        runtime: FederationRuntimeFacts {
            gateway_host: runtime.effective_gateway_host.clone(),
            gateway_port: runtime.effective_gateway_port,
            configured_gateway_host: config.gateway.host.clone(),
            configured_gateway_port: config.gateway.port,
            gateway_restart_required,
            federation_configured: config.federation.enabled,
            federation_effective: state.federation.is_some(),
            delegation_enabled: config.federation.enable_delegation,
            max_tool_iterations: runtime.max_tool_iterations,
            config_revision: config_revision(&config),
        },
        tools: crate::federation::tools_to_capabilities(runtime.tools_registry.as_ref()),
        role_support: local.role,
        allow_remote_subagents: local.allow_remote_subagents,
        health: "online".to_string(),
        api_port: local.api_port,
        last_seen: Utc::now().to_rfc3339(),
    }
}

async fn build_federation_capabilities(state: &AppState) -> anyhow::Result<FederationCapabilities> {
    if state.federation.is_none() {
        anyhow::bail!("Federation is disabled");
    }
    Ok(build_local_capabilities(state).await)
}

/// Combine caller and worker iteration policies without losing the `0 =
/// unlimited` sentinel. The federation contract has historically selected the
/// more permissive of the two values; unlimited is therefore more permissive
/// than every positive cap.
fn combine_tool_iteration_limits(requested: usize, configured: usize) -> usize {
    if requested == 0 || configured == 0 {
        0
    } else {
        requested.max(configured)
    }
}

async fn execute_federation_task(
    state: AppState,
    task_manager: Arc<FederationTaskManager>,
    task_id: String,
    request: FederationTaskRequest,
    cancellation_token: CancellationToken,
) {
    task_manager.publish(
        &task_id,
        FederationTaskEvent::status(&task_id, "Task accepted by remote worker"),
    );

    let runtime = state.runtime_snapshot();
    // Warm per-model capability cache before taking the config lock (guard is !Send).
    runtime
        .provider
        .prefetch_model_capabilities(&runtime.model)
        .await;
    let (
        provider_label,
        parallel_tools,
        native_tools,
        approval_manager,
        system_prompt,
        max_tool_iterations,
        max_history_messages,
        workspace_dir,
    ) = {
        let config_guard = state.config.lock();
        let provider_label = config_guard
            .default_provider
            .clone()
            .unwrap_or_else(|| "unknown".to_string());
        let tool_descs: Vec<(&str, &str)> = runtime
            .tools_registry
            .iter()
            .map(|spec| (spec.name.as_str(), spec.description.as_str()))
            .collect();
        let skills =
            crate::skills::load_skills_with_config(&config_guard.workspace_dir, &config_guard);
        let bootstrap_max_chars = Some(if config_guard.agent.compact_context {
            6000
        } else {
            usize::MAX
        });
        let native_tools = crate::agent::loop_::configured_native_tools_enabled(
            &config_guard.agent.tool_dispatcher,
            &provider_label,
            &runtime.model,
            runtime.provider.supports_native_tools(),
        ) || runtime
            .provider
            .cached_model_tool_support(&runtime.model)
            .unwrap_or(false);
        let mut system_prompt = crate::channels::build_system_prompt_with_mode(
            &config_guard.workspace_dir,
            &runtime.model,
            &tool_descs,
            &skills,
            Some(&config_guard.identity),
            bootstrap_max_chars,
            native_tools,
            config_guard.skills.prompt_injection_mode,
        );
        if !native_tools {
            system_prompt.push_str(&crate::agent::loop_::build_tool_instructions(
                runtime.tools_registry_exec.as_ref(),
            ));
        }
        system_prompt.push_str(&crate::agent::loop_::build_shell_policy_instructions(
            &config_guard.autonomy,
        ));
        system_prompt.push_str(
            &crate::agent::loop_::build_runtime_tool_availability_notice(
                runtime.tools_registry_exec.as_ref(),
            ),
        );
        system_prompt.push_str(&crate::agent::loop_::build_auto_plan_execute_instructions());

        (
            provider_label,
            config_guard.agent.parallel_tools,
            native_tools,
            crate::approval::ApprovalManager::from_config(&config_guard.autonomy),
            system_prompt,
            config_guard.agent.max_tool_iterations,
            config_guard.agent.max_history_messages,
            config_guard.workspace_dir.clone(),
        )
    };

    // Durable run ledger so delegated tasks show up in the Runs page like any
    // other run, instead of only existing as an ephemeral in-browser event
    // list on the Federation page that vanishes on refresh.
    let ledger = crate::agent::run_ledger::RunLedger::open_or_create(
        &workspace_dir,
        &task_id,
        request.session_id.as_deref(),
        "federation",
        &provider_label,
        &runtime.model,
        "chat",
    )
    .map_err(|e| {
        tracing::warn!("Could not open run ledger for federation task {task_id}: {e}");
        e
    })
    .ok();

    let user_prompt = build_federation_user_prompt(&request);
    let mut history = vec![
        crate::providers::ChatMessage::system(&system_prompt),
        crate::providers::ChatMessage::user(&user_prompt),
    ];

    let loop_result = crate::agent::run_ledger::RUN_LEDGER.scope(
        ledger.clone(),
        crate::agent::loop_::with_tool_loop_settings(
        parallel_tools,
        native_tools,
        crate::agent::loop_::with_tool_loop_history_limit(max_history_messages, async {
            let (delta_tx, mut delta_rx) = tokio::sync::mpsc::channel::<String>(128);
            let mut loop_future = std::pin::pin!(crate::agent::loop_::run_tool_call_loop(
                runtime.provider.as_ref(),
                &mut history,
                runtime.tools_registry_exec.as_ref(),
                state.observer.as_ref(),
                &provider_label,
                &runtime.model,
                runtime.temperature,
                true,
                Some(&approval_manager),
                "federation",
                &state.multimodal,
                combine_tool_iteration_limits(request.max_iterations, max_tool_iterations),
                Some(cancellation_token.clone()),
                Some(delta_tx),
                None,
                &[],
            ));

            loop {
                tokio::select! {
                    _ = cancellation_token.cancelled() => {
                        anyhow::bail!("Federation task cancelled");
                    }
                    maybe_delta = delta_rx.recv() => {
                        if let Some(delta) = maybe_delta {
                            if let Some(event) = federation_event_from_delta(&task_id, &delta) {
                                task_manager.publish(&task_id, event);
                            }
                        } else {
                            break loop_future.await;
                        }
                    }
                    response = &mut loop_future => {
                        while let Ok(delta) = delta_rx.try_recv() {
                            if let Some(event) = federation_event_from_delta(&task_id, &delta) {
                                task_manager.publish(&task_id, event);
                            }
                        }
                        break response;
                    }
                }
            }
        }),
        ),
    )
    .await;

    match loop_result {
        Ok(response) => {
            let rendered =
                super::sanitize_gateway_response(&response, runtime.tools_registry_exec.as_ref());
            let final_response = if rendered.trim().is_empty() {
                "Tool execution completed, but no final response text was returned.".to_string()
            } else {
                rendered
            };
            if let Some(ref l) = ledger {
                l.finalize(crate::agent::run_ledger::RunStatus::Completed);
            }
            task_manager.publish(
                &task_id,
                FederationTaskEvent::done(&task_id, final_response),
            );
        }
        Err(error) => {
            // The model produced text but never made (or finished with) a
            // grounding tool call. That's not nothing — a controller
            // delegating a subtask to this worker still wants whatever the
            // worker actually said, same as a Claude Code/Codex subagent
            // that returns its report even when it didn't call a tool.
            // Surface it as a completed-but-unverified result instead of an
            // opaque failure that silently drops the model's output.
            if let Some((text, _retry_count)) = crate::agent::loop_::ungrounded_final_text(&error) {
                let rendered =
                    super::sanitize_gateway_response(text, runtime.tools_registry_exec.as_ref());
                let final_response = if rendered.trim().is_empty() {
                    "Tool execution completed, but no final response text was returned.".to_string()
                } else {
                    format!("[unverified: no tool call grounded this answer]\n{rendered}")
                };
                if let Some(ref l) = ledger {
                    l.finalize(crate::agent::run_ledger::RunStatus::CompletedUnverified);
                }
                task_manager.publish(
                    &task_id,
                    FederationTaskEvent::done(&task_id, final_response),
                );
            } else {
                if let Some(ref l) = ledger {
                    let status = if crate::agent::loop_::is_tool_loop_cancelled(&error) {
                        crate::agent::run_ledger::RunStatus::Cancelled
                    } else {
                        crate::agent::run_ledger::RunStatus::Failed
                    };
                    l.finalize(status);
                }
                task_manager.publish(
                    &task_id,
                    FederationTaskEvent::error(
                        &task_id,
                        crate::providers::sanitize_api_error(&error.to_string()),
                    ),
                );
            }
        }
    }
}

// ── Query parameters ─────────────────────────────────────────────

#[derive(Deserialize)]
pub struct MemoryQuery {
    pub query: Option<String>,
    pub category: Option<String>,
}

#[derive(Deserialize)]
pub struct MemoryStoreBody {
    pub key: String,
    pub content: String,
    pub category: Option<String>,
}

#[derive(Deserialize)]
pub struct CronAddBody {
    pub name: Option<String>,
    pub schedule_kind: Option<String>,
    pub schedule: Option<String>,
    pub run_at: Option<String>,
    pub every_ms: Option<u64>,
    pub timezone: Option<String>,
    pub command: String,
    pub enabled: Option<bool>,
}

#[derive(Deserialize)]
pub struct CronUpdateBody {
    pub name: Option<String>,
    pub schedule_kind: Option<String>,
    pub schedule: Option<String>,
    pub run_at: Option<String>,
    pub every_ms: Option<u64>,
    pub timezone: Option<String>,
    pub command: Option<String>,
    pub enabled: Option<bool>,
}

#[derive(Deserialize)]
pub struct MemoryClearBody {
    pub scope: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct FederationPeerRoleUpdateBody {
    pub role: FederationRole,
}

#[derive(Debug, Deserialize)]
pub struct FederationPeerHintsBody {
    pub specialization: String,
    #[serde(default)]
    pub priority: i32,
}

#[derive(Debug, Deserialize)]
pub struct FederationAddManualPeerBody {
    pub endpoint: String,
}

#[derive(Deserialize)]
pub struct IntegrationCredentialsUpdateBody {
    pub revision: Option<String>,
    #[serde(default)]
    pub fields: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize)]
struct IntegrationCredentialsField {
    key: String,
    label: String,
    required: bool,
    has_value: bool,
    input_type: &'static str,
    #[serde(default)]
    options: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    current_value: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    masked_value: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
struct IntegrationSettingsEntry {
    id: String,
    name: String,
    description: String,
    category: crate::integrations::IntegrationCategory,
    status: crate::integrations::IntegrationStatus,
    configured: bool,
    activates_default_provider: bool,
    fields: Vec<IntegrationCredentialsField>,
}

#[derive(Debug, Clone, Serialize)]
struct IntegrationSettingsPayload {
    revision: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    active_default_provider_integration_id: Option<String>,
    integrations: Vec<IntegrationSettingsEntry>,
}

const OLLAMA_INTEGRATION_ID: &str = "ollama";
const OLLAMA_INTEGRATION_NAME: &str = "Ollama";
const OLLAMA_FALLBACK_MODELS: &[&str] = &["qwen3.5:9b", "devstral-small-2:latest", "llama3.2"];

#[derive(Debug, Default, Clone)]
struct OllamaDashboardInfo {
    endpoint: String,
    reachable: bool,
    installed_models: Vec<String>,
    loaded_models: Vec<String>,
    installed_model_details: Vec<OllamaModelListEntry>,
    loaded_model_details: Vec<OllamaModelListEntry>,
    active_model_loaded: bool,
}

#[derive(Debug, Deserialize)]
struct OllamaModelListResponse {
    #[serde(default)]
    models: Vec<OllamaModelListEntry>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
struct OllamaModelListEntry {
    name: String,
    #[serde(default, rename = "size_bytes", alias = "size")]
    size: u64,
    #[serde(default, rename = "size_vram_bytes", alias = "size_vram")]
    size_vram: u64,
    #[serde(default)]
    context_length: Option<u64>,
    #[serde(default)]
    expires_at: Option<String>,
    #[serde(default)]
    digest: String,
    #[serde(default)]
    details: OllamaModelDetails,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
struct OllamaModelDetails {
    #[serde(default)]
    family: String,
    #[serde(default)]
    parameter_size: String,
    #[serde(default)]
    quantization_level: String,
}

#[derive(Debug, Deserialize)]
pub struct WorkspaceFileUpdateBody {
    pub content: String,
}

#[derive(Debug, Deserialize)]
pub struct WorkspacePathQuery {
    pub path: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
struct ConfigPresetEntry {
    id: &'static str,
    label: &'static str,
    summary: &'static str,
    highlights: Vec<&'static str>,
    content: String,
    workspace_files: Vec<ConfigPresetWorkspaceFile>,
}

#[derive(Debug, Clone, Serialize)]
struct ConfigPresetsPayload {
    safe: ConfigPresetEntry,
    god: ConfigPresetEntry,
}

#[derive(Debug, Clone, Serialize)]
struct ConfigPresetWorkspaceFile {
    name: &'static str,
    content: String,
}

#[derive(Debug, Serialize)]
struct WorkspaceFilePayload {
    name: String,
    content: String,
    exists: bool,
}

#[derive(Debug, Clone, Serialize)]
struct WorkspaceBrowserEntry {
    name: String,
    path: String,
    kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    size_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    modified_at: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
struct WorkspaceBrowserPayload {
    root_path: String,
    current_path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    parent_path: Option<String>,
    entries: Vec<WorkspaceBrowserEntry>,
}

#[derive(Debug, Clone, Serialize)]
struct WorkspaceBlobWritePayload {
    status: &'static str,
    path: String,
    size_bytes: u64,
}

#[derive(Debug, Clone, Serialize)]
pub(super) struct WorkspacePathMutationPayload {
    pub(super) status: &'static str,
    pub(super) path: String,
    pub(super) kind: &'static str,
}

#[derive(Debug, Clone, Serialize)]
struct RuntimeShellInfo {
    path: String,
    name: String,
    available: bool,
}

fn has_non_empty(value: Option<&str>) -> bool {
    value.is_some_and(|candidate| !candidate.trim().is_empty())
}

fn config_preset_path_candidates(file_name: &str) -> [String; 2] {
    [
        format!("/usr/share/llamafarm/{file_name}"),
        format!("{}/dev/{file_name}", env!("CARGO_MANIFEST_DIR")),
    ]
}

fn load_preset_file(file_name: &str) -> Result<String, String> {
    let mut last_error = None;

    for candidate in config_preset_path_candidates(file_name) {
        match std::fs::read_to_string(&candidate) {
            Ok(content) => return Ok(content),
            Err(error) => last_error = Some(format!("{candidate}: {error}")),
        }
    }

    Err(last_error.unwrap_or_else(|| format!("missing preset file {file_name}")))
}

fn config_revision(config: &crate::config::Config) -> String {
    let serialized = toml::to_string(config).unwrap_or_default();
    let digest = Sha256::digest(serialized.as_bytes());
    format!("{digest:x}")
}

fn normalize_ollama_base_url(config: &crate::config::Config) -> String {
    let raw = config
        .api_url
        .as_deref()
        .unwrap_or("http://localhost:11434");
    let trimmed = raw.trim().trim_end_matches('/');
    let trimmed = trimmed.strip_suffix("/api").unwrap_or(trimmed);
    if trimmed.is_empty() {
        "http://localhost:11434".to_string()
    } else {
        trimmed.to_string()
    }
}

fn ollama_auth_token(config: &crate::config::Config) -> Option<String> {
    config
        .api_key
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn default_runtime_shell() -> Option<(String, String)> {
    #[cfg(target_os = "windows")]
    let absolute_candidates = ["C:\\Windows\\System32\\WindowsPowerShell\\v1.0\\powershell.exe"];
    #[cfg(not(target_os = "windows"))]
    let absolute_candidates = ["/bin/bash", "/usr/bin/bash", "/bin/sh", "/usr/bin/sh"];

    for candidate in absolute_candidates {
        let path = FsPath::new(candidate);
        if path.is_file() {
            let name = path
                .file_name()
                .and_then(|value| value.to_str())
                .unwrap_or(candidate)
                .to_string();
            return Some((candidate.to_string(), name));
        }
    }

    #[cfg(target_os = "windows")]
    let cli_candidates = ["pwsh", "powershell", "cmd"];
    #[cfg(not(target_os = "windows"))]
    let cli_candidates = ["bash", "sh"];

    for candidate in cli_candidates {
        if let Some(cli) = crate::tools::cli_discovery::probe_cli_command(candidate) {
            return Some((cli.path.to_string_lossy().into_owned(), cli.name));
        }
    }

    None
}

fn build_runtime_shell_info() -> RuntimeShellInfo {
    let env_shell = std::env::var("SHELL")
        .ok()
        .map(|value| value.trim().to_string())
        .unwrap_or_default();
    let (path, name) = if env_shell.is_empty() {
        default_runtime_shell().unwrap_or_default()
    } else {
        let name = FsPath::new(&env_shell)
            .file_name()
            .and_then(|value| value.to_str())
            .unwrap_or(env_shell.as_str())
            .to_string();
        (env_shell, name)
    };
    let available = if path.is_empty() {
        false
    } else if FsPath::new(&path).is_absolute() {
        FsPath::new(&path).is_file()
    } else {
        crate::tools::cli_discovery::probe_cli_command(&name).is_some()
    };

    RuntimeShellInfo {
        path,
        name,
        available,
    }
}

fn normalize_workspace_editor_name(name: &str) -> Option<&'static str> {
    match name.trim() {
        "AGENTS.md" => Some("AGENTS.md"),
        _ => None,
    }
}

fn workspace_editor_path(
    config: &crate::config::Config,
    name: &str,
) -> Result<std::path::PathBuf, String> {
    let normalized = normalize_workspace_editor_name(name)
        .ok_or_else(|| format!("Unsupported workspace file: {name}"))?;
    Ok(config.workspace_dir.join(normalized))
}

fn normalize_workspace_relative_path(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "." {
        return Ok(String::new());
    }

    let candidate = PathBuf::from(trimmed);
    if candidate.is_absolute() {
        return Err("Workspace paths must be relative to the workspace root".to_string());
    }

    let mut normalized = PathBuf::new();
    for component in candidate.components() {
        match component {
            Component::CurDir => {}
            Component::Normal(part) => normalized.push(part),
            Component::ParentDir => {
                return Err("Workspace paths may not contain '..'".to_string());
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err("Workspace paths must be relative to the workspace root".to_string());
            }
        }
    }

    Ok(normalized
        .to_string_lossy()
        .replace('\\', "/")
        .trim_matches('/')
        .to_string())
}

fn resolve_workspace_path(
    config: &crate::config::Config,
    raw: Option<&str>,
) -> Result<(PathBuf, String), String> {
    let relative = normalize_workspace_relative_path(raw.unwrap_or_default())?;
    let path = if relative.is_empty() {
        config.workspace_dir.clone()
    } else {
        config.workspace_dir.join(&relative)
    };
    Ok((path, relative))
}

fn workspace_parent_path(relative: &str) -> Option<String> {
    if relative.is_empty() {
        return None;
    }

    let parent = FsPath::new(relative).parent()?;
    let parent = parent.to_string_lossy().replace('\\', "/");
    if parent.is_empty() || parent == "." {
        Some(String::new())
    } else {
        Some(parent)
    }
}

fn workspace_entry_kind(is_dir: bool) -> &'static str {
    if is_dir {
        "directory"
    } else {
        "file"
    }
}

pub(super) async fn create_workspace_directory(
    config: &crate::config::Config,
    raw_path: Option<&str>,
) -> Result<WorkspacePathMutationPayload, String> {
    let (target_path, relative_path) = resolve_workspace_path(config, raw_path)?;

    if relative_path.is_empty() {
        return Err("Directory path must include a folder name".to_string());
    }

    if let Ok(metadata) = tokio::fs::metadata(&target_path).await {
        return Err(if metadata.is_dir() {
            "Workspace directory already exists".to_string()
        } else {
            "Workspace path already exists as a file".to_string()
        });
    }

    tokio::fs::create_dir_all(&target_path)
        .await
        .map_err(|error| format!("Failed to create workspace directory: {error}"))?;

    Ok(WorkspacePathMutationPayload {
        status: "ok",
        path: relative_path,
        kind: "directory",
    })
}

pub(super) async fn delete_workspace_path(
    config: &crate::config::Config,
    raw_path: Option<&str>,
) -> Result<WorkspacePathMutationPayload, String> {
    let (target_path, relative_path) = resolve_workspace_path(config, raw_path)?;

    if relative_path.is_empty() {
        return Err("Refusing to delete the workspace root".to_string());
    }

    let metadata = tokio::fs::symlink_metadata(&target_path)
        .await
        .map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                "Workspace path not found".to_string()
            } else {
                format!("Failed to inspect workspace path: {error}")
            }
        })?;

    let file_type = metadata.file_type();
    let is_directory = file_type.is_dir();
    if is_directory {
        tokio::fs::remove_dir_all(&target_path)
            .await
            .map_err(|error| format!("Failed to delete workspace path: {error}"))?;
    } else {
        tokio::fs::remove_file(&target_path)
            .await
            .map_err(|error| format!("Failed to delete workspace path: {error}"))?;
    }

    Ok(WorkspacePathMutationPayload {
        status: "ok",
        path: relative_path,
        kind: workspace_entry_kind(is_directory),
    })
}

fn workspace_download_name(relative: &str, is_dir: bool) -> String {
    let base = if relative.is_empty() {
        "workspace".to_string()
    } else {
        FsPath::new(relative)
            .file_name()
            .and_then(|value| value.to_str())
            .unwrap_or("workspace")
            .to_string()
    };
    let sanitized: String = base
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-') {
                ch
            } else {
                '_'
            }
        })
        .collect();
    if is_dir {
        format!("{sanitized}.tar.gz")
    } else {
        sanitized
    }
}

fn download_content_disposition(filename: &str) -> String {
    format!(
        "attachment; filename=\"{}\"",
        filename
            .replace('"', "_")
            .replace('\r', "_")
            .replace('\n', "_")
    )
}

async fn fetch_ollama_models(
    client: &reqwest::Client,
    endpoint: &str,
    auth_token: Option<&str>,
    suffix: &str,
) -> Option<Vec<OllamaModelListEntry>> {
    let url = format!("{endpoint}{suffix}");
    let mut request = client.get(url);
    if let Some(token) = auth_token {
        request = request.bearer_auth(token);
    }

    let Ok(response) = request.send().await else {
        return None;
    };
    if !response.status().is_success() {
        return None;
    }
    let Ok(payload) = response.json::<OllamaModelListResponse>().await else {
        return None;
    };

    let mut models: Vec<OllamaModelListEntry> = payload
        .models
        .into_iter()
        .filter_map(|mut model| {
            model.name = model.name.trim().to_string();
            (!model.name.is_empty()).then_some(model)
        })
        .collect();
    models.sort_by(|left, right| left.name.cmp(&right.name));
    models.dedup_by(|left, right| left.name == right.name);
    Some(models)
}

fn canonical_ollama_model_name(model: &str) -> String {
    let model = model.trim();
    let leaf = model.rsplit('/').next().unwrap_or(model);
    if leaf.contains(':') {
        model.to_string()
    } else {
        format!("{model}:latest")
    }
}

fn ollama_model_names_match(left: &str, right: &str) -> bool {
    canonical_ollama_model_name(left) == canonical_ollama_model_name(right)
}

fn active_model_environment_override() -> Option<&'static str> {
    if let Ok(value) = std::env::var("LLAMAFARM_MODEL") {
        return (!value.trim().is_empty()).then_some("LLAMAFARM_MODEL");
    }

    std::env::var("MODEL")
        .is_ok_and(|value| !value.trim().is_empty())
        .then_some("MODEL")
}

fn non_empty_build_value(value: Option<String>) -> Option<String> {
    value.and_then(|value| {
        let value = value.trim();
        (!value.is_empty()).then(|| value.to_string())
    })
}

fn build_commit() -> Option<String> {
    non_empty_build_value(std::env::var("LLAMAFARM_BUILD_COMMIT").ok())
        .or_else(|| {
            non_empty_build_value(option_env!("LLAMAFARM_BUILD_COMMIT").map(str::to_string))
        })
        .or_else(|| non_empty_build_value(option_env!("GITHUB_SHA").map(str::to_string)))
}

fn normalize_build_time(value: &str) -> Option<String> {
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    if let Ok(epoch) = value.parse::<i64>() {
        return DateTime::<Utc>::from_timestamp(epoch, 0).map(|time| time.to_rfc3339());
    }
    DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|time| time.to_rfc3339())
        .or_else(|| Some(value.to_string()))
}

fn build_time() -> Option<String> {
    std::env::var("LLAMAFARM_BUILD_TIME")
        .ok()
        .as_deref()
        .and_then(normalize_build_time)
        .or_else(|| {
            option_env!("LLAMAFARM_BUILD_TIME")
                .and_then(normalize_build_time)
                .or_else(|| option_env!("SOURCE_DATE_EPOCH").and_then(normalize_build_time))
        })
}

fn parse_total_memory_bytes(meminfo: &str) -> Option<u64> {
    parse_meminfo_bytes(meminfo, "MemTotal:")
}

fn parse_available_memory_bytes(meminfo: &str) -> Option<u64> {
    parse_meminfo_bytes(meminfo, "MemAvailable:")
}

fn parse_meminfo_bytes(meminfo: &str, field: &str) -> Option<u64> {
    let line = meminfo.lines().find(|line| line.starts_with(field))?;
    let kib = line
        .split_whitespace()
        .nth(1)
        .and_then(|value| value.parse::<u64>().ok())?;
    kib.checked_mul(1024)
}

fn host_memory_bytes() -> (Option<u64>, Option<u64>) {
    let meminfo = std::fs::read_to_string("/proc/meminfo").ok();
    (
        meminfo.as_deref().and_then(parse_total_memory_bytes),
        meminfo.as_deref().and_then(parse_available_memory_bytes),
    )
}

fn parse_cgroup_memory_value(value: &str) -> Option<u64> {
    let value = value.trim();
    if value.is_empty() || value == "max" {
        return None;
    }
    value.parse::<u64>().ok()
}

fn read_first_cgroup_memory_value(paths: &[&str]) -> Option<u64> {
    paths.iter().find_map(|path| {
        std::fs::read_to_string(path)
            .ok()
            .as_deref()
            .and_then(parse_cgroup_memory_value)
    })
}

fn effective_memory_available_bytes(
    host_available_bytes: Option<u64>,
    cgroup_limit_bytes: Option<u64>,
    cgroup_current_bytes: Option<u64>,
) -> Option<u64> {
    match (cgroup_limit_bytes, cgroup_current_bytes) {
        (Some(limit), Some(current)) => {
            let cgroup_available = limit.saturating_sub(current);
            Some(host_available_bytes.map_or(cgroup_available, |available| {
                available.min(cgroup_available)
            }))
        }
        (Some(limit), None) => {
            Some(host_available_bytes.map_or(limit, |available| available.min(limit)))
        }
        (None, _) => host_available_bytes,
    }
}

async fn node_capacity(
    workspace_dir: &FsPath,
    loaded_models: &[FederationLoadedModel],
) -> FederationNodeCapacity {
    const MIB: u64 = 1024 * 1024;
    let gpu_memory = tokio::task::spawn_blocking(query_gpu_memory)
        .await
        .ok()
        .flatten();
    let (gpu_total_memory_bytes, gpu_used_memory_bytes, gpu_free_memory_bytes) =
        gpu_memory.map_or((None, None, None), |(total, used, free)| {
            (
                total.checked_mul(MIB),
                used.checked_mul(MIB),
                free.checked_mul(MIB),
            )
        });
    let (total_memory_bytes, host_memory_available_bytes) = host_memory_bytes();
    let memory_limit_bytes = read_first_cgroup_memory_value(&[
        "/sys/fs/cgroup/memory.max",
        "/sys/fs/cgroup/memory/memory.limit_in_bytes",
    ])
    .filter(|limit| total_memory_bytes.is_none_or(|total| *limit < total));
    let memory_current_bytes = read_first_cgroup_memory_value(&[
        "/sys/fs/cgroup/memory.current",
        "/sys/fs/cgroup/memory/memory.usage_in_bytes",
    ]);
    let memory_available_bytes = effective_memory_available_bytes(
        host_memory_available_bytes,
        memory_limit_bytes,
        memory_current_bytes,
    );

    FederationNodeCapacity {
        logical_cpus: std::thread::available_parallelism().map_or(1, std::num::NonZero::get),
        total_memory_bytes,
        memory_limit_bytes,
        memory_current_bytes,
        memory_available_bytes,
        gpu_total_memory_bytes,
        gpu_used_memory_bytes,
        gpu_free_memory_bytes,
        loaded_model_vram_bytes: loaded_models
            .iter()
            .map(|model| model.size_vram_bytes)
            .sum(),
        active_runs: crate::agent::run_ledger::live_run_count(workspace_dir),
        queued_runs: None,
    }
}

async fn fetch_ollama_dashboard_info(config: &crate::config::Config) -> OllamaDashboardInfo {
    let endpoint = normalize_ollama_base_url(config);
    let client = crate::config::build_runtime_proxy_client_with_timeouts("provider.ollama", 30, 5);
    let auth_token = ollama_auth_token(config);
    let (installed_model_details, loaded_model_details) = tokio::join!(
        fetch_ollama_models(&client, &endpoint, auth_token.as_deref(), "/api/tags"),
        fetch_ollama_models(&client, &endpoint, auth_token.as_deref(), "/api/ps")
    );
    let reachable = installed_model_details.is_some() || loaded_model_details.is_some();
    let installed_model_details = installed_model_details.unwrap_or_default();
    let loaded_model_details = loaded_model_details.unwrap_or_default();
    let installed_models = installed_model_details
        .iter()
        .map(|model| model.name.clone())
        .collect::<Vec<_>>();
    let loaded_models = loaded_model_details
        .iter()
        .map(|model| model.name.clone())
        .collect::<Vec<_>>();
    let active_model = config.default_model.as_deref().unwrap_or_default().trim();

    OllamaDashboardInfo {
        endpoint,
        reachable,
        active_model_loaded: !active_model.is_empty()
            && loaded_models
                .iter()
                .any(|model| ollama_model_names_match(model, active_model)),
        installed_models,
        loaded_models,
        installed_model_details,
        loaded_model_details,
    }
}

fn active_dashboard_provider_id(config: &crate::config::Config) -> Option<String> {
    config
        .default_provider
        .as_deref()
        .is_some_and(|provider| provider.trim().eq_ignore_ascii_case(OLLAMA_INTEGRATION_ID))
        .then(|| OLLAMA_INTEGRATION_ID.to_string())
}

fn build_integration_settings_payload(
    config: &crate::config::Config,
    ollama: &OllamaDashboardInfo,
) -> IntegrationSettingsPayload {
    let all_integrations = crate::integrations::registry::all_integrations();
    let registry_entry = all_integrations
        .iter()
        .find(|entry| entry.name == OLLAMA_INTEGRATION_NAME);
    let is_active_provider = config
        .default_provider
        .as_deref()
        .is_some_and(|provider| provider.trim().eq_ignore_ascii_case(OLLAMA_INTEGRATION_ID));
    let has_key = has_non_empty(config.api_key.as_deref());
    let has_model = has_non_empty(config.default_model.as_deref());
    let has_api_url = has_non_empty(config.api_url.as_deref());
    let model_options = if ollama.installed_models.is_empty() {
        OLLAMA_FALLBACK_MODELS
            .iter()
            .map(|value| (*value).to_string())
            .collect()
    } else {
        ollama.installed_models.clone()
    };
    let fields = vec![
        IntegrationCredentialsField {
            key: "default_model".to_string(),
            label: "Installed Model".to_string(),
            required: false,
            has_value: has_model,
            input_type: "select",
            options: model_options,
            current_value: config
                .default_model
                .as_deref()
                .filter(|value| !value.trim().is_empty())
                .map(std::string::ToString::to_string),
            masked_value: None,
        },
        IntegrationCredentialsField {
            key: "default_temperature".to_string(),
            label: "Temperature".to_string(),
            required: false,
            has_value: true,
            input_type: "text",
            options: Vec::new(),
            current_value: Some(config.default_temperature.to_string()),
            masked_value: None,
        },
        IntegrationCredentialsField {
            key: "api_url".to_string(),
            label: "Ollama Endpoint".to_string(),
            required: false,
            has_value: has_api_url,
            input_type: "text",
            options: Vec::new(),
            current_value: config
                .api_url
                .as_deref()
                .filter(|value| !value.trim().is_empty())
                .map(std::string::ToString::to_string),
            masked_value: None,
        },
        IntegrationCredentialsField {
            key: "api_key".to_string(),
            label: "API Key".to_string(),
            required: false,
            has_value: has_key,
            input_type: "secret",
            options: Vec::new(),
            current_value: None,
            masked_value: has_key.then(|| "••••••••".to_string()),
        },
    ];
    let entry = IntegrationSettingsEntry {
        id: OLLAMA_INTEGRATION_ID.to_string(),
        name: registry_entry
            .map(|entry| entry.name.to_string())
            .unwrap_or_else(|| OLLAMA_INTEGRATION_NAME.to_string()),
        description: registry_entry
            .map(|entry| entry.description.to_string())
            .unwrap_or_else(|| "Local Ollama runtime and model selection".to_string()),
        category: registry_entry
            .map(|entry| entry.category)
            .unwrap_or(crate::integrations::IntegrationCategory::AiModel),
        status: if is_active_provider {
            crate::integrations::IntegrationStatus::Active
        } else {
            crate::integrations::IntegrationStatus::Available
        },
        configured: is_active_provider,
        activates_default_provider: true,
        fields,
    };

    IntegrationSettingsPayload {
        revision: config_revision(config),
        active_default_provider_integration_id: active_dashboard_provider_id(config),
        integrations: vec![entry],
    }
}

fn apply_integration_credentials_update(
    config: &crate::config::Config,
    integration_id: &str,
    fields: &BTreeMap<String, String>,
) -> Result<crate::config::Config, String> {
    if !integration_id.eq_ignore_ascii_case(OLLAMA_INTEGRATION_ID) {
        return Err(format!("Unknown integration id: {integration_id}"));
    }

    let mut updated = config.clone();
    let switching_to_ollama = !config
        .default_provider
        .as_deref()
        .is_some_and(|provider| provider.eq_ignore_ascii_case(OLLAMA_INTEGRATION_ID));

    for (key, value) in fields {
        let trimmed = value.trim();
        match key.as_str() {
            "api_key" => {
                updated.api_key = if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed.to_string())
                };
            }
            "default_model" => {
                updated.default_model = if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed.to_string())
                };
            }
            "default_temperature" => {
                updated.default_temperature = if trimmed.is_empty() {
                    crate::config::Config::default().default_temperature
                } else {
                    trimmed.parse::<f64>().map_err(|_| {
                        "Invalid integration config update: default_temperature must be a number between 0.0 and 2.0".to_string()
                    })?
                };
            }
            "api_url" => {
                updated.api_url = if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed.to_string())
                };
            }
            _ => {
                return Err(format!(
                    "Unsupported field '{key}' for integration '{integration_id}'"
                ));
            }
        }
    }

    updated.default_provider = Some(OLLAMA_INTEGRATION_ID.to_string());
    if switching_to_ollama && !fields.contains_key("api_url") {
        updated.api_url = None;
    }
    if (!fields.contains_key("default_model") && switching_to_ollama)
        || !has_non_empty(updated.default_model.as_deref())
    {
        updated.default_model = Some(OLLAMA_FALLBACK_MODELS[0].to_string());
    }

    updated
        .validate()
        .map_err(|err| format!("Invalid integration config update: {err}"))?;
    Ok(updated)
}

// ── Handlers ────────────────────────────────────────────────────

/// GET /api/status — system status overview
pub async fn handle_api_status(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if let Err(e) = require_auth(&state, &headers) {
        return e.into_response();
    }

    let runtime = state.runtime_snapshot();
    let config = state.config.lock().clone();
    let health = crate::health::snapshot();
    let ollama = fetch_ollama_dashboard_info(&config).await;
    let shell = build_runtime_shell_info();
    let loaded_models = ollama
        .loaded_model_details
        .iter()
        .map(|model| FederationLoadedModel {
            name: model.name.clone(),
            size_bytes: model.size,
            size_vram_bytes: model.size_vram,
            context_length: model.context_length,
            expires_at: model.expires_at.clone(),
        })
        .collect::<Vec<_>>();
    let capacity = node_capacity(&config.workspace_dir, &loaded_models).await;
    let gateway_restart_required = config.gateway.host != runtime.effective_gateway_host
        || config.gateway.port != runtime.effective_gateway_port;
    let federation_effective = state.federation.is_some();

    let mut channels = serde_json::Map::new();

    for (channel, present) in config.channels_config.channels() {
        channels.insert(channel.name().to_string(), serde_json::Value::Bool(present));
    }

    let body = serde_json::json!({
        "version": env!("CARGO_PKG_VERSION"),
        "app_version": env!("CARGO_PKG_VERSION"),
        "build_commit": build_commit(),
        "build_time": build_time(),
        "build": {
            "commit": build_commit(),
            "time": build_time(),
        },
        "provider": runtime.provider_name,
        "model": runtime.model,
        "temperature": runtime.temperature,
        "uptime_seconds": health.uptime_seconds,
        "gateway_port": runtime.effective_gateway_port,
        "locale": "en",
        "memory_backend": runtime.mem.name(),
        "shell": shell,
        "channels": channels,
        "health": health,
        "runtime": {
            "provider": runtime.provider_name,
            "model": runtime.model,
            "temperature": runtime.temperature,
            "memory_backend": runtime.mem.name(),
            "max_tool_iterations": runtime.max_tool_iterations,
            "tool_count": runtime.tools_registry.len(),
            "config_revision": config_revision(&config),
            "gateway": {
                "host": runtime.effective_gateway_host,
                "port": runtime.effective_gateway_port,
                "configured_host": config.gateway.host,
                "configured_port": config.gateway.port,
                "restart_required": gateway_restart_required,
            },
            "federation": {
                "configured_enabled": config.federation.enabled,
                "effective_enabled": federation_effective,
                "delegation_enabled": config.federation.enable_delegation,
            },
        },
        "capacity": &capacity,
        "queue": {
            "active_runs": capacity.active_runs,
            "queued_runs": capacity.queued_runs,
            "queue_depth_available": capacity.queued_runs.is_some(),
        },
        "ollama": {
            "endpoint": ollama.endpoint,
            "reachable": ollama.reachable,
            "configured_model": runtime.model,
            "installed_models": ollama.installed_models,
            "loaded_models": ollama.loaded_models,
            "installed_model_details": ollama.installed_model_details,
            "loaded_model_details": ollama.loaded_model_details,
            "active_model_loaded": ollama.active_model_loaded,
            "revision": config_revision(&config),
            "model_environment_override": active_model_environment_override(),
            "server": {
                "max_loaded_models": std::env::var("OLLAMA_MAX_LOADED_MODELS").ok(),
                "keep_alive": std::env::var("OLLAMA_KEEP_ALIVE").ok(),
                "num_parallel": std::env::var("OLLAMA_NUM_PARALLEL").ok(),
                "kv_cache_type": std::env::var("OLLAMA_KV_CACHE_TYPE").ok(),
            },
        },
    });

    Json(body).into_response()
}

/// GET /api/config — current config (api_key masked)
pub async fn handle_api_config_get(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if let Err(e) = require_auth(&state, &headers) {
        return e.into_response();
    }

    let config = state.config.lock().clone();

    // Serialize to TOML after masking sensitive fields.
    let masked_config = mask_sensitive_fields(&config);
    let toml_str = match toml::to_string_pretty(&masked_config) {
        Ok(s) => s,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"error": format!("Failed to serialize config: {e}")})),
            )
                .into_response();
        }
    };

    Json(serde_json::json!({
        "format": "toml",
        "content": toml_str,
    }))
    .into_response()
}

/// GET /api/config/presets — bundled Safe/God dashboard presets
pub async fn handle_api_config_presets(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if let Err(e) = require_auth(&state, &headers) {
        return e.into_response();
    }

    let safe_content = match load_preset_file(SAFE_CONFIG_PRESET_FILE) {
        Ok(content) => content,
        Err(error) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({
                    "error": format!("Failed to load Safe config preset: {error}")
                })),
            )
                .into_response();
        }
    };

    let god_content = match load_preset_file(GOD_CONFIG_PRESET_FILE) {
        Ok(content) => content,
        Err(error) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({
                    "error": format!("Failed to load God config preset: {error}")
                })),
            )
                .into_response();
        }
    };

    let safe_workspace_agents = match load_preset_file(SAFE_WORKSPACE_AGENTS_PRESET_FILE) {
        Ok(content) => content,
        Err(error) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({
                    "error": format!("Failed to load Safe AGENTS preset: {error}")
                })),
            )
                .into_response();
        }
    };

    let god_workspace_agents = match load_preset_file(GOD_WORKSPACE_AGENTS_PRESET_FILE) {
        Ok(content) => content,
        Err(error) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({
                    "error": format!("Failed to load God AGENTS preset: {error}")
                })),
            )
                .into_response();
        }
    };

    Json(ConfigPresetsPayload {
        safe: ConfigPresetEntry {
            id: "safe",
            label: "Safe",
            summary: "Mostly autonomous local Ollama profile with tighter filesystem reach, lower budgets, and calmer runtime persona files.",
            highlights: vec![
                "default model: qwen3.5:9b",
                "autonomous inside guardrails",
                "workspace-only boundaries",
                "lower budgets than god",
                "safer AGENTS bundle",
            ],
            content: safe_content,
            workspace_files: vec![ConfigPresetWorkspaceFile {
                name: "AGENTS.md",
                content: safe_workspace_agents,
            }],
        },
        god: ConfigPresetEntry {
            id: "god",
            label: "God",
            summary: "Aggressive local Ollama profile with very large budgets, wider system reach, and a harder-edged persona bundle.",
            highlights: vec![
                "default model: qwen3.5:9b",
                "bigger iteration budgets",
                "broader build + low-level commands",
                "redirect + quoted-heredoc shell writes enabled",
                "aggressive AGENTS bundle",
            ],
            content: god_content,
            workspace_files: vec![ConfigPresetWorkspaceFile {
                name: "AGENTS.md",
                content: god_workspace_agents,
            }],
        },
    })
    .into_response()
}

/// GET /api/workspace-files/:name — load AGENTS.md from the live workspace
pub async fn handle_api_workspace_file_get(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> impl IntoResponse {
    if let Err(e) = require_auth(&state, &headers) {
        return e.into_response();
    }

    let config = state.config.lock().clone();
    let file_path = match workspace_editor_path(&config, &name) {
        Ok(path) => path,
        Err(error) => {
            return (
                StatusCode::NOT_FOUND,
                Json(
                    serde_json::json!({ "error": error, "allowed_files": WORKSPACE_EDITOR_FILES }),
                ),
            )
                .into_response();
        }
    };
    let normalized = normalize_workspace_editor_name(&name).unwrap_or(name.as_str());

    match tokio::fs::read_to_string(&file_path).await {
        Ok(content) => Json(WorkspaceFilePayload {
            name: normalized.to_string(),
            content,
            exists: true,
        })
        .into_response(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Json(WorkspaceFilePayload {
            name: normalized.to_string(),
            content: String::new(),
            exists: false,
        })
        .into_response(),
        Err(error) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({
                "error": format!("Failed to read workspace file: {error}")
            })),
        )
            .into_response(),
    }
}

/// PUT /api/workspace-files/:name — save AGENTS.md into the live workspace
pub async fn handle_api_workspace_file_put(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Json(body): Json<WorkspaceFileUpdateBody>,
) -> impl IntoResponse {
    if let Err(e) = require_auth(&state, &headers) {
        return e.into_response();
    }

    let config = state.config.lock().clone();
    let file_path = match workspace_editor_path(&config, &name) {
        Ok(path) => path,
        Err(error) => {
            return (
                StatusCode::NOT_FOUND,
                Json(
                    serde_json::json!({ "error": error, "allowed_files": WORKSPACE_EDITOR_FILES }),
                ),
            )
                .into_response();
        }
    };
    let normalized = normalize_workspace_editor_name(&name).unwrap_or(name.as_str());

    if let Err(error) = tokio::fs::create_dir_all(&config.workspace_dir).await {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({
                "error": format!("Failed to prepare workspace directory: {error}")
            })),
        )
            .into_response();
    }

    if let Err(error) = tokio::fs::write(&file_path, &body.content).await {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({
                "error": format!("Failed to save workspace file: {error}")
            })),
        )
            .into_response();
    }

    Json(serde_json::json!({
        "status": "ok",
        "file": WorkspaceFilePayload {
            name: normalized.to_string(),
            content: body.content,
            exists: true,
        }
    }))
    .into_response()
}

/// GET /api/workspace/browser — browse the live workspace directory tree
pub async fn handle_api_workspace_browser(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<WorkspacePathQuery>,
) -> impl IntoResponse {
    if let Err(e) = require_auth(&state, &headers) {
        return e.into_response();
    }

    let config = state.config.lock().clone();
    let (dir_path, current_path) = match resolve_workspace_path(&config, query.path.as_deref()) {
        Ok(value) => value,
        Err(error) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "error": error })),
            )
                .into_response();
        }
    };

    let metadata = match tokio::fs::metadata(&dir_path).await {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return (
                StatusCode::NOT_FOUND,
                Json(serde_json::json!({ "error": "Workspace path not found" })),
            )
                .into_response();
        }
        Err(error) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({
                    "error": format!("Failed to inspect workspace path: {error}")
                })),
            )
                .into_response();
        }
    };

    if !metadata.is_dir() {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": "Workspace browser path must be a directory" })),
        )
            .into_response();
    }

    let mut read_dir = match tokio::fs::read_dir(&dir_path).await {
        Ok(read_dir) => read_dir,
        Err(error) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({
                    "error": format!("Failed to read workspace directory: {error}")
                })),
            )
                .into_response();
        }
    };

    let mut entries = Vec::new();
    loop {
        let next = match read_dir.next_entry().await {
            Ok(next) => next,
            Err(error) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(serde_json::json!({
                        "error": format!("Failed to enumerate workspace directory: {error}")
                    })),
                )
                    .into_response();
            }
        };
        let Some(entry) = next else {
            break;
        };

        let name = entry.file_name().to_string_lossy().to_string();
        let entry_path = if current_path.is_empty() {
            name.clone()
        } else {
            format!("{current_path}/{name}")
        };

        let metadata = match entry.metadata().await {
            Ok(metadata) => metadata,
            Err(error) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(serde_json::json!({
                        "error": format!("Failed to inspect workspace entry: {error}")
                    })),
                )
                    .into_response();
            }
        };

        let is_dir = metadata.is_dir();
        let modified_at = metadata
            .modified()
            .ok()
            .map(|timestamp| DateTime::<Utc>::from(timestamp).to_rfc3339());

        entries.push(WorkspaceBrowserEntry {
            name,
            path: entry_path,
            kind: workspace_entry_kind(is_dir),
            size_bytes: (!is_dir).then_some(metadata.len()),
            modified_at,
        });
    }

    entries.sort_by(|left, right| {
        let left_dir = left.kind == "directory";
        let right_dir = right.kind == "directory";
        right_dir.cmp(&left_dir).then_with(|| {
            left.name
                .to_ascii_lowercase()
                .cmp(&right.name.to_ascii_lowercase())
        })
    });

    Json(WorkspaceBrowserPayload {
        root_path: config.workspace_dir.display().to_string(),
        current_path: current_path.clone(),
        parent_path: workspace_parent_path(&current_path),
        entries,
    })
    .into_response()
}

/// PUT /api/workspace/blob?path=... — upload raw file bytes into the live workspace
pub async fn handle_api_workspace_blob_put(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<WorkspacePathQuery>,
    body: Bytes,
) -> impl IntoResponse {
    if let Err(e) = require_auth(&state, &headers) {
        return e.into_response();
    }

    let config = state.config.lock().clone();
    let (file_path, relative_path) = match resolve_workspace_path(&config, query.path.as_deref()) {
        Ok(value) => value,
        Err(error) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "error": error })),
            )
                .into_response();
        }
    };

    if relative_path.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": "Upload path must include a file name" })),
        )
            .into_response();
    }

    if let Ok(metadata) = tokio::fs::metadata(&file_path).await {
        if metadata.is_dir() {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "error": "Upload target points to a directory" })),
            )
                .into_response();
        }
    }

    let Some(parent) = file_path.parent() else {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": "Upload target has no parent directory" })),
        )
            .into_response();
    };

    if let Err(error) = tokio::fs::create_dir_all(parent).await {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({
                "error": format!("Failed to prepare workspace directory: {error}")
            })),
        )
            .into_response();
    }

    if let Err(error) = tokio::fs::write(&file_path, &body).await {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({
                "error": format!("Failed to write workspace file: {error}")
            })),
        )
            .into_response();
    }

    Json(WorkspaceBlobWritePayload {
        status: "ok",
        path: relative_path,
        size_bytes: body.len() as u64,
    })
    .into_response()
}

/// GET /api/workspace/download?path=... — download a file or directory from the live workspace
pub async fn handle_api_workspace_download(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<WorkspacePathQuery>,
) -> impl IntoResponse {
    if let Err(e) = require_auth(&state, &headers) {
        return e.into_response();
    }

    let config = state.config.lock().clone();
    let (target_path, relative_path) = match resolve_workspace_path(&config, query.path.as_deref())
    {
        Ok(value) => value,
        Err(error) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "error": error })),
            )
                .into_response();
        }
    };

    let metadata = match tokio::fs::metadata(&target_path).await {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return (
                StatusCode::NOT_FOUND,
                Json(serde_json::json!({ "error": "Workspace path not found" })),
            )
                .into_response();
        }
        Err(error) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({
                    "error": format!("Failed to inspect workspace path: {error}")
                })),
            )
                .into_response();
        }
    };

    let is_dir = metadata.is_dir();
    let download_name = workspace_download_name(&relative_path, is_dir);
    let content_disposition =
        match HeaderValue::from_str(&download_content_disposition(&download_name)) {
            Ok(value) => value,
            Err(error) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(serde_json::json!({
                        "error": format!("Failed to build download headers: {error}")
                    })),
                )
                    .into_response();
            }
        };

    let (content_type, body_bytes) = if is_dir {
        let archive_target = if relative_path.is_empty() {
            ".".to_string()
        } else {
            relative_path.clone()
        };
        let output = match tokio::process::Command::new("tar")
            .arg("-czf")
            .arg("-")
            .arg("-C")
            .arg(&config.workspace_dir)
            .arg(&archive_target)
            .output()
            .await
        {
            Ok(output) => output,
            Err(error) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(serde_json::json!({
                        "error": format!("Failed to create directory archive: {error}")
                    })),
                )
                    .into_response();
            }
        };

        if !output.status.success() {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({
                    "error": format!(
                        "Directory archive command failed: {}",
                        String::from_utf8_lossy(&output.stderr).trim()
                    )
                })),
            )
                .into_response();
        }

        ("application/gzip".to_string(), output.stdout)
    } else {
        let bytes = match tokio::fs::read(&target_path).await {
            Ok(bytes) => bytes,
            Err(error) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(serde_json::json!({
                        "error": format!("Failed to read workspace file: {error}")
                    })),
                )
                    .into_response();
            }
        };

        let mime = mime_guess::from_path(&target_path)
            .first_or_octet_stream()
            .essence_str()
            .to_string();
        (mime, bytes)
    };

    let mut response = Response::new(Body::from(body_bytes));
    *response.status_mut() = StatusCode::OK;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_str(&content_type)
            .unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream")),
    );
    response
        .headers_mut()
        .insert(header::CONTENT_DISPOSITION, content_disposition);
    response.into_response()
}

/// PUT /api/workspace/directory?path=... — create a directory in the live workspace
pub async fn handle_api_workspace_directory_put(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<WorkspacePathQuery>,
) -> impl IntoResponse {
    if let Err(e) = require_auth(&state, &headers) {
        return e.into_response();
    }

    let config = state.config.lock().clone();
    match create_workspace_directory(&config, query.path.as_deref()).await {
        Ok(payload) => Json(payload).into_response(),
        Err(error) if error == "Directory path must include a folder name" => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": error })),
        )
            .into_response(),
        Err(error)
            if error == "Workspace directory already exists"
                || error == "Workspace path already exists as a file" =>
        {
            (
                StatusCode::CONFLICT,
                Json(serde_json::json!({ "error": error })),
            )
                .into_response()
        }
        Err(error)
            if error.starts_with("Workspace paths") || error.starts_with("Workspace path may") =>
        {
            (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "error": error })),
            )
                .into_response()
        }
        Err(error) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": error })),
        )
            .into_response(),
    }
}

/// DELETE /api/workspace/path?path=... — delete a file or directory from the live workspace
pub async fn handle_api_workspace_path_delete(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<WorkspacePathQuery>,
) -> impl IntoResponse {
    if let Err(e) = require_auth(&state, &headers) {
        return e.into_response();
    }

    let config = state.config.lock().clone();
    match delete_workspace_path(&config, query.path.as_deref()).await {
        Ok(payload) => Json(payload).into_response(),
        Err(error)
            if error == "Refusing to delete the workspace root"
                || error.starts_with("Workspace paths")
                || error.starts_with("Workspace path may") =>
        {
            (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "error": error })),
            )
                .into_response()
        }
        Err(error) if error == "Workspace path not found" => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": error })),
        )
            .into_response(),
        Err(error) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": error })),
        )
            .into_response(),
    }
}

const WORKSPACE_EXEC_MAX_OUTPUT_BYTES: usize = 256 * 1024;

fn truncate_exec_output(mut text: String) -> String {
    if text.len() > WORKSPACE_EXEC_MAX_OUTPUT_BYTES {
        text.truncate(crate::util::floor_utf8_char_boundary(
            &text,
            WORKSPACE_EXEC_MAX_OUTPUT_BYTES,
        ));
        text.push_str("\n... [output truncated]");
    }
    text
}

/// POST /api/workspace/exec — run a shell command in the workspace for the
/// dashboard IDE terminal. Runs under the workspace `.venv` when present so
/// `python`/`pip` resolve to the project environment.
///
/// Deliberately has no timeout (and is registered outside the gateway's
/// global TimeoutLayer): commands like `ollama pull` legitimately run for
/// many minutes and the operator decides when to give up.
pub async fn handle_api_workspace_exec(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<serde_json::Value>,
) -> impl IntoResponse {
    if let Err(e) = require_auth(&state, &headers) {
        return e.into_response();
    }

    let Some(command) = body
        .get("command")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|c| !c.is_empty())
    else {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": "Missing 'command'" })),
        )
            .into_response();
    };

    let config = state.config.lock().clone();
    let workspace_dir = config.workspace_dir.clone();

    let started = std::time::Instant::now();
    // Plain -c (not -lc): a login shell would source /etc/profile and reset
    // PATH, clobbering the venv prepend below.
    let mut cmd = tokio::process::Command::new("bash");
    cmd.arg("-c")
        .arg(command)
        .current_dir(&workspace_dir)
        .stdin(std::process::Stdio::null());
    crate::tools::shell::apply_workspace_venv_env(&mut cmd, &workspace_dir);

    match cmd.output().await {
        Ok(output) => {
            let stdout = truncate_exec_output(String::from_utf8_lossy(&output.stdout).to_string());
            let stderr = truncate_exec_output(String::from_utf8_lossy(&output.stderr).to_string());
            Json(serde_json::json!({
                "exit_code": output.status.code(),
                "stdout": stdout,
                "stderr": stderr,
                "duration_secs": started.elapsed().as_secs_f64(),
            }))
            .into_response()
        }
        Err(error) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": format!("Failed to run command: {error}") })),
        )
            .into_response(),
    }
}

/// PUT /api/config — update config from TOML body
pub async fn handle_api_config_put(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: String,
) -> impl IntoResponse {
    if let Err(e) = require_auth(&state, &headers) {
        return e.into_response();
    }

    // Parse the incoming TOML and normalize known dashboard-masked edge cases.
    let mut incoming_toml: toml::Value = match toml::from_str(&body) {
        Ok(v) => v,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"error": format!("Invalid TOML: {e}")})),
            )
                .into_response();
        }
    };
    normalize_dashboard_config_toml(&mut incoming_toml);
    let incoming: crate::config::Config = match incoming_toml.try_into() {
        Ok(c) => c,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"error": format!("Invalid TOML: {e}")})),
            )
                .into_response();
        }
    };

    let current_config = state.config.lock().clone();
    let new_config = match hydrate_config_for_save(incoming, &current_config) {
        Ok(config) => config,
        Err(error) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"error": format!("Invalid config: {error}")})),
            )
                .into_response();
        }
    };
    let discord_config_changed = serde_json::to_value(&current_config.channels_config.discord).ok()
        != serde_json::to_value(&new_config.channels_config.discord).ok();

    if let Err(e) = new_config.validate() {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": format!("Invalid config: {e}")})),
        )
            .into_response();
    }

    let runtime_snapshot = match build_gateway_runtime_snapshot_with_federation(
        &new_config,
        state
            .federation
            .as_ref()
            .map(|federation| federation.remote_adapter()),
    ) {
        Ok(snapshot) => snapshot,
        Err(error) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(
                    serde_json::json!({"error": format!("Config cannot be applied live: {error}")}),
                ),
            )
                .into_response();
        }
    };

    // Save to disk
    if let Err(e) = new_config.save().await {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": format!("Failed to save config: {e}")})),
        )
            .into_response();
    }

    // Update in-memory config
    *state.config.lock() = new_config;
    state.replace_runtime_snapshot(runtime_snapshot);
    if discord_config_changed {
        DISCORD_RESTART_REQUIRED.store(true, Ordering::Release);
    }

    Json(serde_json::json!({"status": "ok"})).into_response()
}

/// GET /api/tools — list registered tool specs
pub async fn handle_api_tools(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if let Err(e) = require_auth(&state, &headers) {
        return e.into_response();
    }

    let runtime = state.runtime_snapshot();
    let tools: Vec<serde_json::Value> = runtime
        .tools_registry
        .iter()
        .map(|spec| {
            serde_json::json!({
                "name": spec.name,
                "description": spec.description,
                "parameters": spec.parameters,
            })
        })
        .collect();

    Json(serde_json::json!({"tools": tools})).into_response()
}

/// GET /api/federation/peers — dashboard peer registry and local federation status.
pub async fn handle_api_federation_peers(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if let Err(error) = require_auth(&state, &headers) {
        return error.into_response();
    }

    Json(build_federation_peers_response(&state).await).into_response()
}

/// PUT /api/federation/peers/:peer_id/role — update an operator-assigned peer role.
pub async fn handle_api_federation_peer_role_put(
    State(state): State<AppState>,
    Path(peer_id): Path<String>,
    headers: HeaderMap,
    Json(body): Json<FederationPeerRoleUpdateBody>,
) -> impl IntoResponse {
    if let Err(error) = require_auth(&state, &headers) {
        return error.into_response();
    }

    let Some(federation) = &state.federation else {
        return federation_disabled_response();
    };

    match federation.set_assigned_role(&peer_id, body.role) {
        Some(peer) => Json(serde_json::json!({
            "status": "ok",
            "peer": peer,
        }))
        .into_response(),
        None => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({
                "error": format!("Unknown federation peer '{peer_id}'")
            })),
        )
            .into_response(),
    }
}

/// PUT /api/federation/peers/:peer_id/hints — set specialization and priority for a peer.
pub async fn handle_api_federation_peer_hints_put(
    State(state): State<AppState>,
    Path(peer_id): Path<String>,
    headers: HeaderMap,
    Json(body): Json<FederationPeerHintsBody>,
) -> impl IntoResponse {
    if let Err(error) = require_auth(&state, &headers) {
        return error.into_response();
    }

    let Some(federation) = &state.federation else {
        return federation_disabled_response();
    };

    match federation.set_peer_hints(&peer_id, body.specialization, body.priority) {
        Some(peer) => Json(serde_json::json!({
            "status": "ok",
            "peer": peer,
        }))
        .into_response(),
        None => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({
                "error": format!("Unknown federation peer '{peer_id}'")
            })),
        )
            .into_response(),
    }
}

/// POST /api/federation/peers — add a manual peer by endpoint URL.
pub async fn handle_api_federation_peer_add(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<FederationAddManualPeerBody>,
) -> impl IntoResponse {
    if let Err(error) = require_auth(&state, &headers) {
        return error.into_response();
    }

    let Some(federation) = &state.federation else {
        return federation_disabled_response();
    };

    match crate::federation::normalize_peer_endpoint(&body.endpoint) {
        None => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "error": "Invalid endpoint — expected http://host:port or host:port"
            })),
        )
            .into_response(),
        Some((base_url, host, port)) => {
            federation
                .registry()
                .seed_manual_peer(base_url.clone(), base_url.clone(), host, port);
            Json(serde_json::json!({
                "status": "ok",
                "base_url": base_url,
            }))
            .into_response()
        }
    }
}

/// GET /api/federation/delegation — read delegation-enabled flag
pub async fn handle_api_federation_delegation_get(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if let Err(e) = require_auth(&state, &headers) {
        return e.into_response();
    }
    let enabled = state.config.lock().federation.enable_delegation;
    Json(serde_json::json!({ "enabled": enabled })).into_response()
}

/// PUT /api/federation/delegation — toggle delegation tools on/off
pub async fn handle_api_federation_delegation_put(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<serde_json::Value>,
) -> impl IntoResponse {
    if let Err(e) = require_auth(&state, &headers) {
        return e.into_response();
    }
    let Some(enabled) = body.get("enabled").and_then(|v| v.as_bool()) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": "expected {\"enabled\": bool}"})),
        )
            .into_response();
    };

    let new_config = {
        let mut cfg = state.config.lock().clone();
        cfg.federation.enable_delegation = enabled;
        cfg
    };

    let runtime_snapshot = match super::build_gateway_runtime_snapshot_with_federation(
        &new_config,
        state.federation.as_ref().map(|f| f.remote_adapter()),
    ) {
        Ok(snapshot) => snapshot,
        Err(error) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"error": format!("{error}")})),
            )
                .into_response();
        }
    };

    if let Err(e) = new_config.save().await {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": format!("Failed to save config: {e}")})),
        )
            .into_response();
    }

    *state.config.lock() = new_config;
    state.replace_runtime_snapshot(runtime_snapshot);

    Json(serde_json::json!({ "enabled": enabled })).into_response()
}

/// GET /federation/health — private/LAN-only worker health probe.
pub async fn handle_federation_health(
    State(state): State<AppState>,
    ConnectInfo(peer_addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if let Err(response) = require_federation_peer_auth(&state, &headers, peer_addr) {
        return response;
    }

    let Some(federation) = &state.federation else {
        return federation_disabled_response();
    };
    let local = federation.local_node_summary();
    let runtime = state.runtime_snapshot();
    Json(serde_json::json!({
        "status": "ok",
        "node_id": local.node_id,
        "display_name": local.display_name,
        "role": local.role,
        "allow_remote_subagents": local.allow_remote_subagents,
        "api_port": local.api_port,
        "app_version": env!("CARGO_PKG_VERSION"),
        "build_commit": build_commit(),
        "build_time": build_time(),
        "gateway_host": runtime.effective_gateway_host,
        "gateway_port": runtime.effective_gateway_port,
        "provider": runtime.provider_name,
        "model": runtime.model,
        "max_tool_iterations": runtime.max_tool_iterations,
        "last_seen": Utc::now().to_rfc3339(),
    }))
    .into_response()
}

/// GET /federation/capabilities — private/LAN-only worker capabilities.
pub async fn handle_federation_capabilities(
    State(state): State<AppState>,
    ConnectInfo(peer_addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if let Err(response) = require_federation_peer_auth(&state, &headers, peer_addr) {
        return response;
    }

    match build_federation_capabilities(&state).await {
        Ok(capabilities) => Json::<FederationCapabilities>(capabilities).into_response(),
        Err(error) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({
                "error": format!("Failed to build federation capabilities: {error}")
            })),
        )
            .into_response(),
    }
}

/// GET /federation/models — private/LAN-only installed model snapshot.
pub async fn handle_federation_models(
    State(state): State<AppState>,
    ConnectInfo(peer_addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if let Err(response) = require_federation_peer_auth(&state, &headers, peer_addr) {
        return response;
    }

    match build_federation_capabilities(&state).await {
        Ok(capabilities) => Json(serde_json::json!({
            "node_id": capabilities.node_id,
            "display_name": capabilities.display_name,
            "model": capabilities.model,
            "installed_models": capabilities.installed_models,
            "loaded_models": capabilities.loaded_models,
            "active_model_loaded": capabilities.active_model_loaded,
            "capacity": capabilities.capacity,
        }))
        .into_response(),
        Err(error) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({
                "error": format!("Failed to build federation model list: {error}")
            })),
        )
            .into_response(),
    }
}

/// GET /federation/tools — private/LAN-only tool capability snapshot.
pub async fn handle_federation_tools(
    State(state): State<AppState>,
    ConnectInfo(peer_addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if let Err(response) = require_federation_peer_auth(&state, &headers, peer_addr) {
        return response;
    }

    match build_federation_capabilities(&state).await {
        Ok(capabilities) => Json(serde_json::json!({
            "node_id": capabilities.node_id,
            "display_name": capabilities.display_name,
            "tools": capabilities.tools,
        }))
        .into_response(),
        Err(error) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({
                "error": format!("Failed to build federation tool list: {error}")
            })),
        )
            .into_response(),
    }
}

/// POST /federation/tasks — private/LAN-only remote subagent task ingress.
pub async fn handle_federation_task_create(
    State(state): State<AppState>,
    ConnectInfo(peer_addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(request): Json<FederationTaskRequest>,
) -> impl IntoResponse {
    if let Err(response) = require_federation_peer_auth(&state, &headers, peer_addr) {
        return response;
    }

    let Some(federation) = &state.federation else {
        return federation_disabled_response();
    };
    let local = federation.local_node_summary();
    if !local.role.allows_worker() || !local.allow_remote_subagents {
        return (
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({
                "error": "This node is not accepting remote worker tasks"
            })),
        )
            .into_response();
    }

    let Some(task_manager) = state.federation_tasks.clone() else {
        return federation_disabled_response();
    };

    let task_id = Uuid::new_v4().to_string();
    task_manager.create_task(&task_id);

    let cancellation = CancellationToken::new();
    let task_state = state.clone();
    let task_request = request.clone();
    let task_manager_clone = task_manager.clone();
    let task_id_clone = task_id.clone();
    let cancellation_for_task = cancellation.clone();
    let handle = tokio::spawn(async move {
        execute_federation_task(
            task_state,
            task_manager_clone,
            task_id_clone,
            task_request,
            cancellation_for_task,
        )
        .await;
    });
    task_manager.set_running_handle(&task_id, handle, cancellation);

    let mut response = Json(FederationTaskAccepted {
        task_id: task_id.clone(),
        status: "accepted".to_string(),
    })
    .into_response();
    if let Ok(value) = HeaderValue::from_str(&task_id) {
        response
            .headers_mut()
            .insert(FEDERATION_TASK_ID_HEADER, value);
    }
    response
}

/// GET /federation/tasks/:task_id/stream — private/LAN-only SSE task stream.
pub async fn handle_federation_task_stream(
    State(state): State<AppState>,
    ConnectInfo(peer_addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(task_id): Path<String>,
) -> impl IntoResponse {
    if let Err(response) = require_federation_peer_auth(&state, &headers, peer_addr) {
        return response;
    }

    let Some(task_manager) = &state.federation_tasks else {
        return federation_disabled_response();
    };
    let Some((history, receiver)) = task_manager.stream(&task_id) else {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({
                "error": format!("Unknown federation task '{task_id}'")
            })),
        )
            .into_response();
    };

    let event_stream = stream::unfold(
        (history.into_iter(), receiver, false),
        |(mut history, mut receiver, done)| async move {
            if let Some(event) = history.next() {
                let terminal = done || federation_event_is_terminal(&event);
                return Some((
                    serialize_federation_sse_event(&event),
                    (history, receiver, terminal),
                ));
            }
            if done {
                return None;
            }

            loop {
                match receiver.recv().await {
                    Ok(event) => {
                        let terminal = federation_event_is_terminal(&event);
                        return Some((
                            serialize_federation_sse_event(&event),
                            (history, receiver, terminal),
                        ));
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return None,
                }
            }
        },
    );

    Sse::new(event_stream)
        .keep_alive(KeepAlive::default())
        .into_response()
}

/// POST /federation/tasks/:task_id/cancel — private/LAN-only task cancellation.
pub async fn handle_federation_task_cancel(
    State(state): State<AppState>,
    ConnectInfo(peer_addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(task_id): Path<String>,
) -> impl IntoResponse {
    if let Err(response) = require_federation_peer_auth(&state, &headers, peer_addr) {
        return response;
    }

    let Some(task_manager) = &state.federation_tasks else {
        return federation_disabled_response();
    };

    if task_manager.cancel(&task_id) {
        Json(serde_json::json!({
            "status": "cancelled",
            "task_id": task_id,
        }))
        .into_response()
    } else {
        (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({
                "error": format!("Unknown or completed federation task '{task_id}'")
            })),
        )
            .into_response()
    }
}

/// GET /api/cron — list cron jobs
pub async fn handle_api_cron_list(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if let Err(e) = require_auth(&state, &headers) {
        return e.into_response();
    }

    let config = state.config.lock().clone();
    match crate::cron::list_jobs(&config) {
        Ok(jobs) => {
            let jobs_json: Vec<serde_json::Value> = jobs.iter().map(cron_job_json).collect();
            Json(serde_json::json!({"jobs": jobs_json})).into_response()
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": format!("Failed to list cron jobs: {e}")})),
        )
            .into_response(),
    }
}

/// POST /api/cron — add a new cron job
pub async fn handle_api_cron_add(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<CronAddBody>,
) -> impl IntoResponse {
    if let Err(e) = require_auth(&state, &headers) {
        return e.into_response();
    }

    let config = state.config.lock().clone();
    let schedule = match parse_cron_schedule(
        body.schedule_kind.as_deref(),
        body.schedule.as_deref(),
        body.run_at.as_deref(),
        body.every_ms,
        body.timezone.as_deref(),
    ) {
        Ok(schedule) => schedule,
        Err(error) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"error": error})),
            )
                .into_response();
        }
    };

    match crate::cron::add_shell_job(&config, body.name, schedule, &body.command) {
        Ok(job) => {
            let job = if body.enabled == Some(false) {
                match crate::cron::update_job(
                    &config,
                    &job.id,
                    crate::cron::CronJobPatch {
                        enabled: Some(false),
                        ..crate::cron::CronJobPatch::default()
                    },
                ) {
                    Ok(updated) => updated,
                    Err(error) => {
                        return (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            Json(serde_json::json!({"error": format!("Failed to disable new cron job: {error}")})),
                        )
                            .into_response();
                    }
                }
            } else {
                job
            };

            Json(serde_json::json!({
                "status": "ok",
                "job": cron_job_json(&job),
            }))
            .into_response()
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": format!("Failed to add cron job: {e}")})),
        )
            .into_response(),
    }
}

/// DELETE /api/cron/:id — remove a cron job
pub async fn handle_api_cron_delete(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> impl IntoResponse {
    if let Err(e) = require_auth(&state, &headers) {
        return e.into_response();
    }

    let config = state.config.lock().clone();
    match crate::cron::remove_job(&config, &id) {
        Ok(()) => Json(serde_json::json!({"status": "ok"})).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": format!("Failed to remove cron job: {e}")})),
        )
            .into_response(),
    }
}

/// PUT /api/cron/:id — update an existing cron job
pub async fn handle_api_cron_update(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<CronUpdateBody>,
) -> impl IntoResponse {
    if let Err(e) = require_auth(&state, &headers) {
        return e.into_response();
    }

    let schedule = if body.schedule_kind.is_some()
        || body.schedule.is_some()
        || body.run_at.is_some()
        || body.every_ms.is_some()
        || body.timezone.is_some()
    {
        match parse_cron_schedule(
            body.schedule_kind.as_deref(),
            body.schedule.as_deref(),
            body.run_at.as_deref(),
            body.every_ms,
            body.timezone.as_deref(),
        ) {
            Ok(schedule) => Some(schedule),
            Err(error) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(serde_json::json!({"error": error})),
                )
                    .into_response();
            }
        }
    } else {
        None
    };

    let config = state.config.lock().clone();
    match crate::cron::update_job(
        &config,
        &id,
        crate::cron::CronJobPatch {
            schedule,
            command: body.command,
            name: body.name,
            enabled: body.enabled,
            ..crate::cron::CronJobPatch::default()
        },
    ) {
        Ok(job) => Json(serde_json::json!({
            "status": "ok",
            "job": cron_job_json(&job),
        }))
        .into_response(),
        Err(error) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": format!("Failed to update cron job: {error}")})),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
pub struct CronRunsQuery {
    pub limit: Option<usize>,
}

/// GET /api/cron/:id/runs — list recent executions for a cron job.
pub async fn handle_api_cron_runs(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(query): Query<CronRunsQuery>,
) -> impl IntoResponse {
    if let Err(e) = require_auth(&state, &headers) {
        return e.into_response();
    }

    let config = state.config.lock().clone();
    if crate::cron::get_job(&config, &id).is_err() {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"error": format!("Cron job '{id}' not found")})),
        )
            .into_response();
    }

    let limit = query.limit.unwrap_or(10).clamp(1, 100);
    match crate::cron::list_runs(&config, &id, limit) {
        Ok(runs) => Json(serde_json::json!({"runs": runs})).into_response(),
        Err(error) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": format!("Failed to list cron runs: {error}")})),
        )
            .into_response(),
    }
}

/// POST /api/cron/:id/run — execute a cron job immediately
pub async fn handle_api_cron_run(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> impl IntoResponse {
    if let Err(e) = require_auth(&state, &headers) {
        return e.into_response();
    }

    let config = state.config.lock().clone();
    let job = match crate::cron::get_job(&config, &id) {
        Ok(job) => job,
        Err(error) => {
            return (
                StatusCode::NOT_FOUND,
                Json(serde_json::json!({"error": format!("Failed to load cron job: {error}")})),
            )
                .into_response();
        }
    };

    let started_at = Utc::now();
    let (success, output) = crate::cron::scheduler::execute_job_now(&config, &job).await;
    let finished_at = Utc::now();
    let duration_ms = (finished_at - started_at).num_milliseconds();
    let _ = crate::cron::record_run(
        &config,
        &job.id,
        started_at,
        finished_at,
        if success { "ok" } else { "error" },
        Some(&output),
        duration_ms,
    );

    if job.delete_after_run && matches!(job.schedule, crate::cron::Schedule::At { .. }) {
        if success {
            let _ = crate::cron::remove_job(&config, &job.id);
        } else {
            let _ = crate::cron::record_last_run(&config, &job.id, finished_at, false, &output);
            let _ = crate::cron::update_job(
                &config,
                &job.id,
                crate::cron::CronJobPatch {
                    enabled: Some(false),
                    ..crate::cron::CronJobPatch::default()
                },
            );
        }
    } else {
        let _ = crate::cron::reschedule_after_run(&config, &job, success, &output);
    }

    let refreshed = crate::cron::get_job(&config, &id).ok();
    Json(serde_json::json!({
        "status": if success { "ok" } else { "error" },
        "output": output,
        "job": refreshed.as_ref().map(cron_job_json),
    }))
    .into_response()
}

/// GET /api/integrations — list all integrations with status
pub async fn handle_api_integrations(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if let Err(e) = require_auth(&state, &headers) {
        return e.into_response();
    }

    let config = state.config.lock().clone();
    let ollama_status = if config
        .default_provider
        .as_deref()
        .is_some_and(|provider| provider.trim().eq_ignore_ascii_case(OLLAMA_INTEGRATION_ID))
    {
        crate::integrations::IntegrationStatus::Active
    } else {
        crate::integrations::IntegrationStatus::Available
    };

    let integrations = vec![serde_json::json!({
        "name": OLLAMA_INTEGRATION_NAME,
        "description": "Local Ollama runtime and model selection",
        "category": crate::integrations::IntegrationCategory::AiModel,
        "status": ollama_status,
    })];

    Json(serde_json::json!({"integrations": integrations})).into_response()
}

/// GET /api/integrations/settings — dashboard credential schema + masked state
pub async fn handle_api_integrations_settings(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if let Err(e) = require_auth(&state, &headers) {
        return e.into_response();
    }

    let config = state.config.lock().clone();
    let ollama = fetch_ollama_dashboard_info(&config).await;
    let payload = build_integration_settings_payload(&config, &ollama);
    Json(payload).into_response()
}

/// PUT /api/integrations/:id/credentials — update integration credentials/config
pub async fn handle_api_integration_credentials_put(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<IntegrationCredentialsUpdateBody>,
) -> impl IntoResponse {
    if let Err(e) = require_auth(&state, &headers) {
        return e.into_response();
    }

    let current = state.config.lock().clone();
    let current_revision = config_revision(&current);
    if let Some(revision) = body.revision.as_deref() {
        if revision != current_revision {
            return (
                StatusCode::CONFLICT,
                Json(serde_json::json!({
                    "error": "Integration settings are out of date. Refresh and retry.",
                    "revision": current_revision,
                })),
            )
                .into_response();
        }
    }

    let updated = match apply_integration_credentials_update(&current, &id, &body.fields) {
        Ok(config) => config,
        Err(error) if error.starts_with("Unknown integration id:") => {
            return (
                StatusCode::NOT_FOUND,
                Json(serde_json::json!({ "error": error })),
            )
                .into_response();
        }
        Err(error) if error.starts_with("Unsupported field") => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "error": error })),
            )
                .into_response();
        }
        Err(error) if error.starts_with("Invalid integration config update:") => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "error": error })),
            )
                .into_response();
        }
        Err(error) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({ "error": error })),
            )
                .into_response();
        }
    };

    let updated_revision = config_revision(&updated);
    if updated_revision == current_revision {
        return Json(serde_json::json!({
            "status": "ok",
            "revision": updated_revision,
            "unchanged": true,
        }))
        .into_response();
    }

    let runtime_snapshot = match build_gateway_runtime_snapshot_with_federation(
        &updated,
        state
            .federation
            .as_ref()
            .map(|federation| federation.remote_adapter()),
    ) {
        Ok(snapshot) => snapshot,
        Err(error) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"error": format!("Integration config cannot be applied live: {error}")})),
            )
                .into_response();
        }
    };

    if let Err(error) = updated.save().await {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": format!("Failed to save config: {error}")})),
        )
            .into_response();
    }

    *state.config.lock() = updated;
    state.replace_runtime_snapshot(runtime_snapshot);
    Json(serde_json::json!({
        "status": "ok",
        "revision": updated_revision,
        "resident_models_changed": false,
    }))
    .into_response()
}

/// POST /api/doctor — run diagnostics
pub async fn handle_api_doctor(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if let Err(e) = require_auth(&state, &headers) {
        return e.into_response();
    }

    let config = state.config.lock().clone();
    let results = crate::doctor::diagnose_gateway(&config);

    let ok_count = results
        .iter()
        .filter(|r| r.severity == crate::doctor::Severity::Ok)
        .count();
    let warn_count = results
        .iter()
        .filter(|r| r.severity == crate::doctor::Severity::Warn)
        .count();
    let error_count = results
        .iter()
        .filter(|r| r.severity == crate::doctor::Severity::Error)
        .count();

    Json(serde_json::json!({
        "results": results,
        "summary": {
            "ok": ok_count,
            "warnings": warn_count,
            "errors": error_count,
        }
    }))
    .into_response()
}

/// GET /api/memory — list or search memory entries
pub async fn handle_api_memory_list(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(params): Query<MemoryQuery>,
) -> impl IntoResponse {
    if let Err(e) = require_auth(&state, &headers) {
        return e.into_response();
    }

    let runtime = state.runtime_snapshot();
    if let Some(ref query) = params.query {
        // Search mode
        match runtime.mem.recall(query, 50, None).await {
            Ok(mut entries) => {
                if let Some(category) = params.category.as_deref().map(parse_memory_category) {
                    entries.retain(|entry| entry.category == category);
                }
                Json(serde_json::json!({"entries": entries})).into_response()
            }
            Err(e) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"error": format!("Memory recall failed: {e}")})),
            )
                .into_response(),
        }
    } else {
        // List mode
        let category = params.category.as_deref().map(parse_memory_category);

        match runtime.mem.list(category.as_ref(), None).await {
            Ok(entries) => Json(serde_json::json!({"entries": entries})).into_response(),
            Err(e) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"error": format!("Memory list failed: {e}")})),
            )
                .into_response(),
        }
    }
}

/// POST /api/memory — store a memory entry
pub async fn handle_api_memory_store(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<MemoryStoreBody>,
) -> impl IntoResponse {
    if let Err(e) = require_auth(&state, &headers) {
        return e.into_response();
    }

    let runtime = state.runtime_snapshot();
    let category = body
        .category
        .as_deref()
        .map(parse_memory_category)
        .unwrap_or(crate::memory::MemoryCategory::Core);

    match runtime
        .mem
        .store(&body.key, &body.content, category, None)
        .await
    {
        Ok(()) => Json(serde_json::json!({"status": "ok"})).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": format!("Memory store failed: {e}")})),
        )
            .into_response(),
    }
}

/// DELETE /api/memory/:key — delete a memory entry
pub async fn handle_api_memory_delete(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(key): Path<String>,
) -> impl IntoResponse {
    if let Err(e) = require_auth(&state, &headers) {
        return e.into_response();
    }

    let runtime = state.runtime_snapshot();
    match runtime.mem.forget(&key).await {
        Ok(deleted) => {
            Json(serde_json::json!({"status": "ok", "deleted": deleted})).into_response()
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": format!("Memory forget failed: {e}")})),
        )
            .into_response(),
    }
}

/// POST /api/memory/clear — clear conversation or all memory entries
pub async fn handle_api_memory_clear(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<MemoryClearBody>,
) -> impl IntoResponse {
    if let Err(e) = require_auth(&state, &headers) {
        return e.into_response();
    }

    let runtime = state.runtime_snapshot();
    let scope = body.scope.unwrap_or_else(|| "conversation".to_string());
    let normalized_scope = scope.trim().to_ascii_lowercase();
    let category = match normalized_scope.as_str() {
        "all" => None,
        "conversation" => Some(crate::memory::MemoryCategory::Conversation),
        "core" => Some(crate::memory::MemoryCategory::Core),
        "daily" => Some(crate::memory::MemoryCategory::Daily),
        other => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"error": format!("Unsupported memory clear scope: {other}")})),
            )
                .into_response();
        }
    };

    let entries = match runtime.mem.list(category.as_ref(), None).await {
        Ok(entries) => entries,
        Err(error) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"error": format!("Memory list failed: {error}")})),
            )
                .into_response();
        }
    };

    let mut deleted = 0usize;
    for entry in entries {
        match runtime.mem.forget(&entry.key).await {
            Ok(true) => deleted += 1,
            Ok(false) => {}
            Err(error) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(serde_json::json!({"error": format!("Memory clear failed: {error}")})),
                )
                    .into_response();
            }
        }
    }

    // Clearing all memory also cleans up run ledgers and per-run traces —
    // the operator's clear means "forget the history", not just key/value
    // entries. Live (registered) runs keep their in-process ledgers.
    let mut runs_removed = 0usize;
    if normalized_scope == "all" {
        let workspace_dir = state.config.lock().workspace_dir.clone();
        let runs_dir = crate::agent::run_ledger::runs_dir(&workspace_dir);
        let live = crate::agent::run_ledger::live_run_ids();
        if let Ok(dir_entries) = std::fs::read_dir(&runs_dir) {
            for entry in dir_entries.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                let is_run_artifact = name.ends_with(".ledger.json") || name.ends_with(".jsonl");
                let is_live = live.iter().any(|id| name.starts_with(id.as_str()));
                if is_run_artifact && !is_live && std::fs::remove_file(entry.path()).is_ok() {
                    runs_removed += 1;
                }
            }
        }
    }

    Json(serde_json::json!({
        "status": "ok",
        "runs_removed": runs_removed,
        "scope": normalized_scope,
        "deleted": deleted,
    }))
    .into_response()
}

/// GET /api/cost — cost summary
pub async fn handle_api_cost(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if let Err(e) = require_auth(&state, &headers) {
        return e.into_response();
    }

    if let Some(ref tracker) = state.cost_tracker {
        match tracker.get_summary() {
            Ok(summary) => Json(serde_json::json!({"cost": summary})).into_response(),
            Err(e) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"error": format!("Cost summary failed: {e}")})),
            )
                .into_response(),
        }
    } else {
        Json(serde_json::json!({
            "cost": {
                "session_cost_usd": 0.0,
                "daily_cost_usd": 0.0,
                "monthly_cost_usd": 0.0,
                "total_tokens": 0,
                "request_count": 0,
                "by_model": {},
            }
        }))
        .into_response()
    }
}

/// GET /api/cli-tools — discovered CLI tools
pub async fn handle_api_cli_tools(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if let Err(e) = require_auth(&state, &headers) {
        return e.into_response();
    }

    let tools = crate::tools::cli_discovery::discover_cli_tools(&[], &[]);

    Json(serde_json::json!({"cli_tools": tools})).into_response()
}

/// GET /api/health — component health snapshot
pub async fn handle_api_health(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if let Err(e) = require_auth(&state, &headers) {
        return e.into_response();
    }

    let snapshot = crate::health::snapshot();
    Json(serde_json::json!({"health": snapshot})).into_response()
}

/// POST /api/history/clear — one-stop space reclaim: clears all memory
/// entries, non-live run ledgers and traces, and persisted chat sessions.
/// This is the "forget everything" button; live runs keep their in-process
/// state until they finish.
pub async fn handle_api_history_clear(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if let Err(e) = require_auth(&state, &headers) {
        return e.into_response();
    }
    let runtime = state.runtime_snapshot();

    // 1. Memory entries (all categories).
    let mut memories_removed = 0usize;
    if let Ok(entries) = runtime.mem.list(None, None).await {
        for entry in entries {
            if matches!(runtime.mem.forget(&entry.key).await, Ok(true)) {
                memories_removed += 1;
            }
        }
    }

    // 2. Run ledgers + per-run traces (skip live runs).
    let (workspace_dir, store_path) = {
        let config = state.config.lock();
        (
            config.workspace_dir.clone(),
            crate::gateway::ws::resolve_ws_chat_store_path(&config),
        )
    };
    let mut runs_removed = 0usize;
    let mut bytes_freed = 0u64;
    let live = crate::agent::run_ledger::live_run_ids();
    if let Ok(dir_entries) = std::fs::read_dir(crate::agent::run_ledger::runs_dir(&workspace_dir)) {
        for entry in dir_entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            let is_run_artifact = name.ends_with(".ledger.json") || name.ends_with(".jsonl");
            let is_live = live.iter().any(|id| name.starts_with(id.as_str()));
            if is_run_artifact && !is_live {
                bytes_freed += entry.metadata().map(|m| m.len()).unwrap_or(0);
                if std::fs::remove_file(entry.path()).is_ok() {
                    runs_removed += 1;
                }
            }
        }
    }

    // 3. Global runtime trace file.
    let trace_path = workspace_dir.join("state").join("runtime-trace.jsonl");
    if let Ok(meta) = std::fs::metadata(&trace_path) {
        bytes_freed += meta.len();
        let _ = std::fs::remove_file(&trace_path);
    }

    // 4. Persisted chat sessions.
    let mut sessions_cleared = false;
    if let Ok(meta) = std::fs::metadata(&store_path) {
        bytes_freed += meta.len();
        sessions_cleared = std::fs::remove_file(&store_path).is_ok();
    }

    // 5. In-memory runtime log buffer (the Logs panel's backing store).
    let log_lines_cleared = crate::runtime_logs::global_runtime_log_store().clear();

    Json(serde_json::json!({
        "status": "ok",
        "memories_removed": memories_removed,
        "runs_removed": runs_removed,
        "sessions_cleared": sessions_cleared,
        "log_lines_cleared": log_lines_cleared,
        "bytes_freed": bytes_freed,
    }))
    .into_response()
}

/// Resolve the node's persistent config directory (where credentials live).
fn node_config_dir(state: &AppState) -> std::path::PathBuf {
    let config = state.config.lock();
    config
        .config_path
        .parent()
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| config.workspace_dir.clone())
}

fn parse_host_tailscale_status(status: &serde_json::Value) -> serde_json::Value {
    let backend_running = status
        .get("BackendState")
        .and_then(serde_json::Value::as_str)
        == Some("Running");
    let ipv4 = status
        .pointer("/Self/TailscaleIPs")
        .and_then(serde_json::Value::as_array)
        .and_then(|values| {
            values
                .iter()
                .filter_map(serde_json::Value::as_str)
                .find(|value| value.parse::<std::net::Ipv4Addr>().is_ok())
        });
    let dns_name = status
        .pointer("/Self/DNSName")
        .and_then(serde_json::Value::as_str)
        .map(|value| value.trim_end_matches('.'))
        .filter(|value| !value.is_empty());
    let health = status
        .get("Health")
        .and_then(serde_json::Value::as_array)
        .map_or(0, Vec::len);

    serde_json::json!({
        "status": if backend_running && ipv4.is_some() { "up" } else { "down" },
        "ipv4": ipv4,
        "dns_name": dns_name,
        "health_warnings": health,
    })
}

fn host_tailscale_status() -> serde_json::Value {
    let socket = std::env::var("LLAMAFARM_TAILSCALE_SOCKET")
        .unwrap_or_else(|_| "/run/tailscale-host/tailscaled.sock".to_string());
    if !std::path::Path::new(&socket).exists() {
        return serde_json::json!({"status": "unavailable"});
    }

    let output = std::process::Command::new("curl")
        .args([
            "--fail",
            "--silent",
            "--show-error",
            "--max-time",
            "2",
            "--unix-socket",
            &socket,
            "http://local-tailscaled.sock/localapi/v0/status",
        ])
        .output();
    let Ok(output) = output else {
        return serde_json::json!({"status": "unavailable"});
    };
    if !output.status.success() {
        return serde_json::json!({"status": "down"});
    }
    let Ok(status) = serde_json::from_slice::<serde_json::Value>(&output.stdout) else {
        return serde_json::json!({"status": "unavailable"});
    };

    // The host LocalAPI is authoritative for whether Tailscale is running and
    // which Tailnet address belongs to this node. Do not probe that same
    // host-published address from a bridge-networked container: Docker
    // hairpin routing commonly rejects it even though remote Tailnet peers can
    // reach the published gateway just fine.
    parse_host_tailscale_status(&status)
}

#[derive(Debug, Deserialize)]
pub struct DiscordConnectionPutBody {
    #[serde(default)]
    bot_token: Option<String>,
    #[serde(default)]
    guild_id: Option<String>,
    #[serde(default)]
    allowed_users: Vec<String>,
    #[serde(default)]
    revision: Option<String>,
}

fn normalize_discord_snowflake(
    value: &str,
    field_name: &str,
    allow_wildcard: bool,
) -> Result<String, String> {
    let value = value.trim();
    if value.is_empty() {
        return Err(format!("{field_name} cannot be empty"));
    }
    if allow_wildcard && value == "*" {
        return Ok(value.to_string());
    }
    if !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(format!("{field_name} must be a numeric Discord ID"));
    }
    Ok(value.to_string())
}

fn build_discord_connection_config(
    current: Option<&crate::config::DiscordConfig>,
    body: &DiscordConnectionPutBody,
) -> Result<crate::config::DiscordConfig, String> {
    let bot_token = body
        .bot_token
        .as_deref()
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .map(str::to_string)
        .or_else(|| current.map(|config| config.bot_token.clone()))
        .ok_or_else(|| "Discord bot token is required".to_string())?;

    let guild_id = body
        .guild_id
        .as_deref()
        .map(str::trim)
        .filter(|guild_id| !guild_id.is_empty())
        .map(|guild_id| normalize_discord_snowflake(guild_id, "Guild ID", false))
        .transpose()?;

    let mut allowed_users = Vec::new();
    for raw in &body.allowed_users {
        let user_id = normalize_discord_snowflake(raw, "Allowed user ID", true)?;
        if !allowed_users.contains(&user_id) {
            allowed_users.push(user_id);
        }
    }
    if allowed_users.is_empty() {
        return Err(
            "At least one allowed Discord user ID is required; use '*' only for deliberate open testing"
                .to_string(),
        );
    }

    Ok(crate::config::DiscordConfig {
        bot_token,
        guild_id,
        allowed_users,
        listen_to_bots: current.is_some_and(|config| config.listen_to_bots),
        mention_only: current.is_some_and(|config| config.mention_only),
        group_reply: current.and_then(|config| config.group_reply.clone()),
    })
}

#[derive(Debug, Clone, Deserialize, Serialize)]
struct DiscordBotIdentity {
    id: String,
    username: String,
    #[serde(default)]
    global_name: Option<String>,
}

async fn verify_discord_bot(token: &str) -> Result<DiscordBotIdentity, String> {
    crate::config::build_runtime_proxy_client("gateway.discord_connection")
        .get("https://discord.com/api/v10/users/@me")
        .header("Authorization", format!("Bot {token}"))
        .send()
        .await
        .map_err(|_| "Discord could not be reached from this node".to_string())?
        .error_for_status()
        .map_err(|_| "Discord rejected the bot token".to_string())?
        .json::<DiscordBotIdentity>()
        .await
        .map_err(|_| "Discord returned an unreadable bot identity".to_string())
}

fn discord_install_url(bot_id: &str, guild_id: Option<&str>) -> String {
    // LlamaFarm currently needs only normal bot permissions: view channels,
    // add reactions, send messages, embed links, attach files, and read
    // message history. It does not request administrator access.
    const PERMISSIONS: u64 = 117_824;
    let mut url = format!(
        "https://discord.com/oauth2/authorize?client_id={bot_id}&scope=bot&permissions={PERMISSIONS}"
    );
    if let Some(guild_id) = guild_id {
        url.push_str("&guild_id=");
        url.push_str(guild_id);
        url.push_str("&disable_guild_select=true");
    }
    url
}

async fn discord_connection_payload(
    discord: Option<&crate::config::DiscordConfig>,
) -> serde_json::Value {
    let restart_required = DISCORD_RESTART_REQUIRED.load(Ordering::Acquire);
    let Some(discord) = discord else {
        return serde_json::json!({
            "status": if restart_required { "disconnect_restart_required" } else { "not_configured" },
            "configured": false,
            "restart_required": restart_required,
        });
    };

    let component_status = crate::health::snapshot()
        .components
        .get("channel:discord")
        .map(|component| component.status.as_str().to_string());
    let (status, needs_restart) = if restart_required || component_status.is_none() {
        ("restart_required", true)
    } else {
        match component_status.as_deref() {
            Some("ok") => ("connected", false),
            Some("error") => ("error", false),
            _ => ("starting", false),
        }
    };

    let identity = tokio::time::timeout(
        Duration::from_secs(3),
        verify_discord_bot(&discord.bot_token),
    )
    .await
    .ok()
    .and_then(Result::ok);
    let bot_id = identity
        .as_ref()
        .map(|bot| bot.id.clone())
        .or_else(|| DiscordChannel::bot_user_id_from_token(&discord.bot_token));
    let install_url = bot_id
        .as_deref()
        .map(|id| discord_install_url(id, discord.guild_id.as_deref()));

    serde_json::json!({
        "status": status,
        "configured": true,
        "restart_required": needs_restart,
        "guild_id": discord.guild_id.as_deref(),
        "allowed_users": &discord.allowed_users,
        "bot": identity,
        "bot_id": bot_id,
        "install_url": install_url,
    })
}

/// PUT /api/connections/discord — verify and persist Discord bot settings.
/// The daemon owns long-lived channel listeners, so a process restart is
/// required after a successful update. Secrets are never returned.
pub async fn handle_api_discord_connection_put(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<DiscordConnectionPutBody>,
) -> impl IntoResponse {
    if let Err(error) = require_auth(&state, &headers) {
        return error.into_response();
    }

    let current = state.config.lock().clone();
    let current_revision = config_revision(&current);
    if body
        .revision
        .as_deref()
        .is_some_and(|revision| revision != current_revision)
    {
        return (
            StatusCode::CONFLICT,
            Json(serde_json::json!({
                "error": "Discord settings are out of date. Refresh and retry.",
                "revision": current_revision,
            })),
        )
            .into_response();
    }

    let discord =
        match build_discord_connection_config(current.channels_config.discord.as_ref(), &body) {
            Ok(discord) => discord,
            Err(error) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(serde_json::json!({"error": error})),
                )
                    .into_response();
            }
        };

    let identity = match tokio::time::timeout(
        Duration::from_secs(10),
        verify_discord_bot(&discord.bot_token),
    )
    .await
    {
        Ok(Ok(identity)) => identity,
        Ok(Err(error)) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"error": error})),
            )
                .into_response();
        }
        Err(_) => {
            return (
                StatusCode::GATEWAY_TIMEOUT,
                Json(serde_json::json!({
                    "error": "Discord verification timed out. Check this node's network and retry."
                })),
            )
                .into_response();
        }
    };

    // Re-check after the network verification so a concurrent config save is
    // never overwritten by this narrow editor.
    let latest = state.config.lock().clone();
    if config_revision(&latest) != current_revision {
        return (
            StatusCode::CONFLICT,
            Json(serde_json::json!({
                "error": "Configuration changed while Discord was being verified. Refresh and retry.",
                "revision": config_revision(&latest),
            })),
        )
            .into_response();
    }

    let install_guild_id = discord.guild_id.clone();
    let mut updated = latest;
    updated.channels_config.discord = Some(discord);
    if let Err(error) = updated.validate() {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": format!("Invalid Discord config: {error}")})),
        )
            .into_response();
    }
    let runtime_snapshot = match build_gateway_runtime_snapshot_with_federation(
        &updated,
        state
            .federation
            .as_ref()
            .map(|federation| federation.remote_adapter()),
    ) {
        Ok(snapshot) => snapshot,
        Err(error) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({
                    "error": format!("Discord config cannot be applied: {error}")
                })),
            )
                .into_response();
        }
    };
    if let Err(error) = updated.save().await {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({
                "error": format!("Failed to save Discord config: {error}")
            })),
        )
            .into_response();
    }

    let revision = config_revision(&updated);
    *state.config.lock() = updated;
    state.replace_runtime_snapshot(runtime_snapshot);
    DISCORD_RESTART_REQUIRED.store(true, Ordering::Release);
    let install_url = discord_install_url(&identity.id, install_guild_id.as_deref());
    Json(serde_json::json!({
        "status": "ok",
        "revision": revision,
        "restart_required": true,
        "bot": identity,
        "install_url": install_url,
    }))
    .into_response()
}

#[derive(Deserialize)]
pub struct DiscordDisconnectBody {
    #[serde(default)]
    revision: Option<String>,
}

/// POST /api/connections/discord/disconnect — remove the stored Discord
/// credential and channel configuration. The existing listener is daemon-owned
/// and stops on the required process restart.
pub async fn handle_api_discord_disconnect(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<DiscordDisconnectBody>,
) -> impl IntoResponse {
    if let Err(error) = require_auth(&state, &headers) {
        return error.into_response();
    }

    let current = state.config.lock().clone();
    let current_revision = config_revision(&current);
    if body
        .revision
        .as_deref()
        .is_some_and(|revision| revision != current_revision)
    {
        return (
            StatusCode::CONFLICT,
            Json(serde_json::json!({
                "error": "Discord settings are out of date. Refresh and retry.",
                "revision": current_revision,
            })),
        )
            .into_response();
    }

    if current.channels_config.discord.is_none() {
        return Json(serde_json::json!({
            "status": "ok",
            "disconnected": false,
            "restart_required": DISCORD_RESTART_REQUIRED.load(Ordering::Acquire),
        }))
        .into_response();
    }

    let mut updated = current;
    updated.channels_config.discord = None;
    let runtime_snapshot = match build_gateway_runtime_snapshot_with_federation(
        &updated,
        state
            .federation
            .as_ref()
            .map(|federation| federation.remote_adapter()),
    ) {
        Ok(snapshot) => snapshot,
        Err(error) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({
                    "error": format!("Discord config cannot be removed: {error}")
                })),
            )
                .into_response();
        }
    };
    if let Err(error) = updated.save().await {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({
                "error": format!("Failed to disconnect Discord: {error}")
            })),
        )
            .into_response();
    }

    let revision = config_revision(&updated);
    *state.config.lock() = updated;
    state.replace_runtime_snapshot(runtime_snapshot);
    DISCORD_RESTART_REQUIRED.store(true, Ordering::Release);
    Json(serde_json::json!({
        "status": "ok",
        "disconnected": true,
        "revision": revision,
        "restart_required": true,
    }))
    .into_response()
}

/// GET /api/connections — friendly settings state for the Connections UI.
/// Reports live status per integration; never returns secrets.
pub async fn handle_api_connections(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if let Err(e) = require_auth(&state, &headers) {
        return e.into_response();
    }
    let config_dir = node_config_dir(&state);
    let github = crate::auth::github_device::connection_status(&config_dir);
    let (model, provider, memory_backend, revision, discord_config) = {
        let config = state.config.lock();
        (
            config.default_model.clone().unwrap_or_default(),
            config.default_provider.clone().unwrap_or_default(),
            config.memory.backend.clone(),
            config_revision(&config),
            config.channels_config.discord.clone(),
        )
    };
    let discord = discord_connection_payload(discord_config.as_ref()).await;
    let tailscale = host_tailscale_status();

    Json(serde_json::json!({
        "github": match github {
            Some(conn) => serde_json::json!({
                "status": "connected",
                "login": conn.login,
                "scopes": conn.scopes,
                "connected_at": conn.connected_at,
            }),
            None => serde_json::json!({"status": "not_connected"}),
        },
        "ollama": {"status": "configured", "model": model, "provider": provider},
        "memory": {"status": "configured", "backend": memory_backend},
        "revision": revision,
        "discord": discord,
        "tailscale": tailscale,
    }))
    .into_response()
}

/// Query GPU memory (total, used, free) in MiB via nvidia-smi. None if no GPU.
fn parse_gpu_memory_output(output: &str) -> Option<(u64, u64, u64)> {
    let mut totals = (0_u64, 0_u64, 0_u64);
    let mut found = false;
    for line in output.lines().filter(|line| !line.trim().is_empty()) {
        let values = line
            .split(',')
            .map(str::trim)
            .map(str::parse::<u64>)
            .collect::<Result<Vec<_>, _>>()
            .ok()?;
        if values.len() != 3 {
            return None;
        }
        totals.0 = totals.0.saturating_add(values[0]);
        totals.1 = totals.1.saturating_add(values[1]);
        totals.2 = totals.2.saturating_add(values[2]);
        found = true;
    }
    found.then_some(totals)
}

fn query_gpu_memory() -> Option<(u64, u64, u64)> {
    let out = std::process::Command::new("nvidia-smi")
        .args([
            "--query-gpu=memory.total,memory.used,memory.free",
            "--format=csv,noheader,nounits",
        ])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    parse_gpu_memory_output(&String::from_utf8_lossy(&out.stdout))
}

#[derive(Debug, Clone, Serialize)]
pub struct OllamaGpuDevice {
    index: u32,
    uuid: String,
    name: String,
    memory_total_mb: u64,
}

fn query_ollama_gpu_devices() -> Vec<OllamaGpuDevice> {
    let output = match std::process::Command::new("nvidia-smi")
        .args([
            "--query-gpu=index,uuid,name,memory.total",
            "--format=csv,noheader,nounits",
        ])
        .output()
    {
        Ok(output) if output.status.success() => output,
        _ => return Vec::new(),
    };

    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| {
            let fields = line.split(',').map(str::trim).collect::<Vec<_>>();
            if fields.len() != 4 {
                return None;
            }
            Some(OllamaGpuDevice {
                index: fields[0].parse().ok()?,
                uuid: fields[1].to_string(),
                name: fields[2].to_string(),
                memory_total_mb: fields[3].parse().ok()?,
            })
        })
        .collect()
}

fn managed_ollama_worker_container_name(worker_id: &str) -> String {
    format!(
        "llamafarm-ollama-worker-{}",
        worker_id.trim().to_ascii_lowercase().replace('_', "-")
    )
}

fn docker_gpu_device_request(gpu_ids: &[String]) -> String {
    let devices = gpu_ids.join(",");
    if gpu_ids.len() > 1 {
        format!("\"device={devices}\"")
    } else {
        format!("device={devices}")
    }
}

fn run_docker_command(arguments: &[String]) -> Result<String, String> {
    let output = std::process::Command::new("docker")
        .args(arguments)
        .output()
        .map_err(|error| format!("Failed to run Docker: {error}"))?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    } else {
        Err(format!(
            "Docker command failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ))
    }
}

fn docker_inspect_format(format: &str, target: &str) -> Result<String, String> {
    run_docker_command(&[
        "inspect".to_string(),
        "--format".to_string(),
        format.to_string(),
        target.to_string(),
    ])
}

fn provision_managed_ollama_worker(worker: &OllamaWorkerConfig) -> Result<String, String> {
    let container_name = managed_ollama_worker_container_name(&worker.id);
    let network = docker_inspect_format(
        "{{range $name, $_ := .NetworkSettings.Networks}}{{$name}}\n{{end}}",
        "LlamaFarm",
    )?
    .lines()
    .map(str::trim)
    .find(|line| !line.is_empty())
    .ok_or_else(|| "LlamaFarm container has no Docker network".to_string())?
    .to_string();
    let image = docker_inspect_format("{{.Config.Image}}", "LlamaFarm")?;
    if image.trim().is_empty() {
        return Err("Could not determine the LlamaFarm bundle image".to_string());
    }

    // Reconciliation is explicit: replacing this one managed worker is the
    // only way to change the GPU visibility of an already-running process.
    let _ = run_docker_command(&["rm".to_string(), "-f".to_string(), container_name.clone()]);

    let gpu_devices = docker_gpu_device_request(&worker.gpu_ids);
    let kv_cache_type = std::env::var("OLLAMA_KV_CACHE_TYPE")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| "q8_0".to_string());
    let spread = if worker.spread { "1" } else { "0" };

    let mut arguments = vec![
        "run".to_string(),
        "-d".to_string(),
        "--name".to_string(),
        container_name.clone(),
        "--restart".to_string(),
        "unless-stopped".to_string(),
        "--label".to_string(),
        "com.llamafarm.ollama-worker=true".to_string(),
        "--label".to_string(),
        format!("com.llamafarm.ollama-worker-id={}", worker.id),
        "--network".to_string(),
        network,
        "--volumes-from".to_string(),
        "LlamaFarm:rw".to_string(),
        "-e".to_string(),
        "HOME=/llamafarm-data".to_string(),
        "-e".to_string(),
        "OLLAMA_MODELS=/llamafarm-data/.ollama/models".to_string(),
        "-e".to_string(),
        "OLLAMA_HOST=0.0.0.0:11434".to_string(),
        "-e".to_string(),
        "OLLAMA_KEEP_ALIVE=-1".to_string(),
        "-e".to_string(),
        "OLLAMA_NO_CLOUD=true".to_string(),
        "-e".to_string(),
        "OLLAMA_FLASH_ATTENTION=true".to_string(),
        "-e".to_string(),
        format!("OLLAMA_KV_CACHE_TYPE={kv_cache_type}"),
        "-e".to_string(),
        format!("OLLAMA_SCHED_SPREAD={spread}"),
    ];
    if worker.cpu_only {
        arguments.extend(["-e".to_string(), "CUDA_VISIBLE_DEVICES=-1".to_string()]);
    } else {
        arguments.extend(["--gpus".to_string(), gpu_devices]);
    }
    arguments.extend([
        "--entrypoint".to_string(),
        "/usr/bin/ollama".to_string(),
        image,
        "serve".to_string(),
    ]);
    run_docker_command(&arguments)?;
    Ok(container_name)
}

#[derive(Debug, Deserialize)]
pub struct OllamaGpuPlacementPutBody {
    #[serde(default)]
    workers: Vec<OllamaWorkerConfig>,
    #[serde(default)]
    placements: Vec<OllamaModelPlacementConfig>,
    #[serde(default)]
    auto_workers: bool,
}

#[derive(Debug, Deserialize)]
pub struct OllamaGpuWorkerActionBody {
    worker_id: String,
    action: String,
}

#[derive(Debug, Deserialize)]
pub struct OllamaModelResidencyBody {
    model: String,
    #[serde(default)]
    worker_id: Option<String>,
    action: String,
}

async fn ollama_worker_runtime_status(worker: &OllamaWorkerConfig) -> serde_json::Value {
    let client = crate::config::build_runtime_proxy_client_with_timeouts(
        "provider.ollama.worker-status",
        10,
        3,
    );
    let endpoint = worker.endpoint.trim_end_matches('/');
    let tags = client.get(format!("{endpoint}/api/tags")).send().await;
    let running = client.get(format!("{endpoint}/api/ps")).send().await;
    let reachable = tags
        .as_ref()
        .is_ok_and(|response| response.status().is_success())
        || running
            .as_ref()
            .is_ok_and(|response| response.status().is_success());
    let loaded_models = match running {
        Ok(response) if response.status().is_success() => response
            .json::<OllamaModelListResponse>()
            .await
            .map(|body| body.models.into_iter().map(|model| model.name).collect())
            .unwrap_or_default(),
        _ => Vec::<String>::new(),
    };
    serde_json::json!({
        "id": worker.id,
        "endpoint": worker.endpoint,
        "label": worker.label,
        "gpu_ids": worker.gpu_ids,
        "spread": worker.spread,
        "cpu_only": worker.cpu_only,
        "managed": worker.managed,
        "reachable": reachable,
        "loaded_models": loaded_models,
        "container_name": worker.managed.then(|| managed_ollama_worker_container_name(&worker.id)),
    })
}

/// GET /api/ollama/gpu-placement — detected GPUs, worker pools and model routes.
pub async fn handle_api_ollama_gpu_placement_get(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if let Err(error) = require_auth(&state, &headers) {
        return error.into_response();
    }
    let config = state.config.lock().clone();
    let mut workers = Vec::with_capacity(config.provider.ollama_workers.len());
    for worker in &config.provider.ollama_workers {
        workers.push(ollama_worker_runtime_status(worker).await);
    }
    Json(serde_json::json!({
        "primary_endpoint": normalize_ollama_base_url(&config),
        "primary_gpu_devices": std::env::var("LLAMAFARM_OLLAMA_GPU_DEVICES").ok().filter(|value| !value.trim().is_empty()),
        "gpus": query_ollama_gpu_devices(),
        "workers": workers,
        "placements": config.provider.ollama_model_placements,
        "auto_workers": config.provider.ollama_auto_workers,
        "managed_workers_supported": which::which("docker").is_ok(),
        "note": "Exact per-model placement uses one GPU-bound Ollama worker per GPU set. Unassigned models use the primary Ollama endpoint.",
    }))
    .into_response()
}

/// PUT /api/ollama/gpu-placement — persist workers/routes and apply routing live.
pub async fn handle_api_ollama_gpu_placement_put(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<OllamaGpuPlacementPutBody>,
) -> impl IntoResponse {
    if let Err(error) = require_auth(&state, &headers) {
        return error.into_response();
    }
    let mut updated = state.config.lock().clone();
    updated.provider.ollama_workers = body.workers;
    updated.provider.ollama_model_placements = body.placements;
    updated.provider.ollama_auto_workers = body.auto_workers;
    if let Err(error) = updated.validate() {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": error.to_string()})),
        )
            .into_response();
    }
    let runtime_snapshot = match build_gateway_runtime_snapshot_with_federation(
        &updated,
        state
            .federation
            .as_ref()
            .map(|federation| federation.remote_adapter()),
    ) {
        Ok(snapshot) => snapshot,
        Err(error) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({
                    "error": format!("GPU placement cannot be applied live: {error}")
                })),
            )
                .into_response();
        }
    };
    if let Err(error) = updated.save().await {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": format!("Failed to save GPU placement: {error}")})),
        )
            .into_response();
    }
    *state.config.lock() = updated;
    state.replace_runtime_snapshot(runtime_snapshot);
    Json(serde_json::json!({"status": "ok"})).into_response()
}

/// POST /api/ollama/gpu-workers — start/reconcile or remove one managed worker.
pub async fn handle_api_ollama_gpu_worker_action(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<OllamaGpuWorkerActionBody>,
) -> impl IntoResponse {
    if let Err(error) = require_auth(&state, &headers) {
        return error.into_response();
    }
    let worker = state
        .config
        .lock()
        .provider
        .ollama_workers
        .iter()
        .find(|worker| worker.id == body.worker_id)
        .cloned();
    let Some(worker) = worker else {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"error": "Unknown Ollama worker"})),
        )
            .into_response();
    };
    if !worker.managed {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": "Worker is externally managed"})),
        )
            .into_response();
    }
    let action = body.action.trim().to_ascii_lowercase();
    let result = tokio::task::spawn_blocking(move || match action.as_str() {
        "start" | "reconcile" => provision_managed_ollama_worker(&worker),
        "remove" => {
            let name = managed_ollama_worker_container_name(&worker.id);
            run_docker_command(&["rm".to_string(), "-f".to_string(), name.clone()])?;
            Ok(name)
        }
        _ => Err("Action must be start, reconcile, or remove".to_string()),
    })
    .await;
    match result {
        Ok(Ok(container)) => Json(serde_json::json!({
            "status": "ok",
            "container": container,
        }))
        .into_response(),
        Ok(Err(error)) => (
            StatusCode::BAD_GATEWAY,
            Json(serde_json::json!({"error": error})),
        )
            .into_response(),
        Err(error) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": format!("Worker task failed: {error}")})),
        )
            .into_response(),
    }
}

/// POST /api/ollama/model-residency — load/pin or explicitly unload a model.
pub async fn handle_api_ollama_model_residency(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<OllamaModelResidencyBody>,
) -> impl IntoResponse {
    if let Err(error) = require_auth(&state, &headers) {
        return error.into_response();
    }
    let config = state.config.lock().clone();
    let endpoint = body
        .worker_id
        .as_deref()
        .and_then(|worker_id| {
            config
                .provider
                .ollama_workers
                .iter()
                .find(|worker| worker.id == worker_id)
                .map(|worker| worker.endpoint.clone())
        })
        .unwrap_or_else(|| normalize_ollama_base_url(&config));
    let model = body.model.trim();
    if model.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": "model must not be empty"})),
        )
            .into_response();
    }
    let keep_alive = match body.action.trim().to_ascii_lowercase().as_str() {
        "load" | "pin" => serde_json::json!(-1),
        "unload" => serde_json::json!(0),
        _ => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"error": "action must be load or unload"})),
            )
                .into_response();
        }
    };
    let client = crate::config::build_runtime_proxy_client_with_optional_timeouts(
        "provider.ollama.model-residency",
        None,
        Some(10),
    );
    let response = client
        .post(format!("{}/api/generate", endpoint.trim_end_matches('/')))
        .json(&serde_json::json!({
            "model": model,
            "prompt": "",
            "stream": false,
            "keep_alive": keep_alive,
        }))
        .send()
        .await;
    match response {
        Ok(response) if response.status().is_success() => Json(serde_json::json!({
            "status": "ok",
            "model": model,
            "endpoint": endpoint,
        }))
        .into_response(),
        Ok(response) => (
            StatusCode::BAD_GATEWAY,
            Json(serde_json::json!({
                "error": format!("Ollama worker returned HTTP {}", response.status())
            })),
        )
            .into_response(),
        Err(error) => (
            StatusCode::BAD_GATEWAY,
            Json(serde_json::json!({"error": format!("Cannot reach Ollama worker: {error}")})),
        )
            .into_response(),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ContextPromptBudget {
    workspace_instruction_tokens_est: usize,
    working_state_included: bool,
    routed_baseline_tool_count: usize,
    routed_baseline_schema_tokens_est: usize,
    compact_catalogue_tokens_est: usize,
    full_catalogue_tool_count: usize,
    full_schema_tokens_upper_bound_est: usize,
}

fn conservative_prompt_token_estimate(bytes: usize) -> usize {
    if bytes == 0 {
        return 0;
    }
    let raw = bytes.saturating_add(1) / 2;
    raw.saturating_add((raw / 4).max(1_024))
}

fn bounded_file_chars(path: &FsPath, max_chars: usize) -> usize {
    std::fs::read_to_string(path)
        .ok()
        .map(|content| content.trim().chars().count().min(max_chars))
        .unwrap_or(0)
}

fn context_prompt_budget(
    workspace_dir: &FsPath,
    compact_context: bool,
    tool_routing_enabled: bool,
    tool_routing_top_k: usize,
    tools: &[crate::tools::ToolSpec],
) -> ContextPromptBudget {
    let agents_max_chars = if compact_context { 6_000 } else { usize::MAX };
    let agents_chars = bounded_file_chars(&workspace_dir.join("AGENTS.md"), agents_max_chars);
    let working_state_path = workspace_dir.join("memory/WORKING_STATE.md");
    let working_state_chars = bounded_file_chars(&working_state_path, 2_000);
    let working_state_included = working_state_chars > 0;

    let route = if tool_routing_enabled {
        crate::agent::tool_router::route_tools(tools, "", tool_routing_top_k)
    } else {
        crate::agent::tool_router::full_selection(
            tools,
            crate::agent::tool_router::ToolRouteStrategy::Disabled,
            "tool routing disabled",
        )
    };
    let selected = route.selected_specs(tools);
    let excluded = route
        .excluded
        .iter()
        .map(String::as_str)
        .collect::<std::collections::HashSet<_>>();
    let discoverable = tools
        .iter()
        .filter(|spec| excluded.contains(spec.name.as_str()))
        .cloned()
        .collect::<Vec<_>>();
    let routed_baseline = crate::agent::tool_router::with_tool_search(selected, &discoverable);
    let compact_catalogue = crate::agent::tool_router::compact_catalogue(&discoverable);

    let routed_schema_bytes =
        serde_json::to_vec(&routed_baseline).map_or(0, |serialized| serialized.len());
    let full_schema_bytes = serde_json::to_vec(tools).map_or(0, |serialized| serialized.len());

    ContextPromptBudget {
        workspace_instruction_tokens_est: conservative_prompt_token_estimate(
            agents_chars.saturating_add(working_state_chars),
        ),
        working_state_included,
        routed_baseline_tool_count: routed_baseline.len(),
        routed_baseline_schema_tokens_est: conservative_prompt_token_estimate(routed_schema_bytes),
        compact_catalogue_tokens_est: conservative_prompt_token_estimate(compact_catalogue.len()),
        full_catalogue_tool_count: tools.len(),
        full_schema_tokens_upper_bound_est: conservative_prompt_token_estimate(full_schema_bytes),
    }
}

/// GET /api/context — current chat context window (num_ctx) + bounds.
pub async fn handle_api_context_get(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if let Err(e) = require_auth(&state, &headers) {
        return e.into_response();
    }
    let (
        num_ctx,
        gpu_layers,
        workspace_dir,
        compact_context,
        tool_routing_enabled,
        tool_routing_top_k,
    ) = {
        let c = state.config.lock();
        (
            c.provider.ollama_num_ctx,
            c.provider.ollama_gpu_layers,
            c.workspace_dir.clone(),
            c.agent.compact_context,
            c.agent.tool_routing_enabled,
            c.agent.tool_routing_top_k,
        )
    };
    let context_runtime = crate::providers::ollama::ollama_context_runtime_config(num_ctx);
    let effective_gpu_layers =
        crate::providers::ollama::ollama_gpu_layers_runtime_config(gpu_layers);
    let runtime = state.runtime_snapshot();

    // Live GPU memory so the UI can show the VRAM tradeoff dynamically
    // (more context / more GPU layers → more VRAM used). Best-effort.
    let (gpu_total_mb, gpu_used_mb, gpu_free_mb) = query_gpu_memory().unwrap_or((0, 0, 0));

    let prompt_budget = context_prompt_budget(
        &workspace_dir,
        compact_context,
        tool_routing_enabled,
        tool_routing_top_k,
        runtime.tools_registry.as_ref(),
    );

    Json(serde_json::json!({
        // null means no persisted/manual override. The effective default can
        // still come from OLLAMA_NUM_CTX, which is reported separately.
        "num_ctx": context_runtime.configured_override,
        "effective_default_num_ctx": context_runtime.effective_default,
        "source": context_runtime.source,
        "min": 2048,
        "max": crate::providers::ollama::MAX_OLLAMA_CONTEXT_TOKENS,
        "note": "num_ctx is capacity allocated for a request, not the number of prompt tokens already spent. Provider-reported prompt tokens in chat telemetry are authoritative. A manual value is exact; Auto uses the selected model's native maximum unless an explicit adaptive policy is enabled.",
        "adaptive": {
            "enabled": context_runtime.adaptive_enabled,
            "active": context_runtime.adaptive_active,
            "baseline": context_runtime.adaptive_baseline,
            "max": context_runtime.adaptive_max,
        },
        // GPU layer offload: 0 = CPU-only, positive = exact forced count,
        // null = Ollama's live VRAM-aware maximum safe fit.
        "gpu_layers": gpu_layers,
        "effective_gpu_layers": effective_gpu_layers,
        // Ollama server-level knobs (read-only here; set in the node profile
        // env and applied on redeploy). Concurrency and model residency remain
        // auto-managed when their overrides are unset.
        "server": {
            "max_loaded_models": std::env::var("OLLAMA_MAX_LOADED_MODELS").ok(),
            "num_parallel": std::env::var("OLLAMA_NUM_PARALLEL").ok(),
            "keep_alive": std::env::var("OLLAMA_KEEP_ALIVE").ok(),
            "kv_cache_type": std::env::var("OLLAMA_KV_CACHE_TYPE").ok(),
            "note": "Server settings apply on redeploy. Unset concurrency/model limits let Ollama auto-manage live capacity; keep_alive=-1 removes idle expiry."
        },
        // Live GPU memory (MiB) so the UI can show the VRAM headroom and the
        // context/GPU-layer tradeoff dynamically. 0 = unavailable.
        "gpu": {
            "total_mb": gpu_total_mb,
            "used_mb": gpu_used_mb,
            "free_mb": gpu_free_mb,
        },
        "budget": {
            "workspace_files": ["AGENTS.md"],
            "soul_included": false,
            "working_state_included": prompt_budget.working_state_included,
            "workspace_instruction_tokens_est": prompt_budget.workspace_instruction_tokens_est,
            "routed_baseline": {
                "tool_count": prompt_budget.routed_baseline_tool_count,
                "schema_tokens_est": prompt_budget.routed_baseline_schema_tokens_est,
                "compact_catalogue_tokens_est": prompt_budget.compact_catalogue_tokens_est,
                "note": "Ordinary turns begin with essential/relevant schemas plus one tool_search schema. The remaining catalogue is names and short purposes only; requested schemas activate on the next model iteration."
            },
            "full_catalogue_upper_bound": {
                "tool_count": prompt_budget.full_catalogue_tool_count,
                "schema_tokens_est": prompt_budget.full_schema_tokens_upper_bound_est,
                "note": "This is not the ordinary-turn default. It applies when an explicit per-turn allowlist (such as Test All Tools) requests the full catalogue, or once as a policy-filtered recovery if on-demand discovery misses or still cannot make progress."
            },
            "actual_prompt_tokens_source": "provider-reported chat metrics"
        }
    }))
    .into_response()
}

#[derive(serde::Deserialize)]
pub struct ContextPutBody {
    /// null or 0 clears the fixed override and restores the automatic policy.
    #[serde(default)]
    pub num_ctx: Option<u32>,
    /// GPU layer offload: positive = exact forced count, 0 = CPU-only, absent
    /// = leave unchanged. Sent as a field only when the operator changes it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpu_layers: Option<i32>,
    /// When true, also apply gpu_layers even if it's None (reset to auto).
    #[serde(default)]
    pub set_gpu_layers: bool,
}

fn normalize_context_override(num_ctx: Option<u32>) -> Option<u32> {
    match num_ctx {
        Some(0) | None => None,
        Some(value) => {
            Some(value.clamp(2_048, crate::providers::ollama::MAX_OLLAMA_CONTEXT_TOKENS))
        }
    }
}

/// PUT /api/context — set the chat context window and/or GPU layer offload,
/// persist it, and replace the live provider/tool snapshot.
pub async fn handle_api_context_put(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<ContextPutBody>,
) -> impl IntoResponse {
    if let Err(e) = require_auth(&state, &headers) {
        return e.into_response();
    }
    let normalized_ctx = normalize_context_override(body.num_ctx);
    let mut updated = state.config.lock().clone();
    updated.provider.ollama_num_ctx = normalized_ctx;
    if body.set_gpu_layers || body.gpu_layers.is_some() {
        // 999 = fill GPU; clamp to a sane range, allow 0 (CPU) and None (auto).
        updated.provider.ollama_gpu_layers = body.gpu_layers.map(|n| n.clamp(0, 999));
    }
    let runtime_snapshot = match build_gateway_runtime_snapshot_with_federation(
        &updated,
        state
            .federation
            .as_ref()
            .map(|federation| federation.remote_adapter()),
    ) {
        Ok(snapshot) => snapshot,
        Err(error) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({
                    "error": format!("Context settings cannot be applied live: {error}")
                })),
            )
                .into_response();
        }
    };
    if let Err(error) = updated.save().await {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": format!("Failed to save runtime settings: {error}")})),
        )
            .into_response();
    }
    let gpu = updated.provider.ollama_gpu_layers;
    *state.config.lock() = updated;
    state.replace_runtime_snapshot(runtime_snapshot);
    Json(serde_json::json!({"status": "ok", "num_ctx": normalized_ctx, "gpu_layers": gpu}))
        .into_response()
}

/// POST /api/connections/github/start — begin the GitHub device flow.
/// Returns the user code + verification URL for the operator to click.
pub async fn handle_api_github_connect_start(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if let Err(e) = require_auth(&state, &headers) {
        return e.into_response();
    }
    match crate::auth::github_device::start(None).await {
        Ok(start) => Json(serde_json::json!(start)).into_response(),
        Err(error) => (
            StatusCode::BAD_GATEWAY,
            Json(serde_json::json!({"error": format!("GitHub device flow failed: {error}")})),
        )
            .into_response(),
    }
}

#[derive(serde::Deserialize)]
pub struct GithubPollBody {
    pub device_code: String,
}

/// POST /api/connections/github/poll — one poll of the device flow.
/// The UI calls this on the interval until status != pending.
pub async fn handle_api_github_connect_poll(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<GithubPollBody>,
) -> impl IntoResponse {
    if let Err(e) = require_auth(&state, &headers) {
        return e.into_response();
    }
    let config_dir = node_config_dir(&state);
    match crate::auth::github_device::poll_once(&body.device_code, &config_dir).await {
        Ok(outcome) => Json(serde_json::json!(outcome)).into_response(),
        Err(error) => (
            StatusCode::BAD_GATEWAY,
            Json(serde_json::json!({"error": format!("GitHub poll failed: {error}")})),
        )
            .into_response(),
    }
}

/// POST /api/connections/github/disconnect — remove the stored credential.
pub async fn handle_api_github_disconnect(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if let Err(e) = require_auth(&state, &headers) {
        return e.into_response();
    }
    let removed = crate::auth::github_device::disconnect(&node_config_dir(&state));
    Json(serde_json::json!({"status": "ok", "disconnected": removed})).into_response()
}

#[derive(serde::Deserialize, Default)]
pub struct DbScanBody {
    /// Optional explicit hosts; empty sweeps the node's private subnets.
    #[serde(default)]
    pub hosts: Vec<String>,
}

const DB_DISCOVERY_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Copy, serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum DbDiscoveryStatus {
    Connected,
    NeedsConfiguration,
    Unsupported,
}

#[derive(Debug, serde::Serialize)]
struct DbDiscoveryResult {
    host: String,
    port: u16,
    driver: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    connection_name: Option<String>,
    status: DbDiscoveryStatus,
    newly_added: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    schema: Option<crate::db::DbSchema>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

fn unsupported_discovery_error(driver: &str) -> String {
    match driver {
        "redis" => "Redis is reachable, but DB Explorer does not support Redis connections yet.",
        "qdrant" => "Qdrant is reachable, but it is managed outside DB Explorer.",
        "ollama" => {
            "Ollama is reachable, but it is a model service rather than a DB Explorer connection."
        }
        _ => "The service is reachable, but DB Explorer does not support its driver.",
    }
    .to_string()
}

fn failed_discovery_result(
    reconciled: &crate::gateway::db_discovery::ReconciledDb,
    connection: &crate::config::DbConnectionConfig,
    error: &dyn std::fmt::Display,
) -> DbDiscoveryResult {
    DbDiscoveryResult {
        host: reconciled.discovered.host.clone(),
        port: reconciled.discovered.port,
        driver: reconciled.discovered.driver.clone(),
        connection_name: Some(connection.name.clone()),
        status: DbDiscoveryStatus::NeedsConfiguration,
        newly_added: reconciled.newly_added,
        schema: None,
        error: Some(format!(
            "Could not load schema: {}",
            crate::db::sanitize_connection_error(error, &connection.uri)
        )),
    }
}

/// POST /api/db/discover — scan, reconcile, and probe local-network databases.
///
/// Explorer-supported endpoints become saved read-only connections. Their
/// internally derived or previously stored URI is never returned. Passwordless
/// connections are schema-probed immediately; authentication/routing failures
/// remain saved so the dashboard can offer Update connection and Retry.
pub async fn handle_api_db_discover(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Option<Json<DbScanBody>>,
) -> impl IntoResponse {
    if let Err(e) = require_auth(&state, &headers) {
        return e.into_response();
    }
    let hosts = body.map(|Json(b)| b.hosts).unwrap_or_default();
    let found = crate::gateway::db_discovery::scan(&hosts).await;
    let mut config = state.config.lock().clone();
    let reconciled =
        crate::gateway::db_discovery::reconcile_connections(found, &mut config.db_connections);

    if reconciled.iter().any(|item| item.newly_added) {
        if config.save_db_connections_only().await.is_err() {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({
                    "error": "Failed to persist discovered database connections"
                })),
            )
                .into_response();
        }
        *state.config.lock() = config.clone();
        if let Ok(snapshot) = build_gateway_runtime_snapshot_with_federation(
            &config,
            state.federation.as_ref().map(|f| f.remote_adapter()),
        ) {
            state.replace_runtime_snapshot(snapshot);
        }
    }

    let mut results = Vec::with_capacity(reconciled.len());
    for item in reconciled {
        let Some(connection) = item.connection.as_ref() else {
            results.push(DbDiscoveryResult {
                host: item.discovered.host.clone(),
                port: item.discovered.port,
                driver: item.discovered.driver.clone(),
                connection_name: None,
                status: DbDiscoveryStatus::Unsupported,
                newly_added: false,
                schema: None,
                error: Some(unsupported_discovery_error(&item.discovered.driver)),
            });
            continue;
        };

        let adapter = match crate::db::build_adapter(connection) {
            Ok(adapter) => adapter,
            Err(error) => {
                results.push(failed_discovery_result(&item, connection, &error));
                continue;
            }
        };
        match tokio::time::timeout(DB_DISCOVERY_CONNECT_TIMEOUT, adapter.schema()).await {
            Ok(Ok(schema)) => results.push(DbDiscoveryResult {
                host: item.discovered.host.clone(),
                port: item.discovered.port,
                driver: item.discovered.driver.clone(),
                connection_name: Some(connection.name.clone()),
                status: DbDiscoveryStatus::Connected,
                newly_added: item.newly_added,
                schema: Some(schema),
                error: None,
            }),
            Ok(Err(error)) => {
                results.push(failed_discovery_result(&item, connection, &error));
            }
            Err(_) => results.push(DbDiscoveryResult {
                host: item.discovered.host.clone(),
                port: item.discovered.port,
                driver: item.discovered.driver.clone(),
                connection_name: Some(connection.name.clone()),
                status: DbDiscoveryStatus::NeedsConfiguration,
                newly_added: item.newly_added,
                schema: None,
                error: Some(
                    "Schema probe timed out. Check authentication and routing, then update the connection or retry."
                        .to_string(),
                ),
            }),
        }
    }

    Json(serde_json::json!({"discovered": results})).into_response()
}

/// GET /api/runs — run inspector index: live + historical run ledgers.
pub async fn handle_api_runs_list(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if let Err(e) = require_auth(&state, &headers) {
        return e.into_response();
    }
    let workspace_dir = state.config.lock().workspace_dir.clone();
    let runs = crate::agent::run_ledger::list_runs(&workspace_dir, 100);
    let live = crate::agent::run_ledger::live_run_ids();
    Json(serde_json::json!({"runs": runs, "live": live})).into_response()
}

/// POST /api/runs/clear — remove all terminal run ledgers and per-run traces.
/// Active runs are deliberately preserved.
pub async fn handle_api_runs_clear(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if let Err(e) = require_auth(&state, &headers) {
        return e.into_response();
    }
    let workspace_dir = state.config.lock().workspace_dir.clone();
    let (artifacts_removed, bytes_freed) =
        crate::agent::run_ledger::clear_terminal_run_artifacts(&workspace_dir, None);
    Json(serde_json::json!({
        "status": "ok",
        "artifacts_removed": artifacts_removed,
        "bytes_freed": bytes_freed,
        "active_runs_preserved": crate::agent::run_ledger::live_run_ids().len(),
    }))
    .into_response()
}

/// GET /api/agent-modes — the chat turn modes the "agent_mode" WS field
/// accepts: the always-present built-ins ("agent" default, "chat" plain
/// conversation), configured delegate personas (config.agents), and any
/// AGENTS.<name>.md variant files found in the workspace root.
pub async fn handle_api_agent_modes(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if let Err(e) = require_auth(&state, &headers) {
        return e.into_response();
    }
    let config = state.config.lock().clone();

    let mut modes = vec![
        serde_json::json!({"id": "agent", "label": "Agent (default)", "kind": "builtin"}),
        serde_json::json!({"id": "chat", "label": "Chat", "kind": "builtin"}),
    ];

    let mut persona_names: Vec<&String> = config.agents.keys().collect();
    persona_names.sort();
    for name in persona_names {
        modes.push(serde_json::json!({"id": name, "label": name, "kind": "persona"}));
    }

    let mut variant_names: Vec<String> = std::fs::read_dir(&config.workspace_dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let file_name = entry.file_name();
            let name = file_name.to_str()?;
            let inner = name.strip_prefix("AGENTS.")?.strip_suffix(".md")?;
            (!inner.is_empty()).then(|| inner.to_string())
        })
        .collect();
    variant_names.sort();
    for name in variant_names {
        modes.push(serde_json::json!({"id": name, "label": name, "kind": "variant"}));
    }

    Json(serde_json::json!({"modes": modes})).into_response()
}

/// GET /api/runs/{run_id} — full run ledger: plan, evidence, tool timeline.
pub async fn handle_api_run_get(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(run_id): Path<String>,
) -> impl IntoResponse {
    if let Err(e) = require_auth(&state, &headers) {
        return e.into_response();
    }
    let workspace_dir = state.config.lock().workspace_dir.clone();
    match crate::agent::run_ledger::load_snapshot(&workspace_dir, &run_id) {
        Some(snapshot) => Json(serde_json::json!({
            "run": snapshot,
            "live": crate::agent::run_ledger::live_run_ids().contains(&run_id),
        }))
        .into_response(),
        None => (
            axum::http::StatusCode::NOT_FOUND,
            Json(serde_json::json!({"error": format!("run '{run_id}' not found")})),
        )
            .into_response(),
    }
}

/// POST /api/runs/{run_id}/cancel — stop a run from the Runs page, whether or
/// not the chat tab that started it is still open. Always leaves the run's
/// on-disk ledger in a terminal `Cancelled` state: it cancels the live
/// websocket-owned task if one is actually running, and separately forces
/// the on-disk status so a stale "running" row left by an unclean restart
/// can be cleared even though nothing is really driving it.
pub async fn handle_api_run_cancel(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(run_id): Path<String>,
) -> impl IntoResponse {
    if let Err(e) = require_auth(&state, &headers) {
        return e.into_response();
    }
    let workspace_dir = state.config.lock().workspace_dir.clone();
    let Some(snapshot) = crate::agent::run_ledger::load_snapshot(&workspace_dir, &run_id) else {
        return (
            axum::http::StatusCode::NOT_FOUND,
            Json(serde_json::json!({"error": format!("run '{run_id}' not found")})),
        )
            .into_response();
    };

    let mut live_cancelled = false;
    if let Some(session_id) = snapshot.meta.session_id.as_deref() {
        live_cancelled = crate::gateway::ws::cancel_run_by_session(session_id).await;
    } else if snapshot.meta.channel == "agent_api" {
        live_cancelled = super::cancel_agent_api_run(&run_id);
    }
    let forced = crate::agent::run_ledger::force_cancel_on_disk(&workspace_dir, &run_id);

    Json(serde_json::json!({
        "run_id": run_id,
        "live_cancelled": live_cancelled,
        "status": "cancelled",
        "ok": forced || live_cancelled,
    }))
    .into_response()
}

// ── Helpers ─────────────────────────────────────────────────────

fn normalize_dashboard_config_toml(root: &mut toml::Value) {
    // Dashboard editors may round-trip masked reliability api_keys as a single
    // string. Accept that shape by normalizing it back to a string array.
    let Some(root_table) = root.as_table_mut() else {
        return;
    };
    let Some(reliability) = root_table
        .get_mut("reliability")
        .and_then(toml::Value::as_table_mut)
    else {
        return;
    };
    let Some(api_keys) = reliability.get_mut("api_keys") else {
        return;
    };
    if let Some(single) = api_keys.as_str() {
        *api_keys = toml::Value::Array(vec![toml::Value::String(single.to_string())]);
    }
}

fn is_masked_secret(value: &str) -> bool {
    value == MASKED_SECRET
}

fn mask_optional_secret(value: &mut Option<String>) {
    if value.is_some() {
        *value = Some(MASKED_SECRET.to_string());
    }
}

fn mask_required_secret(value: &mut String) {
    if !value.is_empty() {
        *value = MASKED_SECRET.to_string();
    }
}

fn mask_vec_secrets(values: &mut [String]) {
    for value in values.iter_mut() {
        if !value.is_empty() {
            *value = MASKED_SECRET.to_string();
        }
    }
}

fn mask_map_secrets(values: &mut std::collections::HashMap<String, String>) {
    for value in values.values_mut() {
        if !value.is_empty() {
            *value = MASKED_SECRET.to_string();
        }
    }
}

#[allow(clippy::ref_option)]
fn restore_optional_secret(value: &mut Option<String>, current: &Option<String>) {
    if value.as_deref().is_some_and(is_masked_secret) {
        *value = current.clone();
    }
}

fn restore_required_secret(value: &mut String, current: &str) {
    if is_masked_secret(value) {
        *value = current.to_string();
    }
}

fn restore_vec_secrets(values: &mut [String], current: &[String]) {
    for (idx, value) in values.iter_mut().enumerate() {
        if is_masked_secret(value) {
            if let Some(existing) = current.get(idx) {
                *value = existing.clone();
            }
        }
    }
}

fn restore_map_secrets(
    values: &mut std::collections::HashMap<String, String>,
    current: &std::collections::HashMap<String, String>,
    field_name: &str,
) -> Result<(), String> {
    for (key, value) in values.iter_mut() {
        if is_masked_secret(value) {
            let existing = current.get(key).ok_or_else(|| {
                format!(
                    "{field_name}.{key} is masked but has no existing credential; provide a value for the new or renamed key"
                )
            })?;
            *value = existing.clone();
        }
    }
    Ok(())
}

fn mask_sensitive_fields(config: &crate::config::Config) -> crate::config::Config {
    let mut masked = config.clone();

    mask_optional_secret(&mut masked.api_key);
    mask_vec_secrets(&mut masked.reliability.api_keys);
    mask_map_secrets(&mut masked.reliability.fallback_api_keys);
    mask_vec_secrets(&mut masked.gateway.paired_tokens);
    mask_optional_secret(&mut masked.composio.api_key);
    mask_optional_secret(&mut masked.proxy.http_proxy);
    mask_optional_secret(&mut masked.proxy.https_proxy);
    mask_optional_secret(&mut masked.proxy.all_proxy);
    mask_optional_secret(&mut masked.browser.computer_use.api_key);
    mask_optional_secret(&mut masked.web_fetch.api_key);
    mask_optional_secret(&mut masked.web_search.api_key);
    mask_optional_secret(&mut masked.web_search.brave_api_key);
    mask_optional_secret(&mut masked.storage.provider.config.db_url);
    if let Some(cloudflare) = masked.tunnel.cloudflare.as_mut() {
        mask_required_secret(&mut cloudflare.token);
    }
    if let Some(ngrok) = masked.tunnel.ngrok.as_mut() {
        mask_required_secret(&mut ngrok.auth_token);
    }
    for connection in &mut masked.db_connections {
        mask_required_secret(&mut connection.uri);
    }

    for agent in masked.agents.values_mut() {
        mask_optional_secret(&mut agent.api_key);
    }

    if let Some(telegram) = masked.channels_config.telegram.as_mut() {
        mask_required_secret(&mut telegram.bot_token);
    }
    if let Some(discord) = masked.channels_config.discord.as_mut() {
        mask_required_secret(&mut discord.bot_token);
    }
    if let Some(slack) = masked.channels_config.slack.as_mut() {
        mask_required_secret(&mut slack.bot_token);
        mask_optional_secret(&mut slack.app_token);
    }
    if let Some(mattermost) = masked.channels_config.mattermost.as_mut() {
        mask_required_secret(&mut mattermost.bot_token);
    }
    if let Some(webhook) = masked.channels_config.webhook.as_mut() {
        mask_optional_secret(&mut webhook.secret);
    }
    if let Some(matrix) = masked.channels_config.matrix.as_mut() {
        mask_required_secret(&mut matrix.access_token);
    }
    if let Some(whatsapp) = masked.channels_config.whatsapp.as_mut() {
        mask_optional_secret(&mut whatsapp.access_token);
        mask_optional_secret(&mut whatsapp.app_secret);
        mask_optional_secret(&mut whatsapp.verify_token);
    }
    if let Some(linq) = masked.channels_config.linq.as_mut() {
        mask_required_secret(&mut linq.api_token);
        mask_optional_secret(&mut linq.signing_secret);
    }
    if let Some(wati) = masked.channels_config.wati.as_mut() {
        mask_required_secret(&mut wati.api_token);
    }
    if let Some(nextcloud) = masked.channels_config.nextcloud_talk.as_mut() {
        mask_required_secret(&mut nextcloud.app_token);
        mask_optional_secret(&mut nextcloud.webhook_secret);
    }
    if let Some(email) = masked.channels_config.email.as_mut() {
        mask_required_secret(&mut email.password);
    }
    if let Some(irc) = masked.channels_config.irc.as_mut() {
        mask_optional_secret(&mut irc.server_password);
        mask_optional_secret(&mut irc.nickserv_password);
        mask_optional_secret(&mut irc.sasl_password);
    }
    if let Some(lark) = masked.channels_config.lark.as_mut() {
        mask_required_secret(&mut lark.app_secret);
        mask_optional_secret(&mut lark.encrypt_key);
        mask_optional_secret(&mut lark.verification_token);
    }
    if let Some(feishu) = masked.channels_config.feishu.as_mut() {
        mask_required_secret(&mut feishu.app_secret);
        mask_optional_secret(&mut feishu.encrypt_key);
        mask_optional_secret(&mut feishu.verification_token);
    }
    if let Some(dingtalk) = masked.channels_config.dingtalk.as_mut() {
        mask_required_secret(&mut dingtalk.client_secret);
    }
    if let Some(qq) = masked.channels_config.qq.as_mut() {
        mask_required_secret(&mut qq.app_secret);
    }
    if let Some(nostr) = masked.channels_config.nostr.as_mut() {
        mask_required_secret(&mut nostr.private_key);
    }
    if let Some(clawdtalk) = masked.channels_config.clawdtalk.as_mut() {
        mask_required_secret(&mut clawdtalk.api_key);
        mask_optional_secret(&mut clawdtalk.webhook_secret);
    }
    masked
}

fn restore_masked_sensitive_fields(
    incoming: &mut crate::config::Config,
    current: &crate::config::Config,
) -> Result<(), String> {
    restore_optional_secret(&mut incoming.api_key, &current.api_key);
    restore_vec_secrets(
        &mut incoming.reliability.api_keys,
        &current.reliability.api_keys,
    );
    restore_map_secrets(
        &mut incoming.reliability.fallback_api_keys,
        &current.reliability.fallback_api_keys,
        "reliability.fallback_api_keys",
    )?;
    restore_vec_secrets(
        &mut incoming.gateway.paired_tokens,
        &current.gateway.paired_tokens,
    );
    restore_optional_secret(&mut incoming.composio.api_key, &current.composio.api_key);
    restore_optional_secret(&mut incoming.proxy.http_proxy, &current.proxy.http_proxy);
    restore_optional_secret(&mut incoming.proxy.https_proxy, &current.proxy.https_proxy);
    restore_optional_secret(&mut incoming.proxy.all_proxy, &current.proxy.all_proxy);
    restore_optional_secret(
        &mut incoming.browser.computer_use.api_key,
        &current.browser.computer_use.api_key,
    );
    restore_optional_secret(&mut incoming.web_fetch.api_key, &current.web_fetch.api_key);
    restore_optional_secret(
        &mut incoming.web_search.api_key,
        &current.web_search.api_key,
    );
    restore_optional_secret(
        &mut incoming.web_search.brave_api_key,
        &current.web_search.brave_api_key,
    );
    restore_optional_secret(
        &mut incoming.storage.provider.config.db_url,
        &current.storage.provider.config.db_url,
    );
    if let (Some(incoming_tunnel), Some(current_tunnel)) = (
        incoming.tunnel.cloudflare.as_mut(),
        current.tunnel.cloudflare.as_ref(),
    ) {
        restore_required_secret(&mut incoming_tunnel.token, &current_tunnel.token);
    }
    if let (Some(incoming_tunnel), Some(current_tunnel)) = (
        incoming.tunnel.ngrok.as_mut(),
        current.tunnel.ngrok.as_ref(),
    ) {
        restore_required_secret(&mut incoming_tunnel.auth_token, &current_tunnel.auth_token);
    }
    for connection in &mut incoming.db_connections {
        if let Some(current_connection) = current
            .db_connections
            .iter()
            .find(|candidate| candidate.name == connection.name)
        {
            restore_required_secret(&mut connection.uri, &current_connection.uri);
        }
    }

    for (name, agent) in &mut incoming.agents {
        if let Some(current_agent) = current.agents.get(name) {
            restore_optional_secret(&mut agent.api_key, &current_agent.api_key);
        }
    }

    if let (Some(incoming_ch), Some(current_ch)) = (
        incoming.channels_config.telegram.as_mut(),
        current.channels_config.telegram.as_ref(),
    ) {
        restore_required_secret(&mut incoming_ch.bot_token, &current_ch.bot_token);
    }
    if let (Some(incoming_ch), Some(current_ch)) = (
        incoming.channels_config.discord.as_mut(),
        current.channels_config.discord.as_ref(),
    ) {
        restore_required_secret(&mut incoming_ch.bot_token, &current_ch.bot_token);
    }
    if let (Some(incoming_ch), Some(current_ch)) = (
        incoming.channels_config.slack.as_mut(),
        current.channels_config.slack.as_ref(),
    ) {
        restore_required_secret(&mut incoming_ch.bot_token, &current_ch.bot_token);
        restore_optional_secret(&mut incoming_ch.app_token, &current_ch.app_token);
    }
    if let (Some(incoming_ch), Some(current_ch)) = (
        incoming.channels_config.mattermost.as_mut(),
        current.channels_config.mattermost.as_ref(),
    ) {
        restore_required_secret(&mut incoming_ch.bot_token, &current_ch.bot_token);
    }
    if let (Some(incoming_ch), Some(current_ch)) = (
        incoming.channels_config.webhook.as_mut(),
        current.channels_config.webhook.as_ref(),
    ) {
        restore_optional_secret(&mut incoming_ch.secret, &current_ch.secret);
    }
    if let (Some(incoming_ch), Some(current_ch)) = (
        incoming.channels_config.matrix.as_mut(),
        current.channels_config.matrix.as_ref(),
    ) {
        restore_required_secret(&mut incoming_ch.access_token, &current_ch.access_token);
    }
    if let (Some(incoming_ch), Some(current_ch)) = (
        incoming.channels_config.whatsapp.as_mut(),
        current.channels_config.whatsapp.as_ref(),
    ) {
        restore_optional_secret(&mut incoming_ch.access_token, &current_ch.access_token);
        restore_optional_secret(&mut incoming_ch.app_secret, &current_ch.app_secret);
        restore_optional_secret(&mut incoming_ch.verify_token, &current_ch.verify_token);
    }
    if let (Some(incoming_ch), Some(current_ch)) = (
        incoming.channels_config.linq.as_mut(),
        current.channels_config.linq.as_ref(),
    ) {
        restore_required_secret(&mut incoming_ch.api_token, &current_ch.api_token);
        restore_optional_secret(&mut incoming_ch.signing_secret, &current_ch.signing_secret);
    }
    if let (Some(incoming_ch), Some(current_ch)) = (
        incoming.channels_config.wati.as_mut(),
        current.channels_config.wati.as_ref(),
    ) {
        restore_required_secret(&mut incoming_ch.api_token, &current_ch.api_token);
    }
    if let (Some(incoming_ch), Some(current_ch)) = (
        incoming.channels_config.nextcloud_talk.as_mut(),
        current.channels_config.nextcloud_talk.as_ref(),
    ) {
        restore_required_secret(&mut incoming_ch.app_token, &current_ch.app_token);
        restore_optional_secret(&mut incoming_ch.webhook_secret, &current_ch.webhook_secret);
    }
    if let (Some(incoming_ch), Some(current_ch)) = (
        incoming.channels_config.email.as_mut(),
        current.channels_config.email.as_ref(),
    ) {
        restore_required_secret(&mut incoming_ch.password, &current_ch.password);
    }
    if let (Some(incoming_ch), Some(current_ch)) = (
        incoming.channels_config.irc.as_mut(),
        current.channels_config.irc.as_ref(),
    ) {
        restore_optional_secret(
            &mut incoming_ch.server_password,
            &current_ch.server_password,
        );
        restore_optional_secret(
            &mut incoming_ch.nickserv_password,
            &current_ch.nickserv_password,
        );
        restore_optional_secret(&mut incoming_ch.sasl_password, &current_ch.sasl_password);
    }
    if let (Some(incoming_ch), Some(current_ch)) = (
        incoming.channels_config.lark.as_mut(),
        current.channels_config.lark.as_ref(),
    ) {
        restore_required_secret(&mut incoming_ch.app_secret, &current_ch.app_secret);
        restore_optional_secret(&mut incoming_ch.encrypt_key, &current_ch.encrypt_key);
        restore_optional_secret(
            &mut incoming_ch.verification_token,
            &current_ch.verification_token,
        );
    }
    if let (Some(incoming_ch), Some(current_ch)) = (
        incoming.channels_config.feishu.as_mut(),
        current.channels_config.feishu.as_ref(),
    ) {
        restore_required_secret(&mut incoming_ch.app_secret, &current_ch.app_secret);
        restore_optional_secret(&mut incoming_ch.encrypt_key, &current_ch.encrypt_key);
        restore_optional_secret(
            &mut incoming_ch.verification_token,
            &current_ch.verification_token,
        );
    }
    if let (Some(incoming_ch), Some(current_ch)) = (
        incoming.channels_config.dingtalk.as_mut(),
        current.channels_config.dingtalk.as_ref(),
    ) {
        restore_required_secret(&mut incoming_ch.client_secret, &current_ch.client_secret);
    }
    if let (Some(incoming_ch), Some(current_ch)) = (
        incoming.channels_config.qq.as_mut(),
        current.channels_config.qq.as_ref(),
    ) {
        restore_required_secret(&mut incoming_ch.app_secret, &current_ch.app_secret);
    }
    if let (Some(incoming_ch), Some(current_ch)) = (
        incoming.channels_config.nostr.as_mut(),
        current.channels_config.nostr.as_ref(),
    ) {
        restore_required_secret(&mut incoming_ch.private_key, &current_ch.private_key);
    }
    if let (Some(incoming_ch), Some(current_ch)) = (
        incoming.channels_config.clawdtalk.as_mut(),
        current.channels_config.clawdtalk.as_ref(),
    ) {
        restore_required_secret(&mut incoming_ch.api_key, &current_ch.api_key);
        restore_optional_secret(&mut incoming_ch.webhook_secret, &current_ch.webhook_secret);
    }
    Ok(())
}

fn hydrate_config_for_save(
    mut incoming: crate::config::Config,
    current: &crate::config::Config,
) -> Result<crate::config::Config, String> {
    restore_masked_sensitive_fields(&mut incoming, current)?;
    // These are runtime-computed fields skipped from TOML serialization.
    incoming.config_path = current.config_path.clone();
    incoming.workspace_dir = current.workspace_dir.clone();
    Ok(incoming)
}

// ── Database explorer API ─────────────────────────────────────────────────────

/// GET /api/db/connections — list configured DB connections (no URIs exposed).
pub async fn handle_api_db_connections(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if let Err(e) = require_auth(&state, &headers) {
        return e.into_response();
    }

    let config = state.config.lock().clone();
    let connections: Vec<serde_json::Value> = config
        .db_connections
        .iter()
        .map(|c| {
            serde_json::json!({
                "name": c.name,
                "driver": format!("{:?}", c.driver).to_lowercase(),
                "uri": MASKED_SECRET,
                "database": c.database,
                "read_only": c.read_only,
                "max_rows": c.max_rows,
                "label": c.label.as_deref().unwrap_or(&c.name),
            })
        })
        .collect();

    Json(serde_json::json!({ "connections": connections })).into_response()
}

/// POST /api/db/connections — add a new DB connection and persist to config.toml.
#[derive(serde::Deserialize)]
pub struct DbAddConnectionBody {
    pub name: String,
    pub driver: String,
    pub uri: String,
    pub database: Option<String>,
    pub label: Option<String>,
    pub read_only: Option<bool>,
    pub max_rows: Option<usize>,
}

pub async fn handle_api_db_add_connection(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<DbAddConnectionBody>,
) -> impl IntoResponse {
    if let Err(e) = require_auth(&state, &headers) {
        return e.into_response();
    }

    let driver = match body.driver.as_str() {
        "sqlite" => crate::config::DbDriver::Sqlite,
        "postgres" => crate::config::DbDriver::Postgres,
        "mongodb" => crate::config::DbDriver::Mongodb,
        "mysql" => crate::config::DbDriver::Mysql,
        other => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "error": format!("Unknown driver '{other}'") })),
            )
                .into_response();
        }
    };

    if body.uri.trim().is_empty() || is_masked_secret(body.uri.trim()) {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": "a new connection URI is required" })),
        )
            .into_response();
    }

    let new_conn = crate::config::DbConnectionConfig {
        name: body.name.clone(),
        driver,
        uri: body.uri,
        database: body.database,
        read_only: body.read_only.unwrap_or(true),
        max_rows: body.max_rows.unwrap_or(500),
        label: body.label,
    };

    // Validate name is unique and non-empty
    if body.name.trim().is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": "name is required" })),
        )
            .into_response();
    }

    let mut config = state.config.lock().clone();
    if config.db_connections.iter().any(|c| c.name == body.name) {
        return (StatusCode::CONFLICT, Json(serde_json::json!({ "error": format!("Connection '{}' already exists", body.name) }))).into_response();
    }

    config.db_connections.push(new_conn);

    if let Err(e) = config.save().await {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": format!("Failed to persist: {e}") })),
        )
            .into_response();
    }
    *state.config.lock() = config.clone();
    if let Ok(snapshot) = build_gateway_runtime_snapshot_with_federation(
        &config,
        state.federation.as_ref().map(|f| f.remote_adapter()),
    ) {
        state.replace_runtime_snapshot(snapshot);
    }

    Json(serde_json::json!({ "status": "ok" })).into_response()
}

/// PUT /api/db/connections/{name} — update an existing DB connection.
pub async fn handle_api_db_update_connection(
    State(state): State<AppState>,
    Path(name): Path<String>,
    headers: HeaderMap,
    Json(body): Json<DbAddConnectionBody>,
) -> impl IntoResponse {
    if let Err(e) = require_auth(&state, &headers) {
        return e.into_response();
    }

    let driver = match body.driver.as_str() {
        "sqlite" => crate::config::DbDriver::Sqlite,
        "postgres" => crate::config::DbDriver::Postgres,
        "mongodb" => crate::config::DbDriver::Mongodb,
        "mysql" => crate::config::DbDriver::Mysql,
        other => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "error": format!("Unknown driver '{other}'") })),
            )
                .into_response();
        }
    };

    let mut config = state.config.lock().clone();
    let Some(conn) = config.db_connections.iter_mut().find(|c| c.name == name) else {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": format!("Connection '{name}' not found") })),
        )
            .into_response();
    };

    conn.driver = driver;
    if !body.uri.trim().is_empty() && !is_masked_secret(body.uri.trim()) {
        conn.uri = body.uri;
    }
    conn.database = body.database;
    conn.read_only = body.read_only.unwrap_or(conn.read_only);
    conn.max_rows = body.max_rows.unwrap_or(conn.max_rows);
    conn.label = body.label;
    // Allow rename: if body.name differs and is not taken, rename
    if body.name != name && !body.name.trim().is_empty() {
        if config.db_connections.iter().any(|c| c.name == body.name) {
            return (
                StatusCode::CONFLICT,
                Json(serde_json::json!({ "error": format!("Name '{}' already taken", body.name) })),
            )
                .into_response();
        }
        config
            .db_connections
            .iter_mut()
            .find(|c| c.name == name)
            .unwrap()
            .name = body.name;
    }

    if let Err(e) = config.save().await {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": format!("Failed to persist: {e}") })),
        )
            .into_response();
    }
    *state.config.lock() = config.clone();
    if let Ok(snapshot) = build_gateway_runtime_snapshot_with_federation(
        &config,
        state.federation.as_ref().map(|f| f.remote_adapter()),
    ) {
        state.replace_runtime_snapshot(snapshot);
    }

    Json(serde_json::json!({ "status": "ok" })).into_response()
}

/// DELETE /api/db/connections/{name} — remove a DB connection and persist to config.toml.
pub async fn handle_api_db_remove_connection(
    State(state): State<AppState>,
    Path(name): Path<String>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if let Err(e) = require_auth(&state, &headers) {
        return e.into_response();
    }

    let mut config = state.config.lock().clone();
    let before = config.db_connections.len();
    config.db_connections.retain(|c| c.name != name);

    if config.db_connections.len() == before {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": format!("Connection '{name}' not found") })),
        )
            .into_response();
    }

    if let Err(e) = config.save().await {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": format!("Failed to persist: {e}") })),
        )
            .into_response();
    }
    *state.config.lock() = config.clone();
    if let Ok(snapshot) = build_gateway_runtime_snapshot_with_federation(
        &config,
        state.federation.as_ref().map(|f| f.remote_adapter()),
    ) {
        state.replace_runtime_snapshot(snapshot);
    }

    Json(serde_json::json!({ "status": "ok" })).into_response()
}

/// POST /api/db/connections/test — test a connection without saving it.
pub async fn handle_api_db_test_connection(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<DbAddConnectionBody>,
) -> impl IntoResponse {
    if let Err(e) = require_auth(&state, &headers) {
        return e.into_response();
    }

    let driver = match body.driver.as_str() {
        "sqlite" => crate::config::DbDriver::Sqlite,
        "postgres" => crate::config::DbDriver::Postgres,
        "mongodb" => crate::config::DbDriver::Mongodb,
        "mysql" => crate::config::DbDriver::Mysql,
        other => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "error": format!("Unknown driver '{other}'") })),
            )
                .into_response();
        }
    };

    let uri = if body.uri.trim().is_empty() || is_masked_secret(body.uri.trim()) {
        let config = state.config.lock();
        let Some(existing) = config
            .db_connections
            .iter()
            .find(|connection| connection.name == body.name)
        else {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({
                    "ok": false,
                    "error": "stored connection URI was not found"
                })),
            )
                .into_response();
        };
        existing.uri.clone()
    } else {
        body.uri.clone()
    };

    let conn_cfg = crate::config::DbConnectionConfig {
        name: body.name.clone(),
        driver,
        uri,
        database: body.database,
        read_only: true,
        max_rows: 1,
        label: body.label,
    };

    match crate::db::build_adapter(&conn_cfg) {
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "ok": false,
                "error": format!(
                    "Connect failed: {}",
                    crate::db::sanitize_connection_error(&e, &conn_cfg.uri)
                )
            })),
        )
            .into_response(),
        Ok(adapter) => match adapter.schema().await {
            Ok(schema) => Json(serde_json::json!({
                "ok": true,
                "tables": schema.tables.len(),
                "driver": schema.driver,
                "database": schema.database,
            }))
            .into_response(),
            Err(e) => (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({
                    "ok": false,
                    "error": format!(
                        "Connected but schema failed: {}",
                        crate::db::sanitize_connection_error(&e, &conn_cfg.uri)
                    )
                })),
            )
                .into_response(),
        },
    }
}

/// GET /api/db/{name}/schema — fetch schema for a named connection.
pub async fn handle_api_db_schema(
    State(state): State<AppState>,
    Path(name): Path<String>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if let Err(e) = require_auth(&state, &headers) {
        return e.into_response();
    }

    let config = state.config.lock().clone();
    let conn_cfg = match config.db_connections.iter().find(|c| c.name == name) {
        Some(c) => c.clone(),
        None => {
            return (
                StatusCode::NOT_FOUND,
                Json(serde_json::json!({ "error": format!("Unknown connection '{name}'") })),
            )
                .into_response();
        }
    };

    let adapter: Box<dyn crate::db::DbAdapter> = match crate::db::build_adapter(&conn_cfg) {
        Ok(a) => a,
        Err(e) => {
            return (
                StatusCode::BAD_GATEWAY,
                Json(serde_json::json!({
                    "error": format!(
                        "Connection failed: {}",
                        crate::db::sanitize_connection_error(&e, &conn_cfg.uri)
                    )
                })),
            )
                .into_response();
        }
    };
    match adapter.schema().await {
        Ok(schema) => Json(schema).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({
                "error": format!(
                    "Schema fetch failed: {}",
                    crate::db::sanitize_connection_error(&e, &conn_cfg.uri)
                )
            })),
        )
            .into_response(),
    }
}

#[derive(serde::Deserialize)]
pub struct DbQueryBody {
    pub query: String,
    pub max_rows: Option<usize>,
}

/// POST /api/db/{name}/query — execute a query on a named connection.
pub async fn handle_api_db_query(
    State(state): State<AppState>,
    Path(name): Path<String>,
    headers: HeaderMap,
    Json(body): Json<DbQueryBody>,
) -> impl IntoResponse {
    if let Err(e) = require_auth(&state, &headers) {
        return e.into_response();
    }

    if body.query.trim().is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": "query must not be empty" })),
        )
            .into_response();
    }

    let config = state.config.lock().clone();
    let conn_cfg = match config.db_connections.iter().find(|c| c.name == name) {
        Some(c) => c.clone(),
        None => {
            return (
                StatusCode::NOT_FOUND,
                Json(serde_json::json!({ "error": format!("Unknown connection '{name}'") })),
            )
                .into_response();
        }
    };

    let max_rows = body
        .max_rows
        .unwrap_or(conn_cfg.max_rows)
        .min(conn_cfg.max_rows);

    let adapter: Box<dyn crate::db::DbAdapter> = match crate::db::build_adapter(&conn_cfg) {
        Ok(a) => a,
        Err(e) => {
            return (
                StatusCode::BAD_GATEWAY,
                Json(serde_json::json!({
                    "error": format!(
                        "Connection failed: {}",
                        crate::db::sanitize_connection_error(&e, &conn_cfg.uri)
                    )
                })),
            )
                .into_response();
        }
    };
    match adapter.query(&body.query, max_rows).await {
        Ok(result) => Json(result).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({
                "error": format!(
                    "Query failed: {}",
                    crate::db::sanitize_connection_error(&e, &conn_cfg.uri)
                )
            })),
        )
            .into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::schema::{
        CloudflareTunnelConfig, LarkReceiveMode, NgrokTunnelConfig, WatiConfig,
    };
    use std::collections::BTreeMap;

    #[test]
    fn workspace_prompt_editor_exposes_only_agents_md() {
        assert_eq!(WORKSPACE_EDITOR_FILES, &["AGENTS.md"]);
        assert_eq!(
            normalize_workspace_editor_name("AGENTS.md"),
            Some("AGENTS.md")
        );
        assert_eq!(normalize_workspace_editor_name("SOUL.md"), None);
    }

    #[test]
    fn discord_connection_config_is_normalized_and_deduplicated() {
        let body = DiscordConnectionPutBody {
            bot_token: Some("  bot-token  ".to_string()),
            guild_id: Some(" 123456789 ".to_string()),
            allowed_users: vec![" 987654321 ".to_string(), "987654321".to_string()],
            revision: None,
        };

        let config = build_discord_connection_config(None, &body)
            .expect("valid Discord settings should normalize");

        assert_eq!(config.bot_token, "bot-token");
        assert_eq!(config.guild_id.as_deref(), Some("123456789"));
        assert_eq!(config.allowed_users, ["987654321"]);
        assert!(!config.listen_to_bots);
    }

    #[test]
    fn discord_connection_update_preserves_existing_token_and_advanced_policy() {
        let current = crate::config::DiscordConfig {
            bot_token: "existing-token".to_string(),
            guild_id: None,
            allowed_users: vec!["111".to_string()],
            listen_to_bots: true,
            mention_only: true,
            group_reply: None,
        };
        let body = DiscordConnectionPutBody {
            bot_token: Some(" ".to_string()),
            guild_id: None,
            allowed_users: vec!["222".to_string()],
            revision: None,
        };

        let config = build_discord_connection_config(Some(&current), &body)
            .expect("blank replacement token should preserve configured secret");

        assert_eq!(config.bot_token, "existing-token");
        assert_eq!(config.allowed_users, ["222"]);
        assert!(config.listen_to_bots);
        assert!(config.mention_only);
    }

    #[test]
    fn discord_connection_config_rejects_unusable_allowlist() {
        let missing = DiscordConnectionPutBody {
            bot_token: Some("bot-token".to_string()),
            guild_id: None,
            allowed_users: Vec::new(),
            revision: None,
        };
        assert!(build_discord_connection_config(None, &missing)
            .unwrap_err()
            .contains("At least one allowed"));

        let invalid = DiscordConnectionPutBody {
            bot_token: Some("bot-token".to_string()),
            guild_id: None,
            allowed_users: vec!["not-a-discord-id".to_string()],
            revision: None,
        };
        assert!(build_discord_connection_config(None, &invalid)
            .unwrap_err()
            .contains("numeric Discord ID"));
    }

    #[test]
    fn discord_install_link_is_scoped_to_expected_bot_permissions() {
        let url = discord_install_url("123456", Some("987654"));

        assert_eq!(
            url,
            "https://discord.com/oauth2/authorize?client_id=123456&scope=bot&permissions=117824&guild_id=987654&disable_guild_select=true"
        );
        assert!(!url.contains("administrator"));
    }

    #[test]
    fn context_override_accepts_full_262k_window() {
        assert_eq!(normalize_context_override(Some(0)), None);
        assert_eq!(normalize_context_override(Some(1)), Some(2_048));
        assert_eq!(normalize_context_override(Some(262_144)), Some(262_144));
        assert_eq!(normalize_context_override(Some(500_000)), Some(262_144));
    }

    #[test]
    fn context_budget_reports_routed_baseline_separately_from_full_catalogue() {
        let workspace = tempfile::tempdir().unwrap();
        std::fs::write(workspace.path().join("AGENTS.md"), "agent rules").unwrap();
        std::fs::write(workspace.path().join("SOUL.md"), "not in the hot prompt").unwrap();
        let specs = [
            ("task_plan", "Plan work"),
            ("file_read", "Read files"),
            ("docker", "Manage containers"),
            ("packet_capture", "Capture network traffic"),
        ]
        .into_iter()
        .map(|(name, description)| crate::tools::ToolSpec {
            name: name.to_string(),
            description: description.to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": { "value": { "type": "string" } }
            }),
        })
        .collect::<Vec<_>>();

        let budget = context_prompt_budget(workspace.path(), false, true, 1, &specs);

        assert_eq!(budget.full_catalogue_tool_count, 4);
        assert_eq!(budget.routed_baseline_tool_count, 3); // essentials + tool_search
        assert!(budget.routed_baseline_schema_tokens_est > 0);
        assert!(budget.compact_catalogue_tokens_est > 0);
        assert!(budget.full_schema_tokens_upper_bound_est > 0);
        assert_eq!(budget.workspace_instruction_tokens_est, 1_030);
        assert!(!budget.working_state_included);
    }

    #[test]
    fn context_budget_full_catalogue_is_used_when_routing_is_disabled() {
        let workspace = tempfile::tempdir().unwrap();
        let specs = vec![crate::tools::ToolSpec {
            name: "fixture_tool".to_string(),
            description: "Fixture".to_string(),
            parameters: serde_json::json!({"type": "object"}),
        }];

        let budget = context_prompt_budget(workspace.path(), true, false, 12, &specs);

        assert_eq!(budget.routed_baseline_tool_count, 1);
        assert_eq!(budget.full_catalogue_tool_count, 1);
        assert_eq!(budget.compact_catalogue_tokens_est, 0);
    }

    #[test]
    fn federation_iteration_policy_preserves_unlimited_sentinel() {
        assert_eq!(combine_tool_iteration_limits(0, 0), 0);
        assert_eq!(combine_tool_iteration_limits(0, 24), 0);
        assert_eq!(combine_tool_iteration_limits(24, 0), 0);
        assert_eq!(combine_tool_iteration_limits(12, 24), 24);
    }

    #[test]
    fn federation_metrics_delta_stays_structured_instead_of_becoming_content() {
        let delta = format!(
            "{}{}",
            crate::agent::loop_::DRAFT_METRICS_SENTINEL,
            serde_json::json!({
                "ttft_ms": 1250.0,
                "generation_tps": 88.25,
                "prefill_tps": 900.0,
                "total_ms": 2500.0,
                "prompt_tokens": 4096
            })
        );
        let event =
            federation_event_from_delta("task-metrics", &delta).expect("federation metrics event");

        assert_eq!(event.event_type, "metrics");
        assert!(event.content.is_none());
        assert_eq!(event.metrics.as_ref().unwrap()["generation_tps"], 88.25);
        assert_eq!(event.metrics.as_ref().unwrap()["prompt_tokens"], 4096);
    }

    #[test]
    fn cron_schedule_parser_preserves_explicit_timezone() {
        let schedule = parse_cron_schedule(
            Some("cron"),
            Some("0 9 * * 1-5"),
            None,
            None,
            Some("America/New_York"),
        )
        .expect("cron schedule should parse");

        assert_eq!(
            schedule,
            crate::cron::Schedule::Cron {
                expr: "0 9 * * 1-5".to_string(),
                tz: Some("America/New_York".to_string()),
            }
        );
    }

    #[test]
    fn cron_schedule_parser_rejects_empty_intervals() {
        let error = parse_cron_schedule(Some("every"), None, None, Some(0), None)
            .expect_err("zero interval should fail");
        assert_eq!(error, "every_ms must be greater than 0");
    }

    #[test]
    fn cron_schedule_parser_rejects_invalid_timezone() {
        let error = parse_cron_schedule(
            Some("cron"),
            Some("0 9 * * *"),
            None,
            None,
            Some("Mars/Olympus_Mons"),
        )
        .expect_err("unknown timezone should fail");
        assert!(error.contains("Invalid IANA timezone"));
    }

    #[test]
    fn masking_keeps_toml_valid_and_preserves_api_keys_type() {
        let mut cfg = crate::config::Config::default();
        cfg.api_key = Some("sk-live-123".to_string());
        cfg.reliability.api_keys = vec!["rk-1".to_string(), "rk-2".to_string()];
        cfg.reliability
            .fallback_api_keys
            .insert("openai".to_string(), "fallback-live-123".to_string());
        cfg.gateway.paired_tokens = vec!["paired-live-123".to_string()];
        cfg.db_connections.push(crate::config::DbConnectionConfig {
            name: "secret-db".to_string(),
            driver: crate::config::DbDriver::Mongodb,
            uri: "mongodb://user:password@db.internal:27017".to_string(),
            database: Some("papers".to_string()),
            read_only: true,
            max_rows: 100,
            label: Some("Secret DB".to_string()),
        });

        let masked = mask_sensitive_fields(&cfg);
        let toml = toml::to_string_pretty(&masked).expect("masked config should serialize");
        let parsed: crate::config::Config =
            toml::from_str(&toml).expect("masked config should remain valid TOML for Config");

        assert_eq!(parsed.api_key.as_deref(), Some(MASKED_SECRET));
        assert_eq!(
            parsed.reliability.api_keys,
            vec![MASKED_SECRET.to_string(), MASKED_SECRET.to_string()]
        );
        assert_eq!(
            parsed
                .reliability
                .fallback_api_keys
                .get("openai")
                .map(String::as_str),
            Some(MASKED_SECRET)
        );
        assert_eq!(
            parsed.gateway.paired_tokens,
            vec![MASKED_SECRET.to_string()]
        );
        assert_eq!(parsed.db_connections[0].uri, MASKED_SECRET);
    }

    #[test]
    fn hydrate_config_for_save_restores_masked_secrets_and_paths() {
        let mut current = crate::config::Config::default();
        current.config_path = std::path::PathBuf::from("/tmp/current/config.toml");
        current.workspace_dir = std::path::PathBuf::from("/tmp/current/workspace");
        current.api_key = Some("real-key".to_string());
        current.reliability.api_keys = vec!["r1".to_string(), "r2".to_string()];
        current
            .reliability
            .fallback_api_keys
            .insert("openai".to_string(), "fallback-real".to_string());
        current.gateway.paired_tokens = vec!["paired-real".to_string()];
        current
            .db_connections
            .push(crate::config::DbConnectionConfig {
                name: "arxiv".to_string(),
                driver: crate::config::DbDriver::Mongodb,
                uri: "mongodb://reader:real-password@db.internal:27017".to_string(),
                database: Some("ArXivDB".to_string()),
                read_only: true,
                max_rows: 100,
                label: None,
            });

        let mut incoming = mask_sensitive_fields(&current);
        incoming.default_model = Some("gpt-4.1-mini".to_string());
        // Simulate UI changing only one key and keeping the first masked.
        incoming.reliability.api_keys = vec![MASKED_SECRET.to_string(), "r2-new".to_string()];

        let hydrated =
            hydrate_config_for_save(incoming, &current).expect("masked secrets should restore");

        assert_eq!(hydrated.config_path, current.config_path);
        assert_eq!(hydrated.workspace_dir, current.workspace_dir);
        assert_eq!(hydrated.api_key, current.api_key);
        assert_eq!(hydrated.default_model.as_deref(), Some("gpt-4.1-mini"));
        assert_eq!(
            hydrated.reliability.api_keys,
            vec!["r1".to_string(), "r2-new".to_string()]
        );
        assert_eq!(
            hydrated
                .reliability
                .fallback_api_keys
                .get("openai")
                .map(String::as_str),
            Some("fallback-real")
        );
        assert_eq!(
            hydrated.gateway.paired_tokens,
            vec!["paired-real".to_string()]
        );
        assert_eq!(
            hydrated.db_connections[0].uri,
            "mongodb://reader:real-password@db.internal:27017"
        );
    }

    #[test]
    fn hydrate_config_for_save_rejects_orphan_masked_fallback_key() {
        let mut current = crate::config::Config::default();
        current
            .reliability
            .fallback_api_keys
            .insert("old-provider".to_string(), "existing-secret".to_string());

        let mut incoming = mask_sensitive_fields(&current);
        incoming
            .reliability
            .fallback_api_keys
            .remove("old-provider");
        incoming
            .reliability
            .fallback_api_keys
            .insert("renamed-provider".to_string(), MASKED_SECRET.to_string());

        let error = hydrate_config_for_save(incoming, &current)
            .expect_err("a masked renamed key has no credential to restore");

        assert!(error.contains("reliability.fallback_api_keys.renamed-provider"));
        assert!(error.contains("provide a value"));
        assert_eq!(
            current
                .reliability
                .fallback_api_keys
                .get("old-provider")
                .map(String::as_str),
            Some("existing-secret")
        );
    }

    #[test]
    fn discovery_probe_error_serialization_never_exposes_uri_or_password() {
        let connection = crate::config::DbConnectionConfig {
            name: "research".to_string(),
            driver: crate::config::DbDriver::Mongodb,
            uri: "mongodb://reader:private-value@db.internal:27017/research".to_string(),
            database: Some("research".to_string()),
            read_only: true,
            max_rows: 100,
            label: None,
        };
        let reconciled = crate::gateway::db_discovery::ReconciledDb {
            discovered: crate::gateway::db_discovery::DiscoveredDb {
                host: "10.0.0.5".to_string(),
                port: 27017,
                driver: "mongodb".to_string(),
            },
            connection: Some(connection.clone()),
            newly_added: false,
        };
        let driver_error = anyhow::anyhow!("server rejected {}", connection.uri);

        let result = failed_discovery_result(&reconciled, &connection, &driver_error);
        let serialized =
            serde_json::to_string(&result).expect("discovery probe result should serialize");

        assert!(serialized.contains("\"status\":\"needs_configuration\""));
        assert!(serialized.contains("\"connection_name\":\"research\""));
        assert!(!serialized.contains("mongodb://"));
        assert!(!serialized.contains("private-value"));
    }

    #[test]
    fn normalize_dashboard_config_toml_promotes_single_api_key_string_to_array() {
        let mut cfg = crate::config::Config::default();
        cfg.reliability.api_keys = vec!["rk-live".to_string()];
        let raw_toml = toml::to_string_pretty(&cfg).expect("config should serialize");
        let mut raw =
            toml::from_str::<toml::Value>(&raw_toml).expect("serialized config should parse");
        raw.as_table_mut()
            .and_then(|root| root.get_mut("reliability"))
            .and_then(toml::Value::as_table_mut)
            .and_then(|reliability| reliability.get_mut("api_keys"))
            .map(|api_keys| *api_keys = toml::Value::String(MASKED_SECRET.to_string()))
            .expect("reliability.api_keys should exist");

        normalize_dashboard_config_toml(&mut raw);

        let parsed: crate::config::Config = raw
            .try_into()
            .expect("normalized toml should parse as Config");
        assert_eq!(parsed.reliability.api_keys, vec![MASKED_SECRET.to_string()]);
    }

    #[test]
    fn mask_sensitive_fields_covers_wati_email_and_feishu_secrets() {
        let mut cfg = crate::config::Config::default();
        cfg.proxy.http_proxy = Some("http://user:pass@proxy.internal:8080".to_string());
        cfg.proxy.https_proxy = Some("https://user:pass@proxy.internal:8443".to_string());
        cfg.proxy.all_proxy = Some("socks5://user:pass@proxy.internal:1080".to_string());
        cfg.tunnel.cloudflare = Some(CloudflareTunnelConfig {
            token: "cloudflare-real-token".to_string(),
        });
        cfg.tunnel.ngrok = Some(NgrokTunnelConfig {
            auth_token: "ngrok-real-token".to_string(),
            domain: Some("ollama.ngrok.app".to_string()),
        });
        cfg.channels_config.wati = Some(WatiConfig {
            api_token: "wati-real-token".to_string(),
            api_url: "https://live-mt-server.wati.io".to_string(),
            tenant_id: Some("tenant-1".to_string()),
            allowed_numbers: vec!["*".to_string()],
        });
        let mut email = crate::channels::email_channel::EmailConfig::default();
        email.password = "email-real-password".to_string();
        cfg.channels_config.email = Some(email);
        cfg.channels_config.feishu = Some(crate::config::FeishuConfig {
            app_id: "cli_app_id".to_string(),
            app_secret: "feishu-real-secret".to_string(),
            encrypt_key: Some("feishu-encrypt-key".to_string()),
            verification_token: Some("feishu-verify-token".to_string()),
            allowed_users: vec!["*".to_string()],
            group_reply: None,
            receive_mode: LarkReceiveMode::Webhook,
            port: Some(42617),
            draft_update_interval_ms: crate::config::schema::default_lark_draft_update_interval_ms(
            ),
            max_draft_edits: crate::config::schema::default_lark_max_draft_edits(),
        });

        let masked = mask_sensitive_fields(&cfg);
        assert_eq!(masked.proxy.http_proxy.as_deref(), Some(MASKED_SECRET));
        assert_eq!(masked.proxy.https_proxy.as_deref(), Some(MASKED_SECRET));
        assert_eq!(masked.proxy.all_proxy.as_deref(), Some(MASKED_SECRET));
        assert_eq!(
            masked
                .tunnel
                .cloudflare
                .as_ref()
                .map(|value| value.token.as_str()),
            Some(MASKED_SECRET)
        );
        assert_eq!(
            masked
                .tunnel
                .ngrok
                .as_ref()
                .map(|value| value.auth_token.as_str()),
            Some(MASKED_SECRET)
        );
        assert_eq!(
            masked
                .channels_config
                .wati
                .as_ref()
                .map(|value| value.api_token.as_str()),
            Some(MASKED_SECRET)
        );
        assert_eq!(
            masked
                .channels_config
                .email
                .as_ref()
                .map(|value| value.password.as_str()),
            Some(MASKED_SECRET)
        );
        let masked_feishu = masked
            .channels_config
            .feishu
            .as_ref()
            .expect("feishu config should exist");
        assert_eq!(masked_feishu.app_secret, MASKED_SECRET);
        assert_eq!(masked_feishu.encrypt_key.as_deref(), Some(MASKED_SECRET));
        assert_eq!(
            masked_feishu.verification_token.as_deref(),
            Some(MASKED_SECRET)
        );
    }

    #[test]
    fn hydrate_config_for_save_restores_wati_email_and_feishu_secrets() {
        let mut current = crate::config::Config::default();
        current.proxy.http_proxy = Some("http://user:pass@proxy.internal:8080".to_string());
        current.proxy.https_proxy = Some("https://user:pass@proxy.internal:8443".to_string());
        current.proxy.all_proxy = Some("socks5://user:pass@proxy.internal:1080".to_string());
        current.tunnel.cloudflare = Some(CloudflareTunnelConfig {
            token: "cloudflare-real-token".to_string(),
        });
        current.tunnel.ngrok = Some(NgrokTunnelConfig {
            auth_token: "ngrok-real-token".to_string(),
            domain: Some("ollama.ngrok.app".to_string()),
        });
        current.channels_config.wati = Some(WatiConfig {
            api_token: "wati-real-token".to_string(),
            api_url: "https://live-mt-server.wati.io".to_string(),
            tenant_id: Some("tenant-1".to_string()),
            allowed_numbers: vec!["*".to_string()],
        });
        let mut email = crate::channels::email_channel::EmailConfig::default();
        email.password = "email-real-password".to_string();
        current.channels_config.email = Some(email);
        current.channels_config.feishu = Some(crate::config::FeishuConfig {
            app_id: "cli_app_id".to_string(),
            app_secret: "feishu-real-secret".to_string(),
            encrypt_key: Some("feishu-encrypt-key".to_string()),
            verification_token: Some("feishu-verify-token".to_string()),
            allowed_users: vec!["*".to_string()],
            group_reply: None,
            receive_mode: LarkReceiveMode::Webhook,
            port: Some(42617),
            draft_update_interval_ms: crate::config::schema::default_lark_draft_update_interval_ms(
            ),
            max_draft_edits: crate::config::schema::default_lark_max_draft_edits(),
        });

        let incoming = mask_sensitive_fields(&current);
        let restored =
            hydrate_config_for_save(incoming, &current).expect("masked secrets should restore");

        assert_eq!(
            restored.proxy.http_proxy.as_deref(),
            Some("http://user:pass@proxy.internal:8080")
        );
        assert_eq!(
            restored.proxy.https_proxy.as_deref(),
            Some("https://user:pass@proxy.internal:8443")
        );
        assert_eq!(
            restored.proxy.all_proxy.as_deref(),
            Some("socks5://user:pass@proxy.internal:1080")
        );
        assert_eq!(
            restored
                .tunnel
                .cloudflare
                .as_ref()
                .map(|value| value.token.as_str()),
            Some("cloudflare-real-token")
        );
        assert_eq!(
            restored
                .tunnel
                .ngrok
                .as_ref()
                .map(|value| value.auth_token.as_str()),
            Some("ngrok-real-token")
        );
        assert_eq!(
            restored
                .channels_config
                .wati
                .as_ref()
                .map(|value| value.api_token.as_str()),
            Some("wati-real-token")
        );
        assert_eq!(
            restored
                .channels_config
                .email
                .as_ref()
                .map(|value| value.password.as_str()),
            Some("email-real-password")
        );
        let restored_feishu = restored
            .channels_config
            .feishu
            .as_ref()
            .expect("feishu config should exist");
        assert_eq!(restored_feishu.app_secret, "feishu-real-secret");
        assert_eq!(
            restored_feishu.encrypt_key.as_deref(),
            Some("feishu-encrypt-key")
        );
        assert_eq!(
            restored_feishu.verification_token.as_deref(),
            Some("feishu-verify-token")
        );
    }

    #[test]
    fn integration_settings_payload_includes_ollama_fields_and_revision() {
        let config = crate::config::Config::default();
        let payload = build_integration_settings_payload(&config, &OllamaDashboardInfo::default());

        assert!(
            !payload.revision.is_empty(),
            "settings payload should include deterministic revision"
        );
        assert!(
            payload
                .integrations
                .iter()
                .any(|entry| entry.id == "ollama" && entry.name == "Ollama"),
            "dashboard settings payload should expose Ollama editor metadata"
        );
        let ollama = payload
            .integrations
            .iter()
            .find(|entry| entry.id == "ollama")
            .expect("ollama settings entry should exist");
        assert!(
            ollama
                .fields
                .iter()
                .any(|field| field.key == "default_temperature"),
            "ollama settings payload should expose default_temperature"
        );
    }

    #[test]
    fn apply_integration_credentials_update_switches_provider_with_fallback_model() {
        let mut config = crate::config::Config::default();
        config.default_provider = Some("openrouter".to_string());
        config.default_model = Some("anthropic/claude-sonnet-4-6".to_string());
        config.api_url = Some("https://old.example.com".to_string());

        let updated = apply_integration_credentials_update(&config, "ollama", &BTreeMap::new())
            .expect("ollama update should succeed");

        assert_eq!(updated.default_provider.as_deref(), Some("ollama"));
        assert_eq!(updated.default_model.as_deref(), Some("qwen3.5:9b"));
        assert!(
            updated.api_url.is_none(),
            "switching providers without api_url field should reset stale api_url"
        );
    }

    #[test]
    fn apply_integration_credentials_update_rejects_unknown_fields() {
        let config = crate::config::Config::default();
        let mut fields = BTreeMap::new();
        fields.insert("unknown".to_string(), "value".to_string());

        let err = apply_integration_credentials_update(&config, "ollama", &fields)
            .expect_err("unknown fields should fail validation");
        assert!(err.contains("Unsupported field 'unknown'"));
    }

    #[test]
    fn apply_integration_credentials_update_accepts_temperature() {
        let config = crate::config::Config::default();
        let mut fields = BTreeMap::new();
        fields.insert("default_temperature".to_string(), "0.25".to_string());

        let updated = apply_integration_credentials_update(&config, "ollama", &fields)
            .expect("temperature update should succeed");

        assert!((updated.default_temperature - 0.25).abs() < f64::EPSILON);
    }

    #[test]
    fn apply_integration_credentials_update_rejects_invalid_temperature() {
        let config = crate::config::Config::default();
        let mut fields = BTreeMap::new();
        fields.insert("default_temperature".to_string(), "hot".to_string());

        let err = apply_integration_credentials_update(&config, "ollama", &fields)
            .expect_err("invalid temperature should fail validation");
        assert!(err.contains("default_temperature must be a number"));
    }

    #[test]
    fn model_only_update_preserves_existing_ollama_endpoint() {
        let config = crate::config::Config {
            default_provider: Some("ollama".to_string()),
            default_model: Some("qwen3.5:9b".to_string()),
            api_url: Some("http://ollama.internal:11434".to_string()),
            ..crate::config::Config::default()
        };
        let mut fields = BTreeMap::new();
        fields.insert(
            "default_model".to_string(),
            "devstral-small-2:latest".to_string(),
        );

        let updated = apply_integration_credentials_update(&config, "ollama", &fields)
            .expect("model-only update should succeed");

        assert_eq!(
            updated.api_url.as_deref(),
            Some("http://ollama.internal:11434"),
            "switching the model must not silently move an existing Ollama connection"
        );
    }

    #[test]
    fn normalize_ollama_base_url_strips_api_suffix() {
        let config = crate::config::Config {
            api_url: Some("http://localhost:11434/api/".to_string()),
            ..crate::config::Config::default()
        };

        assert_eq!(normalize_ollama_base_url(&config), "http://localhost:11434");
    }

    #[test]
    fn ollama_model_matching_treats_implicit_latest_as_same_model() {
        assert!(ollama_model_names_match("llama3.2", "llama3.2:latest"));
        assert!(ollama_model_names_match(
            "registry.local/team/model",
            "registry.local/team/model:latest"
        ));
        assert!(!ollama_model_names_match("llama3.2:latest", "llama3.2:8b"));
    }

    #[test]
    fn ollama_running_model_details_preserve_capacity_facts() {
        let payload: OllamaModelListResponse = serde_json::from_value(serde_json::json!({
            "models": [{
                "name": "qwen3.5:9b",
                "size": 6_000_000_000_u64,
                "size_vram": 5_000_000_000_u64,
                "context_length": 32_768,
                "expires_at": "2026-07-30T19:00:00Z",
                "details": {
                    "family": "qwen3",
                    "parameter_size": "9B",
                    "quantization_level": "Q4_K_M"
                }
            }]
        }))
        .expect("Ollama model details should deserialize");

        let model = &payload.models[0];
        assert_eq!(model.name, "qwen3.5:9b");
        assert_eq!(model.size_vram, 5_000_000_000);
        assert_eq!(model.context_length, Some(32_768));
        assert_eq!(model.details.parameter_size, "9B");

        let serialized = serde_json::to_value(model).expect("model details should serialize");
        assert_eq!(serialized["size_bytes"], 6_000_000_000_u64);
        assert_eq!(serialized["size_vram_bytes"], 5_000_000_000_u64);
        assert!(
            serialized.get("size").is_none() && serialized.get("size_vram").is_none(),
            "dashboard payload should use the public byte-suffixed field names"
        );
    }

    #[test]
    fn total_memory_parser_converts_kib_to_bytes() {
        assert_eq!(
            parse_total_memory_bytes(
                "MemTotal:       16384 kB\nMemAvailable:   4096 kB\nMemFree: 42 kB\n"
            ),
            Some(16 * 1024 * 1024)
        );
        assert_eq!(
            parse_available_memory_bytes(
                "MemTotal:       16384 kB\nMemAvailable:   4096 kB\nMemFree: 42 kB\n"
            ),
            Some(4 * 1024 * 1024)
        );
        assert_eq!(parse_total_memory_bytes("MemFree: 42 kB\n"), None);
        assert_eq!(parse_available_memory_bytes("MemFree: 42 kB\n"), None);
        assert_eq!(parse_cgroup_memory_value("1073741824\n"), Some(1 << 30));
        assert_eq!(parse_cgroup_memory_value("max\n"), None);
        assert_eq!(
            effective_memory_available_bytes(Some(4_000), None, Some(900)),
            Some(4_000),
            "unlimited cgroups must report host MemAvailable"
        );
        assert_eq!(
            effective_memory_available_bytes(Some(4_000), Some(8_000), Some(1_000)),
            Some(4_000),
            "host pressure must cap finite-cgroup availability"
        );
        assert_eq!(
            effective_memory_available_bytes(Some(9_000), Some(8_000), Some(1_000)),
            Some(7_000),
            "finite cgroup headroom must cap host availability"
        );
    }

    #[test]
    fn gpu_memory_parser_sums_all_visible_devices() {
        assert_eq!(
            parse_gpu_memory_output("8192, 4096, 4096\n24576, 6144, 18432\n"),
            Some((32_768, 10_240, 22_528))
        );
        assert_eq!(parse_gpu_memory_output(""), None);
        assert_eq!(parse_gpu_memory_output("not, valid, values\n"), None);
    }

    #[test]
    fn docker_gpu_request_quotes_multiple_device_ids() {
        assert_eq!(
            docker_gpu_device_request(&["GPU-a".into()]),
            "device=GPU-a"
        );
        assert_eq!(
            docker_gpu_device_request(&["GPU-a".into(), "GPU-b".into()]),
            "\"device=GPU-a,GPU-b\""
        );
    }

    #[test]
    fn build_time_normalizes_source_date_epoch() {
        assert_eq!(
            normalize_build_time("0").as_deref(),
            Some("1970-01-01T00:00:00+00:00")
        );
        assert_eq!(
            normalize_build_time("2026-07-30T18:00:00Z").as_deref(),
            Some("2026-07-30T18:00:00+00:00")
        );
        assert_eq!(normalize_build_time("  "), None);
    }

    #[test]
    fn host_tailscale_status_requires_running_backend_and_ipv4() {
        let up = parse_host_tailscale_status(&serde_json::json!({
            "BackendState": "Running",
            "Self": {
                "Online": false,
                "TailscaleIPs": ["100.107.226.49", "fd7a:115c:a1e0::1"],
                "DNSName": "pop-os.tail.example.ts.net."
            },
            "Health": []
        }));
        assert_eq!(up["status"], "up");
        assert_eq!(up["ipv4"], "100.107.226.49");
        assert_eq!(up["dns_name"], "pop-os.tail.example.ts.net");

        let down = parse_host_tailscale_status(&serde_json::json!({
            "BackendState": "Stopped",
            "Self": {"Online": false, "TailscaleIPs": []},
            "Health": ["not running"]
        }));
        assert_eq!(down["status"], "down");
        assert_eq!(down["health_warnings"], 1);
    }

    #[test]
    fn config_revision_changes_when_config_changes() {
        let mut config = crate::config::Config::default();
        let initial = config_revision(&config);
        config.default_model = Some("gpt-5.2".to_string());
        let changed = config_revision(&config);
        assert_ne!(initial, changed);
    }
}
