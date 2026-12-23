//! Hermes ACP v1 adapter (#97).
//!
//! Delivers the #97 scope only: per-session isolated `HERMES_HOME` layout,
//! controlled environment, read-only `installs` symlink, loopback credential
//! broker with placeholder key, initialize/session-new/two-turn interaction,
//! model/config capability projection, basic `session/load` cwd/session-id
//! binding checks, fail-closed unsupported capabilities, and bounded cleanup
//! of processes attributed by the isolated `HERMES_HOME`.
//!
//! Complete cancel/interactions/compression recovery belongs to #102. This
//! adapter advertises `supports_interrupt=false` / `interactions=[]` and
//! rejects those operations fail-closed.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{BufRead, BufReader, Read as _, Write as _};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Mutex as TokioMutex, Semaphore, oneshot};
use tokio::task::JoinSet;
use url::Url;

use crate::acp::jsonrpc::{AcpError, RpcErrorDetail};
use crate::acp::transport::{AcpClient, AcpReply, AcpTurnFrame};
use crate::adapter::{
    AdapterCapabilities, AdapterDirectoryProbe, AdapterFuture, AdapterLaunchRequest,
    AdapterPurpose, AdapterTurn, AgentAdapter, BoundedStdioProcess, ConfigOptionChoice,
    ConfigOptionOverride, ConfigOptionSpec, NativeTurnHandle, ProcessShutdownReport,
    SessionAdoptRequest, SessionCreateOutcome, SessionCreateRequest, StdioShutdownPolicy,
    TurnRequest, validate_allowed_directory,
};
use crate::opencode::{
    AdapterError, AdapterEvent, FormDetail, ModelOption, ModelRef, ModelSelection,
    PermissionDecision, PermissionRequest, SafeError, SafeErrorCategory, SessionInfo, TextDelta,
    TextEnded, TurnResult, TurnStatus,
};
use crate::targets::{ConfigSourceKind, InstanceDef, validate_instance_def};

pub const HERMES_PROVIDER_ID: &str = "hermes";
pub const HERMES_TOOL_ID: &str = "hermes";
pub const HERMES_LABEL: &str = "Hermes";
/// Meaningless placeholder placed in the isolated `config.yaml`; the real
/// credential only lives in broker memory and is substituted upstream.
pub const HERMES_DUMMY_API_KEY: &str = "clowder-hermes-loopback-placeholder";
const HERMES_PLACEHOLDER_PREFIX: &str = "clowder-hermes-";
const BROKER_MAX_CONNECTIONS: usize = 64;
const BROKER_MAX_NON_STREAM_BODY: usize = 32 * 1024 * 1024;
const BROKER_ALLOWED_PATHS: &[&str] = &[
    "/chat/completions",
    "/responses",
    "/models",
    "/api/v1/models",
    "/api/tags",
    "/v1/props",
    "/props",
    "/version",
];
const MAX_LIST_PAGES: usize = 32;
pub const HERMES_DISABLE_LAZY_INSTALLS_ENV: &str = "HERMES_DISABLE_LAZY_INSTALLS";
pub const HERMES_SESSIONS_DIR: &str = "hermes-sessions";

const HERMES_SESSION_TIMEOUT: Duration = Duration::from_secs(90);
const HERMES_LOAD_TIMEOUT: Duration = Duration::from_secs(90);
const HERMES_PROMPT_TIMEOUT: Duration = Duration::from_secs(240);
const HERMES_LIST_TIMEOUT: Duration = Duration::from_secs(30);
const HERMES_SET_TIMEOUT: Duration = Duration::from_secs(30);
const HERMES_CLEANUP_TERM_GRACE: Duration = Duration::from_secs(3);

const MAX_MODEL_STRING_CHARS: usize = 256;
const MAX_CONFIG_STRING_CHARS: usize = 128;
const MAX_CONFIG_VALUE_CHARS: usize = 512;
const MAX_CONFIG_OPTIONS: usize = 32;
const MAX_CONFIG_OPTION_CHOICES: usize = 64;

fn valid_text(value: &str, max_chars: usize) -> bool {
    !value.is_empty()
        && value.trim() == value
        && value.chars().count() <= max_chars
        && !value.chars().any(char::is_control)
}

fn hex_prefix(bytes: &[u8], take: usize) -> String {
    bytes
        .iter()
        .take(take)
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Raw upstream model id from the Hermes catalog id (`custom:<model>`).
fn raw_model_for_config(catalog_model_id: &str) -> Option<String> {
    let raw = catalog_model_id
        .strip_prefix("custom:")
        .unwrap_or(catalog_model_id)
        .trim();
    valid_text(raw, MAX_MODEL_STRING_CHARS).then(|| raw.to_owned())
}

fn is_loopback_broker_endpoint(endpoint: &str) -> bool {
    let Some(rest) = endpoint
        .strip_prefix("http://127.0.0.1:")
        .or_else(|| endpoint.strip_prefix("http://[::1]:"))
    else {
        return false;
    };
    !rest.is_empty()
        && rest.bytes().all(|byte| byte.is_ascii_digit())
        && rest.parse::<u16>().is_ok_and(|port| port != 0)
}

fn ensure_private_dir(path: &Path) -> Result<(), AdapterError> {
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(AdapterError::StartFailed(
                "hermes isolated session path is not a private directory".into(),
            ));
        }
    } else {
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true).mode(0o700);
        builder.create(path).map_err(|error| {
            AdapterError::StartFailed(format!(
                "cannot create hermes isolated directory: {}",
                error.kind()
            ))
        })?;
        if let Ok(meta) = std::fs::symlink_metadata(path)
            && (meta.file_type().is_symlink() || !meta.is_dir())
        {
            return Err(AdapterError::StartFailed(
                "hermes isolated session path is not a private directory".into(),
            ));
        }
    }
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).map_err(|error| {
        AdapterError::StartFailed(format!(
            "cannot secure hermes isolated directory: {}",
            error.kind()
        ))
    })
}

fn resolve_config_default_model(path: &Path) -> Option<String> {
    let metadata = std::fs::metadata(path).ok()?;
    if !metadata.is_file() || metadata.len() > 2 * 1024 * 1024 {
        return None;
    }
    // Stream line-by-line and stop as soon as the non-secret model.default is
    // resolved; never read the whole config (which may contain api_key) into
    // one buffer.
    let file = std::fs::File::open(path).ok()?;
    let reader = BufReader::new(file);
    let mut in_model = false;
    for line in reader.lines() {
        let line = line.ok()?;
        let trimmed_start = line.trim_start();
        if trimmed_start.is_empty() || trimmed_start.starts_with('#') {
            continue;
        }
        let indent = line.len() - trimmed_start.len();
        if indent == 0 {
            in_model = trimmed_start == "model:";
            continue;
        }
        if !in_model {
            continue;
        }
        if let Some(rest) = trimmed_start.strip_prefix("default:") {
            let raw = rest.split('#').next().unwrap_or("").trim();
            let value = raw.trim_matches('"').trim_matches('\'').trim();
            return valid_text(value, MAX_MODEL_STRING_CHARS).then(|| value.to_owned());
        }
    }
    None
}

fn write_private_config(path: &Path, content: &str) -> Result<(), AdapterError> {
    if let Ok(meta) = std::fs::symlink_metadata(path)
        && (meta.file_type().is_symlink() || !meta.is_file())
    {
        return Err(AdapterError::StartFailed(
            "hermes isolated config path is not a regular file".into(),
        ));
    }
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .map_err(|error| {
            AdapterError::StartFailed(format!(
                "cannot create hermes isolated config: {}",
                error.kind()
            ))
        })?;
    file.write_all(content.as_bytes()).map_err(|error| {
        AdapterError::StartFailed(format!(
            "cannot write hermes isolated config: {}",
            error.kind()
        ))
    })?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).map_err(|error| {
        AdapterError::StartFailed(format!(
            "cannot secure hermes isolated config: {}",
            error.kind()
        ))
    })
}

fn random_placeholder_token() -> Result<String, AdapterError> {
    let mut bytes = [0u8; 32];
    let mut source = std::fs::File::open("/dev/urandom").map_err(|_| {
        AdapterError::StartFailed("hermes placeholder randomness is unavailable".into())
    })?;
    source.read_exact(&mut bytes).map_err(|_| {
        AdapterError::StartFailed("hermes placeholder randomness is unavailable".into())
    })?;
    Ok(format!(
        "{HERMES_PLACEHOLDER_PREFIX}{}",
        hex_prefix(&bytes, bytes.len())
    ))
}

fn session_directory(
    root: &Path,
    def: &InstanceDef,
    session_id: Option<&str>,
    purpose: AdapterPurpose,
) -> PathBuf {
    let purpose_tag = match purpose {
        AdapterPurpose::Probe => "probe",
        AdapterPurpose::Chat => "chat",
    };
    let key = session_id
        .filter(|value| !value.trim().is_empty())
        .unwrap_or("probe");
    let mut hasher = Sha256::new();
    hasher.update(def.id.as_bytes());
    hasher.update(b"\0");
    hasher.update(purpose_tag.as_bytes());
    hasher.update(b"\0");
    hasher.update(key.as_bytes());
    let digest = hasher.finalize();
    root.join(HERMES_SESSIONS_DIR)
        .join(format!("s-{}", hex_prefix(&digest, 16)))
}

struct HermesLayout {
    home: PathBuf,
    hermes_home: PathBuf,
    work: PathBuf,
    tmp: PathBuf,
    xdg_config: PathBuf,
    xdg_data: PathBuf,
    xdg_cache: PathBuf,
    xdg_state: PathBuf,
    xdg_runtime: PathBuf,
}

fn build_layout(
    def: &InstanceDef,
    request: &AdapterLaunchRequest<'_>,
    installs_source: &Path,
) -> Result<HermesLayout, AdapterError> {
    if !def.root.is_absolute() {
        return Err(AdapterError::StartFailed(
            "hermes instance root must be absolute".into(),
        ));
    }
    let sessions_base = def.root.join(HERMES_SESSIONS_DIR);
    ensure_private_dir(&sessions_base)?;
    let session_root = session_directory(&def.root, def, request.session_id, request.purpose);
    ensure_private_dir(&session_root)?;
    let session_root = std::fs::canonicalize(&session_root).map_err(|error| {
        AdapterError::StartFailed(format!(
            "cannot resolve hermes session root: {}",
            error.kind()
        ))
    })?;
    if session_root.to_str().is_none() {
        return Err(AdapterError::StartFailed(
            "hermes session root must be valid UTF-8".into(),
        ));
    }
    let home = session_root.join("home");
    let hermes_home = home.join(".hermes");
    let xdg = session_root.join("xdg");
    let xdg_config = xdg.join("config");
    let xdg_data = xdg.join("data");
    let xdg_cache = xdg.join("cache");
    let xdg_state = xdg.join("state");
    let xdg_runtime = xdg.join("run");
    let tmp = session_root.join("tmp");
    let work = session_root.join("work");
    for dir in [
        &home,
        &hermes_home,
        &xdg,
        &xdg_config,
        &xdg_data,
        &xdg_cache,
        &xdg_state,
        &xdg_runtime,
        &tmp,
        &work,
    ] {
        ensure_private_dir(dir)?;
    }
    // Only the installs directory may be a symlink into the registered real
    // installation tree. Never link gateway lock/pid/sock or copy credential
    // files.
    let installs_link = hermes_home.join("installs");
    if let Ok(meta) = std::fs::symlink_metadata(&installs_link) {
        if meta.file_type().is_symlink() {
            std::fs::remove_file(&installs_link).map_err(|error| {
                AdapterError::StartFailed(format!(
                    "cannot refresh hermes installs symlink: {}",
                    error.kind()
                ))
            })?;
        } else {
            return Err(AdapterError::StartFailed(
                "hermes installs link path is not a symlink".into(),
            ));
        }
    }
    symlink(installs_source, &installs_link).map_err(|error| {
        AdapterError::StartFailed(format!(
            "cannot create hermes installs symlink: {}",
            error.kind()
        ))
    })?;
    Ok(HermesLayout {
        home,
        hermes_home,
        work,
        tmp,
        xdg_config,
        xdg_data,
        xdg_cache,
        xdg_state,
        xdg_runtime,
    })
}

