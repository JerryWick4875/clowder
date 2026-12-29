//! Daemon-side target selection: actual configured Agent instances for this
//! paired environment and live directory/model capability probing through the
//! unified `AdapterRegistry` / `AgentAdapter` seam. No chat, file listing or
//! execution happens here.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use super::{InstanceDef, current_system_account};
use clowder_protocol::{
    CapabilitySource, TARGET_ACTION_CHECK_DIRECTORY, TARGET_ACTION_LIST_INSTANCES,
    TARGET_CANCEL_TYPE, TARGET_RESPONSE_TYPE, TargetCancel, TargetInstanceView, TargetRequest,
    TargetResponse,
};
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore, mpsc, watch};
use tokio_tungstenite::tungstenite::Message;

use crate::adapter::{
    AdapterCapabilities, AdapterFactory, AdapterLaunchOptions, AdapterLaunchRequest,
    AdapterPurpose, AdapterRegistry, AgentAdapter, CapabilitiesCache, CleanupContext, CleanupScope,
    NativeModelEntry, project_capabilities, project_model_for_tool, report_cleanup_outcomes,
    with_cleanup_context,
};
use crate::opencode::AdapterError;

const MAX_DIRECTORY_CHARS: usize = 4096;

pub const DAEMON_MAX_CONCURRENT_CHECKS: usize = 4;
pub const DAEMON_MAX_QUEUED_CHECKS: usize = 12;
pub const DAEMON_MAX_IN_FLIGHT_PER_INSTANCE: usize = 4;
pub const DAEMON_MAX_IN_FLIGHT_LIST_INSTANCES: usize = 4;
pub const DAEMON_TARGET_OUTBOUND_CAPACITY: usize = 32;

/// Confirmed per-instance capability matrix populated by live target probing
/// (`check_directory`). Absence in the cache always means fail-closed.
pub type InstanceCapabilities = AdapterCapabilities;

/// Generation-scoped capability cache shared with `ChatService`.
pub type InstanceCapabilitiesCache = CapabilitiesCache;

/// Build a redacted failure response for a probe that exceeded its total deadline.
pub fn query_failed_response(request: &TargetRequest) -> TargetResponse {
    TargetResponse {
        bot_memory_proof: None,
        supports_bot_prompt: false,
        message_type: TARGET_RESPONSE_TYPE.to_owned(),
        request_id: request.request_id.clone(),
        environment_id: request.environment_id.clone(),
        action: request.action.clone(),
        ok: false,
        instances: Vec::new(),
        instance_id: request.instance_id.clone(),
        directory: request.directory.clone(),
        canonical_directory: None,
        models: Vec::new(),
        interactions: Vec::new(),
        supports_interrupt: false,
        supports_delegation: false,
        capabilities: None,
        error: Some("query_failed".to_owned()),
    }
}

struct InstanceAdapterSlot {
    adapter: Option<Arc<dyn AgentAdapter>>,
    closed: bool,
}

struct RuntimeInstance {
    def: InstanceDef,
    slot: tokio::sync::Mutex<InstanceAdapterSlot>,
}

/// Actual instances belonging to this paired environment identity, keyed by
/// the environment and system account from the pairing announcement.
///
/// Connection-scoped: probes and cached probe adapters belong to a single WSS
/// connection and are dropped/stopped on reconnect without disturbing running
/// `ChatService` turns.
pub struct TargetRegistry {
    environment_id: String,
    system_account: String,
    actual_account: Option<String>,
    account_error: Option<&'static str>,
    instances: Vec<RuntimeInstance>,
    instance_indices: HashMap<String, usize>,
    adapter_registry: Arc<AdapterRegistry>,
    capabilities_cache: InstanceCapabilitiesCache,
    connection_generation: AtomicU64,
    cleanup_scope: Arc<CleanupScope>,
    closed: AtomicBool,
}

impl TargetRegistry {
    pub fn new(
        environment_id: impl Into<String>,
        paired_system_account: impl Into<String>,
        definitions: Vec<InstanceDef>,
    ) -> Self {
        let paired_account = paired_system_account.into();
        let (actual_account, account_error) = match current_system_account() {
            Ok(actual) if actual == paired_account => (Some(actual), None),
            Ok(_) => (None, Some("execution_account_mismatch")),
            Err(_) => (None, Some("execution_account_unavailable")),
        };
        let instances: Vec<RuntimeInstance> = definitions
            .into_iter()
            .map(|def| RuntimeInstance {
                def,
                slot: tokio::sync::Mutex::new(InstanceAdapterSlot {
                    adapter: None,
                    closed: false,
                }),
            })
            .collect();
        let mut instance_indices = HashMap::with_capacity(instances.len());
        for (index, item) in instances.iter().enumerate() {
            // Keep the first occurrence to match the previous linear lookup
            // semantics for duplicate definitions.
            instance_indices.entry(item.def.id.clone()).or_insert(index);
        }
        Self {
            environment_id: environment_id.into(),
            system_account: paired_account,
            actual_account,
            account_error,
            instances,
            instance_indices,
            adapter_registry: Arc::new(AdapterRegistry::with_builtin_tools()),
            capabilities_cache: CapabilitiesCache::new(),
            connection_generation: AtomicU64::new(0),
            cleanup_scope: CleanupScope::new(),
            closed: AtomicBool::new(false),
        }
    }

    /// Inject a custom `AdapterRegistry` (for fake adapters in tests or
    /// additional tool factories).
    pub fn with_adapter_registry(mut self, registry: Arc<AdapterRegistry>) -> Self {
        self.adapter_registry = registry;
        self
    }

    /// Share the generation-scoped capabilities cache with `ChatService` so
    /// probes and chat acknowledgements/sync stay consistent and fail closed
    /// across generation switches.
    pub fn with_capabilities_cache(mut self, cache: InstanceCapabilitiesCache) -> Self {
        self.capabilities_cache = cache;
        self
    }

    /// Pin this connection-scoped registry to a specific connection generation
    /// so stale probes can never overwrite a newer connection's capabilities.
    pub fn with_connection_generation(self, generation: u64) -> Self {
        self.connection_generation
            .store(generation, Ordering::Release);
        self
    }

    /// Update the pinned connection generation after handshake completes.
    pub fn set_connection_generation(&mut self, generation: u64) {
        self.set_connection_generation_shared(generation);
    }

