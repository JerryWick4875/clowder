//! Daemon-side target selection: actual configured Agent instances for this
//! paired environment and live directory/model capability probing through the
//! OpenCode adapter. No chat, file listing or execution happens here.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use clowder_protocol::{
    TARGET_ACTION_CHECK_DIRECTORY, TARGET_ACTION_LIST_INSTANCES, TARGET_RESPONSE_TYPE,
    TargetInstanceView, TargetModelView, TargetRequest, TargetResponse, is_valid_instance_id,
};
use serde::Deserialize;

use crate::opencode::{AdapterError, InstanceConfig, ModelSelection, OpenCodeAdapter};

const MAX_DIRECTORY_CHARS: usize = 4096;
const TOOL_OPENCODE: &str = "opencode";
const TOOL_LABEL_OPENCODE: &str = "OpenCode";

/// Resolve the operating-system account name for the current effective UID
/// through `getpwuid_r`. Errors are intentionally generic and contain no raw
/// account or system data.
#[cfg(unix)]
pub fn current_system_account() -> Result<String, String> {
    use std::ffi::CStr;
    unsafe {
        let uid = libc::geteuid();
        let mut size = libc::sysconf(libc::_SC_GETPW_R_SIZE_MAX);
        if size < 16_384 {
            size = 16_384;
        }
        let mut buffer = vec![0u8; size as usize];
        let mut passwd: libc::passwd = std::mem::zeroed();
        let mut result: *mut libc::passwd = std::ptr::null_mut();
        let rc = libc::getpwuid_r(
            uid,
            &mut passwd,
            buffer.as_mut_ptr() as *mut libc::c_char,
            buffer.len(),
            &mut result,
        );
        if rc != 0 || result.is_null() || passwd.pw_name.is_null() {
            return Err("无法确认当前有效系统账号，已拒绝目标探测。".to_owned());
        }
        let name = CStr::from_ptr(passwd.pw_name)
            .to_str()
            .map_err(|_| "无法确认当前有效系统账号，已拒绝目标探测。".to_owned())?;
        if name.is_empty() {
            return Err("无法确认当前有效系统账号，已拒绝目标探测。".to_owned());
        }
        Ok(name.to_owned())
    }
}

#[cfg(not(unix))]
pub fn current_system_account() -> Result<String, String> {
    Err("当前平台无法确认有效系统账号，已拒绝目标探测。".to_owned())
}