fn hermes_config_text(
    base_url: &str,
    placeholder_api_key: &str,
    default_model: Option<&str>,
) -> String {
    let mut text = String::new();
    text.push_str("model:\n");
    text.push_str("  provider: custom\n");
    text.push_str(&format!("  base_url: {base_url}\n"));
    text.push_str(&format!("  api_key: {placeholder_api_key}\n"));
    if let Some(model) = default_model {
        let quoted = serde_json::to_string(model).unwrap_or_else(|_| "\"\"".to_owned());
        text.push_str(&format!("  default: {quoted}\n"));
    }
    text
}

fn map_acp_error(error: AcpError) -> AdapterError {
    match error {
        AcpError::Rpc {
            detail: RpcErrorDetail::NotFound,
            ..
        } => AdapterError::SessionNotOwned("hermes session was not found".into()),
        AcpError::Rpc {
            detail: RpcErrorDetail::InvalidParams,
            ..
        } => AdapterError::Protocol("hermes rejected the request parameters".into()),
        AcpError::Rpc { .. } => AdapterError::Protocol("hermes rejected the request".into()),
        AcpError::Incomplete(reason) => {
            AdapterError::Protocol(format!("hermes acp frame is incomplete: {reason}"))
        }
        AcpError::Timeout => AdapterError::Unknown("hermes request timed out".into()),
        AcpError::Closed => AdapterError::Unknown("hermes connection is closed".into()),
        AcpError::NotInitialized => AdapterError::Protocol("hermes acp is not initialized".into()),
        AcpError::UnknownMethod => {
            AdapterError::Unsupported("hermes acp method is not supported".into())
        }
        AcpError::InvalidParams(detail) => {
            AdapterError::Protocol(format!("hermes acp request is invalid: {detail}"))
        }
        AcpError::Protocol(detail) => {
            AdapterError::Protocol(format!("hermes acp protocol error: {detail}"))
        }
    }
}

fn capabilities_from_config_options(options: &[ConfigOptionSpec]) -> AdapterCapabilities {
    AdapterCapabilities {
        interactions: Vec::new(),
        supports_interrupt: false,
        supports_permission_reject_message: false,
        supports_history_replay: false,
        supports_steer: false,
        supports_tool_injection: false,
        supports_config_options: !options.is_empty(),
        config_options: options.to_vec(),
    }
}

fn parse_models_field(result: &Value) -> Result<Option<Vec<(String, String)>>, AdapterError> {
    match result.get("models") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Object(object)) => {
            let Some(Value::Array(list)) = object.get("availableModels") else {
                return Err(AdapterError::Protocol(
                    "hermes model catalog is malformed".into(),
                ));
            };
            let mut seen = HashSet::new();
            let mut entries = Vec::with_capacity(list.len());
            for entry in list {
                let Some(object) = entry.as_object() else {
                    return Err(AdapterError::Protocol(
                        "hermes model entry is malformed".into(),
                    ));
                };
                let Some(model_id) = object.get("modelId").and_then(Value::as_str) else {
                    return Err(AdapterError::Protocol(
                        "hermes model entry is missing modelId".into(),
                    ));
                };
                if !valid_text(model_id, MAX_MODEL_STRING_CHARS)
                    || !seen.insert(model_id.to_owned())
                {
                    return Err(AdapterError::Protocol(
                        "hermes model entry has an invalid or duplicate modelId".into(),
                    ));
                }
                let name = match object.get("name").and_then(Value::as_str) {
                    Some(name) if valid_text(name, MAX_MODEL_STRING_CHARS) => name.to_owned(),
                    Some(_) => {
                        return Err(AdapterError::Protocol(
                            "hermes model entry has an invalid name".into(),
                        ));
                    }
                    None => model_id.to_owned(),
                };
                entries.push((model_id.to_owned(), name));
            }
            Ok(Some(entries))
        }
        Some(_) => Err(AdapterError::Protocol(
            "hermes model catalog is malformed".into(),
        )),
    }
}

fn parse_config_options_field(result: &Value) -> Result<Vec<ConfigOptionSpec>, AdapterError> {
    match result.get("configOptions") {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => parse_config_options_array(items),
        Some(_) => Err(AdapterError::Protocol(
            "hermes config options are malformed".into(),
        )),
    }
}

fn parse_config_options_array(items: &[Value]) -> Result<Vec<ConfigOptionSpec>, AdapterError> {
    if items.len() > MAX_CONFIG_OPTIONS {
        return Err(AdapterError::Protocol(
            "hermes config options exceed the limit".into(),
        ));
    }
    let mut seen_ids = HashSet::new();
    let mut options = Vec::with_capacity(items.len());
    for item in items {
        let Some(object) = item.as_object() else {
            return Err(AdapterError::Protocol(
                "hermes config option is malformed".into(),
            ));
        };
        let Some(id) = object.get("id").and_then(Value::as_str) else {
            return Err(AdapterError::Protocol(
                "hermes config option is missing id".into(),
            ));
        };
        if !valid_text(id, MAX_CONFIG_STRING_CHARS) || !seen_ids.insert(id.to_owned()) {
            return Err(AdapterError::Protocol(
                "hermes config option has an invalid or duplicate id".into(),
            ));
        }
        let Some(label) = object
            .get("name")
            .or_else(|| object.get("label"))
            .and_then(Value::as_str)
        else {
            return Err(AdapterError::Protocol(
                "hermes config option is missing a label".into(),
            ));
        };
        if !valid_text(label, MAX_CONFIG_STRING_CHARS) {
            return Err(AdapterError::Protocol(
                "hermes config option has an invalid label".into(),
            ));
        }
        let Some(kind) = object
            .get("type")
            .or_else(|| object.get("kind"))
            .and_then(Value::as_str)
        else {
            return Err(AdapterError::Protocol(
                "hermes config option is missing a type".into(),
            ));
        };
        if !valid_text(kind, MAX_CONFIG_STRING_CHARS) {
            return Err(AdapterError::Protocol(
                "hermes config option has an invalid type".into(),
            ));
        }
        let current_value = match object.get("currentValue") {
            None | Some(Value::Null) => None,
            Some(Value::String(value)) if valid_text(value, MAX_CONFIG_VALUE_CHARS) => {
                Some(value.clone())
            }
            Some(_) => {
                return Err(AdapterError::Protocol(
                    "hermes config option has an invalid current value".into(),
                ));
            }
        };
        let Some(Value::Array(choice_items)) = object.get("options") else {
            return Err(AdapterError::Protocol(
                "hermes config option is missing choices".into(),
            ));
        };
        if choice_items.is_empty() || choice_items.len() > MAX_CONFIG_OPTION_CHOICES {
            return Err(AdapterError::Protocol(
                "hermes config option choices are invalid".into(),
            ));
        }
        let mut seen_values = HashSet::new();
        let mut choices = Vec::with_capacity(choice_items.len());
        for choice in choice_items {
            let Some(choice) = choice.as_object() else {
                return Err(AdapterError::Protocol(
                    "hermes config option choice is malformed".into(),
                ));
            };
            let Some(value) = choice.get("value").and_then(Value::as_str) else {
                return Err(AdapterError::Protocol(
                    "hermes config option choice is missing value".into(),
                ));
            };
            let Some(choice_label) = choice
                .get("name")
                .or_else(|| choice.get("label"))
                .and_then(Value::as_str)
            else {
                return Err(AdapterError::Protocol(
                    "hermes config option choice is missing label".into(),
                ));
            };
            if !valid_text(value, MAX_CONFIG_STRING_CHARS)
                || !seen_values.insert(value.to_owned())
                || !valid_text(choice_label, MAX_CONFIG_STRING_CHARS)
            {
                return Err(AdapterError::Protocol(
                    "hermes config option choice has an invalid or duplicate value".into(),
                ));
            }
            let description = match choice.get("description") {
                None | Some(Value::Null) => None,
                Some(Value::String(text)) if valid_text(text, MAX_CONFIG_VALUE_CHARS) => {
                    Some(text.clone())
                }
                Some(_) => {
                    return Err(AdapterError::Protocol(
                        "hermes config option choice has an invalid description".into(),
                    ));
                }
            };
            choices.push(ConfigOptionChoice {
                value: value.to_owned(),
                label: choice_label.to_owned(),
                description,
            });
        }
        options.push(ConfigOptionSpec {
            id: id.to_owned(),
            label: label.to_owned(),
            kind: kind.to_owned(),
            current_value,
            choices,
        });
    }
    Ok(options)
}