    /// Shared-reference variant used by the connection loop before probes run.
    pub fn set_connection_generation_shared(&self, generation: u64) {
        self.connection_generation
            .store(generation, Ordering::Release);
    }

    fn effective_generation(&self) -> u64 {
        let pinned = self.connection_generation.load(Ordering::Acquire);
        if pinned == 0 {
            self.capabilities_cache.current_generation()
        } else {
            pinned
        }
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    pub fn instance_count(&self) -> usize {
        self.instances.len()
    }

    fn instance_index(&self, instance_id: &str) -> Option<usize> {
        self.instance_indices.get(instance_id).copied()
    }

    /// Server-assigned connection generation the active handshake announced.
    /// Capability projections are only emitted when it is known so the Server
    /// can bind them to the exact generation it issued.
    pub fn projection_generation(&self) -> Option<u64> {
        self.capabilities_cache.server_generation()
    }

    pub fn probed_capabilities(&self, instance_id: &str) -> Option<InstanceCapabilities> {
        let generation = self.effective_generation();
        self.capabilities_cache
            .get_instance(generation, instance_id)
    }

    fn record_capabilities(
        &self,
        generation: u64,
        instance_id: &str,
        capabilities: AdapterCapabilities,
    ) {
        self.capabilities_cache
            .set_instance(generation, instance_id, capabilities);
    }

    fn clear_capabilities(&self, generation: u64, instance_id: &str) {
        self.capabilities_cache
            .clear_instance(generation, instance_id);
    }

    /// Redacted local identity diagnostic exposed to the connection loop.
    pub fn account_error(&self) -> Option<&'static str> {
        self.account_error
    }

    /// Connection-owned cleanup scope: only probe work started on this
    /// connection registers here; chat adapters and other connections never
    /// extend this connection's drain.
    pub fn cleanup_scope(&self) -> Arc<CleanupScope> {
        Arc::clone(&self.cleanup_scope)
    }

    /// Stop and drop a cached probe adapter for one instance after a timed-out probe.
    pub async fn clear_adapter_shared(&self, instance_id: &str) {
        let generation = self.effective_generation();
        self.clear_capabilities(generation, instance_id);
        if let Some(index) = self.instance_index(instance_id) {
            let adapter = {
                let mut slot = self.instances[index].slot.lock().await;
                slot.adapter.take()
            };
            if let Some(adapter) = adapter {
                adapter.shutdown().await;
            }
        }
    }

    /// Compatibility `&mut self` wrapper for existing callers.
    pub async fn clear_adapter(&mut self, instance_id: &str) {
        self.clear_adapter_shared(instance_id).await;
    }

    /// Bounded, parallel shutdown of all probe adapters owned by this
    /// connection-scoped registry. Never stops `ChatService`-owned execution
    /// adapters.
    pub async fn shutdown_shared(&self) {
        self.closed.store(true, Ordering::Release);
        let mut adapters = Vec::new();
        for item in &self.instances {
            let mut slot = item.slot.lock().await;
            slot.closed = true;
            if let Some(adapter) = slot.adapter.take() {
                adapters.push(adapter);
            }
        }
        futures_util::future::join_all(adapters.iter().map(|adapter| adapter.shutdown())).await;
        // Drain only cleanup handles owned by this connection's probe tasks;
        // unrelated chat cleanups and cleanups registered later by other
        // owners are never included.
        let outcomes = self.cleanup_scope.wait_all().await;
        report_cleanup_outcomes(&outcomes);
    }

    /// Compatibility `&mut self` wrapper for existing callers.
    pub async fn shutdown(&mut self) {
        self.shutdown_shared().await;
    }

    fn error_response(
        &self,
        request: &TargetRequest,
        error: &'static str,
        instance_id: Option<String>,
        directory: Option<String>,
    ) -> TargetResponse {
        TargetResponse {
            bot_memory_proof: None,
            supports_bot_prompt: false,
            message_type: TARGET_RESPONSE_TYPE.to_owned(),
            request_id: request.request_id.clone(),
            environment_id: request.environment_id.clone(),
            action: request.action.clone(),
            ok: false,
            instances: Vec::new(),
            instance_id,
            directory,
            canonical_directory: None,
            models: Vec::new(),
            interactions: Vec::new(),
            supports_interrupt: false,
            supports_delegation: false,
            capabilities: None,
            error: Some(error.to_owned()),
        }
    }

    fn precheck_request(
        &self,
        request: &TargetRequest,
    ) -> Result<PrecheckedRequest, Box<TargetResponse>> {
        if request.message_type != clowder_protocol::TARGET_REQUEST_TYPE {
            return Err(Box::new(self.error_response(
                request,
                "invalid_request",
                None,
                None,
            )));
        }
        if request.environment_id != self.environment_id {
            return Err(Box::new(self.error_response(
                request,
                "environment_mismatch",
                request.instance_id.clone(),
                request.directory.clone(),
            )));
        }
        if let Some(error) = self.account_error {
            return Err(Box::new(self.error_response(
                request,
                error,
                request.instance_id.clone(),
                request.directory.clone(),
            )));
        }
        let Some(expected_account) = request.expected_system_account.as_deref() else {
            return Err(Box::new(self.error_response(
                request,
                "execution_account_mismatch",
                request.instance_id.clone(),
                request.directory.clone(),
            )));
        };
        let Some(actual_account) = self.actual_account.as_deref() else {
            return Err(Box::new(self.error_response(
                request,
                "execution_account_unavailable",
                request.instance_id.clone(),
                request.directory.clone(),
            )));
        };
        if expected_account != self.system_account || self.system_account != actual_account {
            return Err(Box::new(self.error_response(
                request,
                "execution_account_mismatch",
                request.instance_id.clone(),
                request.directory.clone(),
            )));
        }
        match request.action.as_str() {
            TARGET_ACTION_LIST_INSTANCES => Ok(PrecheckedRequest::List),
            TARGET_ACTION_CHECK_DIRECTORY => {
                let probe_generation = self.effective_generation();
                let Some(instance_id) = request.instance_id.clone() else {
                    return Err(Box::new(self.error_response(
                        request,
                        "invalid_request",
                        None,
                        request.directory.clone(),
                    )));
                };
                let Some(directory_text) = request.directory.clone() else {
                    return Err(Box::new(self.error_response(
                        request,
                        "invalid_request",
                        Some(instance_id),
                        None,
                    )));
                };
                if !valid_directory_text(&directory_text) {
                    return Err(Box::new(self.error_response(
                        request,
                        "invalid_directory",
                        Some(instance_id),
                        Some(directory_text),
                    )));
                }
                let Some(index) = self.instance_index(&instance_id) else {
                    self.clear_capabilities(probe_generation, &instance_id);
                    return Err(Box::new(self.error_response(
                        request,
                        "instance_not_found",
                        Some(instance_id),
                        Some(directory_text),
                    )));
                };
                let actual = self
                    .actual_account
                    .as_deref()
                    .unwrap_or(&self.system_account);
                if let Some(account) = self.instances[index].def.system_account.as_deref()
                    && account != actual
                {
                    self.clear_capabilities(probe_generation, &instance_id);
                    return Err(Box::new(self.error_response(
                        request,
                        "account_mismatch",
                        Some(instance_id),
                        Some(directory_text),
                    )));
                }
                let Some(factory) = self.adapter_registry.get(&self.instances[index].def.tool)
                else {
                    self.clear_capabilities(probe_generation, &instance_id);
                    return Err(Box::new(self.error_response(
                        request,
                        "tool_unavailable",
                        Some(instance_id),
                        Some(directory_text),
                    )));
                };
                Ok(PrecheckedRequest::Check(PrecheckedCheck {
                    index,
                    instance_id,
                    directory_text,
                    factory,
                }))
            }
            _ => Err(Box::new(self.error_response(
                request,
                "invalid_request",
                None,
                None,
            ))),
        }
    }