/// Build a redacted failure response for a probe that exceeded its total deadline.
pub fn query_failed_response(request: &TargetRequest) -> TargetResponse {
    TargetResponse {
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
        error: Some("query_failed".to_owned()),
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InstancesFile {
    pub instances: Vec<InstanceDef>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InstanceDef {
    pub id: String,
    #[serde(default = "default_tool")]
    pub tool: String,
    pub binary: PathBuf,
    pub root: PathBuf,
    #[serde(default)]
    pub allowed_directories: Vec<PathBuf>,
    #[serde(default)]
    pub allowed_git_metadata_roots: Vec<PathBuf>,
    #[serde(default)]
    pub system_account: Option<String>,
}

fn default_tool() -> String {
    TOOL_OPENCODE.to_owned()
}

/// Load and validate the explicit instance catalog. Unknown tools or malformed
/// identifiers are rejected instead of being scheduled by guesswork.
pub fn load_instances(path: &Path) -> Result<Vec<InstanceDef>, String> {
    let bytes = std::fs::read(path)
        .map_err(|_| "无法读取 Agent 实例配置，请检查 --instances 路径。".to_owned())?;
    let file: InstancesFile = serde_json::from_slice(&bytes)
        .map_err(|_| "Agent 实例配置格式无效，无法启动连接。".to_owned())?;
    let mut seen = HashSet::new();
    for def in &file.instances {
        if !is_valid_instance_id(&def.id) {
            return Err("Agent 实例标识无效。请使用 1-64 个字母、数字、点、横线或下划线，且不能是 . 或 ..。".into());
        }
        if !seen.insert(def.id.as_str()) {
            return Err("Agent 实例标识重复，拒绝启动。".into());
        }
        if def.tool != TOOL_OPENCODE {
            return Err("Agent 实例配置了当前 Daemon 不支持的工具。".into());
        }
        if !def.binary.is_absolute() {
            return Err("Agent 实例可执行文件必须是绝对路径。".into());
        }
        if !def.root.is_absolute() {
            return Err("Agent 实例根目录必须是绝对路径。".into());
        }
        for dir in &def.allowed_directories {
            if !dir.is_absolute() {
                return Err("Agent 实例允许目录必须是绝对路径。".into());
            }
        }
        for dir in &def.allowed_git_metadata_roots {
            if !dir.is_absolute() {
                return Err("Agent 实例允许的 Git 元数据根目录必须是绝对路径。".into());
            }
        }
    }
    Ok(file.instances)
}

/// Confirmed per-instance interaction and interrupt capabilities populated by
/// live target probing (`check_directory`). Absence in the cache always means
/// fail-closed (no interactions, no interrupt support).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InstanceCapabilities {
    pub interactions: Vec<String>,
    pub supports_interrupt: bool,
}

pub type InstanceCapabilitiesCache = Arc<Mutex<HashMap<String, InstanceCapabilities>>>;

struct RuntimeInstance {
    def: InstanceDef,
    adapter: Option<OpenCodeAdapter>,
}

/// Actual instances belonging to this paired environment identity, keyed by
/// the environment and system account from the pairing announcement.
pub struct TargetRegistry {
    environment_id: String,
    system_account: String,
    actual_account: Option<String>,
    account_error: Option<&'static str>,
    instances: Vec<RuntimeInstance>,
    capabilities_cache: InstanceCapabilitiesCache,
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
        Self {
            environment_id: environment_id.into(),
            system_account: paired_account,
            actual_account,
            account_error,
            instances: definitions
                .into_iter()
                .map(|def| RuntimeInstance { def, adapter: None })
                .collect(),
            capabilities_cache: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Share the probed instance capabilities cache with `ChatService` so
    /// reconnect sync reports real probed capabilities and fails closed when
    /// unconfirmed.
    pub fn with_capabilities_cache(mut self, cache: InstanceCapabilitiesCache) -> Self {
        self.capabilities_cache = cache;
        self
    }

    pub fn probed_capabilities(&self, instance_id: &str) -> Option<InstanceCapabilities> {
        self.capabilities_cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(instance_id)
            .cloned()
    }

    fn record_capabilities(
        &self,
        instance_id: &str,
        interactions: &[String],
        supports_interrupt: bool,
    ) {
        let mut cache = self
            .capabilities_cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        cache.insert(
            instance_id.to_owned(),
            InstanceCapabilities {
                interactions: interactions.to_vec(),
                supports_interrupt,
            },
        );
    }

    fn clear_capabilities(&self, instance_id: &str) {
        let mut cache = self
            .capabilities_cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        cache.remove(instance_id);
    }

    /// Redacted local identity diagnostic exposed to the connection loop.
    pub fn account_error(&self) -> Option<&'static str> {
        self.account_error
    }

    /// Stop and drop a cached adapter for one instance after a timed-out probe.
    pub async fn clear_adapter(&mut self, instance_id: &str) {
        self.clear_capabilities(instance_id);
        if let Some(index) = self
            .instances
            .iter()
            .position(|item| item.def.id == instance_id)
            && let Some(mut adapter) = self.instances[index].adapter.take()
        {
            adapter.stop().await;
        }
    }

    fn error_response(
        &self,
        request: &TargetRequest,
        error: &'static str,
        instance_id: Option<String>,
        directory: Option<String>,
    ) -> TargetResponse {
        TargetResponse {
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
            error: Some(error.to_owned()),
        }
    }

    pub async fn handle(&mut self, request: TargetRequest) -> TargetResponse {
        if request.message_type != clowder_protocol::TARGET_REQUEST_TYPE {
            return self.error_response(&request, "invalid_request", None, None);
        }
        if request.environment_id != self.environment_id {
            return self.error_response(
                &request,
                "environment_mismatch",
                request.instance_id.clone(),
                request.directory.clone(),
            );
        }
        if let Some(error) = self.account_error {
            return self.error_response(
                &request,
                error,
                request.instance_id.clone(),
                request.directory.clone(),
            );
        }
        let Some(expected_account) = request.expected_system_account.as_deref() else {
            return self.error_response(
                &request,
                "execution_account_mismatch",
                request.instance_id.clone(),
                request.directory.clone(),
            );
        };
        let Some(actual_account) = self.actual_account.as_deref() else {
            return self.error_response(
                &request,
                "execution_account_unavailable",
                request.instance_id.clone(),
                request.directory.clone(),
            );
        };
        if expected_account != self.system_account || self.system_account != actual_account {
            return self.error_response(
                &request,
                "execution_account_mismatch",
                request.instance_id.clone(),
                request.directory.clone(),
            );
        }
        match request.action.as_str() {
            TARGET_ACTION_LIST_INSTANCES => self.list_instances(&request),
            TARGET_ACTION_CHECK_DIRECTORY => self.check_directory(&request).await,
            _ => self.error_response(&request, "invalid_request", None, None),
        }
    }

    fn list_instances(&self, request: &TargetRequest) -> TargetResponse {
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
            .map(|item| TargetInstanceView {
                id: item.def.id.clone(),
                tool: item.def.tool.clone(),
                tool_label: if item.def.tool == TOOL_OPENCODE {
                    TOOL_LABEL_OPENCODE.to_owned()
                } else {
                    item.def.tool.clone()
                },
                system_account: self
                    .actual_account
                    .clone()
                    .unwrap_or_else(|| self.system_account.clone()),
                status: if executable_present(&item.def.binary) {
                    "available".to_owned()
                } else {
                    "not_installed".to_owned()
                },
            })
            .collect();
        TargetResponse {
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
            error: None,
        }
    }

    async fn check_directory(&mut self, request: &TargetRequest) -> TargetResponse {
        let Some(instance_id) = request.instance_id.clone() else {
            return self.error_response(
                request,
                "invalid_request",
                None,
                request.directory.clone(),
            );
        };
        let Some(directory_text) = request.directory.clone() else {
            return self.error_response(request, "invalid_request", Some(instance_id), None);
        };
        if !valid_directory_text(&directory_text) {
            return self.error_response(
                request,
                "invalid_directory",
                Some(instance_id),
                Some(directory_text),
            );
        }
        let Some(index) = self
            .instances
            .iter()
            .position(|item| item.def.id == instance_id)
        else {
            self.clear_capabilities(&instance_id);
            return self.error_response(
                request,
                "instance_not_found",
                Some(instance_id),
                Some(directory_text),
            );
        };
        if let Some(account) = self.instances[index].def.system_account.as_deref()
            && account
                != self
                    .actual_account
                    .as_deref()
                    .unwrap_or(&self.system_account)
        {
            self.clear_capabilities(&instance_id);
            return self.error_response(
                request,
                "account_mismatch",
                Some(instance_id),
                Some(directory_text),
            );
        }

        let directory = Path::new(&directory_text);
        let cfg = self.instance_config(&self.instances[index].def, &instance_id);
        // Validate directory against this exact instance's allowed roots before
        // starting or reusing any tool process.
        let canonical = match OpenCodeAdapter::new(cfg.clone()).validate_directory(directory) {
            Ok(path) => path,
            Err(AdapterError::InvalidDirectory(_)) => {
                return self.error_response(
                    request,
                    "invalid_directory",
                    Some(instance_id),
                    Some(directory_text),
                );
            }
            Err(_) => {
                return self.error_response(
                    request,
                    "query_failed",
                    Some(instance_id),
                    Some(directory_text),
                );
            }
        };

        // Reject non-UTF-8 canonical paths losslessly before starting or querying tools.
        let Some(canonical_text) = canonical.to_str().map(ToOwned::to_owned) else {
            return self.error_response(
                request,
                "invalid_directory",
                Some(instance_id),
                Some(directory_text),
            );
        };

        // Recover from a previously launched process that exited unexpectedly.
        if self.instances[index]
            .adapter
            .as_mut()
            .is_some_and(|adapter| adapter.process_exited())
            && let Some(mut dead) = self.instances[index].adapter.take()
        {
            self.clear_capabilities(&instance_id);
            dead.stop().await;
        }

        if self.instances[index].adapter.is_none() {
            if !executable_present(&self.instances[index].def.binary) {
                self.clear_capabilities(&instance_id);
                return self.error_response(
                    request,
                    "not_installed",
                    Some(instance_id),
                    Some(directory_text),
                );
            }
            match OpenCodeAdapter::new(cfg).launch().await {
                Ok(adapter) => self.instances[index].adapter = Some(adapter),
                Err(AdapterError::NotInstalled) => {
                    self.clear_capabilities(&instance_id);
                    return self.error_response(
                        request,
                        "not_installed",
                        Some(instance_id),
                        Some(directory_text),
                    );
                }
                Err(AdapterError::LoginUnavailable(_)) => {
                    self.clear_capabilities(&instance_id);
                    return self.error_response(
                        request,
                        "login_unavailable",
                        Some(instance_id),
                        Some(directory_text),
                    );
                }
                Err(AdapterError::RateLimited) => {
                    self.clear_capabilities(&instance_id);
                    return self.error_response(
                        request,
                        "rate_limited",
                        Some(instance_id),
                        Some(directory_text),
                    );
                }
                Err(_) => {
                    self.clear_capabilities(&instance_id);
                    return self.error_response(
                        request,
                        "tool_unavailable",
                        Some(instance_id),
                        Some(directory_text),
                    );
                }
            }
        }
        let probe_result = match self.instances[index].adapter.as_mut() {
            Some(adapter) => adapter.probe_directory(&canonical).await,
            None => {
                self.clear_capabilities(&instance_id);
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
                let exited = self.instances[index]
                    .adapter
                    .as_mut()
                    .is_some_and(|adapter| adapter.process_exited());
                if (exited
                    || matches!(
                        error,
                        AdapterError::Unknown(_)
                            | AdapterError::Protocol(_)
                            | AdapterError::VersionUnsupported { .. }
                    ))
                    && let Some(mut dead) = self.instances[index].adapter.take()
                {
                    dead.stop().await;
                }
                let category = match error {
                    AdapterError::InvalidDirectory(_) => "invalid_directory",
                    AdapterError::LoginUnavailable(_) => "login_unavailable",
                    AdapterError::RateLimited => "rate_limited",
                    AdapterError::NotInstalled => "not_installed",
                    _ => "query_failed",
                };
                if category != "invalid_directory" {
                    self.clear_capabilities(&instance_id);
                }
                return self.error_response(
                    request,
                    category,
                    Some(instance_id),
                    Some(directory_text),
                );
            }
        };

        let models = probe
            .models
            .into_iter()
            .filter(|model| model.enabled && model.status != "deprecated")
            .map(|model| TargetModelView {
                provider_id: model.provider_id,
                id: model.id,
                name: model.name,
                variants: model.variants,
                tools: model.tools,
            })
            .collect();

        let (interactions, supports_interrupt) = match probe.capabilities {
            Some(caps) => {
                self.record_capabilities(&instance_id, &caps.interactions, caps.supports_interrupt);
                (caps.interactions, caps.supports_interrupt)
            }
            None => {
                self.clear_capabilities(&instance_id);
                (Vec::new(), false)
            }
        };

        TargetResponse {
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
            error: None,
        }
    }

    fn instance_config(&self, def: &InstanceDef, instance_id: &str) -> InstanceConfig {
        // The configured model is only used by create_session/discover_model;
        // target selection calls list_models directly and never dispatches work.
        let placeholder = ModelSelection::new("selection-only", "selection-only", "default");
        let root = def.root.join(instance_id);
        InstanceConfig::new(
            instance_id,
            def.binary.clone(),
            root,
            def.allowed_directories.clone(),
            placeholder,
        )
    }
}

fn valid_directory_text(value: &str) -> bool {
    !value.trim().is_empty()
        && value.chars().count() <= MAX_DIRECTORY_CHARS
        && !value.chars().any(char::is_control)
}

fn executable_present(binary: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(binary) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let Ok(path) = CString::new(binary.as_os_str().as_bytes()) else {
            return false;
        };
        // Check execute permission for the effective identity (including ACLs/groups),
        // not merely whether any execute bit is set on the file.
        unsafe { libc::faccessat(libc::AT_FDCWD, path.as_ptr(), libc::X_OK, libc::AT_EACCESS) == 0 }
    }
    #[cfg(not(unix))]
    {
        true
    }
}