fn build_model_options(
    entries: &[(String, String)],
    config_options: &[ConfigOptionSpec],
) -> Vec<ModelOption> {
    let variants = config_options
        .iter()
        .find(|option| option.id == "reasoning_effort")
        .map(|option| {
            option
                .choices
                .iter()
                .map(|choice| choice.value.clone())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    entries
        .iter()
        .map(|(model_id, name)| ModelOption {
            provider_id: HERMES_PROVIDER_ID.to_owned(),
            id: model_id.clone(),
            model_id: model_id.clone(),
            name: name.clone(),
            enabled: true,
            status: "active".to_owned(),
            variants: variants.clone(),
            tools: false,
        })
        .collect()
}

fn validate_model_shape(model: &ModelSelection) -> Result<(), AdapterError> {
    if model.provider_id != HERMES_PROVIDER_ID {
        return Err(AdapterError::InvalidModelSelection {
            model: model.display(),
            detail: "hermes requires the stable hermes provider id".into(),
        });
    }
    if !valid_text(&model.id, MAX_MODEL_STRING_CHARS) || raw_model_for_config(&model.id).is_none() {
        return Err(AdapterError::InvalidModelSelection {
            model: model.display(),
            detail: "hermes model id is missing or invalid".into(),
        });
    }
    if !valid_text(&model.variant, MAX_CONFIG_STRING_CHARS) {
        return Err(AdapterError::InvalidModelSelection {
            model: model.display(),
            detail: "hermes model variant is missing or invalid".into(),
        });
    }
    Ok(())
}

fn validate_model_against_catalog(
    model: &ModelSelection,
    catalog: &[ModelOption],
) -> Result<(), AdapterError> {
    validate_model_shape(model)?;
    let Some(found) = catalog.iter().find(|entry| entry.id == model.id) else {
        return Err(AdapterError::InvalidModelSelection {
            model: model.display(),
            detail: "model is not present in the hermes catalog".into(),
        });
    };
    if model.variant != "default" && !found.variants.iter().any(|value| value == &model.variant) {
        return Err(AdapterError::InvalidModelSelection {
            model: model.display(),
            detail: "variant is not offered by the hermes catalog".into(),
        });
    }
    Ok(())
}

#[derive(Debug, Clone)]
struct SessionBinding {
    directory: PathBuf,
    model: ModelSelection,
    config_options: Vec<ConfigOptionSpec>,
    turns: u32,
}

#[derive(Default)]
struct HermesState {
    bindings: HashMap<String, SessionBinding>,
    probe_cache: Option<(PathBuf, AdapterDirectoryProbe)>,
}

struct HermesAdapterInner {
    client: AcpClient,
    allowed_directories: Vec<PathBuf>,
    hermes_home: PathBuf,
    broker: TokioMutex<Option<HermesBroker>>,
    state: TokioMutex<HermesState>,
    shutdown: TokioMutex<bool>,
}

/// Per-session Hermes adapter. Kept under the historical `HermesStubFactory`
/// registration name in `acp::mod` so the shared registry registration from
/// #92 stays untouched.
pub struct HermesAdapter {
    inner: Arc<HermesAdapterInner>,
}

impl Drop for HermesAdapter {
    fn drop(&mut self) {
        self.inner.client.close_stdin();
        let hermes_home = self.inner.hermes_home.clone();
        let _ = std::thread::Builder::new()
            .name("hermes-cleanup".into())
            .spawn(move || {
                let _ = cleanup_hermes_home_processes(&hermes_home, Duration::from_millis(500));
            });
    }
}

impl HermesAdapter {
    async fn canonical_directory(&self, directory: &Path) -> Result<PathBuf, AdapterError> {
        validate_allowed_directory(&self.inner.allowed_directories, directory)
    }

    fn parse_catalog(
        &self,
        result: &Value,
    ) -> Result<(Vec<ModelOption>, Vec<ConfigOptionSpec>), AdapterError> {
        let entries = parse_models_field(result)?.unwrap_or_default();
        let configs = parse_config_options_field(result)?;
        let models = build_model_options(&entries, &configs);
        Ok((models, configs))
    }

    async fn request(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<AcpReply, AdapterError> {
        self.inner
            .client
            .request(method, params, timeout)
            .await
            .map_err(map_acp_error)
    }

    async fn set_config_option(
        &self,
        session_id: &str,
        configs: &mut Vec<ConfigOptionSpec>,
        config_id: &str,
        value: &str,
    ) -> Result<(), AdapterError> {
        let Some(option) = configs.iter().find(|option| option.id == config_id) else {
            return Err(AdapterError::Unsupported(
                "hermes config option is not advertised".into(),
            ));
        };
        if !option.choices.iter().any(|choice| choice.value == value) {
            return Err(AdapterError::Unsupported(
                "hermes config option value is not offered".into(),
            ));
        }
        let reply = self
            .request(
                "session/set_config_option",
                json!({
                    "sessionId": session_id,
                    "configId": config_id,
                    "value": value,
                }),
                HERMES_SET_TIMEOUT,
            )
            .await?;
        let Some(object) = reply.result.as_object() else {
            return Err(AdapterError::Protocol(
                "hermes setter returned a malformed result".into(),
            ));
        };
        if !object.get("configOptions").is_some_and(Value::is_array) {
            // A lenient setter returning `{}` is not support evidence.
            return Err(AdapterError::Protocol(
                "hermes setter returned no confirmation".into(),
            ));
        }
        let updated = parse_config_options_field(&reply.result)?;
        let confirmed = updated
            .iter()
            .find(|option| option.id == config_id)
            .and_then(|option| option.current_value.as_deref())
            == Some(value);
        if !confirmed {
            return Err(AdapterError::Protocol(
                "hermes setter did not confirm the requested value".into(),
            ));
        }
        *configs = updated;
        Ok(())
    }

    async fn ensure_model_and_variant(
        &self,
        session_id: &str,
        mut configs: Vec<ConfigOptionSpec>,
        model: &ModelSelection,
        catalog: &[ModelOption],
        current_model_id: Option<&str>,
    ) -> Result<Vec<ConfigOptionSpec>, AdapterError> {
        validate_model_against_catalog(model, catalog)?;
        let model_option = configs.iter().find(|option| option.id == "model");
        match model_option {
            Some(option) => {
                if option.current_value.as_deref() != Some(model.id.as_str()) {
                    self.set_config_option(session_id, &mut configs, "model", &model.id)
                        .await?;
                }
            }
            None => {
                if current_model_id != Some(model.id.as_str()) {
                    return Err(AdapterError::Unsupported(
                        "hermes session does not confirm the selected model".into(),
                    ));
                }
            }
        }
        let variant_option = configs
            .iter()
            .find(|option| option.id == "reasoning_effort")
            .cloned();
        if let Some(option) = variant_option {
            let desired = model.variant.as_str();
            let offered = option.choices.iter().any(|choice| choice.value == desired);
            if !offered {
                return Err(AdapterError::InvalidModelSelection {
                    model: model.display(),
                    detail: "reasoning effort is not offered".into(),
                });
            }
            if option.current_value.as_deref() != Some(desired) {
                self.set_config_option(session_id, &mut configs, "reasoning_effort", desired)
                    .await?;
            }
        } else if model.variant != "default" {
            return Err(AdapterError::InvalidModelSelection {
                model: model.display(),
                detail: "hermes does not advertise reasoning effort".into(),
            });
        }
        Ok(configs)
    }

    async fn apply_overrides(
        &self,
        session_id: &str,
        mut configs: Vec<ConfigOptionSpec>,
        overrides: &[ConfigOptionOverride],
    ) -> Result<Vec<ConfigOptionSpec>, AdapterError> {
        if overrides.len() > MAX_CONFIG_OPTIONS {
            return Err(AdapterError::Unsupported(
                "too many hermes config option overrides".into(),
            ));
        }
        for override_option in overrides {
            if override_option.id == "model" {
                return Err(AdapterError::Unsupported(
                    "hermes model selection uses provider/model/variant".into(),
                ));
            }
            if !valid_text(&override_option.id, MAX_CONFIG_STRING_CHARS)
                || !valid_text(&override_option.value, MAX_CONFIG_VALUE_CHARS)
            {
                return Err(AdapterError::Unsupported(
                    "hermes config option override is invalid".into(),
                ));
            }
            self.set_config_option(
                session_id,
                &mut configs,
                &override_option.id,
                &override_option.value,
            )
            .await?;
        }
        Ok(configs)
    }

    async fn list_session_cwd(
        &self,
        native_session_id: &str,
    ) -> Result<Option<PathBuf>, AdapterError> {
        let mut cursor: Option<String> = None;
        let mut seen_cursors: HashSet<String> = HashSet::new();
        for page in 0..MAX_LIST_PAGES {
            let reply = self
                .request(
                    "session/list",
                    json!({"cwd": null, "cursor": cursor}),
                    HERMES_LIST_TIMEOUT,
                )
                .await?;
            let Some(object) = reply.result.as_object() else {
                return Err(AdapterError::Protocol(
                    "hermes session/list result is malformed".into(),
                ));
            };
            let Some(Value::Array(sessions)) = object.get("sessions") else {
                return Err(AdapterError::Protocol(
                    "hermes session/list is missing sessions".into(),
                ));
            };
            for entry in sessions {
                let Some(entry) = entry.as_object() else {
                    return Err(AdapterError::Protocol(
                        "hermes session/list entry is malformed".into(),
                    ));
                };
                let Some(session_id) = entry.get("sessionId").and_then(Value::as_str) else {
                    return Err(AdapterError::Protocol(
                        "hermes session/list entry is missing sessionId".into(),
                    ));
                };
                if session_id != native_session_id {
                    continue;
                }
                let Some(cwd) = entry.get("cwd").and_then(Value::as_str) else {
                    return Err(AdapterError::Protocol(
                        "hermes session/list entry is missing cwd".into(),
                    ));
                };
                if !valid_text(cwd, 4096) {
                    return Err(AdapterError::Protocol(
                        "hermes session/list entry has an invalid cwd".into(),
                    ));
                }
                let cwd_path = PathBuf::from(cwd);
                let canonical = std::fs::canonicalize(&cwd_path).unwrap_or(cwd_path);
                return Ok(Some(canonical));
            }
            let next_cursor = match object.get("nextCursor") {
                None | Some(Value::Null) => return Ok(None),
                Some(Value::String(text)) if valid_text(text, 1024) => text.clone(),
                Some(_) => {
                    return Err(AdapterError::Protocol(
                        "hermes session/list has an invalid nextCursor".into(),
                    ));
                }
            };
            if !seen_cursors.insert(next_cursor.clone()) {
                return Err(AdapterError::Protocol(
                    "hermes session/list repeated its nextCursor".into(),
                ));
            }
            if page + 1 >= MAX_LIST_PAGES {
                return Err(AdapterError::Protocol(
                    "hermes session/list exceeded the pagination limit".into(),
                ));
            }
            cursor = Some(next_cursor);
        }
        Err(AdapterError::Protocol(
            "hermes session/list exceeded the pagination limit".into(),
        ))
    }

    async fn probe_directory_impl(
        &self,
        directory: &Path,
    ) -> Result<AdapterDirectoryProbe, AdapterError> {
        let canonical = self.canonical_directory(directory).await?;
        let Some(directory_text) = canonical.to_str().map(ToOwned::to_owned) else {
            return Err(AdapterError::InvalidDirectory(
                "directory is not valid UTF-8".into(),
            ));
        };
        {
            let state = self.inner.state.lock().await;
            if let Some((cached_directory, cached_probe)) = &state.probe_cache
                && cached_directory == &canonical
            {
                return Ok(cached_probe.clone());
            }
        }
        let reply = self
            .request(
                "session/new",
                json!({"cwd": directory_text, "mcpServers": []}),
                HERMES_SESSION_TIMEOUT,
            )
            .await?;
        let probe = match self.parse_catalog(&reply.result) {
            Ok((models, configs)) if !models.is_empty() => AdapterDirectoryProbe {
                models,
                capabilities: Some(capabilities_from_config_options(&configs)),
            },
            _ => AdapterDirectoryProbe {
                models: Vec::new(),
                capabilities: None,
            },
        };
        if !probe.models.is_empty() && probe.capabilities.is_some() {
            let mut state = self.inner.state.lock().await;
            state.probe_cache = Some((canonical, probe.clone()));
        }
        Ok(probe)
    }

    async fn create_session_impl(
        &self,
        request: SessionCreateRequest,
    ) -> Result<SessionCreateOutcome, AdapterError> {
        if request.mcp_injection.is_some() {
            return Err(AdapterError::Unsupported(
                "hermes mcp injection is not supported".into(),
            ));
        }
        validate_model_shape(&request.model)?;
        let canonical = self.canonical_directory(&request.directory).await?;
        let Some(directory_text) = canonical.to_str().map(ToOwned::to_owned) else {
            return Err(AdapterError::InvalidDirectory(
                "directory is not valid UTF-8".into(),
            ));
        };
        let reply = self
            .request(
                "session/new",
                json!({"cwd": directory_text, "mcpServers": []}),
                HERMES_SESSION_TIMEOUT,
            )
            .await?;
        let Some(object) = reply.result.as_object() else {
            return Err(AdapterError::Protocol(
                "hermes session/new result is malformed".into(),
            ));
        };
        let Some(session_id) = object.get("sessionId").and_then(Value::as_str) else {
            return Err(AdapterError::Protocol(
                "hermes session/new is missing sessionId".into(),
            ));
        };
        if !valid_text(session_id, MAX_MODEL_STRING_CHARS) {
            return Err(AdapterError::Protocol(
                "hermes session/new returned an invalid sessionId".into(),
            ));
        }
        let session_id = session_id.to_owned();
        let (models, configs) = self.parse_catalog(&reply.result)?;
        if models.is_empty() {
            return Err(AdapterError::ModelUnavailable {
                model: request.model.display(),
                detail: "hermes advertised no models".into(),
            });
        }
        validate_model_against_catalog(&request.model, &models)?;
        let current_model_id = reply
            .result
            .pointer("/models/currentModelId")
            .and_then(Value::as_str);
        let configs = self
            .ensure_model_and_variant(
                &session_id,
                configs,
                &request.model,
                &models,
                current_model_id,
            )
            .await?;
        let configs = self
            .apply_overrides(&session_id, configs, &request.config_options)
            .await?;
        let capabilities = capabilities_from_config_options(&configs);
        let info = SessionInfo {
            id: session_id.clone(),
            model: Some(ModelRef {
                provider_id: HERMES_PROVIDER_ID.to_owned(),
                id: request.model.id.clone(),
                variant: Some(request.model.variant.clone()),
            }),
            location_directory: Some(directory_text.clone()),
            title: None,
            outcome: None,
        };
        {
            let mut state = self.inner.state.lock().await;
            state.bindings.insert(
                session_id.clone(),
                SessionBinding {
                    directory: canonical,
                    model: request.model.clone(),
                    config_options: configs,
                    turns: 0,
                },
            );
        }
        Ok(SessionCreateOutcome {
            info,
            capabilities: Some(capabilities),
        })
    }

    async fn adopt_session_impl(
        &self,
        request: SessionAdoptRequest,
    ) -> Result<Option<AdapterCapabilities>, AdapterError> {
        if request.mcp_injection.is_some() {
            return Err(AdapterError::Unsupported(
                "hermes mcp injection is not supported".into(),
            ));
        }
        validate_model_shape(&request.model)?;
        if !self.inner.client.load_session_supported() {
            return Err(AdapterError::Unsupported(
                "hermes session/load is not advertised".into(),
            ));
        }
        let native_session_id = request.native_session_id.clone();
        if !valid_text(&native_session_id, MAX_MODEL_STRING_CHARS) {
            return Err(AdapterError::SessionNotOwned(
                "hermes native session id is invalid".into(),
            ));
        }
        let canonical = self.canonical_directory(&request.directory).await?;
        let Some(directory_text) = canonical.to_str().map(ToOwned::to_owned) else {
            return Err(AdapterError::InvalidDirectory(
                "directory is not valid UTF-8".into(),
            ));
        };
        let local_binding = {
            let state = self.inner.state.lock().await;
            state.bindings.get(&native_session_id).cloned()
        };
        let fresh = local_binding.is_none();
        if let Some(binding) = &local_binding {
            if binding.directory != canonical {
                return Err(AdapterError::SessionBindingChanged(
                    "hermes session cwd binding changed".into(),
                ));
            }
        } else {
            match self.list_session_cwd(&native_session_id).await? {
                Some(listed_cwd) if listed_cwd == canonical => {}
                Some(_) => {
                    return Err(AdapterError::SessionBindingChanged(
                        "hermes persisted session cwd binding changed".into(),
                    ));
                }
                None => {
                    return Err(AdapterError::SessionNotOwned(
                        "hermes session was not found in the persisted session list".into(),
                    ));
                }
            }
        }
        let reply = self
            .request(
                "session/load",
                json!({
                    "sessionId": native_session_id,
                    "cwd": directory_text,
                    "mcpServers": [],
                }),
                HERMES_LOAD_TIMEOUT,
            )
            .await?;
        let Some(object) = reply.result.as_object() else {
            return Err(AdapterError::Protocol(
                "hermes session/load result is malformed".into(),
            ));
        };
        match object.get("sessionId") {
            None | Some(Value::Null) => {
                // Hermes 1.0.0 omits sessionId; bind to the requested id.
            }
            Some(Value::String(returned)) if returned == &native_session_id => {}
            Some(Value::String(_)) => {
                return Err(AdapterError::SessionBindingChanged(
                    "hermes session/load returned a different session id".into(),
                ));
            }
            Some(_) => {
                return Err(AdapterError::Protocol(
                    "hermes session/load returned an invalid session id".into(),
                ));
            }
        }
        if let Some(acp_id) = reply
            .result
            .pointer("/_meta/hermes/sessionProvenance/acpSessionId")
            .and_then(Value::as_str)
            && acp_id != native_session_id
        {
            return Err(AdapterError::SessionBindingChanged(
                "hermes session/load provenance does not match".into(),
            ));
        }
        if let Some(depth) = reply
            .result
            .pointer("/_meta/hermes/sessionProvenance/compressionDepth")
            && depth.as_u64() != Some(0)
        {
            return Err(AdapterError::Protocol(
                "hermes compression replay is not verified".into(),
            ));
        }
        let entries = parse_models_field(&reply.result)?;
        let mut configs = parse_config_options_field(&reply.result)?;
        let models = match entries.as_deref() {
            Some(entries) => {
                if entries.is_empty() {
                    return Err(AdapterError::ModelUnavailable {
                        model: request.model.display(),
                        detail: "hermes session/load advertised no models".into(),
                    });
                }
                build_model_options(entries, &configs)
            }
            None => Vec::new(),
        };
        if !models.is_empty() {
            validate_model_against_catalog(&request.model, &models)?;
            let current_model_id = reply
                .result
                .pointer("/models/currentModelId")
                .and_then(Value::as_str);
            configs = self
                .ensure_model_and_variant(
                    &native_session_id,
                    configs,
                    &request.model,
                    &models,
                    current_model_id,
                )
                .await?;
        }
        let local_turns = local_binding.as_ref().map(|binding| binding.turns);
        if reply.replay_updates == 0 && (fresh || local_turns.unwrap_or(0) > 0) {
            return Err(AdapterError::Protocol(
                "hermes session/load returned no replay".into(),
            ));
        }
        let turns = if fresh {
            if reply.replay_updates > 0 { 1 } else { 0 }
        } else {
            local_turns.unwrap_or(0)
        };
        {
            let mut state = self.inner.state.lock().await;
            state.bindings.insert(
                native_session_id.clone(),
                SessionBinding {
                    directory: canonical,
                    model: request.model.clone(),
                    config_options: configs.clone(),
                    turns,
                },
            );
        }
        Ok(Some(capabilities_from_config_options(&configs)))
    }

    async fn open_turn_impl(
        &self,
        native_session_id: &str,
        request: TurnRequest,
    ) -> Result<Box<dyn AdapterTurn>, AdapterError> {
        validate_model_shape(&request.model)?;
        let binding = {
            let state = self.inner.state.lock().await;
            state.bindings.get(native_session_id).cloned()
        };
        let Some(binding) = binding else {
            return Err(AdapterError::SessionNotOwned(
                "hermes session is not owned by this adapter".into(),
            ));
        };
        if binding.model != request.model {
            return Err(AdapterError::InvalidModelSelection {
                model: request.model.display(),
                detail: "hermes does not change model per turn".into(),
            });
        }
        if let Some(effort) = request.effort.as_deref() {
            if binding.model.variant != "default" {
                if effort != binding.model.variant {
                    return Err(AdapterError::Unsupported(
                        "hermes per-turn effort cannot override the selected variant".into(),
                    ));
                }
            } else if effort != "default" {
                return Err(AdapterError::Unsupported(
                    "hermes per-turn effort requires a configured variant".into(),
                ));
            }
        }
        let configs = self
            .apply_overrides(
                native_session_id,
                binding.config_options.clone(),
                &request.config_options,
            )
            .await?;
        {
            let mut state = self.inner.state.lock().await;
            if let Some(binding) = state.bindings.get_mut(native_session_id) {
                binding.config_options = configs;
            }
        }
        let turn = self
            .inner
            .client
            .begin_turn(
                "session/prompt",
                json!({
                    "sessionId": native_session_id,
                    "prompt": [{
                        "type": "text",
                        "text": request.text,
                    }],
                }),
            )
            .await
            .map_err(map_acp_error)?;
        {
            let mut state = self.inner.state.lock().await;
            if let Some(binding) = state.bindings.get_mut(native_session_id) {
                binding.turns = binding.turns.saturating_add(1);
            }
        }
        let handle = NativeTurnHandle::new(format!("hermes-turn-{}", turn.response_id()));
        Ok(Box::new(HermesActiveTurn::new(
            turn,
            native_session_id.to_owned(),
            handle,
        )) as Box<dyn AdapterTurn>)
    }

    async fn shutdown_impl(&self) -> ProcessShutdownReport {
        let mut shutdown = self.inner.shutdown.lock().await;
        if *shutdown {
            return ProcessShutdownReport {
                pid: None,
                exited_cleanly_after_eof: false,
                escalated_to_sigterm: false,
                escalated_to_sigkill: false,
                elapsed: Duration::ZERO,
            };
        }
        *shutdown = true;
        drop(shutdown);
        let report = self.inner.client.shutdown().await;
        if let Some(broker) = self.inner.broker.lock().await.take() {
            broker.stop().await;
        }
        let hermes_home = self.inner.hermes_home.clone();
        let _ = tokio::task::spawn_blocking(move || {
            cleanup_hermes_home_processes(&hermes_home, HERMES_CLEANUP_TERM_GRACE)
        })
        .await;
        report
    }
}

struct HermesActiveTurn {
    turn: Option<crate::acp::transport::AcpTurnHandle>,
    session_id: String,
    turn_handle: NativeTurnHandle,
    assistant_message_id: String,
    queue: VecDeque<AdapterEvent>,
    status: Option<TurnStatus>,
    text: String,
    deltas: Vec<TextDelta>,
    final_texts: Vec<TextEnded>,
    ordinal: u64,
    deadline: Instant,
}

impl HermesActiveTurn {
    fn new(
        turn: crate::acp::transport::AcpTurnHandle,
        session_id: String,
        turn_handle: NativeTurnHandle,
    ) -> Self {
        let assistant_message_id = format!("hermes-msg-{}", turn.response_id());
        Self {
            turn: Some(turn),
            session_id,
            turn_handle,
            assistant_message_id,
            queue: VecDeque::new(),
            status: None,
            text: String::new(),
            deltas: Vec::new(),
            final_texts: Vec::new(),
            ordinal: 0,
            deadline: Instant::now() + HERMES_PROMPT_TIMEOUT,
        }
    }

    fn finish_terminal(&mut self, status: TurnStatus) {
        if !self.text.is_empty() {
            self.ordinal += 1;
            let ended = TextEnded {
                session_id: self.session_id.clone(),
                assistant_message_id: self.assistant_message_id.clone(),
                ordinal: self.ordinal,
                text: self.text.clone(),
            };
            self.final_texts.push(ended.clone());
            self.queue.push_back(AdapterEvent::TextEnded {
                session_id: self.session_id.clone(),
                assistant_message_id: self.assistant_message_id.clone(),
                ordinal: self.ordinal,
                text: self.text.clone(),
            });
        }
        match &status {
            TurnStatus::Succeeded => {
                self.queue.push_back(AdapterEvent::ExecutionSucceeded {
                    session_id: self.session_id.clone(),
                });
            }
            TurnStatus::Failed { error } => {
                self.queue.push_back(AdapterEvent::ExecutionFailed {
                    session_id: self.session_id.clone(),
                    error: error.clone(),
                });
            }
            TurnStatus::Interrupted { reason } => {
                self.queue.push_back(AdapterEvent::ExecutionInterrupted {
                    session_id: self.session_id.clone(),
                    reason: reason.clone(),
                });
            }
            TurnStatus::Incomplete { .. } => {}
        }
        self.status = Some(status);
        self.turn = None;
    }

    async fn next_event_impl(&mut self) -> Result<Option<AdapterEvent>, AdapterError> {
        loop {
            if let Some(event) = self.queue.pop_front() {
                return Ok(Some(event));
            }
            if self.status.is_some() {
                return Ok(None);
            }
            let Some(turn) = self.turn.as_mut() else {
                return Ok(None);
            };
            let remaining = self.deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                self.status = Some(TurnStatus::Incomplete {
                    reason: "timeout".into(),
                });
                return Err(AdapterError::Unknown("hermes prompt timed out".into()));
            }
            let frame = match turn.next_frame(remaining).await {
                Ok(frame) => frame,
                Err(AcpError::Rpc { .. }) => {
                    let error = SafeError::new(SafeErrorCategory::Unknown, None);
                    self.finish_terminal(TurnStatus::Failed { error });
                    continue;
                }
                Err(error) => {
                    let mapped = map_acp_error(error);
                    self.status = Some(TurnStatus::Incomplete {
                        reason: "stream_error".into(),
                    });
                    return Err(mapped);
                }
            };
            match frame {
                AcpTurnFrame::Update(params) => {
                    if params.get("sessionId").and_then(Value::as_str)
                        != Some(self.session_id.as_str())
                    {
                        continue;
                    }
                    let Some(update) = params.get("update").and_then(Value::as_object) else {
                        continue;
                    };
                    let Some(kind) = update.get("sessionUpdate").and_then(Value::as_str) else {
                        continue;
                    };
                    match kind {
                        "agent_message_chunk" => {
                            let Some(delta) = chunk_text(update.get("content")) else {
                                continue;
                            };
                            if delta.is_empty() {
                                continue;
                            }
                            self.text.push_str(&delta);
                            self.ordinal += 1;
                            let event = TextDelta {
                                session_id: self.session_id.clone(),
                                assistant_message_id: self.assistant_message_id.clone(),
                                ordinal: self.ordinal,
                                delta,
                            };
                            self.deltas.push(event.clone());
                            return Ok(Some(AdapterEvent::TextDelta {
                                session_id: event.session_id,
                                assistant_message_id: event.assistant_message_id,
                                ordinal: event.ordinal,
                                delta: event.delta,
                            }));
                        }
                        // Thought text, usage and metadata are intentionally
                        // not projected on public events in #97.
                        _ => continue,
                    }
                }
                AcpTurnFrame::Response(result) => match parse_prompt_terminal(&result) {
                    Ok(mut status) => {
                        if matches!(&status, TurnStatus::Interrupted { reason } if reason.is_empty())
                        {
                            status = TurnStatus::Interrupted {
                                reason: "user".into(),
                            };
                        }
                        self.finish_terminal(status);
                        continue;
                    }
                    Err(error) => {
                        self.status = Some(TurnStatus::Incomplete {
                            reason: "protocol_error".into(),
                        });
                        return Err(error);
                    }
                },
            }
        }
    }
}

fn chunk_text(content: Option<&Value>) -> Option<String> {
    let content = content?;
    match content {
        Value::String(text) => Some(text.clone()),
        Value::Object(object) => {
            if object.get("type").and_then(Value::as_str) == Some("text") {
                object
                    .get("text")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            } else {
                None
            }
        }
        Value::Array(items) => {
            let mut text = String::new();
            for item in items {
                if let Some(part) = chunk_text(Some(item)) {
                    text.push_str(&part);
                }
            }
            Some(text)
        }
        _ => None,
    }
}

fn parse_prompt_terminal(result: &Value) -> Result<TurnStatus, AdapterError> {
    let Some(object) = result.as_object() else {
        return Err(AdapterError::Protocol(
            "hermes session/prompt result is malformed".into(),
        ));
    };
    let Some(stop_reason) = object.get("stopReason").and_then(Value::as_str) else {
        return Err(AdapterError::Protocol(
            "hermes session/prompt is missing stopReason".into(),
        ));
    };
    match stop_reason {
        "end_turn" | "max_tokens" | "max_turn_requests" => Ok(TurnStatus::Succeeded),
        "cancelled" => Ok(TurnStatus::Interrupted {
            reason: "user".into(),
        }),
        "refusal" => Ok(TurnStatus::Failed {
            error: SafeError::new(SafeErrorCategory::Provider, None),
        }),
        _ => Err(AdapterError::Protocol(
            "hermes session/prompt returned an unrecognized stopReason".into(),
        )),
    }
}

impl AdapterTurn for HermesActiveTurn {
    fn native_session_id(&self) -> &str {
        &self.session_id
    }

    fn turn_handle(&self) -> &NativeTurnHandle {
        &self.turn_handle
    }

    fn next_event(&mut self) -> AdapterFuture<'_, Result<Option<AdapterEvent>, AdapterError>> {
        Box::pin(self.next_event_impl())
    }

    fn terminal(&self) -> Option<&TurnStatus> {
        self.status.as_ref()
    }

    fn finish(self: Box<Self>, incomplete_reason: Option<String>) -> TurnResult {
        let status = self.status.unwrap_or_else(|| TurnStatus::Incomplete {
            reason: incomplete_reason.unwrap_or_else(|| "stream_closed".into()),
        });
        TurnResult {
            session_id: self.session_id,
            inbox_id: self.turn_handle.into_inner(),
            status,
            final_texts: self.final_texts,
            deltas: self.deltas,
            tools: Vec::new(),
            permissions: Vec::new(),
            forms: Vec::new(),
            unknown_events: Vec::new(),
        }
    }
}

impl AgentAdapter for HermesAdapter {
    fn process_exited(&self) -> bool {
        self.inner.client.process_exited()
    }

    fn probe_directory<'a>(
        &'a self,
        directory: &'a Path,
    ) -> AdapterFuture<'a, Result<AdapterDirectoryProbe, AdapterError>> {
        Box::pin(self.probe_directory_impl(directory))
    }

    fn create_session<'a>(
        &'a self,
        request: SessionCreateRequest,
    ) -> AdapterFuture<'a, Result<SessionCreateOutcome, AdapterError>> {
        Box::pin(self.create_session_impl(request))
    }

    fn adopt_session<'a>(
        &'a self,
        request: SessionAdoptRequest,
    ) -> AdapterFuture<'a, Result<Option<AdapterCapabilities>, AdapterError>> {
        Box::pin(self.adopt_session_impl(request))
    }

    fn open_turn<'a>(
        &'a self,
        native_session_id: &'a str,
        request: TurnRequest,
    ) -> AdapterFuture<'a, Result<Box<dyn AdapterTurn>, AdapterError>> {
        Box::pin(self.open_turn_impl(native_session_id, request))
    }

    fn interrupt<'a>(
        &'a self,
        _native_session_id: &'a str,
        _turn_handle: &'a NativeTurnHandle,
    ) -> AdapterFuture<'a, Result<bool, AdapterError>> {
        Box::pin(async move {
            Err(AdapterError::Unsupported(
                "hermes interrupt is not supported in #97".into(),
            ))
        })
    }

    fn get_permission<'a>(
        &'a self,
        _native_session_id: &'a str,
        _request_id: &'a str,
    ) -> AdapterFuture<'a, Result<PermissionRequest, AdapterError>> {
        Box::pin(async move {
            Err(AdapterError::Unsupported(
                "hermes permissions are not supported in #97".into(),
            ))
        })
    }

    fn reply_permission<'a>(
        &'a self,
        _native_session_id: &'a str,
        _request_id: &'a str,
        _decision: PermissionDecision,
        _message: Option<&'a str>,
    ) -> AdapterFuture<'a, Result<(), AdapterError>> {
        Box::pin(async move {
            Err(AdapterError::Unsupported(
                "hermes permissions are not supported in #97".into(),
            ))
        })
    }

    fn get_form<'a>(
        &'a self,
        _native_session_id: &'a str,
        _form_id: &'a str,
    ) -> AdapterFuture<'a, Result<FormDetail, AdapterError>> {
        Box::pin(async move {
            Err(AdapterError::Unsupported(
                "hermes questions are not supported in #97".into(),
            ))
        })
    }

    fn reply_form<'a>(
        &'a self,
        _native_session_id: &'a str,
        _form_id: &'a str,
        _answer: serde_json::Map<String, Value>,
    ) -> AdapterFuture<'a, Result<(), AdapterError>> {
        Box::pin(async move {
            Err(AdapterError::Unsupported(
                "hermes questions are not supported in #97".into(),
            ))
        })
    }

    fn cancel_form<'a>(
        &'a self,
        _native_session_id: &'a str,
        _form_id: &'a str,
        _message: Option<&'a str>,
    ) -> AdapterFuture<'a, Result<(), AdapterError>> {
        Box::pin(async move {
            Err(AdapterError::Unsupported(
                "hermes questions are not supported in #97".into(),
            ))
        })
    }

    fn recover_turn<'a>(
        &'a self,
        _native_session_id: &'a str,
        _turn_handle: &'a NativeTurnHandle,
    ) -> AdapterFuture<'a, Result<TurnResult, AdapterError>> {
        Box::pin(async move {
            Err(AdapterError::Unsupported(
                "hermes full recovery belongs to #102".into(),
            ))
        })
    }

    fn shutdown(&self) -> AdapterFuture<'_, ()> {
        Box::pin(async move {
            let _ = self.shutdown_impl().await;
        })
    }
}