    pub async fn handle(&mut self, request: TargetRequest) -> TargetResponse {
        self.handle_shared(request).await
    }

    pub async fn handle_shared(&self, request: TargetRequest) -> TargetResponse {
        match self.precheck_request(&request) {
            Ok(PrecheckedRequest::List) => self.list_instances_shared(&request),
            Ok(PrecheckedRequest::Check(check)) => {
                self.check_directory_shared(&request, &check).await
            }
            Err(response) => *response,
        }
    }

    pub fn list_instances_shared(&self, request: &TargetRequest) -> TargetResponse {
        let instances = self
            .instances
            .iter()
            .filter(|item| {
                let actual = self
                    .actual_account
                    .as_deref()
                    .unwrap_or(&self.system_account);
                item.def
                    .system_account
                    .as_deref()
                    .is_none_or(|account| account == actual)
            })
            .map(|item| {
                let factory = self.adapter_registry.get(&item.def.tool);
                let available = factory
                    .as_ref()
                    .is_some_and(|factory| factory.is_available(&item.def));
                let supports_delegation = available
                    && self
                        .probed_capabilities(&item.def.id)
                        .is_some_and(|caps| caps.supports_delegation);
                TargetInstanceView {
                    supports_bot_prompt: available
                        && factory.is_some_and(|factory| factory.supports_bot_prompt(&item.def)),
                    id: item.def.id.clone(),
                    tool: item.def.tool.clone(),
                    tool_label: self.adapter_registry.tool_label(&item.def.tool),
                    system_account: self
                        .actual_account
                        .clone()
                        .unwrap_or_else(|| self.system_account.clone()),
                    status: if available {
                        "available".to_owned()
                    } else {
                        "not_installed".to_owned()
                    },
                    supports_delegation,
                }
            })
            .collect();
        TargetResponse {
            bot_memory_proof: None,
            supports_bot_prompt: false,
            message_type: TARGET_RESPONSE_TYPE.to_owned(),
            request_id: request.request_id.clone(),
            environment_id: self.environment_id.clone(),
            action: request.action.clone(),
            ok: true,
            instances,
            instance_id: None,
            directory: None,
            canonical_directory: None,
            models: Vec::new(),
            interactions: Vec::new(),
            supports_interrupt: false,
            supports_delegation: false,
            capabilities: None,
            error: None,
        }
    }

    fn validate_check_directory(
        &self,
        request: &TargetRequest,
        check: &PrecheckedCheck,
    ) -> Result<(PathBuf, String), Box<TargetResponse>> {
        let def = &self.instances[check.index].def;
        let directory = Path::new(&check.directory_text);
        let canonical = match check.factory.validate_directory(def, directory) {
            Ok(path) => path,
            Err(AdapterError::InvalidDirectory(_)) => {
                return Err(Box::new(self.error_response(
                    request,
                    "invalid_directory",
                    Some(check.instance_id.clone()),
                    Some(check.directory_text.clone()),
                )));
            }
            Err(_) => {
                return Err(Box::new(self.error_response(
                    request,
                    "query_failed",
                    Some(check.instance_id.clone()),
                    Some(check.directory_text.clone()),
                )));
            }
        };
        let Some(canonical_text) = canonical.to_str().map(ToOwned::to_owned) else {
            return Err(Box::new(self.error_response(
                request,
                "invalid_directory",
                Some(check.instance_id.clone()),
                Some(check.directory_text.clone()),
            )));
        };
        Ok((canonical, canonical_text))
    }

    async fn check_directory_shared(
        &self,
        request: &TargetRequest,
        check: &PrecheckedCheck,
    ) -> TargetResponse {
        let (canonical, canonical_text) = match self.validate_check_directory(request, check) {
            Ok(paths) => paths,
            Err(response) => return *response,
        };
        let mut slot = self.instances[check.index].slot.lock().await;
        if slot.closed || self.is_closed() {
            return query_failed_response(request);
        }
        self.run_launch_and_probe(request, check, canonical, canonical_text, &mut slot)
            .await
    }