/// Launch and handshake one Hermes adapter according to the D3 layout.
pub async fn launch_hermes(
    request: AdapterLaunchRequest<'_>,
) -> Result<Arc<dyn AgentAdapter>, AdapterError> {
    let def = request.def;
    validate_instance_def(def)
        .map_err(|_| AdapterError::StartFailed("hermes instance definition is invalid".into()))?;
    if request.purpose == AdapterPurpose::Chat
        && request
            .session_id
            .is_none_or(|value| value.trim().is_empty())
    {
        return Err(AdapterError::StartFailed(
            "hermes chat adapter requires a session id".into(),
        ));
    }
    let mut installs_source: Option<PathBuf> = None;
    let mut config_source: Option<PathBuf> = None;
    let mut declared_broker: Option<String> = None;
    for source in &def.config_sources {
        match source.kind {
            ConfigSourceKind::HermesInstallsReadOnlyLink => {
                let Some(path) = source.path.as_deref() else {
                    return Err(AdapterError::StartFailed(
                        "hermes installs source is missing a path".into(),
                    ));
                };
                let canonical = std::fs::canonicalize(path).map_err(|_| {
                    AdapterError::StartFailed("hermes installs source is unavailable".into())
                })?;
                if canonical != path || !canonical.is_dir() || canonical == Path::new("/") {
                    return Err(AdapterError::StartFailed(
                        "hermes installs source is invalid".into(),
                    ));
                }
                installs_source = Some(canonical);
            }
            ConfigSourceKind::HermesConfigReadOnly => {
                let Some(path) = source.path.as_deref() else {
                    return Err(AdapterError::StartFailed(
                        "hermes config source is missing a path".into(),
                    ));
                };
                let canonical = std::fs::canonicalize(path).map_err(|_| {
                    AdapterError::StartFailed("hermes config source is unavailable".into())
                })?;
                if canonical != path || !canonical.is_file() {
                    return Err(AdapterError::StartFailed(
                        "hermes config source is invalid".into(),
                    ));
                }
                // Open read-only to recheck access; content is never copied.
                std::fs::File::open(&canonical).map_err(|_| {
                    AdapterError::StartFailed("hermes config source is unreadable".into())
                })?;
                config_source = Some(canonical);
            }
            ConfigSourceKind::CredentialBrokerLoopback => {
                let Some(endpoint) = source.endpoint.as_deref() else {
                    return Err(AdapterError::StartFailed(
                        "hermes broker endpoint is missing".into(),
                    ));
                };
                if !is_loopback_broker_endpoint(endpoint) {
                    return Err(AdapterError::StartFailed(
                        "hermes broker endpoint must be loopback".into(),
                    ));
                }
                if declared_broker.is_some() {
                    return Err(AdapterError::StartFailed(
                        "hermes declares multiple credential broker endpoints".into(),
                    ));
                }
                declared_broker = Some(endpoint.to_owned());
            }
            _ => {
                return Err(AdapterError::StartFailed(
                    "hermes instance declares an unsupported config source".into(),
                ));
            }
        }
    }
    let Some(installs_source) = installs_source else {
        return Err(AdapterError::StartFailed(
            "hermes installs source is not configured".into(),
        ));
    };

    let layout = build_layout(def, &request, &installs_source)?;
    let requested_model = request.model.cloned();
    if let Some(model) = &requested_model {
        validate_model_shape(model)?;
    }
    let default_model = match &requested_model {
        Some(model) => Some(raw_model_for_config(&model.id).ok_or_else(|| {
            AdapterError::InvalidModelSelection {
                model: model.display(),
                detail: "hermes model id cannot be mapped to a config model".into(),
            }
        })?),
        None => config_source
            .as_deref()
            .and_then(resolve_config_default_model),
    };

    let placeholder = random_placeholder_token()?;
    let mut broker: Option<HermesBroker> = None;
    let base_url = if let Some(endpoint) = declared_broker {
        endpoint
    } else {
        let upstream = std::env::var("LITELLM_BASE_URL")
            .ok()
            .filter(|value| !value.trim().is_empty());
        let credential = std::env::var("LITELLM_API_KEY")
            .ok()
            .filter(|value| !value.trim().is_empty());
        match (upstream, credential) {
            (Some(upstream), Some(credential)) => {
                let started = HermesBroker::start(&upstream, &credential, &placeholder).await?;
                let base = started.base_url().to_owned();
                broker = Some(started);
                base
            }
            _ => {
                return Err(AdapterError::LoginUnavailable(
                    "hermes loopback credential broker is not configured".into(),
                ));
            }
        }
    };
    let config_path = layout.hermes_home.join("config.yaml");
    let config_text = hermes_config_text(&base_url, &placeholder, default_model.as_deref());
    if let Err(error) = write_private_config(&config_path, &config_text) {
        stop_broker(broker).await;
        return Err(error);
    }

    let mut cmd = Command::new(&def.binary);
    cmd.args(&def.args);
    cmd.current_dir(&layout.work);
    cmd.env_clear();
    let path = "/usr/local/bin:/usr/bin:/bin".to_owned();
    let env_pairs: Vec<(&str, String)> = vec![
        ("PATH", path),
        ("HOME", layout.home.to_string_lossy().into_owned()),
        (
            "HERMES_HOME",
            layout.hermes_home.to_string_lossy().into_owned(),
        ),
        (
            "XDG_CONFIG_HOME",
            layout.xdg_config.to_string_lossy().into_owned(),
        ),
        (
            "XDG_DATA_HOME",
            layout.xdg_data.to_string_lossy().into_owned(),
        ),
        (
            "XDG_CACHE_HOME",
            layout.xdg_cache.to_string_lossy().into_owned(),
        ),
        (
            "XDG_STATE_HOME",
            layout.xdg_state.to_string_lossy().into_owned(),
        ),
        (
            "XDG_RUNTIME_DIR",
            layout.xdg_runtime.to_string_lossy().into_owned(),
        ),
        ("TMPDIR", layout.tmp.to_string_lossy().into_owned()),
        ("LANG", "C.UTF-8".to_owned()),
        ("TERM", "dumb".to_owned()),
        (HERMES_DISABLE_LAZY_INSTALLS_ENV, "1".to_owned()),
    ];
    for (name, value) in env_pairs {
        cmd.env(name, value);
    }
    // `InstanceDef.env_allowlist` values are launcher-produced, never read
    // from the host environment. Hermes' #92 table currently allows none; if
    // future names are added they still resolve only from fixed constants.
    for name in &def.env_allowlist {
        match name.as_str() {
            "LANG" => {
                cmd.env("LANG", "C.UTF-8");
            }
            "TMPDIR" => {
                cmd.env("TMPDIR", layout.tmp.as_os_str());
            }
            _ => {}
        }
    }
    let policy = StdioShutdownPolicy {
        eof_grace: Duration::from_millis(300),
        term_grace: Duration::from_secs(2),
        poll_interval: Duration::from_millis(50),
    };
    let process = match BoundedStdioProcess::spawn(cmd, policy) {
        Ok(process) => process,
        Err(error) => {
            stop_broker(broker).await;
            return Err(error);
        }
    };
    let Some(stdout) = process.take_stdout() else {
        stop_broker(broker).await;
        return Err(AdapterError::StartFailed(
            "hermes stdout pipe is unavailable".into(),
        ));
    };
    let client = AcpClient::new(process, stdout);
    if let Err(error) = client.initialize().await {
        let _ = client.shutdown().await;
        stop_broker(broker).await;
        let _ = tokio::task::spawn_blocking(move || {
            cleanup_hermes_home_processes(&layout.hermes_home, Duration::from_millis(500))
        })
        .await;
        return Err(map_acp_error(error));
    }
    let inner = Arc::new(HermesAdapterInner {
        client,
        allowed_directories: def.allowed_directories.clone(),
        hermes_home: layout.hermes_home,
        broker: TokioMutex::new(broker),
        state: TokioMutex::new(HermesState::default()),
        shutdown: TokioMutex::new(false),
    });
    Ok(Arc::new(HermesAdapter { inner }) as Arc<dyn AgentAdapter>)
}

async fn stop_broker(broker: Option<HermesBroker>) {
    if let Some(broker) = broker {
        broker.stop().await;
    }
}

/// Report from bounded Hermes process-tree cleanup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HermesCleanupReport {
    pub matched: Vec<u32>,
    pub sigterm_sent: usize,
    pub sigkill_sent: usize,
    pub residual: Vec<u32>,
    pub platform_supported: bool,
    pub elapsed: Duration,
}

#[cfg(target_os = "linux")]
fn proc_environ_contains(pid: u32, marker: &[u8]) -> bool {
    let Ok(bytes) = std::fs::read(format!("/proc/{pid}/environ")) else {
        return false;
    };
    bytes.split(|byte| *byte == 0).any(|entry| entry == marker)
}

#[cfg(target_os = "linux")]
#[derive(Debug, Clone, Copy)]
struct ProcStat {
    ppid: u32,
    pgrp: i32,
    state: u8,
    starttime: u64,
}

#[cfg(target_os = "linux")]
fn proc_stat(pid: u32) -> Option<ProcStat> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let rest = stat.rsplit_once(')')?.1;
    let mut fields = rest.split_whitespace();
    let state = fields.next()?.as_bytes().first().copied()?;
    let ppid = fields.next()?.parse::<u32>().ok()?;
    let pgrp = fields.next()?.parse::<i32>().ok()?;
    // Fields 6..=21 follow; field 22 is starttime (PID reuse identity).
    for _ in 0..16 {
        fields.next()?;
    }
    let starttime = fields.next()?.parse::<u64>().ok()?;
    Some(ProcStat {
        ppid,
        pgrp,
        state,
        starttime,
    })
}