    async fn run_launch_and_probe(
        &self,
        request: &TargetRequest,
        check: &PrecheckedCheck,
        canonical: PathBuf,
        canonical_text: String,
        slot: &mut InstanceAdapterSlot,
    ) -> TargetResponse {
        let probe_generation = self.effective_generation();
        let instance_id = check.instance_id.clone();
        let directory_text = check.directory_text.clone();
        let def = &self.instances[check.index].def;
        let factory = &check.factory;

        // Recover from a previously launched process that exited unexpectedly.
        if slot
            .adapter
            .as_ref()
            .is_some_and(|adapter| adapter.process_exited())
            && let Some(dead) = slot.adapter.take()
        {
            self.clear_capabilities(probe_generation, &instance_id);
            dead.shutdown().await;
        }

        if slot.adapter.is_none() {
            if !factory.is_available(def) {
                self.clear_capabilities(probe_generation, &instance_id);
                return self.error_response(
                    request,
                    "not_installed",
                    Some(instance_id),
                    Some(directory_text),
                );
            }
            let launch_options = AdapterLaunchOptions::default();
            let launch_request = AdapterLaunchRequest {
                def,
                purpose: AdapterPurpose::Probe,
                model: None,
                session_id: None,
                launch_options: &launch_options,
            };
            match factory.launch(launch_request).await {
                Ok(adapter) => slot.adapter = Some(adapter),
                Err(AdapterError::NotInstalled) => {
                    self.clear_capabilities(probe_generation, &instance_id);
                    return self.error_response(
                        request,
                        "not_installed",
                        Some(instance_id),
                        Some(directory_text),
                    );
                }
                Err(AdapterError::LoginUnavailable(_)) => {
                    self.clear_capabilities(probe_generation, &instance_id);
                    return self.error_response(
                        request,
                        "login_unavailable",
                        Some(instance_id),
                        Some(directory_text),
                    );
                }
                Err(AdapterError::RateLimited) => {
                    self.clear_capabilities(probe_generation, &instance_id);
                    return self.error_response(
                        request,
                        "rate_limited",
                        Some(instance_id),
                        Some(directory_text),
                    );
                }
                Err(_) => {
                    self.clear_capabilities(probe_generation, &instance_id);
                    return self.error_response(
                        request,
                        "tool_unavailable",
                        Some(instance_id),
                        Some(directory_text),
                    );
                }
            }
        }
        let probe_result = match slot.adapter.as_ref() {
            Some(adapter) => adapter.probe_directory(&canonical).await,
            None => {
                self.clear_capabilities(probe_generation, &instance_id);
                return self.error_response(
                    request,
                    "query_failed",
                    Some(instance_id),
                    Some(directory_text),
                );
            }
        };

        let probe = match probe_result {
            Ok(probe) => probe,
            Err(error) => {
                let exited = slot
                    .adapter
                    .as_ref()
                    .is_some_and(|adapter| adapter.process_exited());
                if (exited
                    || matches!(
                        error,
                        AdapterError::Unknown(_)
                            | AdapterError::Protocol(_)
                            | AdapterError::VersionUnsupported { .. }
                    ))
                    && let Some(dead) = slot.adapter.take()
                {
                    dead.shutdown().await;
                }
                let category = match error {
                    AdapterError::InvalidDirectory(_) => "invalid_directory",
                    AdapterError::LoginUnavailable(_) => "login_unavailable",
                    AdapterError::RateLimited => "rate_limited",
                    AdapterError::NotInstalled => "not_installed",
                    AdapterError::McpInjection(error) => error.public_target_error(),
                    _ => "query_failed",
                };
                if category != "invalid_directory" {
                    self.clear_capabilities(probe_generation, &instance_id);
                }
                return self.error_response(
                    request,
                    category,
                    Some(instance_id),
                    Some(directory_text),
                );
            }
        };

        // Stable `(tool, provider_id, model_id, variant)` mapping: OpenCode
        // keeps native ids, Codex/Hermes fold onto their stable provider id.
        // An entry missing provider/model or carrying an empty variant fails
        // closed and is dropped from the catalog.
        let tool = def.tool.clone();
        let models: Vec<_> = probe
            .models
            .iter()
            .filter(|model| model.enabled && model.status != "deprecated")
            .filter_map(|model| {
                project_model_for_tool(
                    &tool,
                    &NativeModelEntry {
                        provider_id: Some(model.provider_id.as_str()),
                        model_id: Some(model.id.as_str()),
                        name: Some(model.name.as_str()),
                        variants: Some(model.variants.clone()),
                        tools: model.tools,
                    },
                )
            })
            .collect();

        let confirmed = probe.capabilities.is_some();
        let (interactions, supports_interrupt, supports_delegation, capabilities) =
            match probe.capabilities {
                Some(caps) => {
                    let sanitized = caps.sanitized();
                    let interactions = sanitized.interactions.clone();
                    let supports_interrupt = sanitized.supports_interrupt;
                    let supports_delegation = sanitized.supports_delegation;
                    let projection = self.projection_generation().map(|generation| {
                        project_capabilities(
                            &tool,
                            &instance_id,
                            generation,
                            &sanitized,
                            CapabilitySource::Probe,
                        )
                    });
                    self.record_capabilities(probe_generation, &instance_id, sanitized);
                    (
                        interactions,
                        supports_interrupt,
                        supports_delegation,
                        projection,
                    )
                }
                None => {
                    self.clear_capabilities(probe_generation, &instance_id);
                    (Vec::new(), false, false, None)
                }
            };

        let bot_memory_proof = match slot.adapter.as_ref() {
            Some(adapter) if !models.is_empty() && confirmed => adapter.bot_memory_proof(def).await,
            _ => None,
        };
        TargetResponse {
            bot_memory_proof,
            supports_bot_prompt: factory.supports_bot_prompt(def),
            message_type: TARGET_RESPONSE_TYPE.to_owned(),
            request_id: request.request_id.clone(),
            environment_id: self.environment_id.clone(),
            action: request.action.clone(),
            ok: true,
            instances: Vec::new(),
            instance_id: Some(instance_id),
            directory: Some(directory_text),
            canonical_directory: Some(canonical_text),
            models,
            interactions,
            supports_interrupt,
            supports_delegation,
            capabilities,
            error: None,
        }
    }
}

struct PrecheckedCheck {
    index: usize,
    instance_id: String,
    directory_text: String,
    factory: Arc<dyn AdapterFactory>,
}

enum PrecheckedRequest {
    List,
    Check(PrecheckedCheck),
}

/// Redacted `concurrency_limit_exceeded` response bound to the rejected request.
pub fn concurrency_limit_response(request: &TargetRequest) -> TargetResponse {
    TargetResponse {
        bot_memory_proof: None,
        supports_bot_prompt: false,
        message_type: TARGET_RESPONSE_TYPE.to_owned(),
        request_id: request.request_id.clone(),
        environment_id: request.environment_id.clone(),
        action: request.action.clone(),
        ok: false,
        instances: Vec::new(),
        instance_id: request.instance_id.clone(),
        directory: request.directory.clone(),
        canonical_directory: None,
        models: Vec::new(),
        interactions: Vec::new(),
        supports_interrupt: false,
        supports_delegation: false,
        capabilities: None,
        error: Some("concurrency_limit_exceeded".to_owned()),
    }
}