#[cfg(target_os = "linux")]
fn proc_identity_alive(pid: u32, starttime: u64) -> bool {
    proc_stat(pid).is_some_and(|stat| stat.starttime == starttime && stat.state != b'Z')
}

#[cfg(target_os = "linux")]
fn list_proc_pids() -> Vec<u32> {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| {
            entry
                .file_name()
                .to_str()
                .and_then(|name| name.parse::<u32>().ok())
        })
        .collect()
}

#[cfg(target_os = "linux")]
fn hermes_home_marker_bytes(hermes_home: &Path) -> Vec<u8> {
    let mut marker = b"HERMES_HOME=".to_vec();
    marker.extend_from_slice(hermes_home.as_os_str().as_bytes());
    marker
}

/// Internal scan returning `(pid, starttime)` identities attributed to the
/// isolated HERMES_HOME via exact environment bytes or the `/proc` ppid tree.
#[cfg(target_os = "linux")]
fn scan_hermes_home_processes(hermes_home: &Path) -> Vec<(u32, u64)> {
    let marker = hermes_home_marker_bytes(hermes_home);
    let own_pid = std::process::id();
    let pids = list_proc_pids();
    let mut tree: HashMap<u32, u64> = HashMap::new();
    for pid in &pids {
        if *pid == own_pid {
            continue;
        }
        let Some(stat) = proc_stat(*pid) else {
            continue;
        };
        if stat.state == b'Z' {
            continue;
        }
        if proc_environ_contains(*pid, &marker) {
            tree.insert(*pid, stat.starttime);
        }
    }
    if tree.is_empty() {
        return Vec::new();
    }
    loop {
        let mut grew = false;
        for pid in &pids {
            if *pid == own_pid || tree.contains_key(pid) {
                continue;
            }
            let Some(stat) = proc_stat(*pid) else {
                continue;
            };
            if stat.state == b'Z' {
                continue;
            }
            if tree.contains_key(&stat.ppid) {
                tree.insert(*pid, stat.starttime);
                grew = true;
            }
        }
        if !grew {
            break;
        }
    }
    let mut result: Vec<(u32, u64)> = tree.into_iter().collect();
    result.sort_unstable_by_key(|(pid, _)| *pid);
    result
}

/// Pids whose environment carries exactly this isolated `HERMES_HOME`,
/// expanded to every descendant still reachable via the `/proc` ppid chain.
/// Never matches by process name or process group, so the host gateway and
/// other sessions are untouched.
pub fn find_hermes_home_processes(hermes_home: &Path) -> Vec<u32> {
    #[cfg(target_os = "linux")]
    {
        scan_hermes_home_processes(hermes_home)
            .into_iter()
            .map(|(pid, _)| pid)
            .collect()
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = hermes_home;
        Vec::new()
    }
}

#[cfg(target_os = "linux")]
fn signal_pids(pids: &[(u32, u64)], signal: libc::c_int) -> usize {
    let own_pid = std::process::id();
    let own_pgid = unsafe { libc::getpgrp() };
    let target_leaders: HashSet<u32> = pids.iter().map(|(pid, _)| *pid).collect();
    let mut signalled = 0usize;
    let mut groups = HashSet::new();
    for (pid, starttime) in pids {
        if *pid <= 1 || *pid == own_pid {
            continue;
        }
        let Some(stat) = proc_stat(*pid) else {
            continue;
        };
        if stat.starttime != *starttime || stat.state == b'Z' {
            continue;
        }
        // Collect the process group before signalling: the pid may exit
        // immediately after SIGTERM and /proc/<pid>/stat would disappear.
        if stat.pgrp > 1 && stat.pgrp != own_pgid && target_leaders.contains(&(stat.pgrp as u32)) {
            groups.insert(stat.pgrp);
        }
        unsafe {
            if libc::kill(*pid as libc::pid_t, signal) == 0 {
                signalled += 1;
            }
        }
    }
    for group in groups {
        unsafe {
            libc::kill(-group, signal);
        }
    }
    signalled
}

/// Terminate every process attributed to this isolated `HERMES_HOME` with a
/// bounded SIGTERM grace followed by starttime-verified SIGKILL and a final
/// residual scan.
pub fn cleanup_hermes_home_processes(
    hermes_home: &Path,
    term_grace: Duration,
) -> HermesCleanupReport {
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (hermes_home, term_grace);
        return HermesCleanupReport {
            matched: Vec::new(),
            sigterm_sent: 0,
            sigkill_sent: 0,
            residual: Vec::new(),
            platform_supported: false,
            elapsed: Duration::ZERO,
        };
    }
    #[cfg(target_os = "linux")]
    {
        let start = Instant::now();
        let matched_entries = scan_hermes_home_processes(hermes_home);
        let matched: Vec<u32> = matched_entries.iter().map(|(pid, _)| *pid).collect();
        if matched_entries.is_empty() {
            return HermesCleanupReport {
                matched,
                sigterm_sent: 0,
                sigkill_sent: 0,
                residual: Vec::new(),
                platform_supported: true,
                elapsed: start.elapsed(),
            };
        }
        let sigterm_sent = signal_pids(&matched_entries, libc::SIGTERM);
        let deadline = Instant::now() + term_grace;
        let mut remaining: Vec<(u32, u64)> = matched_entries
            .iter()
            .copied()
            .filter(|(pid, starttime)| proc_identity_alive(*pid, *starttime))
            .collect();
        while !remaining.is_empty() && Instant::now() < deadline {
            std::thread::sleep(
                Duration::from_millis(20).min(deadline.saturating_duration_since(Instant::now())),
            );
            remaining.retain(|(pid, starttime)| proc_identity_alive(*pid, *starttime));
        }
        // Never SIGKILL stale pids from the first scan blindly: re-scan for
        // newly attributed descendants and revalidate `(pid, starttime)` for
        // every originally matched identity before signalling.
        let mut kill_targets: HashMap<u32, u64> = scan_hermes_home_processes(hermes_home)
            .into_iter()
            .collect();
        for (pid, starttime) in &matched_entries {
            if proc_identity_alive(*pid, *starttime) {
                kill_targets.insert(*pid, *starttime);
            }
        }
        let mut kill_list: Vec<(u32, u64)> = kill_targets.into_iter().collect();
        kill_list.sort_unstable_by_key(|(pid, _)| *pid);
        let sigkill_sent = if kill_list.is_empty() {
            0
        } else {
            signal_pids(&kill_list, libc::SIGKILL)
        };
        if sigkill_sent > 0 {
            std::thread::sleep(Duration::from_millis(100));
        }
        let mut residual_set: HashSet<u32> = scan_hermes_home_processes(hermes_home)
            .into_iter()
            .filter(|(pid, starttime)| proc_identity_alive(*pid, *starttime))
            .map(|(pid, _)| pid)
            .collect();
        for (pid, starttime) in &matched_entries {
            if proc_identity_alive(*pid, *starttime) {
                residual_set.insert(*pid);
            }
        }
        let mut residual: Vec<u32> = residual_set.into_iter().collect();
        residual.sort_unstable();
        HermesCleanupReport {
            matched,
            sigterm_sent,
            sigkill_sent,
            residual,
            platform_supported: true,
            elapsed: start.elapsed(),
        }
    }
}

// ---- loopback credential broker -----------------------------------------------------------

/// Redacted broker observation: never records header values, bodies, keys or
/// the upstream host. Query strings are stripped from paths.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrokerRecord {
    pub method: String,
    pub path: String,
    pub status: Option<u16>,
    pub stream: bool,
    pub client_auth_present: bool,
    pub client_auth_matches_placeholder: bool,
    pub client_auth_contains_real_key: bool,
    pub duration_ms: u64,
    pub error: Option<&'static str>,
}

struct BrokerUpstream {
    origin: String,
    prefix: String,
    key: String,
    placeholder: String,
    client: reqwest::Client,
}

/// Per-session loopback credential broker. Binds `127.0.0.1:0` only, requires
/// the per-session random placeholder token before forwarding anything to the
/// upstream, holds the real credential in memory, replaces the client
/// `Authorization` header upstream, and closes its listener on stop/drop.
pub struct HermesBroker {
    base_url: String,
    records: Arc<StdMutex<Vec<BrokerRecord>>>,
    stop: Option<oneshot::Sender<()>>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl std::fmt::Debug for HermesBroker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HermesBroker")
            .field("base_url", &"<loopback redacted>")
            .finish()
    }
}

fn sanitize_broker_path(target: &str) -> String {
    let cleaned: String = target
        .chars()
        .filter(|ch| ch.is_ascii_graphic() && *ch != '"')
        .take(256)
        .collect();
    if cleaned.is_empty() {
        "/".to_owned()
    } else {
        cleaned
    }
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    let mut diff = left.len() ^ right.len();
    let max = left.len().max(right.len());
    for index in 0..max {
        let left_byte = left.get(index).copied().unwrap_or(0);
        let right_byte = right.get(index).copied().unwrap_or(0);
        diff |= usize::from(left_byte ^ right_byte);
    }
    diff == 0
}

fn push_broker_record(records: &StdMutex<Vec<BrokerRecord>>, record: BrokerRecord) {
    let mut guard = records
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if guard.len() >= 1024 {
        guard.remove(0);
    }
    guard.push(record);
}

fn valid_broker_prefix(prefix: &str) -> bool {
    if prefix.is_empty() {
        return true;
    }
    prefix.starts_with('/')
        && !prefix.contains(['%', '\\', '?', '#'])
        && !prefix.chars().any(char::is_control)
        && prefix
            .split('/')
            .skip(1)
            .all(|segment| !segment.is_empty() && segment != "." && segment != "..")
}

fn validate_broker_target(prefix: &str, target: &str) -> Option<String> {
    if !target.starts_with('/')
        || target.len() > 8192
        || target.contains(['%', '\\', '?', '#'])
        || target
            .chars()
            .any(|ch| ch.is_control() || ch.is_whitespace())
    {
        return None;
    }
    let mut segments = target.split('/').skip(1).peekable();
    segments.peek()?;
    for segment in segments {
        if segment.is_empty() || segment == "." || segment == ".." {
            return None;
        }
    }
    if prefix.is_empty() {
        if !BROKER_ALLOWED_PATHS.contains(&target) {
            return None;
        }
        return Some(target.to_owned());
    }
    let prefix_slash = format!("{prefix}/");
    if let Some(rest) = target.strip_prefix(&prefix_slash) {
        let rest_path = format!("/{rest}");
        if !BROKER_ALLOWED_PATHS.contains(&rest_path.as_str()) {
            return None;
        }
        return Some(target.to_owned());
    }
    if !BROKER_ALLOWED_PATHS.contains(&target) {
        return None;
    }
    Some(format!("{prefix}{target}"))
}

async fn read_limited_broker_body(
    response: &mut reqwest::Response,
) -> Result<Vec<u8>, &'static str> {
    if response
        .content_length()
        .is_some_and(|length| length > BROKER_MAX_NON_STREAM_BODY as u64)
    {
        return Err("response_too_large");
    }
    let mut body = Vec::new();
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                if body.len().saturating_add(chunk.len()) > BROKER_MAX_NON_STREAM_BODY {
                    return Err("response_too_large");
                }
                body.extend_from_slice(&chunk);
            }
            Ok(None) => return Ok(body),
            Err(_) => return Err("upstream_body_error"),
        }
    }
}

impl HermesBroker {
    pub async fn start(
        upstream_base: &str,
        api_key: &str,
        placeholder: &str,
    ) -> Result<Self, AdapterError> {
        if api_key.is_empty() || api_key.trim().len() != api_key.len() {
            return Err(AdapterError::LoginUnavailable(
                "hermes broker credential is unavailable".into(),
            ));
        }
        if placeholder.is_empty() || placeholder.chars().any(char::is_control) {
            return Err(AdapterError::StartFailed(
                "hermes broker placeholder is missing".into(),
            ));
        }
        let parsed = Url::parse(upstream_base).map_err(|_| {
            AdapterError::LoginUnavailable("hermes broker upstream is invalid".into())
        })?;
        if !matches!(parsed.scheme(), "http" | "https")
            || parsed.host_str().is_none()
            || !parsed.username().is_empty()
            || parsed.password().is_some()
            || parsed.query().is_some()
            || parsed.fragment().is_some()
        {
            return Err(AdapterError::LoginUnavailable(
                "hermes broker upstream is invalid".into(),
            ));
        }
        let prefix = parsed.path().trim_end_matches('/').to_owned();
        if !valid_broker_prefix(&prefix) {
            return Err(AdapterError::LoginUnavailable(
                "hermes broker upstream prefix is invalid".into(),
            ));
        }
        let mut origin_url = parsed;
        origin_url.set_path("");
        origin_url.set_query(None);
        origin_url.set_fragment(None);
        let origin = origin_url.as_str().trim_end_matches('/').to_owned();
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| AdapterError::StartFailed("hermes broker client is unavailable".into()))?;
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.map_err(|_| {
            AdapterError::StartFailed("hermes broker could not bind loopback".into())
        })?;
        let port = listener
            .local_addr()
            .map_err(|_| AdapterError::StartFailed("hermes broker has no address".into()))?
            .port();
        let records = Arc::new(StdMutex::new(Vec::new()));
        let upstream = Arc::new(BrokerUpstream {
            origin,
            prefix,
            key: api_key.to_owned(),
            placeholder: placeholder.to_owned(),
            client,
        });
        let records_for_task = Arc::clone(&records);
        let semaphore = Arc::new(Semaphore::new(BROKER_MAX_CONNECTIONS));
        let (stop_tx, mut stop_rx) = oneshot::channel::<()>();
        let task = tokio::spawn(async move {
            let mut connections = JoinSet::new();
            loop {
                tokio::select! {
                    biased;
                    _ = &mut stop_rx => break,
                    joined = connections.join_next(), if !connections.is_empty() => {
                        let _ = joined;
                    }
                    accepted = listener.accept() => {
                        match accepted {
                            Ok((stream, _)) => {
                                let permit = tokio::select! {
                                    biased;
                                    _ = &mut stop_rx => break,
                                    permit = semaphore.clone().acquire_owned() => match permit {
                                        Ok(permit) => permit,
                                        Err(_) => break,
                                    },
                                };
                                let upstream = Arc::clone(&upstream);
                                let records = Arc::clone(&records_for_task);
                                connections.spawn(async move {
                                    let _permit = permit;
                                    handle_broker_connection(stream, upstream, records).await;
                                });
                            }
                            Err(_) => break,
                        }
                    }
                }
            }
            connections.abort_all();
            while connections.join_next().await.is_some() {}
        });
        Ok(Self {
            base_url: format!("http://127.0.0.1:{port}"),
            records,
            stop: Some(stop_tx),
            task: Some(task),
        })
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    pub fn records(&self) -> Vec<BrokerRecord> {
        self.records
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    pub async fn stop(mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(task) = self.task.take() {
            let _ = tokio::time::timeout(Duration::from_secs(3), task).await;
        }
    }
}

impl Drop for HermesBroker {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

struct BrokerHead {
    method: String,
    target: String,
    headers: Vec<(String, String)>,
    content_length: usize,
    authorization: Option<String>,
    expect_continue: bool,
    body_prefix: Vec<u8>,
}

/// Read and validate request headers without sending `100 Continue` yet; the
/// caller must authenticate and validate method/path before any body read or
/// upstream action.
async fn read_broker_head(stream: &mut TcpStream) -> Option<BrokerHead> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        if let Some(index) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            break index;
        }
        if buffer.len() > 64 * 1024 {
            return None;
        }
        let read = tokio::time::timeout(Duration::from_secs(30), stream.read(&mut chunk))
            .await
            .ok()?
            .ok()?;
        if read == 0 {
            return None;
        }
        buffer.extend_from_slice(&chunk[..read]);
    };
    let head = std::str::from_utf8(&buffer[..header_end]).ok()?;
    let mut lines = head.split("\r\n");
    let request_line = lines.next()?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next()?;
    let target = parts.next()?;
    let _version = parts.next()?;
    if method.is_empty()
        || method.len() > 16
        || !method.bytes().all(|byte| byte.is_ascii_alphabetic())
        || !target.starts_with('/')
        || target
            .chars()
            .any(|ch| ch.is_control() || ch.is_whitespace())
        || target.len() > 8192
    {
        return None;
    }
    let mut headers = Vec::new();
    let mut content_length = 0usize;
    let mut seen_content_length = false;
    let mut authorization = None;
    let mut expect_continue = false;
    for line in lines {
        let (name, value) = line.split_once(':')?;
        let name = name.trim();
        let value = value.trim();
        if name.is_empty()
            || !name
                .bytes()
                .all(|byte| byte.is_ascii_graphic() && byte != b':')
        {
            return None;
        }
        let lower = name.to_ascii_lowercase();
        if lower == "transfer-encoding" {
            return None;
        }
        if lower == "content-length" {
            if seen_content_length {
                return None;
            }
            seen_content_length = true;
            content_length = value.parse::<usize>().ok()?;
            if content_length > BROKER_MAX_NON_STREAM_BODY {
                return None;
            }
        }
        if lower == "expect" && value.eq_ignore_ascii_case("100-continue") {
            expect_continue = true;
        }
        if lower == "authorization" {
            if authorization.is_some() {
                return None;
            }
            authorization = Some(value.to_owned());
        }
        headers.push((name.to_owned(), value.to_owned()));
    }
    let body_prefix = buffer[header_end + 4..].to_vec();
    if body_prefix.len() > content_length {
        return None;
    }
    Some(BrokerHead {
        method: method.to_ascii_uppercase(),
        target: target.to_owned(),
        headers,
        content_length,
        authorization,
        expect_continue,
        body_prefix,
    })
}