/// Validate an inbound `target_cancel` binding without touching the cancel table.
pub fn valid_target_cancel(
    cancel: &TargetCancel,
    environment_id: &str,
    server_generation: Option<u64>,
) -> bool {
    cancel.message_type == TARGET_CANCEL_TYPE
        && !cancel.request_id.is_empty()
        && cancel.environment_id == environment_id
        && match (cancel.connection_generation, server_generation) {
            (Some(cancel_generation), Some(current_generation)) => {
                cancel_generation == current_generation
            }
            _ => true,
        }
}

fn try_send_target_response(outbound: &mpsc::Sender<Message>, response: TargetResponse) {
    let Ok(serialized) = serde_json::to_string(&response) else {
        return;
    };
    match outbound.try_send(Message::Text(serialized.into())) {
        Ok(()) => {}
        Err(mpsc::error::TrySendError::Full(_)) => {
            eprintln!("警告：目标探测出站队列已满，已丢弃一个目标响应。");
        }
        Err(mpsc::error::TrySendError::Closed(_)) => {}
    }
}

async fn send_target_response_with_backpressure(
    outbound: &mpsc::Sender<Message>,
    response: TargetResponse,
    conn_cancel: &mut watch::Receiver<bool>,
    req_cancel: &mut watch::Receiver<bool>,
    deadline: tokio::time::Instant,
) -> bool {
    let Ok(serialized) = serde_json::to_string(&response) else {
        return false;
    };
    let send = outbound.send(Message::Text(serialized.into()));
    tokio::pin!(send);
    tokio::select! {
        biased;
        _ = conn_cancel.changed() => false,
        _ = req_cancel.changed() => false,
        _ = tokio::time::sleep_until(deadline) => false,
        result = &mut send => result.is_ok(),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TargetProbeLimits {
    pub max_concurrent_checks: usize,
    pub max_queued_checks: usize,
    pub max_in_flight_per_instance: usize,
    pub max_in_flight_list_instances: usize,
}

impl Default for TargetProbeLimits {
    fn default() -> Self {
        Self {
            max_concurrent_checks: DAEMON_MAX_CONCURRENT_CHECKS,
            max_queued_checks: DAEMON_MAX_QUEUED_CHECKS,
            max_in_flight_per_instance: DAEMON_MAX_IN_FLIGHT_PER_INSTANCE,
            max_in_flight_list_instances: DAEMON_MAX_IN_FLIGHT_LIST_INSTANCES,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TargetProbeMetricsSnapshot {
    pub active_checks: usize,
    pub active_lists: usize,
    pub running_checks: usize,
    pub active_requests: usize,
    pub rejected_total: usize,
    pub cancelled_before_start_total: usize,
}

/// Direct permit availability snapshot used by leak/no-regression tests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetProbePermitSnapshot {
    pub check_admit_available: usize,
    pub check_exec_available: usize,
    pub list_admit_available: usize,
    pub instance_admit_available: Vec<usize>,
    pub max_probe_tasks: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RequestLane {
    Check,
    List,
}

struct ActiveRequestEntry {
    registration_id: u64,
    cancel: watch::Sender<bool>,
}

struct ActiveRequestGuard {
    coordinator: Arc<TargetProbeCoordinator>,
    request_id: String,
    registration_id: u64,
    lane: RequestLane,
    _check_admit_permit: Option<OwnedSemaphorePermit>,
    _instance_admit_permit: Option<OwnedSemaphorePermit>,
    _list_admit_permit: Option<OwnedSemaphorePermit>,
}

impl Drop for ActiveRequestGuard {
    fn drop(&mut self) {
        {
            let mut active = self
                .coordinator
                .active_requests
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if active
                .get(&self.request_id)
                .is_some_and(|entry| entry.registration_id == self.registration_id)
            {
                active.remove(&self.request_id);
            }
        }
        match self.lane {
            RequestLane::Check => {
                self.coordinator
                    .active_checks
                    .fetch_sub(1, Ordering::AcqRel);
            }
            RequestLane::List => {
                self.coordinator.active_lists.fetch_sub(1, Ordering::AcqRel);
            }
        }
    }
}

struct RunningCheckGuard {
    coordinator: Arc<TargetProbeCoordinator>,
}

impl RunningCheckGuard {
    fn new(coordinator: Arc<TargetProbeCoordinator>) -> Self {
        coordinator.running_checks.fetch_add(1, Ordering::AcqRel);
        Self { coordinator }
    }
}

impl Drop for RunningCheckGuard {
    fn drop(&mut self) {
        self.coordinator
            .running_checks
            .fetch_sub(1, Ordering::AcqRel);
    }
}

struct InstanceQueue {
    order: std::sync::Mutex<VecDeque<u64>>,
    notify: Notify,
}

impl InstanceQueue {
    fn new() -> Self {
        Self {
            order: std::sync::Mutex::new(VecDeque::new()),
            notify: Notify::new(),
        }
    }

    fn lock_order(&self) -> std::sync::MutexGuard<'_, VecDeque<u64>> {
        self.order
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// Removes one admitted request from its per-instance FIFO admission queue.
/// The guard is created synchronously in `dispatch` (so admission order is
/// fixed there) and dropped on completion, cancellation, timeout or task
/// abort; dropping the head wakes the next admitted same-instance request.
struct InstanceTurnGuard {
    coordinator: Arc<TargetProbeCoordinator>,
    instance_index: usize,
    registration_id: u64,
}

impl Drop for InstanceTurnGuard {
    fn drop(&mut self) {
        self.coordinator
            .leave_instance_queue(self.instance_index, self.registration_id);
    }
}

/// Connection-scoped admission and execution coordinator for target probes.
///
/// `check_directory` has a bounded admission queue (execution + waiting) and a
/// separate execution semaphore, with a per-instance admission cap so one
/// slow/blocked instance cannot exhaust the queue. Admission also records a
/// bounded per-instance FIFO order synchronously before any task is spawned,
/// so later requests cannot acquire the instance slot ahead of earlier ones.
/// `list_instances` runs on an independent fast lane and never touches
/// instance locks, FIFO queues or execution permits.
pub struct TargetProbeCoordinator {
    limits: TargetProbeLimits,
    check_admit_semaphore: Arc<Semaphore>,
    check_exec_semaphore: Arc<Semaphore>,
    list_admit_semaphore: Arc<Semaphore>,
    instance_admit_semaphores: Vec<Arc<Semaphore>>,
    instance_queues: Vec<InstanceQueue>,
    active_requests: std::sync::Mutex<std::collections::HashMap<String, ActiveRequestEntry>>,
    next_registration: AtomicU64,
    active_checks: AtomicUsize,
    active_lists: AtomicUsize,
    running_checks: AtomicUsize,
    rejected_total: AtomicUsize,
    cancelled_before_start_total: AtomicUsize,
    closed: AtomicBool,
}

impl TargetProbeCoordinator {
    pub fn new(instance_count: usize) -> Self {
        Self::with_limits(instance_count, TargetProbeLimits::default())
    }

    pub fn with_limits(instance_count: usize, limits: TargetProbeLimits) -> Self {
        let admit = limits.max_concurrent_checks + limits.max_queued_checks;
        Self {
            limits,
            check_admit_semaphore: Arc::new(Semaphore::new(admit)),
            check_exec_semaphore: Arc::new(Semaphore::new(limits.max_concurrent_checks)),
            list_admit_semaphore: Arc::new(Semaphore::new(limits.max_in_flight_list_instances)),
            instance_admit_semaphores: (0..instance_count)
                .map(|_| Arc::new(Semaphore::new(limits.max_in_flight_per_instance)))
                .collect(),
            instance_queues: (0..instance_count).map(|_| InstanceQueue::new()).collect(),
            active_requests: std::sync::Mutex::new(std::collections::HashMap::new()),
            next_registration: AtomicU64::new(1),
            active_checks: AtomicUsize::new(0),
            active_lists: AtomicUsize::new(0),
            running_checks: AtomicUsize::new(0),
            rejected_total: AtomicUsize::new(0),
            cancelled_before_start_total: AtomicUsize::new(0),
            closed: AtomicBool::new(false),
        }
    }

    pub fn limits(&self) -> TargetProbeLimits {
        self.limits
    }

    pub fn metrics(&self) -> TargetProbeMetricsSnapshot {
        let active_requests = self
            .active_requests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len();
        TargetProbeMetricsSnapshot {
            active_checks: self.active_checks.load(Ordering::Acquire),
            active_lists: self.active_lists.load(Ordering::Acquire),
            running_checks: self.running_checks.load(Ordering::Acquire),
            active_requests,
            rejected_total: self.rejected_total.load(Ordering::Acquire),
            cancelled_before_start_total: self.cancelled_before_start_total.load(Ordering::Acquire),
        }
    }

    /// Hard cap for connection-owned probe tasks, including completed tasks
    /// that have not yet been joined out of the `JoinSet`.
    pub fn max_probe_tasks(&self) -> usize {
        self.limits.max_concurrent_checks
            + self.limits.max_queued_checks
            + self.limits.max_in_flight_list_instances
    }

    /// Directly inspect every admission/execution semaphore's available
    /// permits for leak-free regression tests.
    pub fn available_permits(&self) -> TargetProbePermitSnapshot {
        TargetProbePermitSnapshot {
            check_admit_available: self.check_admit_semaphore.available_permits(),
            check_exec_available: self.check_exec_semaphore.available_permits(),
            list_admit_available: self.list_admit_semaphore.available_permits(),
            instance_admit_available: self
                .instance_admit_semaphores
                .iter()
                .map(|semaphore| semaphore.available_permits())
                .collect(),
            max_probe_tasks: self.max_probe_tasks(),
        }
    }

    fn enqueue_instance_turn(&self, instance_index: usize, registration_id: u64) {
        let queue = &self.instance_queues[instance_index];
        let mut order = queue.lock_order();
        order.push_back(registration_id);
        drop(order);
        queue.notify.notify_waiters();
    }

    fn leave_instance_queue(&self, instance_index: usize, registration_id: u64) {
        let queue = &self.instance_queues[instance_index];
        let removed = {
            let mut order = queue.lock_order();
            if let Some(position) = order.iter().position(|id| *id == registration_id) {
                order.remove(position);
                true
            } else {
                false
            }
        };
        if removed {
            queue.notify.notify_waiters();
        }
    }

    /// Cancel one in-flight or queued target request. Unknown ids are a no-op.
    pub fn cancel_request(&self, request_id: &str) -> bool {
        let active = self
            .active_requests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(entry) = active.get(request_id) {
            let _ = entry.cancel.send(true);
            true
        } else {
            false
        }
    }

    /// Stop admitting new work and signal cancellation to every active request.
    pub fn close(&self) {
        self.closed.store(true, Ordering::Release);
        let active = self
            .active_requests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for entry in active.values() {
            let _ = entry.cancel.send(true);
        }
        drop(active);
        for queue in &self.instance_queues {
            queue.notify.notify_waiters();
        }
    }

    fn reject_capacity(&self, outbound: &mpsc::Sender<Message>, request: &TargetRequest) {
        self.rejected_total.fetch_add(1, Ordering::AcqRel);
        try_send_target_response(outbound, concurrency_limit_response(request));
    }

    /// Perform the O(1) precheck, non-blocking admission, and spawn the bounded
    /// task into the connection-owned `JoinSet`.
    pub fn dispatch(
        self: &Arc<Self>,
        registry: Arc<TargetRegistry>,
        request: TargetRequest,
        outbound: mpsc::Sender<Message>,
        conn_cancel: watch::Receiver<bool>,
        deadline: tokio::time::Instant,
        probe_tasks: &mut tokio::task::JoinSet<()>,
    ) -> bool {
        if self.closed.load(Ordering::Acquire) {
            try_send_target_response(&outbound, query_failed_response(&request));
            return false;
        }
        // Reclaim completed tasks before admission so completed-but-unjoined
        // entries cannot push `JoinSet::len()` past the hard task bound.
        while probe_tasks.try_join_next().is_some() {}
        let precheck = match registry.precheck_request(&request) {
            Ok(precheck) => precheck,
            Err(response) => {
                try_send_target_response(&outbound, *response);
                return false;
            }
        };
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let registration_id = self.next_registration.fetch_add(1, Ordering::Relaxed);
        let mut check_admit_permit: Option<OwnedSemaphorePermit> = None;
        let mut instance_admit_permit: Option<OwnedSemaphorePermit> = None;
        let mut list_admit_permit: Option<OwnedSemaphorePermit> = None;
        let lane;
        {
            // Hold the active-ID table lock across duplicate detection,
            // capacity checks, and registration so concurrent admissions can
            // never overwrite an existing request id or race its cancellation
            // handle. Duplicate detection always runs before capacity refusal.
            let mut active = self
                .active_requests
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if active.contains_key(&request.request_id) {
                drop(active);
                let response = registry.error_response(
                    &request,
                    "invalid_request",
                    request.instance_id.clone(),
                    request.directory.clone(),
                );
                try_send_target_response(&outbound, response);
                return false;
            }
            if probe_tasks.len() >= self.max_probe_tasks() {
                drop(active);
                self.reject_capacity(&outbound, &request);
                return false;
            }
            match &precheck {
                PrecheckedRequest::List => {
                    match Arc::clone(&self.list_admit_semaphore).try_acquire_owned() {
                        Ok(permit) => list_admit_permit = Some(permit),
                        Err(_) => {
                            drop(active);
                            self.reject_capacity(&outbound, &request);
                            return false;
                        }
                    }
                    lane = RequestLane::List;
                }
                PrecheckedRequest::Check(check) => {
                    match Arc::clone(&self.check_admit_semaphore).try_acquire_owned() {
                        Ok(permit) => check_admit_permit = Some(permit),
                        Err(_) => {
                            drop(active);
                            self.reject_capacity(&outbound, &request);
                            return false;
                        }
                    }
                    match Arc::clone(&self.instance_admit_semaphores[check.index])
                        .try_acquire_owned()
                    {
                        Ok(permit) => instance_admit_permit = Some(permit),
                        Err(_) => {
                            drop(check_admit_permit.take());
                            drop(active);
                            self.reject_capacity(&outbound, &request);
                            return false;
                        }
                    }
                    lane = RequestLane::Check;
                }
            }
            active.insert(
                request.request_id.clone(),
                ActiveRequestEntry {
                    registration_id,
                    cancel: cancel_tx,
                },
            );
            if let PrecheckedRequest::Check(check) = &precheck {
                self.enqueue_instance_turn(check.index, registration_id);
            }
        }
        match lane {
            RequestLane::Check => {
                self.active_checks.fetch_add(1, Ordering::AcqRel);
            }
            RequestLane::List => {
                self.active_lists.fetch_add(1, Ordering::AcqRel);
            }
        }
        let guard = ActiveRequestGuard {
            coordinator: Arc::clone(self),
            request_id: request.request_id.clone(),
            registration_id,
            lane,
            _check_admit_permit: check_admit_permit,
            _instance_admit_permit: instance_admit_permit,
            _list_admit_permit: list_admit_permit,
        };
        match precheck {
            PrecheckedRequest::List => {
                probe_tasks.spawn(run_list_task(
                    Arc::clone(&registry),
                    request,
                    outbound,
                    conn_cancel,
                    cancel_rx,
                    deadline,
                    guard,
                ));
            }
            PrecheckedRequest::Check(check) => {
                let turn_guard = InstanceTurnGuard {
                    coordinator: Arc::clone(self),
                    instance_index: check.index,
                    registration_id,
                };
                probe_tasks.spawn(run_check_task(CheckTask {
                    coordinator: Arc::clone(self),
                    registry,
                    request,
                    check,
                    outbound,
                    conn_cancel,
                    req_cancel: cancel_rx,
                    deadline,
                    guard,
                    turn_guard,
                }));
            }
        }
        true
    }
}

async fn run_list_task(
    registry: Arc<TargetRegistry>,
    request: TargetRequest,
    outbound: mpsc::Sender<Message>,
    mut conn_cancel: watch::Receiver<bool>,
    mut req_cancel: watch::Receiver<bool>,
    deadline: tokio::time::Instant,
    _guard: ActiveRequestGuard,
) {
    if *conn_cancel.borrow() || *req_cancel.borrow() || registry.is_closed() {
        return;
    }
    let response = registry.list_instances_shared(&request);
    let _ = send_target_response_with_backpressure(
        &outbound,
        response,
        &mut conn_cancel,
        &mut req_cancel,
        deadline,
    )
    .await;
}

enum RunOutcome {
    ConnCancel,
    ReqCancel,
    Deadline,
    Completed(Box<TargetResponse>),
}

struct CheckTask {
    coordinator: Arc<TargetProbeCoordinator>,
    registry: Arc<TargetRegistry>,
    request: TargetRequest,
    check: PrecheckedCheck,
    outbound: mpsc::Sender<Message>,
    conn_cancel: watch::Receiver<bool>,
    req_cancel: watch::Receiver<bool>,
    deadline: tokio::time::Instant,
    guard: ActiveRequestGuard,
    turn_guard: InstanceTurnGuard,
}

enum InstanceTurnOutcome {
    Turn,
    ConnCancel,
    ReqCancel,
    Cancelled,
    Deadline,
}

async fn wait_for_instance_turn(
    queue: &InstanceQueue,
    registration_id: u64,
    conn_cancel: &mut watch::Receiver<bool>,
    req_cancel: &mut watch::Receiver<bool>,
    deadline: tokio::time::Instant,
) -> InstanceTurnOutcome {
    loop {
        let notified = queue.notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        {
            let order = queue.lock_order();
            if order.front() == Some(&registration_id) {
                return InstanceTurnOutcome::Turn;
            }
            if !order.contains(&registration_id) {
                return InstanceTurnOutcome::Cancelled;
            }
        }
        tokio::select! {
            biased;
            _ = conn_cancel.changed() => return InstanceTurnOutcome::ConnCancel,
            _ = req_cancel.changed() => return InstanceTurnOutcome::ReqCancel,
            _ = tokio::time::sleep_until(deadline) => return InstanceTurnOutcome::Deadline,
            _ = &mut notified => {}
        }
    }
}

async fn run_check_task(task: CheckTask) {
    let CheckTask {
        coordinator,
        registry,
        request,
        check,
        outbound,
        mut conn_cancel,
        mut req_cancel,
        deadline,
        guard: _guard,
        turn_guard,
    } = task;
    // Step 1: validate the directory without touching the instance slot lock.
    let (canonical, canonical_text) = match registry.validate_check_directory(&request, &check) {
        Ok(paths) => paths,
        Err(response) => {
            drop(turn_guard);
            let _ = send_target_response_with_backpressure(
                &outbound,
                *response,
                &mut conn_cancel,
                &mut req_cancel,
                deadline,
            )
            .await;
            return;
        }
    };

    // Step 2: wait for this admitted request to become the head of the
    // per-instance FIFO queue (synchronously established at dispatch time).
    if *conn_cancel.borrow() || *req_cancel.borrow() || registry.is_closed() {
        coordinator
            .cancelled_before_start_total
            .fetch_add(1, Ordering::AcqRel);
        return;
    }
    match wait_for_instance_turn(
        &coordinator.instance_queues[check.index],
        turn_guard.registration_id,
        &mut conn_cancel,
        &mut req_cancel,
        deadline,
    )
    .await
    {
        InstanceTurnOutcome::Turn => {}
        InstanceTurnOutcome::ConnCancel
        | InstanceTurnOutcome::ReqCancel
        | InstanceTurnOutcome::Cancelled => {
            coordinator
                .cancelled_before_start_total
                .fetch_add(1, Ordering::AcqRel);
            return;
        }
        InstanceTurnOutcome::Deadline => {
            try_send_target_response(&outbound, query_failed_response(&request));
            return;
        }
    }
    let mut slot = tokio::select! {
        biased;
        _ = conn_cancel.changed() => {
            coordinator
                .cancelled_before_start_total
                .fetch_add(1, Ordering::AcqRel);
            return;
        }
        _ = req_cancel.changed() => {
            coordinator
                .cancelled_before_start_total
                .fetch_add(1, Ordering::AcqRel);
            return;
        }
        _ = tokio::time::sleep_until(deadline) => {
            try_send_target_response(&outbound, query_failed_response(&request));
            return;
        }
        guard = registry.instances[check.index].slot.lock() => guard,
    };

    // Step 3: wait for the shared execution permit while holding only this
    // instance's slot (lock order instance.slot -> check_exec_semaphore).
    if *conn_cancel.borrow() || *req_cancel.borrow() || slot.closed || registry.is_closed() {
        coordinator
            .cancelled_before_start_total
            .fetch_add(1, Ordering::AcqRel);
        return;
    }
    let exec_permit = tokio::select! {
        biased;
        _ = conn_cancel.changed() => {
            coordinator
                .cancelled_before_start_total
                .fetch_add(1, Ordering::AcqRel);
            return;
        }
        _ = req_cancel.changed() => {
            coordinator
                .cancelled_before_start_total
                .fetch_add(1, Ordering::AcqRel);
            return;
        }
        _ = tokio::time::sleep_until(deadline) => {
            drop(slot);
            try_send_target_response(&outbound, query_failed_response(&request));
            return;
        }
        permit = Arc::clone(&coordinator.check_exec_semaphore).acquire_owned() => match permit {
            Ok(permit) => permit,
            Err(_) => {
                drop(slot);
                try_send_target_response(&outbound, query_failed_response(&request));
                return;
            }
        },
    };

    if *conn_cancel.borrow() || *req_cancel.borrow() || slot.closed || registry.is_closed() {
        drop(exec_permit);
        drop(slot);
        coordinator
            .cancelled_before_start_total
            .fetch_add(1, Ordering::AcqRel);
        return;
    }

    let running_guard = RunningCheckGuard::new(Arc::clone(&coordinator));
    let request_cleanup = CleanupScope::new();
    let cleanup_context = CleanupContext {
        request: Arc::clone(&request_cleanup),
        connection: registry.cleanup_scope(),
    };
    let outcome = {
        let run = with_cleanup_context(
            cleanup_context.clone(),
            registry.run_launch_and_probe(&request, &check, canonical, canonical_text, &mut slot),
        );
        tokio::pin!(run);
        tokio::select! {
            biased;
            _ = conn_cancel.changed() => RunOutcome::ConnCancel,
            _ = req_cancel.changed() => RunOutcome::ReqCancel,
            _ = tokio::time::sleep_until(deadline) => RunOutcome::Deadline,
            response = &mut run => RunOutcome::Completed(Box::new(response)),
        }
    };
    drop(running_guard);

    match outcome {
        RunOutcome::Completed(response) => {
            // A normal completion can still have spawned background cleanup
            // (for example a Hermes launch early-exit/cancel guard). The
            // request owns those handles and must converge them before its
            // execution permit/instance slot are returned.
            let outcomes = request_cleanup.wait_all().await;
            report_cleanup_outcomes(&outcomes);
            drop(exec_permit);
            drop(slot);
            drop(turn_guard);
            let _ = send_target_response_with_backpressure(
                &outbound,
                *response,
                &mut conn_cancel,
                &mut req_cancel,
                deadline,
            )
            .await;
        }
        RunOutcome::Deadline => {
            let generation = registry.effective_generation();
            registry.clear_capabilities(generation, &check.instance_id);
            if let Some(adapter) = slot.adapter.take() {
                with_cleanup_context(cleanup_context.clone(), async {
                    adapter.shutdown().await;
                })
                .await;
            }
            // Keep the execution permit until this request's cancelled launch
            // cleanup converges; unrelated cleanups never extend the wait.
            let outcomes = request_cleanup.wait_all().await;
            report_cleanup_outcomes(&outcomes);
            drop(slot);
            drop(exec_permit);
            drop(turn_guard);
            if !*conn_cancel.borrow() && !*req_cancel.borrow() {
                try_send_target_response(&outbound, query_failed_response(&request));
            }
        }
        RunOutcome::ReqCancel => {
            let generation = registry.effective_generation();
            let adapter_dead_or_absent = slot
                .adapter
                .as_ref()
                .is_none_or(|adapter| adapter.process_exited());
            if adapter_dead_or_absent {
                registry.clear_capabilities(generation, &check.instance_id);
                if let Some(adapter) = slot.adapter.take() {
                    with_cleanup_context(cleanup_context.clone(), async {
                        adapter.shutdown().await;
                    })
                    .await;
                }
            }
            let outcomes = request_cleanup.wait_all().await;
            report_cleanup_outcomes(&outcomes);
            drop(slot);
            drop(exec_permit);
            drop(turn_guard);
        }
        RunOutcome::ConnCancel => {
            let outcomes = request_cleanup.wait_all().await;
            report_cleanup_outcomes(&outcomes);
            drop(slot);
            drop(exec_permit);
            drop(turn_guard);
        }
    }
}

fn valid_directory_text(value: &str) -> bool {
    !value.trim().is_empty()
        && value.chars().count() <= MAX_DIRECTORY_CHARS
        && !value.chars().any(char::is_control)
}