async fn read_broker_body(stream: &mut TcpStream, head: BrokerHead) -> Option<Vec<u8>> {
    let mut body = head.body_prefix;
    if body.len() < head.content_length && head.expect_continue {
        let _ = stream.write_all(b"HTTP/1.1 100 Continue\r\n\r\n").await;
        let _ = stream.flush().await;
    }
    let mut chunk = [0u8; 4096];
    while body.len() < head.content_length {
        let remaining = head.content_length - body.len();
        let limit = remaining.min(chunk.len());
        let read = tokio::time::timeout(Duration::from_secs(30), stream.read(&mut chunk[..limit]))
            .await
            .ok()?
            .ok()?;
        if read == 0 {
            return None;
        }
        body.extend_from_slice(&chunk[..read]);
    }
    Some(body)
}

async fn write_broker_json_response(stream: &mut TcpStream, status: u16, reason: &str, body: &str) {
    let response = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.flush().await;
}

async fn handle_broker_connection(
    mut stream: TcpStream,
    upstream: Arc<BrokerUpstream>,
    records: Arc<StdMutex<Vec<BrokerRecord>>>,
) {
    let start = Instant::now();
    let Some(head) = read_broker_head(&mut stream).await else {
        let _ = write_broker_json_response(&mut stream, 400, "Bad Request", "{}").await;
        return;
    };
    let path = sanitize_broker_path(&head.target);
    let auth_present = head
        .authorization
        .as_deref()
        .is_some_and(|value| !value.is_empty());
    let expected_auth = format!("Bearer {}", upstream.placeholder);
    let auth_matches_placeholder = head
        .authorization
        .as_deref()
        .is_some_and(|value| constant_time_eq(value.as_bytes(), expected_auth.as_bytes()));
    let auth_contains_real_key = head
        .authorization
        .as_deref()
        .is_some_and(|value| !upstream.key.is_empty() && value.contains(&upstream.key));
    let reject = |method: &str, path: &str, status: u16, error: &'static str| {
        push_broker_record(
            &records,
            BrokerRecord {
                method: method.to_owned(),
                path: path.to_owned(),
                status: Some(status),
                stream: false,
                client_auth_present: auth_present,
                client_auth_matches_placeholder: auth_matches_placeholder,
                client_auth_contains_real_key: auth_contains_real_key,
                duration_ms: start.elapsed().as_millis() as u64,
                error: Some(error),
            },
        );
    };
    // Authenticate before 100-continue or any upstream connection. No valid
    // per-session token means no forwarding, even for otherwise valid paths.
    if !auth_matches_placeholder {
        reject(&head.method, &path, 401, "unauthorized");
        let _ = write_broker_json_response(&mut stream, 401, "Unauthorized", "{}").await;
        return;
    }
    let Some(method) = (match head.method.as_str() {
        "GET" => Some(reqwest::Method::GET),
        "POST" => Some(reqwest::Method::POST),
        _ => None,
    }) else {
        reject(&head.method, &path, 403, "forbidden_method");
        let _ = write_broker_json_response(&mut stream, 403, "Forbidden", "{}").await;
        return;
    };
    let Some(combined) = validate_broker_target(&upstream.prefix, &head.target) else {
        reject(&head.method, &path, 403, "forbidden_path");
        let _ = write_broker_json_response(&mut stream, 403, "Forbidden", "{}").await;
        return;
    };
    let method_name = head.method.clone();
    let headers = head.headers.clone();
    let Some(body) = read_broker_body(&mut stream, head).await else {
        reject(&method_name, &path, 400, "bad_request");
        let _ = write_broker_json_response(&mut stream, 400, "Bad Request", "{}").await;
        return;
    };
    let stream_requested = body.windows(12).any(|window| window == b"\"stream\":true")
        || body.windows(13).any(|window| window == b"\"stream\": true");
    let target_url = format!("{}{}", upstream.origin, combined);
    let mut builder = upstream.client.request(method, target_url);
    for (name, value) in &headers {
        let lower = name.to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "host"
                | "content-length"
                | "transfer-encoding"
                | "connection"
                | "accept-encoding"
                | "upgrade"
                | "te"
                | "trailer"
                | "keep-alive"
                | "proxy-connection"
                | "proxy-authorization"
                | "authorization"
                | "x-api-key"
        ) {
            continue;
        }
        if value.chars().any(|ch| ch.is_control() && ch != '\t') {
            continue;
        }
        if let (Ok(name), Ok(value)) = (
            reqwest::header::HeaderName::from_bytes(name.as_bytes()),
            reqwest::header::HeaderValue::from_str(value),
        ) {
            builder = builder.header(name, value);
        }
    }
    builder = builder
        .header(
            reqwest::header::AUTHORIZATION,
            format!("Bearer {}", upstream.key),
        )
        .header(reqwest::header::ACCEPT_ENCODING, "identity")
        .body(body);
    let mut response = match builder.send().await {
        Ok(response) => response,
        Err(_) => {
            push_broker_record(
                &records,
                BrokerRecord {
                    method: method_name.clone(),
                    path,
                    status: None,
                    stream: stream_requested,
                    client_auth_present: auth_present,
                    client_auth_matches_placeholder: auth_matches_placeholder,
                    client_auth_contains_real_key: auth_contains_real_key,
                    duration_ms: start.elapsed().as_millis() as u64,
                    error: Some("upstream_error"),
                },
            );
            let _ = write_broker_json_response(
                &mut stream,
                502,
                "Bad Gateway",
                "{\"error\":{\"message\":\"loopback broker upstream failure\"}}",
            )
            .await;
            return;
        }
    };
    let status = response.status().as_u16();
    let reason = response
        .status()
        .canonical_reason()
        .unwrap_or("OK")
        .to_owned();
    let response_headers: Vec<(String, String)> = response
        .headers()
        .iter()
        .filter_map(|(name, value)| {
            let lower = name.as_str().to_ascii_lowercase();
            if matches!(
                lower.as_str(),
                "content-length"
                    | "transfer-encoding"
                    | "connection"
                    | "keep-alive"
                    | "trailer"
                    | "upgrade"
            ) {
                return None;
            }
            let value = value.to_str().ok()?;
            if value.contains(['\r', '\n']) {
                return None;
            }
            Some((name.as_str().to_owned(), value.to_owned()))
        })
        .collect();
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    let streaming = content_type
        .to_ascii_lowercase()
        .contains("text/event-stream")
        || stream_requested;
    if streaming {
        let mut head = format!("HTTP/1.1 {status} {reason}\r\n");
        for (name, value) in &response_headers {
            head.push_str(&format!("{name}: {value}\r\n"));
        }
        head.push_str("Transfer-Encoding: chunked\r\nConnection: close\r\n\r\n");
        if stream.write_all(head.as_bytes()).await.is_err() {
            push_broker_record(
                &records,
                BrokerRecord {
                    method: method_name,
                    path,
                    status: Some(status),
                    stream: true,
                    client_auth_present: auth_present,
                    client_auth_matches_placeholder: auth_matches_placeholder,
                    client_auth_contains_real_key: auth_contains_real_key,
                    duration_ms: start.elapsed().as_millis() as u64,
                    error: Some("client_disconnected"),
                },
            );
            return;
        }
        let _ = stream.flush().await;
        let mut error = None;
        loop {
            match response.chunk().await {
                Ok(Some(chunk)) => {
                    if chunk.is_empty() {
                        continue;
                    }
                    let frame = format!("{:x}\r\n", chunk.len());
                    if stream.write_all(frame.as_bytes()).await.is_err()
                        || stream.write_all(&chunk).await.is_err()
                        || stream.write_all(b"\r\n").await.is_err()
                        || stream.flush().await.is_err()
                    {
                        error = Some("client_disconnected");
                        break;
                    }
                }
                Ok(None) => {
                    let _ = stream.write_all(b"0\r\n\r\n").await;
                    let _ = stream.flush().await;
                    break;
                }
                Err(_) => {
                    error = Some("upstream_stream_error");
                    break;
                }
            }
        }
        push_broker_record(
            &records,
            BrokerRecord {
                method: method_name,
                path,
                status: Some(status),
                stream: true,
                client_auth_present: auth_present,
                client_auth_matches_placeholder: auth_matches_placeholder,
                client_auth_contains_real_key: auth_contains_real_key,
                duration_ms: start.elapsed().as_millis() as u64,
                error,
            },
        );
        return;
    }
    let body = match read_limited_broker_body(&mut response).await {
        Ok(body) => body,
        Err(error) => {
            push_broker_record(
                &records,
                BrokerRecord {
                    method: method_name,
                    path,
                    status: None,
                    stream: false,
                    client_auth_present: auth_present,
                    client_auth_matches_placeholder: auth_matches_placeholder,
                    client_auth_contains_real_key: auth_contains_real_key,
                    duration_ms: start.elapsed().as_millis() as u64,
                    error: Some(error),
                },
            );
            let _ = write_broker_json_response(
                &mut stream,
                502,
                "Bad Gateway",
                "{\"error\":{\"message\":\"loopback broker upstream failure\"}}",
            )
            .await;
            return;
        }
    };
    let mut head = format!("HTTP/1.1 {status} {reason}\r\n");
    for (name, value) in &response_headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str(&format!(
        "Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    ));
    let _ = stream.write_all(head.as_bytes()).await;
    let _ = stream.write_all(&body).await;
    let _ = stream.flush().await;
    push_broker_record(
        &records,
        BrokerRecord {
            method: method_name,
            path,
            status: Some(status),
            stream: false,
            client_auth_present: auth_present,
            client_auth_matches_placeholder: auth_matches_placeholder,
            client_auth_contains_real_key: auth_contains_real_key,
            duration_ms: start.elapsed().as_millis() as u64,
            error: None,
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn stale_starttime_is_never_signalled() {
        let mut child = std::process::Command::new("/bin/sleep")
            .arg("30")
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .spawn()
            .unwrap();
        let pid = child.id();
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut stat = None;
        while Instant::now() < deadline {
            if let Some(current) = proc_stat(pid) {
                stat = Some(current);
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let stat = stat.expect("spawned child stat");
        let signalled = signal_pids(&[(pid, stat.starttime.wrapping_add(1))], libc::SIGTERM);
        assert_eq!(signalled, 0, "stale starttime must block signalling");
        assert!(proc_identity_alive(pid, stat.starttime));
        let _ = child.kill();
        let _ = child.wait();
    }
}
