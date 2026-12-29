//! Hermes ACP v1 adapter (#97 foundation, #102 interactions/recovery).
//!
//! Delivers the per-session isolated `HERMES_HOME` layout, controlled
//! environment, read-only `installs` symlink, loopback credential broker with
//! placeholder key, initialize/session-new/two-turn interaction, model/config
//! capability projection and `session/load` binding checks (#97), plus the
//! #102 scope wired through the private submodules:
//!
//! - `interaction`: `session/request_permission` allow/deny (no side effects
//!   beyond the decision, no reject message), the three mutually exclusive
//!   clarify branches, and the daemon-bounded wait after a fail-closed
//!   `-32601`.
//! - `recovery`: the `session/cancel` state machine (`Running→Cancelling→
//!   Terminal`), the persisted cancelled-turn replay ledger (project at most
//!   once, keep the redacted `user`/`tool(failed)` records), compaction /
//!   zero-replay / duplicate-load detection, `recover_turn`, and the
//!   fork-orphan quarantine.
//! - `gateway`: ownership by isolated `HERMES_HOME` + `/proc` ppid tree,
//!   residual tracking and bounded SIGTERM→SIGKILL cleanup that never touches
//!   other sessions or the host gateway.
//!
//! Capabilities follow the real Hermes 1.0.0 probe: `interactions=["permission"]`
//! by default (`question` only with an explicit `clarify` toolset),
//! `supports_interrupt=true`, `supports_history_replay=load_session_supported()`,
//! `supports_permission_reject_message=false`, `supports_steer=false`,
//! `supports_tool_injection=false`. `session/close` is never sent (it is a
//! no-op upstream) and the adapter never claims it.

mod memory;

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{BufRead, BufReader, Read as _, Write as _};
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Mutex as TokioMutex, Notify, Semaphore, oneshot};
use tokio::task::JoinSet;
use url::Url;

use crate::acp::gateway::{GatewayOwnership, GatewayResidual, cleanup_turn_descendants};
use crate::acp::interaction::{
    ElicitationForm, InteractionDiagnostic, ParsedPermissionRequest, PermissionOptions,
    QuestionMode, bounded_wait_after_minus_32601, elicitation_accept_result,
    elicitation_decline_result, elicitation_form_from_env, normalize_wire_id,
    parse_elicitation_create, parse_permission_request, permission_card_reply,
    permission_card_skip, permission_decision_result, permission_wait_from_env,
    public_tool_call_id, refused_server_request_error, sanitize_permission_wait,
};
use crate::acp::jsonrpc::{AcpError, RpcErrorDetail};
use crate::acp::recovery::{
    CancelPhase, CancelTracker, CancelledToolRecord, CancelledTurnProjection, CancelledTurnRecord,
    HERMES_CANCEL_SETTLE_GRACE, HERMES_CANCEL_TERM_GRACE, LoadConsistency, ProjectionClaim,
    QuarantineTable, RecoveryDiagnostic, ReplayLedger, analyze_replay, failed_tool_call,
    match_cancelled_turn, new_session_ids, session_id_sha256, text_sha256,
};
use crate::acp::transport::{AcpClient, AcpReply, AcpTurnFrame};
use crate::adapter::{
    AdapterCapabilities, AdapterDirectoryProbe, AdapterFuture, AdapterLaunchRequest,
    AdapterPurpose, AdapterTurn, AgentAdapter, BoundedStdioProcess, CleanupContext, CleanupHandle,
    CleanupOutcome, ConfigOptionChoice, ConfigOptionOverride, ConfigOptionSpec, NativeTurnHandle,
    ProcessShutdownReport, SessionAdoptRequest, SessionCreateOutcome, SessionCreateRequest,
    StdioShutdownPolicy, TurnRequest, current_cleanup_context, register_cleanup,
    validate_allowed_directory,
};
use crate::opencode::{
    AdapterError, AdapterEvent, FormDetail, FormInfo, FormState, ModelOption, ModelRef,
    ModelSelection, PermissionDecision, PermissionRequest, SafeError, SafeErrorCategory,
    SessionInfo, TextDelta, TextEnded, ToolCall, ToolState, TurnResult, TurnStatus,
};
use crate::targets::{ConfigSourceKind, InstanceDef, validate_instance_def};

pub use crate::acp::gateway::{
    GATEWAY_STATE_FILE, HermesCleanupReport, HomeOwnership, classify_residual,
    cleanup_hermes_home_processes, cleanup_hermes_home_processes_owned, find_hermes_home_processes,
    home_operation_lock, stale_gateway_files,
};
pub use crate::acp::recovery::{REPLAY_LEDGER_FILE, REPLAY_LEDGER_VERSION};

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

/// Whether the declared read-only Hermes config explicitly enables the
/// `clarify` toolset under `platform_toolsets.acp` (B3). Streamed line by
/// line like `resolve_config_default_model`: only the toolset section is
/// inspected and no other line (notably secrets) is ever retained. Both the
/// block list and the flow form `acp: [hermes-acp, clarify]` are accepted.
/// Same bound as `resolve_config_default_model`: an oversized config is not
/// parsed (it may hold secrets and is streamed, never buffered whole).
const MAX_HERMES_CONFIG_BYTES: u64 = 2 * 1024 * 1024;

fn config_declares_clarify_toolset(path: &Path) -> bool {
    let Ok(metadata) = std::fs::symlink_metadata(path) else {
        return false;
    };
    if !metadata.is_file()
        || metadata.file_type().is_symlink()
        || metadata.len() > MAX_HERMES_CONFIG_BYTES
    {
        return false;
    }
    let Ok(file) = std::fs::File::open(path) else {
        return false;
    };
    let reader = BufReader::new(file);
    let mut in_platform_toolsets = false;
    let mut acp_indent: Option<usize> = None;
    for line in reader.lines() {
        let Ok(line) = line else {
            return false;
        };
        let trimmed_start = line.trim_start();
        if trimmed_start.is_empty() || trimmed_start.starts_with('#') {
            continue;
        }
        let indent = line.len() - trimmed_start.len();
        if indent == 0 {
            in_platform_toolsets = trimmed_start.starts_with("platform_toolsets:")
                || trimmed_start.starts_with("platform_toolsets :");
            acp_indent = None;
            continue;
        }
        if !in_platform_toolsets {
            continue;
        }
        if let Some(current) = acp_indent {
            let is_list_item = trimmed_start.starts_with('-') || trimmed_start.starts_with('[');
            // Block lists may sit at the key's own indentation
            // (`acp:\n- hermes-acp`) or deeper; both are accepted as long
            // as the line is a list item.
            if indent >= current && is_list_item {
                if yaml_list_items(trimmed_start.trim_start_matches(['-', '[']).trim())
                    .iter()
                    .any(|item| item == "clarify")
                {
                    return true;
                }
                continue;
            }
            acp_indent = None;
        }
        if let Some((key, value)) = trimmed_start.split_once(':') {
            if key.trim() != "acp" {
                continue;
            }
            let value = value.trim();
            if !value.is_empty() {
                if yaml_list_items(value).iter().any(|item| item == "clarify") {
                    return true;
                }
                continue;
            }
            acp_indent = Some(indent);
        }
    }
    false
}

/// Strip a trailing `# comment` that is outside quotes.
fn strip_yaml_comment(raw: &str) -> &str {
    let mut quote: Option<char> = None;
    for (index, ch) in raw.char_indices() {
        match quote {
            Some(active) if ch == active => quote = None,
            Some(_) => {}
            None => match ch {
                '\'' | '"' => quote = Some(ch),
                '#' => return &raw[..index],
                _ => {}
            },
        }
    }
    raw
}

/// Split a YAML flow list (`[a, b]`) or a scalar into bare item names.
fn yaml_list_items(raw: &str) -> Vec<String> {
    strip_yaml_comment(raw)
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .split(',')
        .map(|item| {
            item.split('#')
                .next()
                .unwrap_or("")
                .trim()
                .trim_matches('"')
                .trim_matches('\'')
                .trim()
                .to_owned()
        })
        .filter(|item| !item.is_empty())
        .collect()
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

fn is_placeholder_token(value: &str) -> bool {
    value
        .strip_prefix(HERMES_PLACEHOLDER_PREFIX)
        .is_some_and(|hex| hex.len() == 64 && hex.bytes().all(|byte| byte.is_ascii_hexdigit()))
}

fn parse_loopback_broker_port(value: &str) -> Option<u16> {
    let rest = value.strip_prefix("http://127.0.0.1:")?;
    if rest.is_empty() || !rest.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    rest.parse::<u16>().ok().filter(|port| *port != 0)
}

#[derive(Default)]
struct ExistingIsolatedConfig {
    placeholder: Option<String>,
    broker_port: Option<u16>,
}

/// Recover the harmless placeholder and loopback broker port already bound to
/// this isolated `HERMES_HOME` so a restarted daemon keeps the Hermes session
/// credential and endpoint binding stable. Streams the isolated config and
/// only accepts the exact random placeholder shape; anything else (including
/// a non-placeholder secret) is discarded and replaced with a fresh
/// placeholder.
fn existing_isolated_config(config_path: &Path) -> ExistingIsolatedConfig {
    let Some(meta) = std::fs::symlink_metadata(config_path).ok() else {
        return ExistingIsolatedConfig::default();
    };
    if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > MAX_HERMES_CONFIG_BYTES {
        return ExistingIsolatedConfig::default();
    }
    let Ok(file) = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(config_path)
    else {
        return ExistingIsolatedConfig::default();
    };
    let reader = BufReader::new(file);
    let mut placeholder = None;
    let mut broker_port = None;
    let mut in_model = false;
    for line in reader.lines() {
        let Ok(line) = line else {
            return ExistingIsolatedConfig::default();
        };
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
        if let Some(rest) = trimmed_start.strip_prefix("api_key:") {
            let raw = rest.split('#').next().unwrap_or("").trim();
            let value = raw.trim_matches('"').trim_matches('\'').trim();
            if is_placeholder_token(value) {
                placeholder = Some(value.to_owned());
            } else {
                placeholder = None;
            }
        } else if let Some(rest) = trimmed_start.strip_prefix("base_url:") {
            let raw = rest.split('#').next().unwrap_or("").trim();
            let value = raw.trim_matches('"').trim_matches('\'').trim();
            broker_port = parse_loopback_broker_port(value);
        }
    }
    if placeholder.is_none() {
        return ExistingIsolatedConfig::default();
    }
    ExistingIsolatedConfig {
        placeholder,
        broker_port,
    }
}

/// Reuse the isolated home's placeholder token when it already can hold a
/// Hermes session; a brand-new home still gets fresh randomness.
fn resolve_placeholder_token(existing: &ExistingIsolatedConfig) -> Result<String, AdapterError> {
    existing
        .placeholder
        .clone()
        .map_or_else(random_placeholder_token, Ok)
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
    session_root: PathBuf,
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
        session_root,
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
    clarify_explicit: bool,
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
    if clarify_explicit {
        // Only the explicitly declared, allowlisted toolsets are projected;
        // the isolated config never copies anything else from the source.
        text.push_str("platform_toolsets:\n");
        text.push_str("  acp:\n");
        text.push_str("    - hermes-acp\n");
        text.push_str("    - clarify\n");
    }
    text
}

/// Capabilities as verified against real Hermes 1.0.0 (`hermes-102`):
/// permission interactions and interrupt are supported, history replay only
/// when the agent advertised `loadSession`, questions only on the explicit
/// `clarify` branches, and never reject messages, steering or tool injection.
fn hermes_capabilities(
    options: &[ConfigOptionSpec],
    question_mode: QuestionMode,
    load_session: bool,
) -> AdapterCapabilities {
    let mut interactions = vec!["permission".to_owned()];
    if question_mode.supported() {
        interactions.push("question".to_owned());
    }
    AdapterCapabilities {
        interactions,
        supports_interrupt: true,
        supports_permission_reject_message: false,
        supports_history_replay: load_session,
        supports_steer: false,
        supports_tool_injection: false,
        supports_config_options: !options.is_empty(),
        config_options: options.to_vec(),
        // Hermes stays fail-closed; #102 lifecycle evidence does not yet gate
        // delegation (OD-01).
        supports_delegation: false,
    }
}

/// Daemon-side launch options for the Hermes adapter. Both fields are read
/// from the daemon environment by default; explicit values are only used by
/// the programmatic launch seam (tests). Neither can be influenced by a
/// browser/client request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HermesLaunchOptions {
    /// Local bounded wait after a fail-closed `-32601` (default 15 s, cap 30 s).
    pub permission_wait: Option<Duration>,
    /// Explicit opt-in to declare `elicitation.form` during `initialize`.
    pub elicitation_form: Option<bool>,
    /// Upper bound for one `session/prompt` turn. Can only *shorten* the
    /// daemon default (`HERMES_PROMPT_TIMEOUT`); zero or larger values fall
    /// back to the default. Lets tests exercise the timeout cleanup path.
    pub prompt_timeout: Option<Duration>,
}

impl HermesLaunchOptions {
    pub const fn from_env() -> Self {
        Self {
            permission_wait: None,
            elicitation_form: None,
            prompt_timeout: None,
        }
    }

    fn resolved_permission_wait(self) -> Duration {
        sanitize_permission_wait(
            self.permission_wait
                .or_else(|| Some(permission_wait_from_env())),
        )
    }

    fn resolved_prompt_timeout(self) -> Duration {
        sanitize_prompt_timeout(self.prompt_timeout)
    }

    fn resolved_elicitation_form(self) -> bool {
        self.elicitation_form
            .unwrap_or_else(elicitation_form_from_env)
    }
}

/// Prompt bound that can only be shortened relative to the daemon default.
fn sanitize_prompt_timeout(configured: Option<Duration>) -> Duration {
    configured
        .filter(|value| !value.is_zero() && *value <= HERMES_PROMPT_TIMEOUT)
        .unwrap_or(HERMES_PROMPT_TIMEOUT)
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
    /// Turns known to be persisted upstream (reached a `stopReason` response).
    turns: u32,
    /// Prompts sent since the last verified load; a retained replay is only
    /// reused while this is zero.
    turns_since_load: u32,
    /// Bounded replay frames retained by the last verified load.
    last_replay: Option<Vec<Value>>,
    last_replay_truncated: bool,
}

/// A server request surfaced during a turn and waiting for the user's reply.
#[derive(Debug, Clone)]
struct PendingInteraction {
    turn_handle: String,
    wire_id: Value,
    session_id: String,
    kind: PendingKind,
}

#[derive(Debug, Clone)]
enum PendingKind {
    Permission {
        request: PermissionRequest,
        options: PermissionOptions,
    },
    /// Clarify question delivered as a choice/skip permission card.
    Card {
        info: FormInfo,
        options: Vec<(String, String)>,
        skip_option_id: Option<String>,
    },
    /// Clarify question delivered as an `elicitation/create` string enum form.
    Elicitation { form: ElicitationForm },
}

impl PendingKind {
    fn public_id(&self) -> &str {
        match self {
            Self::Permission { request, .. } => &request.id,
            Self::Card { info, .. } => &info.id,
            Self::Elicitation { form } => &form.info.id,
        }
    }
}

#[derive(Default)]
struct HermesState {
    bindings: HashMap<String, SessionBinding>,
    probe_cache: Option<(PathBuf, AdapterDirectoryProbe)>,
    pending: HashMap<String, PendingInteraction>,
    /// Live turns by opaque turn handle, for `interrupt` arbitration.
    active_cancels: HashMap<String, Arc<CancelTracker>>,
    /// Normalised raw JSON-RPC wire ids that were successfully registered in
    /// each live turn (pending, replied or swept). The key is the raw wire id
    /// with its JSON type tagged, not the public id, so reusing one id across
    /// interaction types (`session/request_permission`, permission cards,
    /// `elicitation/create`) is still refused in the same turn even after its
    /// first entry left `pending`.
    turn_request_ids: HashMap<String, HashSet<String>>,
    quarantine: QuarantineTable,
    /// Last private diagnostic (fixed code) for inspection; never a
    /// public field.
    last_diagnostic: Option<&'static str>,
    last_residual: Option<GatewayResidual>,
}

impl HermesState {
    /// A turn is replyable only while its tracker exists *and* is still
    /// `Running`; a missing tracker fails closed just like a stopped one.
    fn active_turn_running(&self, turn_handle: &str) -> bool {
        self.active_cancels
            .get(turn_handle)
            .is_some_and(|tracker| tracker.phase() == CancelPhase::Running)
    }

    /// Whether a normalised raw wire id was already registered in this turn.
    fn turn_wire_id_seen(&self, turn_handle: &str, wire_id_key: &str) -> bool {
        self.turn_request_ids
            .get(turn_handle)
            .is_some_and(|ids| ids.contains(wire_id_key))
    }

    /// Validate a pending reply target under one state lock: session binding,
    /// public id, owning session and fail-closed active turn (`Running`).
    fn pending_reply_target(
        &self,
        native_session_id: &str,
        public_id: &str,
    ) -> Result<&PendingInteraction, AdapterError> {
        if !self.bindings.contains_key(native_session_id) {
            return Err(AdapterError::SessionNotOwned(
                "hermes session is not owned by this adapter".into(),
            ));
        }
        let Some(pending) = self.pending.get(public_id) else {
            return Err(AdapterError::InteractionNotPending);
        };
        if pending.session_id != native_session_id {
            return Err(AdapterError::InteractionNotPending);
        }
        if !self.active_turn_running(&pending.turn_handle) {
            return Err(AdapterError::InteractionNotPending);
        }
        Ok(pending)
    }
}

/// Outcome of one background Hermes home cleanup run. Kept explicit so
/// residual processes or cleanup failures are reported instead of discarded.
#[derive(Debug, Clone)]
struct HermesCleanupOutcome {
    context: &'static str,
    residual: Vec<u32>,
    platform_supported: bool,
    failed: bool,
}

impl HermesCleanupOutcome {
    fn from_report(context: &'static str, report: &HermesCleanupReport) -> Self {
        Self {
            context,
            residual: report.residual.clone(),
            platform_supported: report.platform_supported,
            failed: false,
        }
    }

    fn failed(context: &'static str) -> Self {
        Self {
            context,
            residual: Vec::new(),
            platform_supported: cfg!(target_os = "linux"),
            failed: true,
        }
    }

    fn report_if_unclean(&self) {
        if !self.residual.is_empty() {
            eprintln!(
                "Hermes 后台清理未收敛：{} 残留进程 {} 个。",
                self.context,
                self.residual.len()
            );
        }
        if self.failed {
            eprintln!("Hermes 后台清理任务失败：{}。", self.context);
        } else if !self.platform_supported {
            eprintln!("Hermes 后台清理平台不支持进程归属扫描：{}。", self.context);
        }
    }
}

const HERMES_MAX_PENDING_CLEANUP_RECORDS: usize = 64;
static HERMES_CLEANUP_SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

struct HermesPendingCleanup {
    id: u64,
    home: Option<PathBuf>,
    done: std::sync::atomic::AtomicBool,
    notify: Notify,
    outcome: StdMutex<Option<HermesCleanupOutcome>>,
    registered_global: std::sync::atomic::AtomicBool,
    completion: Arc<CleanupHandle>,
}

impl HermesPendingCleanup {
    fn new(home: Option<PathBuf>) -> Arc<Self> {
        Arc::new(Self {
            id: HERMES_CLEANUP_SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::SeqCst),
            home,
            done: std::sync::atomic::AtomicBool::new(false),
            notify: Notify::new(),
            outcome: StdMutex::new(None),
            registered_global: std::sync::atomic::AtomicBool::new(false),
            completion: CleanupHandle::new(),
        })
    }

    fn complete(&self, outcome: HermesCleanupOutcome) {
        let mut slot = self.outcome.lock().unwrap_or_else(|e| e.into_inner());
        if slot.is_some() {
            return;
        }
        outcome.report_if_unclean();
        *slot = Some(outcome.clone());
        if self
            .registered_global
            .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            let mut pending = HERMES_PENDING_CLEANUPS
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            pending.retain(|entry| entry.id != self.id);
        }
        self.done.store(true, std::sync::atomic::Ordering::Release);
        drop(slot);
        self.notify.notify_waiters();
        self.completion.complete(CleanupOutcome {
            context: outcome.context,
            residual: outcome.residual.len(),
            failed: outcome.failed || !outcome.platform_supported,
        });
    }

    fn complete_if_pending(&self, outcome: HermesCleanupOutcome) {
        if !self.done.load(std::sync::atomic::Ordering::SeqCst) {
            self.complete(outcome);
        }
    }

    fn completion_handle(&self) -> Arc<CleanupHandle> {
        Arc::clone(&self.completion)
    }

    async fn wait(&self) -> HermesCleanupOutcome {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.done.load(std::sync::atomic::Ordering::SeqCst) {
                return self
                    .outcome
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .clone()
                    .unwrap_or_else(|| HermesCleanupOutcome::failed("hermes_cleanup"));
            }
            notified.await;
        }
    }
}

/// Bounded active-cleanup diagnostics only. Completed records remove
/// themselves by owner id; probes/connections never wait on this table.
static HERMES_PENDING_CLEANUPS: StdMutex<Vec<Arc<HermesPendingCleanup>>> =
    StdMutex::new(Vec::new());

fn register_hermes_cleanup(home: Option<PathBuf>) -> Arc<HermesPendingCleanup> {
    let entry = HermesPendingCleanup::new(home);
    entry
        .registered_global
        .store(true, std::sync::atomic::Ordering::SeqCst);
    {
        let mut pending = HERMES_PENDING_CLEANUPS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        pending.retain(|candidate| !candidate.done.load(std::sync::atomic::Ordering::SeqCst));
        if pending.len() >= HERMES_MAX_PENDING_CLEANUP_RECORDS {
            pending.remove(0);
        }
        pending.push(Arc::clone(&entry));
    }
    entry
}

/// Owner-scoped active cleanup diagnostic count for one isolated `HERMES_HOME`.
/// Tests never read the process-wide table, so parallel fixtures stay isolated.
#[doc(hidden)]
pub fn active_hermes_cleanup_records_for_home(hermes_home: &Path) -> usize {
    let key = std::fs::canonicalize(hermes_home).unwrap_or_else(|_| hermes_home.to_path_buf());
    HERMES_PENDING_CLEANUPS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .iter()
        .filter(|entry| {
            entry.home.as_ref().is_some_and(|home| {
                std::fs::canonicalize(home).unwrap_or_else(|_| home.clone()) == key
            })
        })
        .count()
}

/// Transfer home ownership to the worker reserved before launch. The
/// cleanup handle stays registered until that worker has finished.
fn spawn_background_home_cleanup(
    worker: &crate::adapter::CleanupWorker,
    context: &'static str,
    hermes_home: PathBuf,
    generation: u64,
    ownership: Option<HomeOwnership>,
    grace: Duration,
) -> Arc<HermesPendingCleanup> {
    let entry = register_hermes_cleanup(Some(hermes_home.clone()));
    let thread_entry = Arc::clone(&entry);
    struct HomeCleanupFinishGuard(Arc<HermesPendingCleanup>, &'static str);
    impl Drop for HomeCleanupFinishGuard {
        fn drop(&mut self) {
            self.0
                .complete_if_pending(HermesCleanupOutcome::failed(self.1));
        }
    }
    worker.submit(move |_| {
        let _finish = HomeCleanupFinishGuard(Arc::clone(&thread_entry), context);
        let _ownership = ownership;
        let report = cleanup_hermes_home_processes_owned(&hermes_home, generation, grace);
        thread_entry.complete(HermesCleanupOutcome::from_report(context, &report));
    });
    entry
}

/// Wait for the active Hermes cleanup records that exist at call time,
/// draining only that snapshot. Production probe/connection callers use their
/// own owner-scoped handles instead; this remains as a bounded diagnostic
/// helper (and test seam).
pub async fn wait_pending_hermes_cleanups() -> Vec<(String, usize, bool)> {
    let entries: Vec<Arc<HermesPendingCleanup>> = HERMES_PENDING_CLEANUPS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();
    let mut outcomes = Vec::new();
    for entry in &entries {
        let outcome = entry.wait().await;
        outcomes.push((
            outcome.context.to_owned(),
            outcome.residual.len(),
            outcome.failed || !outcome.platform_supported,
        ));
    }
    let mut pending = HERMES_PENDING_CLEANUPS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    pending.retain(|candidate| !entries.iter().any(|entry| entry.id == candidate.id));
    outcomes
}

async fn cleanup_home_owned_async(
    context: &'static str,
    hermes_home: PathBuf,
    generation: u64,
    grace: Duration,
) -> HermesCleanupReport {
    match tokio::task::spawn_blocking(move || {
        cleanup_hermes_home_processes_owned(&hermes_home, generation, grace)
    })
    .await
    {
        Ok(report) => {
            HermesCleanupOutcome::from_report(context, &report).report_if_unclean();
            report
        }
        Err(_) => {
            HermesCleanupOutcome::failed(context).report_if_unclean();
            HermesCleanupReport {
                matched: Vec::new(),
                sigterm_sent: 0,
                sigkill_sent: 0,
                residual: Vec::new(),
                platform_supported: cfg!(target_os = "linux"),
                elapsed: Duration::ZERO,
            }
        }
    }
}

/// Covers the gap before an active turn owns teardown and notification
/// writes cancelled while the upstream prompt completes independently.
struct HermesWriteGuard<'a>(Option<&'a Arc<HermesAdapterInner>>);
impl Drop for HermesWriteGuard<'_> {
    fn drop(&mut self) {
        if let Some(inner) = self.0 {
            inner.start_teardown();
        }
    }
}

struct HermesAdapterInner {
    probe_identity: Option<String>,
    bot_memory: Option<clowder_protocol::BotMemory>,
    worker: crate::adapter::CleanupWorker,
    client: AcpClient,
    allowed_directories: Vec<PathBuf>,
    hermes_home: PathBuf,
    broker: TokioMutex<Option<HermesBroker>>,
    state: TokioMutex<HermesState>,
    ledger: TokioMutex<ReplayLedger>,
    /// Serialises whole `load_and_verify` runs (adapter = one session), so the
    /// read-only consistency check and the compare-and-set commit of one load
    /// can never interleave with another; the ledger CAS is scoped to this
    /// adapter instance (the ledger is read from disk once at launch, no
    /// cross-process re-read or `flock`).
    load_gate: TokioMutex<()>,
    teardown_started: std::sync::atomic::AtomicBool,
    teardown_complete: std::sync::atomic::AtomicBool,
    teardown_notify: Notify,
    teardown_report: StdMutex<Option<ProcessShutdownReport>>,
    teardown_entry: StdMutex<Option<Arc<HermesPendingCleanup>>>,
    cleanup_context: Option<CleanupContext>,
    /// Generation token for the isolated home. Only the current owner may run
    /// the home-wide cleanup, so a stale generation's `Drop`/teardown never
    /// kills a newer generation that reuses the same deterministic home.
    ownership: HomeOwnership,
    /// Set once complete teardown converged.
    torn_down: std::sync::atomic::AtomicBool,
    permission_wait: Duration,
    prompt_timeout: Duration,
    question_mode: QuestionMode,
}

/// Per-session Hermes adapter. Kept under the historical `HermesStubFactory`
/// registration name in `acp::mod` so the shared registry registration from
/// #92 stays untouched.
pub struct HermesAdapter {
    inner: Arc<HermesAdapterInner>,
}

impl Drop for HermesAdapter {
    /// An adapter dropped without an explicit teardown (ChatService replaced
    /// or discarded it) starts the same gated, owner-checked background
    /// teardown as every other path. The teardown thread owns an `Arc` to the
    /// inner state until cleanup converges, so a dropped or aborted caller can
    /// never leave the session gateway orphaned.
    fn drop(&mut self) {
        self.inner.client.close_stdin();
        if self
            .inner
            .teardown_complete
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            return;
        }
        self.inner.start_teardown();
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

    /// Every persisted session with its canonical cwd, across bounded pages.
    async fn list_sessions(&self) -> Result<Vec<(String, PathBuf)>, AdapterError> {
        let mut sessions: Vec<(String, PathBuf)> = Vec::new();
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
            let Some(Value::Array(entries)) = object.get("sessions") else {
                return Err(AdapterError::Protocol(
                    "hermes session/list is missing sessions".into(),
                ));
            };
            for entry in entries {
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
                sessions.push((session_id.to_owned(), canonical));
            }
            let next_cursor = match object.get("nextCursor") {
                None | Some(Value::Null) => return Ok(sessions),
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

    async fn list_session_cwd(
        &self,
        native_session_id: &str,
    ) -> Result<Option<PathBuf>, AdapterError> {
        Ok(self
            .list_sessions()
            .await?
            .into_iter()
            .find(|(session_id, _)| session_id == native_session_id)
            .map(|(_, cwd)| cwd))
    }

    fn capabilities(&self, configs: &[ConfigOptionSpec]) -> AdapterCapabilities {
        hermes_capabilities(
            configs,
            self.inner.question_mode,
            self.inner.client.load_session_supported(),
        )
    }

    /// Fail closed on the load/adopt path, remembering the private diagnostic.
    async fn fail_load(&self, diagnostic: RecoveryDiagnostic) -> AdapterError {
        self.inner.state.lock().await.last_diagnostic = Some(diagnostic.code());
        diagnostic.into_load_error()
    }

    /// Fail closed on the `recover_turn` path, remembering the diagnostic.
    async fn fail_recovery(&self, diagnostic: RecoveryDiagnostic) -> AdapterError {
        self.inner.state.lock().await.last_diagnostic = Some(diagnostic.code());
        diagnostic.into_recovery_error()
    }

    async fn note_diagnostic(&self, code: &'static str) {
        self.inner.state.lock().await.last_diagnostic = Some(code);
    }

    /// Refuse a session that is bound but quarantined, or not bound at all.
    async fn bound_session(&self, native_session_id: &str) -> Result<SessionBinding, AdapterError> {
        let state = self.inner.state.lock().await;
        if state.quarantine.is_quarantined(native_session_id) {
            return Err(RecoveryDiagnostic::SessionMappingMissing.into_load_error());
        }
        state
            .bindings
            .get(native_session_id)
            .cloned()
            .ok_or_else(|| {
                AdapterError::SessionNotOwned("hermes session is not owned by this adapter".into())
            })
    }

    async fn probe_directory_impl(
        &self,
        directory: &Path,
    ) -> Result<AdapterDirectoryProbe, AdapterError> {
        let canonical = self.canonical_directory(directory).await?;
        // Recovery only needs the live initialize capabilities here. Never
        // create a probe session inside a memory-bound chat home.
        if self.inner.bot_memory.is_some() {
            return Ok(AdapterDirectoryProbe {
                models: Vec::new(),
                capabilities: Some(self.capabilities(&[])),
            });
        }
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
                capabilities: Some(self.capabilities(&configs)),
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

    fn new_binding(
        directory: PathBuf,
        model: ModelSelection,
        config_options: Vec<ConfigOptionSpec>,
    ) -> SessionBinding {
        SessionBinding {
            directory,
            model,
            config_options,
            turns: 0,
            turns_since_load: 0,
            last_replay: None,
            last_replay_truncated: false,
        }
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
        let finished = self
            .finish_created_session(
                &reply.result,
                &request.model,
                &directory_text,
                &request.config_options,
            )
            .await;
        let (session_id, configs) = match finished {
            Ok(finished) => finished,
            Err(error) => {
                self.quarantine_created_session(&reply.result).await;
                return Err(error);
            }
        };
        {
            let mut state = self.inner.state.lock().await;
            if state.quarantine.is_quarantined(&session_id) {
                return Err(RecoveryDiagnostic::SessionMappingMissing.into_load_error());
            }
            state.bindings.insert(
                session_id.clone(),
                Self::new_binding(canonical, request.model.clone(), configs.clone()),
            );
        }
        let info = SessionInfo {
            id: session_id,
            model: Some(ModelRef {
                provider_id: HERMES_PROVIDER_ID.to_owned(),
                id: request.model.id.clone(),
                variant: Some(request.model.variant.clone()),
            }),
            location_directory: Some(directory_text),
            title: None,
            outcome: None,
        };
        Ok(SessionCreateOutcome {
            info,
            capabilities: Some(self.capabilities(&configs)),
        })
    }

    /// Shared tail of `session/new`/`session/fork`: validate the returned
    /// session id and catalog, confirm the selected model and return the
    /// confirmed config options.
    /// A `session/new`/`session/fork` that answered ok but could not be
    /// finished (catalog/model/setter failure) left a session upstream whose
    /// zero side effects cannot be proven: quarantine it so no later
    /// load/resume/prompt touches it (S4). Nothing is ever sent for it.
    async fn quarantine_created_session(&self, result: &Value) {
        let Some(session_id) = result
            .get("sessionId")
            .and_then(Value::as_str)
            .filter(|session_id| valid_text(session_id, MAX_MODEL_STRING_CHARS))
        else {
            return;
        };
        let mut state = self.inner.state.lock().await;
        state.quarantine.quarantine(session_id);
        state.last_diagnostic = Some(RecoveryDiagnostic::SessionMappingMissing.code());
    }

    async fn finish_created_session(
        &self,
        result: &Value,
        model: &ModelSelection,
        _directory_text: &str,
        overrides: &[ConfigOptionOverride],
    ) -> Result<(String, Vec<ConfigOptionSpec>), AdapterError> {
        let Some(object) = result.as_object() else {
            return Err(AdapterError::Protocol(
                "hermes session result is malformed".into(),
            ));
        };
        let Some(session_id) = object.get("sessionId").and_then(Value::as_str) else {
            return Err(AdapterError::Protocol(
                "hermes session is missing sessionId".into(),
            ));
        };
        if !valid_text(session_id, MAX_MODEL_STRING_CHARS) {
            return Err(AdapterError::Protocol(
                "hermes session returned an invalid sessionId".into(),
            ));
        }
        let session_id = session_id.to_owned();
        let (models, configs) = self.parse_catalog(result)?;
        if models.is_empty() {
            return Err(AdapterError::ModelUnavailable {
                model: model.display(),
                detail: "hermes advertised no models".into(),
            });
        }
        validate_model_against_catalog(model, &models)?;
        let current_model_id = result
            .pointer("/models/currentModelId")
            .and_then(Value::as_str);
        let configs = self
            .ensure_model_and_variant(&session_id, configs, model, &models, current_model_id)
            .await?;
        let configs = self
            .apply_overrides(&session_id, configs, overrides)
            .await?;
        Ok((session_id, configs))
    }

    /// Shared verification path for `session/load` and `session/resume`
    /// (R3/D7). Cross-cwd requests are refused before anything is sent; the
    /// response never carries `sessionId` on Hermes 1.0.0, so the requested id
    /// stays the binding unless the response names a different one; any
    /// compaction evidence, zero replay, replay gap, duplicate item or
    /// inconsistent repeated load fails closed into `NeedsVerification`.
    async fn load_and_verify(
        &self,
        method: &str,
        native_session_id: &str,
        canonical: &Path,
        directory_text: &str,
        model: &ModelSelection,
    ) -> Result<(AdapterCapabilities, Vec<Value>), AdapterError> {
        // One load at a time per adapter: the check below and the CAS commit
        // at the end belong to the same critical section.
        let _load = self.inner.load_gate.lock().await;
        if !self.inner.client.load_session_supported() {
            return Err(AdapterError::Unsupported(
                "hermes session/load is not advertised".into(),
            ));
        }
        if !valid_text(native_session_id, MAX_MODEL_STRING_CHARS) {
            return Err(AdapterError::SessionNotOwned(
                "hermes native session id is invalid".into(),
            ));
        }
        let session_hash = session_id_sha256(native_session_id);
        let ledger_knows_session = self.inner.ledger.lock().await.has_session(&session_hash);
        let local_binding = {
            let state = self.inner.state.lock().await;
            if state.quarantine.is_quarantined(native_session_id) {
                return Err(RecoveryDiagnostic::SessionMappingMissing.into_load_error());
            }
            state.bindings.get(native_session_id).cloned()
        };
        let fresh = local_binding.is_none();
        if let Some(binding) = &local_binding {
            if binding.directory != canonical {
                return Err(AdapterError::SessionBindingChanged(
                    "hermes session cwd binding changed".into(),
                ));
            }
        } else {
            match self.list_session_cwd(native_session_id).await? {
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
                method,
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
                "hermes session load result is malformed".into(),
            ));
        };
        match object.get("sessionId") {
            None | Some(Value::Null) => {
                // Hermes 1.0.0 omits sessionId; bind to the requested id.
            }
            Some(Value::String(returned)) if returned == native_session_id => {}
            Some(Value::String(_)) => {
                return Err(AdapterError::SessionBindingChanged(
                    "hermes session load returned a different session id".into(),
                ));
            }
            Some(_) => {
                return Err(AdapterError::Protocol(
                    "hermes session load returned an invalid session id".into(),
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
                "hermes session load provenance does not match".into(),
            ));
        }
        // In-place compaction keeps depth 0 but is still compaction: the
        // replay summary flag below catches it. Depth > 0 or a continuation
        // kind is the legacy rotation shape and fails closed here.
        match reply
            .result
            .pointer("/_meta/hermes/sessionProvenance/compressionDepth")
        {
            None | Some(Value::Null) => {}
            Some(depth) if depth.as_u64() == Some(0) => {}
            Some(_) => {
                return Err(self
                    .fail_load(RecoveryDiagnostic::HistoryCompactionDepth)
                    .await);
            }
        }
        match reply
            .result
            .pointer("/_meta/hermes/sessionProvenance/sessionKind")
        {
            None | Some(Value::Null) => {}
            Some(Value::String(kind)) if kind == "root" => {}
            Some(_) => {
                return Err(self
                    .fail_load(RecoveryDiagnostic::HistoryCompactionContinuation)
                    .await);
            }
        }
        let summary = match analyze_replay(&reply.replay_frames, reply.replay_truncated) {
            Ok(summary) => summary,
            Err(diagnostic) => return Err(self.fail_load(diagnostic).await),
        };
        let local_turns = local_binding
            .as_ref()
            .map(|binding| binding.turns)
            .unwrap_or(0);
        let expected_replay = fresh || local_turns > 0 || ledger_knows_session;
        if reply.replay_updates == 0 && expected_replay {
            return Err(self.fail_load(RecoveryDiagnostic::HistoryZeroReplay).await);
        }
        if let Some(binding) = &local_binding
            && (summary.segments.len() as u32) < binding.turns
        {
            return Err(self.fail_load(RecoveryDiagnostic::HistoryReplayGap).await);
        }
        // A repeated load without any turn in between must replay the same
        // items; a changed fingerprint there is an inconsistent duplicate load.
        // This comparison is read-only: the verified baseline fingerprint is
        // committed only after every check below passed, so a rejected load
        // never replaces it (a retry with the same deviant replay fails again
        // instead of fail-opening).
        let (consistency, baseline) = {
            let ledger = self.inner.ledger.lock().await;
            (
                ledger.check_load(&session_hash, &summary.fingerprint),
                ledger.load_baseline(&session_hash),
            )
        };
        if consistency == LoadConsistency::Changed
            && let Some(binding) = &local_binding
            && binding.turns_since_load == 0
        {
            return Err(self
                .fail_load(RecoveryDiagnostic::HistoryInconsistentLoad)
                .await);
        }
        let entries = parse_models_field(&reply.result)?;
        let mut configs = parse_config_options_field(&reply.result)?;
        let models = match entries.as_deref() {
            Some(entries) => {
                if entries.is_empty() {
                    return Err(AdapterError::ModelUnavailable {
                        model: model.display(),
                        detail: "hermes session load advertised no models".into(),
                    });
                }
                build_model_options(entries, &configs)
            }
            None => Vec::new(),
        };
        if !models.is_empty() {
            validate_model_against_catalog(model, &models)?;
            let current_model_id = reply
                .result
                .pointer("/models/currentModelId")
                .and_then(Value::as_str);
            configs = self
                .ensure_model_and_variant(
                    native_session_id,
                    configs,
                    model,
                    &models,
                    current_model_id,
                )
                .await?;
        }
        let turns = if fresh {
            summary.segments.len() as u32
        } else {
            local_turns.max(summary.segments.len() as u32)
        };
        let caps = self.capabilities(&configs);
        // Every check passed: commit the verified fingerprint as a CAS against
        // the baseline observed above. A changed fingerprint is only
        // accepted when a turn happened since the last verified load (or for
        // a fresh adapter generation, which has no local turn count); the
        // ledger refuses anything else without writing, and that refusal is
        // `NeedsVerification(history_incomplete)`. Only a load with a
        // non-empty replay marks the session as having history.
        let allow_change = local_binding
            .as_ref()
            .is_none_or(|binding| binding.turns_since_load > 0);
        let committed = self.inner.ledger.lock().await.commit_load(
            &session_hash,
            &summary.fingerprint,
            reply.replay_updates > 0,
            baseline.as_deref(),
            allow_change,
        );
        match committed {
            Ok(LoadConsistency::Changed) if !allow_change => {
                return Err(self
                    .fail_load(RecoveryDiagnostic::HistoryInconsistentLoad)
                    .await);
            }
            Ok(_) => {}
            Err(_) => {
                // Baseline moved under us or an unexpected change: the ledger
                // is untouched, the binding is not written.
                return Err(self
                    .fail_load(RecoveryDiagnostic::HistoryInconsistentLoad)
                    .await);
            }
        }
        {
            let mut state = self.inner.state.lock().await;
            state.bindings.insert(
                native_session_id.to_owned(),
                SessionBinding {
                    directory: canonical.to_path_buf(),
                    model: model.clone(),
                    config_options: configs,
                    turns,
                    turns_since_load: 0,
                    last_replay: Some(reply.replay_frames.clone()),
                    last_replay_truncated: reply.replay_truncated,
                },
            );
        }
        Ok((caps, reply.replay_frames))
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
        let canonical = self.canonical_directory(&request.directory).await?;
        let Some(directory_text) = canonical.to_str().map(ToOwned::to_owned) else {
            return Err(AdapterError::InvalidDirectory(
                "directory is not valid UTF-8".into(),
            ));
        };
        let mut loading = HermesWriteGuard(Some(&self.inner));
        let result = self
            .load_and_verify(
                "session/load",
                &request.native_session_id,
                &canonical,
                &directory_text,
                &request.model,
            )
            .await;
        if !self.inner.client.is_closed() {
            loading.0 = None;
        }
        let (caps, _) = result?;
        Ok(Some(caps))
    }

    /// `session/resume` is load-shaped on Hermes 1.0.0 (no `sessionId`, full
    /// replay, repeatable). It shares the verified load path so a different
    /// cwd is refused before anything is sent and the same replay checks apply.
    pub async fn resume_session(
        &self,
        request: SessionAdoptRequest,
    ) -> Result<Option<AdapterCapabilities>, AdapterError> {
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
        let (caps, _) = self
            .load_and_verify(
                "session/resume",
                &request.native_session_id,
                &canonical,
                &directory_text,
                &request.model,
            )
            .await?;
        Ok(Some(caps))
    }

    /// `session/fork` (R4). The canonical cwd is validated before anything is
    /// sent. A fork that errors upstream may still have created a child, so
    /// `session/list` is compared before/after: any new id that is not the
    /// verified child is quarantined and the fork fails with
    /// `session_mapping_missing` because zero side effects can no longer be
    /// proven. No remote close/delete RPC is ever attempted.
    pub async fn fork_session(
        &self,
        request: HermesForkRequest,
    ) -> Result<SessionCreateOutcome, AdapterError> {
        validate_model_shape(&request.model)?;
        let parent = request.parent_session_id.clone();
        self.bound_session(&parent).await?;
        let canonical = self.canonical_directory(&request.directory).await?;
        let Some(directory_text) = canonical.to_str().map(ToOwned::to_owned) else {
            return Err(AdapterError::InvalidDirectory(
                "directory is not valid UTF-8".into(),
            ));
        };
        let before = self.list_sessions().await?;
        let before_ids: Vec<String> = before.iter().map(|(id, _)| id.clone()).collect();
        let reply = match self
            .request(
                "session/fork",
                json!({
                    "sessionId": parent,
                    "cwd": directory_text,
                    "mcpServers": [],
                }),
                HERMES_SESSION_TIMEOUT,
            )
            .await
        {
            Ok(reply) => reply,
            Err(error) => {
                let after = self.list_sessions().await.ok();
                let orphans = after
                    .as_ref()
                    .map(|after| {
                        new_session_ids(
                            &before_ids,
                            &after.iter().map(|(id, _)| id.clone()).collect::<Vec<_>>(),
                        )
                    })
                    .unwrap_or_default();
                let mut state = self.inner.state.lock().await;
                for id in &orphans {
                    state.quarantine.quarantine(id);
                }
                if orphans.is_empty() && after.is_some() {
                    // Nothing new upstream: the error itself is the verdict.
                    return Err(error);
                }
                state.last_diagnostic = Some(RecoveryDiagnostic::SessionMappingMissing.code());
                return Err(RecoveryDiagnostic::SessionMappingMissing.into_load_error());
            }
        };
        let finished = self
            .finish_created_session(&reply.result, &request.model, &directory_text, &[])
            .await;
        let (child, configs) = match finished {
            Ok(finished) => finished,
            Err(error) => {
                self.quarantine_created_session(&reply.result).await;
                return Err(error);
            }
        };
        if child == parent {
            return Err(AdapterError::Protocol(
                "hermes session/fork returned the parent session id".into(),
            ));
        }
        let after = self.list_sessions().await?;
        let orphans: Vec<String> = new_session_ids(
            &before_ids,
            &after.iter().map(|(id, _)| id.clone()).collect::<Vec<_>>(),
        )
        .into_iter()
        .filter(|id| id != &child)
        .collect();
        {
            let mut state = self.inner.state.lock().await;
            for id in &orphans {
                state.quarantine.quarantine(id);
            }
            if !orphans.is_empty() {
                // Extra ids mean the fork's side effects are not provable:
                // the child itself is quarantined too, never adopted.
                state.quarantine.quarantine(&child);
                state.last_diagnostic = Some(RecoveryDiagnostic::SessionMappingMissing.code());
                return Err(RecoveryDiagnostic::SessionMappingMissing.into_load_error());
            }
            state.bindings.insert(
                child.clone(),
                Self::new_binding(canonical, request.model.clone(), configs.clone()),
            );
        }
        let info = SessionInfo {
            id: child,
            model: Some(ModelRef {
                provider_id: HERMES_PROVIDER_ID.to_owned(),
                id: request.model.id.clone(),
                variant: Some(request.model.variant.clone()),
            }),
            location_directory: Some(directory_text),
            title: None,
            outcome: None,
        };
        Ok(SessionCreateOutcome {
            info,
            capabilities: Some(self.capabilities(&configs)),
        })
    }

    /// `session/close` answers `{}` and closes nothing on Hermes 1.0.0, so the
    /// capability is fixed `UNSUPPORTED`: the method is never sent.
    pub async fn close_session(&self, _native_session_id: &str) -> Result<(), AdapterError> {
        Err(AdapterError::Unsupported(
            "hermes session/close is not supported".into(),
        ))
    }

    async fn open_turn_impl(
        &self,
        native_session_id: &str,
        request: TurnRequest,
    ) -> Result<Box<dyn AdapterTurn>, AdapterError> {
        validate_model_shape(&request.model)?;
        let turn_deadline = Instant::now() + self.inner.prompt_timeout;
        let binding = self.bound_session(native_session_id).await?;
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
        let mut opening = HermesWriteGuard(Some(&self.inner));
        let configs = self
            .apply_overrides(
                native_session_id,
                binding.config_options.clone(),
                &request.config_options,
            )
            .await;
        if configs.is_err() && !self.inner.client.is_closed() {
            // Local validation errors leave the transport reusable.
            opening.0 = None;
        }
        let configs = configs?;
        // Baseline of processes attributed to this home before the prompt is
        // sent: everything that exists now (agent, gateway, supervisor,
        // leftovers of earlier turns) is protected from turn-scoped cleanup.
        let hermes_home = self.inner.hermes_home.clone();
        let baseline =
            tokio::task::spawn_blocking(move || GatewayOwnership::scan(&hermes_home).processes)
                .await
                .map(|processes| {
                    processes
                        .into_iter()
                        .map(|process| (process.pid, process.starttime))
                        .collect()
                })
                .unwrap_or_default();
        let turn = self
            .inner
            .client
            .begin_turn_until(
                "session/prompt",
                json!({
                    "sessionId": native_session_id,
                    "prompt": [{
                        "type": "text",
                        "text": request.text,
                    }],
                }),
                Some(turn_deadline),
            )
            .await
            .map_err(map_acp_error)?;
        let turn_handle = NativeTurnHandle::new(format!("hermes-turn-{}", turn.response_id()));
        let cancel = Arc::new(CancelTracker::new());
        {
            let mut state = self.inner.state.lock().await;
            if let Some(binding) = state.bindings.get_mut(native_session_id) {
                binding.config_options = configs;
                binding.turns_since_load = binding.turns_since_load.saturating_add(1);
            }
            state
                .active_cancels
                .insert(turn_handle.as_str().to_owned(), Arc::clone(&cancel));
        }
        let assistant_message_id = format!("hermes-msg-{}", turn.response_id());
        let ctx = TurnContext {
            inner: Arc::clone(&self.inner),
            turn_handle: turn_handle.as_str().to_owned(),
            cancel,
            baseline,
            user_sha256: text_sha256(&request.text),
            user_chars: request.text.chars().count(),
            permission_wait: self.inner.permission_wait,
            workspace: binding.directory.clone(),
        };
        opening.0 = None;
        Ok(Box::new(HermesActiveTurn::new(
            turn,
            native_session_id.to_owned(),
            turn_handle,
            assistant_message_id,
            ctx,
            turn_deadline,
        )) as Box<dyn AdapterTurn>)
    }

    /// `session/cancel` is a no-response notification (R1). The single winner
    /// of `Running→Cancelling` sends it once; the terminal is observed from the
    /// original `session/prompt` response (`stopReason=cancelled`), never from
    /// the notification. Unknown/finished turns report `false` (not active).
    async fn interrupt_impl(
        &self,
        native_session_id: &str,
        turn_handle: &NativeTurnHandle,
    ) -> Result<bool, AdapterError> {
        self.bound_session(native_session_id).await?;
        let tracker = {
            let state = self.inner.state.lock().await;
            state.active_cancels.get(turn_handle.as_str()).cloned()
        };
        let Some(tracker) = tracker else {
            return Ok(false);
        };
        if tracker.phase() == CancelPhase::Terminal {
            return Ok(false);
        }
        let first = tracker.request_cancel();
        // ADR-0018: once the turn is stopping, no user decision may reach the
        // agent. Drop every pending interaction of this turn before the
        // cancel notification goes out (and again on repeated stops, in case
        // a late server request slipped in); later replies fail with
        // `InteractionNotPending` and never touch the wire.
        {
            let mut state = self.inner.state.lock().await;
            state
                .pending
                .retain(|_, pending| pending.turn_handle != turn_handle.as_str());
            state.turn_request_ids.remove(turn_handle.as_str());
        }
        if first {
            let mut sending = HermesWriteGuard(Some(&self.inner));
            self.inner
                .client
                .notify(
                    "session/cancel",
                    Some(json!({"sessionId": native_session_id})),
                )
                .await
                .map_err(map_acp_error)?;
            sending.0 = None;
        }
        Ok(true)
    }

    async fn get_permission_impl(
        &self,
        native_session_id: &str,
        request_id: &str,
    ) -> Result<PermissionRequest, AdapterError> {
        let state = self.inner.state.lock().await;
        if !state.bindings.contains_key(native_session_id) {
            return Err(AdapterError::SessionNotOwned(
                "hermes session is not owned by this adapter".into(),
            ));
        }
        match state.pending.get(request_id) {
            Some(PendingInteraction {
                session_id,
                kind: PendingKind::Permission { request, .. },
                ..
            }) if session_id == native_session_id => Ok(request.clone()),
            _ => Err(AdapterError::InteractionNotPending),
        }
    }

    /// Apply a permission decision: exactly one reply per server request. The
    /// decision is validated against the pending entry first (an unsupported
    /// decision leaves it pending for a valid one), then the entry is claimed
    /// before the wire write so a concurrent second reply fails with
    /// `InteractionNotPending` instead of replying twice.
    async fn reply_permission_impl(
        &self,
        native_session_id: &str,
        request_id: &str,
        decision: PermissionDecision,
        _message: Option<&str>,
    ) -> Result<(), AdapterError> {
        // Validation and removal happen in one state-lock critical section:
        // an invalid decision leaves the entry pending, a valid one removes
        // it before any wire write, and the reply only uses the registered
        // `wire_id` of that entry.
        let (pending, result) = {
            let mut state = self.inner.state.lock().await;
            let result = {
                let pending = state.pending_reply_target(native_session_id, request_id)?;
                let PendingKind::Permission { options, .. } = &pending.kind else {
                    return Err(AdapterError::InteractionNotPending);
                };
                permission_decision_result(options, decision)?
            };
            let pending = state
                .pending
                .remove(request_id)
                .expect("pending entry validated under the same lock");
            (pending, result)
        };
        self.inner
            .client
            .reply_result_async(&pending.wire_id, result)
            .await
            .map_err(map_acp_error)
    }

    /// Snapshot of the pending entry for `(session, id)` without claiming it.
    async fn peek_pending(
        &self,
        native_session_id: &str,
        public_id: &str,
    ) -> Result<PendingKind, AdapterError> {
        let state = self.inner.state.lock().await;
        if !state.bindings.contains_key(native_session_id) {
            return Err(AdapterError::SessionNotOwned(
                "hermes session is not owned by this adapter".into(),
            ));
        }
        match state.pending.get(public_id) {
            Some(pending) if pending.session_id == native_session_id => Ok(pending.kind.clone()),
            _ => Err(AdapterError::InteractionNotPending),
        }
    }

    async fn get_form_impl(
        &self,
        native_session_id: &str,
        form_id: &str,
    ) -> Result<FormDetail, AdapterError> {
        let info = match self.peek_pending(native_session_id, form_id).await? {
            PendingKind::Card { info, .. } => info,
            PendingKind::Elicitation { form } => form.info,
            PendingKind::Permission { .. } => {
                return Err(AdapterError::InteractionNotPending);
            }
        };
        Ok(FormDetail {
            info,
            state: FormState::Pending,
        })
    }

    /// Answer a clarify question: exactly one reply per server request. An
    /// answer outside the offered choices is refused without claiming, so the
    /// form stays pending and nothing is answered upstream.
    async fn reply_form_impl(
        &self,
        native_session_id: &str,
        form_id: &str,
        answer: serde_json::Map<String, Value>,
    ) -> Result<(), AdapterError> {
        let (pending, result) = {
            let mut state = self.inner.state.lock().await;
            let result = {
                let pending = state.pending_reply_target(native_session_id, form_id)?;
                match &pending.kind {
                    PendingKind::Card { options, .. } => {
                        // Exactly one answer for the single question field,
                        // aligned with the elicitation branch.
                        if answer.len() != 1 {
                            return Err(AdapterError::Unsupported(
                                "hermes clarify answer must have exactly one field".into(),
                            ));
                        }
                        let value = answer
                            .get(crate::acp::interaction::QUESTION_FIELD_KEY)
                            .and_then(Value::as_str)
                            .ok_or_else(|| {
                                AdapterError::Unsupported("hermes clarify answer is invalid".into())
                            })?;
                        permission_card_reply(options, value)?
                    }
                    PendingKind::Elicitation { form } => {
                        elicitation_accept_result(&form.values, &answer)?
                    }
                    PendingKind::Permission { .. } => {
                        return Err(AdapterError::InteractionNotPending);
                    }
                }
            };
            let pending = state
                .pending
                .remove(form_id)
                .expect("pending entry validated under the same lock");
            (pending, result)
        };
        self.inner
            .client
            .reply_result_async(&pending.wire_id, result)
            .await
            .map_err(map_acp_error)
    }

    async fn cancel_form_impl(
        &self,
        native_session_id: &str,
        form_id: &str,
        _message: Option<&str>,
    ) -> Result<(), AdapterError> {
        let (pending, result) = {
            let mut state = self.inner.state.lock().await;
            let result = {
                let pending = state.pending_reply_target(native_session_id, form_id)?;
                match &pending.kind {
                    PendingKind::Card { skip_option_id, .. } => {
                        permission_card_skip(skip_option_id.as_deref())
                    }
                    PendingKind::Elicitation { .. } => elicitation_decline_result(),
                    PendingKind::Permission { .. } => {
                        return Err(AdapterError::InteractionNotPending);
                    }
                }
            };
            let pending = state
                .pending
                .remove(form_id)
                .expect("pending entry validated under the same lock");
            (pending, result)
        };
        self.inner
            .client
            .reply_result_async(&pending.wire_id, result)
            .await
            .map_err(map_acp_error)
    }

    /// `recover_turn` (R1/R3): only a turn whose cancellation is recorded in
    /// the persisted ledger can be recovered. Its replayed `user`/`tool(failed)`
    /// records are projected at most once; an already projected turn is
    /// skipped without re-prompting or re-emitting tool events. Anything else
    /// (no record, missing/duplicate/mismatched replay, assistant body,
    /// completed tool) is `NeedsVerification(history_incomplete)`.
    async fn recover_turn_impl(
        &self,
        native_session_id: &str,
        turn_handle: &NativeTurnHandle,
    ) -> Result<TurnResult, AdapterError> {
        let binding = self.bound_session(native_session_id).await?;
        if !self.inner.client.load_session_supported() {
            return Err(AdapterError::Unsupported(
                "hermes session/load is not advertised".into(),
            ));
        }
        let session_hash = session_id_sha256(native_session_id);
        let record = self
            .inner
            .ledger
            .lock()
            .await
            .cancelled(&session_hash, turn_handle.as_str())
            .cloned();
        let Some(record) = record else {
            return Err(self
                .fail_recovery(RecoveryDiagnostic::HistoryIncomplete)
                .await);
        };
        // A turn whose bounded cleanup left processes behind is never
        // recovered: its recorded tools may still be running.
        if record.residual {
            return Err(self
                .fail_recovery(RecoveryDiagnostic::ProcessResidual)
                .await);
        }
        let (frames, truncated) = match (&binding.last_replay, binding.turns_since_load) {
            (Some(frames), 0) => (frames.clone(), binding.last_replay_truncated),
            _ => {
                let canonical = binding.directory.clone();
                let Some(directory_text) = canonical.to_str().map(ToOwned::to_owned) else {
                    return Err(AdapterError::InvalidDirectory(
                        "directory is not valid UTF-8".into(),
                    ));
                };
                let (_, frames) = self
                    .load_and_verify(
                        "session/load",
                        native_session_id,
                        &canonical,
                        &directory_text,
                        &binding.model,
                    )
                    .await?;
                (frames, false)
            }
        };
        let summary = match analyze_replay(&frames, truncated) {
            Ok(summary) => summary,
            Err(diagnostic) => return Err(self.fail_recovery(diagnostic).await),
        };
        match match_cancelled_turn(&summary, &record) {
            Ok(CancelledTurnProjection::AlreadyProjected) => {
                // Already projected once (live or by an earlier recovery):
                // not recoverable again. The caller must not write another
                // terminal for it, so this is an error, never a `TurnResult`.
                return Err(self
                    .fail_recovery(RecoveryDiagnostic::CancelledTurnAlreadyProjected)
                    .await);
            }
            Ok(CancelledTurnProjection::Project { tools }) => {
                // Atomic claim of the single projection right (persisted
                // first). Concurrent recoveries see `AlreadyProjected`; a
                // ledger write failure tears the session down instead of
                // projecting without a persisted counterpart.
                let claim = self
                    .inner
                    .ledger
                    .lock()
                    .await
                    .claim_projection(&session_hash, turn_handle.as_str());
                match claim {
                    Ok(Some(ProjectionClaim::Claimed)) => {}
                    Ok(Some(ProjectionClaim::AlreadyProjected)) | Ok(None) => {
                        return Err(self
                            .fail_recovery(RecoveryDiagnostic::CancelledTurnAlreadyProjected)
                            .await);
                    }
                    Ok(Some(ProjectionClaim::Residual)) => {
                        return Err(self
                            .fail_recovery(RecoveryDiagnostic::ProcessResidual)
                            .await);
                    }
                    Err(_) => {
                        self.inner.teardown().await;
                        self.note_diagnostic("ledger_unavailable").await;
                        return Err(AdapterError::Unsupported(
                            "hermes recovery requires verification: ledger_unavailable".into(),
                        ));
                    }
                }
                Ok(TurnResult {
                    session_id: native_session_id.to_owned(),
                    inbox_id: turn_handle.as_str().to_owned(),
                    status: TurnStatus::Interrupted {
                        reason: "user".into(),
                    },
                    final_texts: Vec::new(),
                    deltas: Vec::new(),
                    tools: tools
                        .into_iter()
                        .map(|(id_sha256, kind)| {
                            failed_tool_call(
                                format!("hermes-tool-{id_sha256}"),
                                &record.assistant_message_id,
                                kind,
                            )
                        })
                        .collect(),
                    permissions: Vec::new(),
                    forms: Vec::new(),
                    unknown_events: Vec::new(),
                })
            }
            Err(diagnostic) => return Err(self.fail_recovery(diagnostic).await),
        }
    }

    // ---- inspection seams (fixed codes/counts only; never native ids) ------

    pub fn question_mode(&self) -> QuestionMode {
        self.inner.question_mode
    }

    pub fn permission_wait(&self) -> Duration {
        self.inner.permission_wait
    }

    /// Effective prompt bound (the daemon default, or a shorter injected one).
    pub fn prompt_timeout(&self) -> Duration {
        self.inner.prompt_timeout
    }

    pub async fn last_diagnostic(&self) -> Option<&'static str> {
        self.inner.state.lock().await.last_diagnostic
    }

    pub async fn last_gateway_residual(&self) -> Option<GatewayResidual> {
        self.inner.state.lock().await.last_residual.clone()
    }

    pub async fn replay_ledger_summary(&self) -> crate::acp::recovery::LedgerSummary {
        self.inner.ledger.lock().await.summary()
    }

    pub async fn quarantined_session_count(&self) -> usize {
        self.inner.state.lock().await.quarantine.len()
    }

    pub async fn is_session_quarantined(&self, native_session_id: &str) -> bool {
        self.inner
            .state
            .lock()
            .await
            .quarantine
            .is_quarantined(native_session_id)
    }
}

impl HermesAdapterInner {
    /// Start the single-flight background teardown exactly once. The thread
    /// owns an `Arc` to the inner state for the whole cleanup, so aborting a
    /// caller future or dropping the adapter cannot interrupt or duplicate it.
    fn start_teardown(self: &Arc<Self>) {
        if self
            .teardown_started
            .swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            return;
        }
        let entry = register_hermes_cleanup(Some(self.hermes_home.clone()));
        let completion = entry.completion_handle();
        if let Some(context) = &self.cleanup_context {
            context.register(Arc::clone(&completion));
        }
        if let Some(context) = current_cleanup_context() {
            context.register(Arc::clone(&completion));
        }
        if self.cleanup_context.is_none() && current_cleanup_context().is_none() {
            register_cleanup(Arc::clone(&completion));
        }
        *self
            .teardown_entry
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(Arc::clone(&entry));
        let inner = Arc::clone(self);
        let thread_entry = Arc::clone(&entry);
        struct TeardownFinishGuard {
            inner: Arc<HermesAdapterInner>,
            entry: Arc<HermesPendingCleanup>,
            armed: bool,
        }
        impl Drop for TeardownFinishGuard {
            fn drop(&mut self) {
                if !self.armed {
                    return;
                }
                self.inner
                    .torn_down
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                self.inner
                    .teardown_complete
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                self.inner.teardown_notify.notify_waiters();
                self.entry
                    .complete_if_pending(HermesCleanupOutcome::failed("hermes_teardown"));
            }
        }
        self.worker.submit(move |runtime| {
            let mut finish = TeardownFinishGuard {
                inner: Arc::clone(&inner),
                entry: Arc::clone(&thread_entry),
                armed: true,
            };
            let result = runtime.block_on(inner.teardown_unlocked());
            let outcome = match &result {
                Ok((_, residual)) => HermesCleanupOutcome {
                    context: "hermes_teardown",
                    residual: residual.clone(),
                    platform_supported: cfg!(target_os = "linux"),
                    failed: false,
                },
                Err(_) => HermesCleanupOutcome::failed("hermes_teardown"),
            };
            if let Ok((report, _)) = result {
                *inner
                    .teardown_report
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(report);
            }
            inner
                .torn_down
                .store(true, std::sync::atomic::Ordering::SeqCst);
            inner
                .teardown_complete
                .store(true, std::sync::atomic::Ordering::SeqCst);
            inner.teardown_notify.notify_waiters();
            thread_entry.complete(outcome);
            finish.armed = false;
        });
    }

    /// Single idempotent teardown entry used by every terminal path
    /// (`shutdown`, the `-32601` timeout, prompt timeout, stream failure and
    /// a dropped turn). Starts the background cleanup once and waits for it
    /// to converge; dropping the awaiting future never interrupts cleanup.
    async fn teardown(self: &Arc<Self>) -> ProcessShutdownReport {
        self.start_teardown();
        let entry = self
            .teardown_entry
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        if let Some(entry) = entry {
            // Same completion handle receives async completion or thread
            // failure; waiting on it never touches any process-wide table.
            let _outcome = entry.wait().await;
        } else {
            loop {
                let notified = self.teardown_notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if self
                    .teardown_complete
                    .load(std::sync::atomic::Ordering::SeqCst)
                {
                    break;
                }
                notified.await;
            }
        }
        self.teardown_report
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
            .unwrap_or(ProcessShutdownReport {
                pid: None,
                exited_cleanly_after_eof: false,
                escalated_to_sigterm: false,
                escalated_to_sigkill: false,
                elapsed: Duration::ZERO,
            })
    }

    /// Bounded teardown of this session's whole process tree: agent EOF →
    /// SIGTERM → SIGKILL, then gateway/descendant cleanup by isolated
    /// `HERMES_HOME` and a final residual classification. Never touches other
    /// sessions or the host gateway. Only reachable through [`Self::teardown`].
    async fn teardown_unlocked(&self) -> Result<(ProcessShutdownReport, Vec<u32>), String> {
        // This generation's own agent (its direct child) always goes away.
        let report = self.client.shutdown().await;
        if let Some(broker) = self.broker.lock().await.take() {
            broker.stop().await;
        }
        // The home-wide cleanup and the residual classification belong to the
        // current owner of the home only: a stale generation that is torn
        // down (or dropped) after a newer one took over must neither kill the
        // newer generation's processes nor report on its residual.
        if !self.ownership.is_owner() {
            return Ok((report, Vec::new()));
        }
        let hermes_home = self.hermes_home.clone();
        let generation = self.ownership.generation();
        let residual_home = hermes_home.clone();
        // Already on the dedicated worker. Do not require another OS
        // thread for a sweep when the host is out of thread slots.
        let report_home = cleanup_hermes_home_processes_owned(
            &hermes_home,
            generation,
            HERMES_CLEANUP_TERM_GRACE,
        );
        HermesCleanupOutcome::from_report("hermes_teardown", &report_home).report_if_unclean();
        let cleanup_residual = report_home.residual;
        if !self.ownership.is_owner() {
            return Ok((report, cleanup_residual));
        }
        let residual = classify_residual(&residual_home);
        // Re-check under the state lock: a newer generation may have taken
        // the home while the cleanup ran.
        if self.ownership.is_owner() {
            self.state.lock().await.last_residual = Some(residual);
        }
        Ok((report, cleanup_residual))
    }
}

/// Parameters for `HermesAdapter::fork_session` (`session/fork`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HermesForkRequest {
    pub parent_session_id: String,
    pub directory: PathBuf,
    pub model: ModelSelection,
}

/// Shared per-turn context: the adapter inner, the opaque turn handle, the
/// cancel state machine, the pre-turn process baseline and the redacted user
/// fingerprint used by the persisted replay ledger.
struct TurnContext {
    inner: Arc<HermesAdapterInner>,
    turn_handle: String,
    cancel: Arc<CancelTracker>,
    baseline: Vec<(u32, u64)>,
    user_sha256: String,
    user_chars: usize,
    permission_wait: Duration,
    /// Canonical workspace the session is bound to; the only root upstream
    /// resource paths are ever projected against.
    workspace: PathBuf,
}

struct HermesActiveTurn {
    turn: Option<crate::acp::transport::AcpTurnHandle>,
    session_id: String,
    turn_handle: NativeTurnHandle,
    assistant_message_id: String,
    ctx: TurnContext,
    queue: VecDeque<AdapterEvent>,
    status: Option<TurnStatus>,
    text: String,
    deltas: Vec<TextDelta>,
    final_texts: Vec<TextEnded>,
    /// Tool calls observed live, keyed by the opaque public tool id.
    tools: Vec<ToolCall>,
    ordinal: u64,
    deadline: Instant,
    /// Local bound after the adapter answered a server request with `-32601`
    /// (R2); Hermes otherwise waits for `approvals.timeout` (default 300 s).
    minus_32601_deadline: Option<Instant>,
}

/// Public tool name projected from the ACP `toolCall.kind` (a fixed enum, so
/// no title/command text ever reaches public events).
fn tool_name(kind: Option<&str>) -> String {
    match kind {
        Some(
            "read" | "search" | "edit" | "execute" | "delete" | "fetch" | "other" | "write"
            | "patch" | "think",
        ) => kind.unwrap_or("other").to_owned(),
        _ => "other".to_owned(),
    }
}

impl Drop for HermesActiveTurn {
    /// Safety net for a turn dropped before it reached a terminal (e.g. the
    /// `ChatService` turn timeout): the agent must not keep running an
    /// orphaned prompt and nothing of this turn may stay pending. Starts the
    /// single-flight background teardown synchronously (the thread owns the
    /// inner state until cleanup converges), then clears pending state
    /// asynchronously when a runtime is available.
    fn drop(&mut self) {
        if self.status.is_some() {
            return;
        }
        self.ctx.cancel.mark_terminal();
        self.ctx.inner.client.close_stdin();
        self.ctx.inner.start_teardown();
        let inner = Arc::clone(&self.ctx.inner);
        let turn_handle = self.ctx.turn_handle.clone();
        let cleanup = async move {
            {
                let mut state = inner.state.lock().await;
                state
                    .pending
                    .retain(|_, pending| pending.turn_handle != turn_handle);
                state.active_cancels.remove(&turn_handle);
                state.turn_request_ids.remove(&turn_handle);
            }
            let _ = inner.teardown().await;
        };
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(cleanup);
        }
    }
}

impl HermesActiveTurn {
    fn new(
        turn: crate::acp::transport::AcpTurnHandle,
        session_id: String,
        turn_handle: NativeTurnHandle,
        assistant_message_id: String,
        ctx: TurnContext,
        deadline: Instant,
    ) -> Self {
        Self {
            turn: Some(turn),
            session_id,
            turn_handle,
            assistant_message_id,
            ctx,
            queue: VecDeque::new(),
            status: None,
            text: String::new(),
            deltas: Vec::new(),
            final_texts: Vec::new(),
            tools: Vec::new(),
            ordinal: 0,
            deadline,
            minus_32601_deadline: None,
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

    /// Bookkeeping shared by every terminal path: pending interactions die
    /// with their turn, the cancel tracker closes, and turns that reached a
    /// `stopReason` count as persisted upstream (used for replay-gap checks).
    async fn complete(&mut self, status: TurnStatus) {
        self.clear_pending().await;
        self.ctx.cancel.mark_terminal();
        let persisted = matches!(
            status,
            TurnStatus::Succeeded | TurnStatus::Interrupted { .. }
        );
        let mut state = self.ctx.inner.state.lock().await;
        state.active_cancels.remove(&self.ctx.turn_handle);
        if persisted && let Some(binding) = state.bindings.get_mut(&self.session_id) {
            binding.turns = binding.turns.saturating_add(1);
        }
        drop(state);
        self.finish_terminal(status);
    }

    async fn clear_pending(&self) {
        let turn_handle = self.ctx.turn_handle.clone();
        let mut state = self.ctx.inner.state.lock().await;
        state
            .pending
            .retain(|_, pending| pending.turn_handle != turn_handle);
        state.turn_request_ids.remove(&turn_handle);
    }

    /// Register a surfaced server request as pending. The decision is taken
    /// while the state lock is held so it is atomic with `interrupt`'s pending
    /// sweep and with any other registration: the turn must still be
    /// `Running`, and a normalised raw wire id already registered in this turn
    /// (or a public id already pending) is refused instead of overwriting the
    /// earlier request. The caller answers refused requests with `-32601`;
    /// nothing is registered or recorded for them.
    async fn register_pending(
        &self,
        wire_id: Value,
        wire_id_key: String,
        kind: PendingKind,
    ) -> Result<(), InteractionDiagnostic> {
        let public_id = kind.public_id().to_owned();
        let pending = PendingInteraction {
            turn_handle: self.ctx.turn_handle.clone(),
            wire_id,
            session_id: self.session_id.clone(),
            kind,
        };
        let turn_handle = self.ctx.turn_handle.clone();
        let mut state = self.ctx.inner.state.lock().await;
        // The tracker is re-read under the lock: a concurrent `interrupt`
        // has either already swept this turn's pending entries (and the
        // phase is no longer Running) or sweeps after us and removes this
        // entry too.
        if self.ctx.cancel.phase() != CancelPhase::Running {
            return Err(InteractionDiagnostic::RequestAfterCancel);
        }
        // Both the live pending map and every raw wire id that was already
        // registered in this turn are checked and updated under the same
        // lock: reusing a wire id after its first entry was replied to (or
        // swept), or across interaction types, is refused like a duplicate,
        // never overwriting or re-emitting an event.
        let already_seen = state.turn_wire_id_seen(&turn_handle, &wire_id_key);
        if state.pending.contains_key(&public_id) || already_seen {
            state.last_diagnostic = Some(InteractionDiagnostic::DuplicateRequestId.code());
            return Err(InteractionDiagnostic::DuplicateRequestId);
        }
        state
            .turn_request_ids
            .entry(turn_handle)
            .or_default()
            .insert(wire_id_key);
        state.pending.insert(public_id, pending);
        Ok(())
    }

    /// Refuse a surfaced server request fail-closed and start the local
    /// bounded wait: Hermes keeps the turn open until `approvals.timeout`.
    async fn refuse_server_request(
        &mut self,
        id: &Value,
        diagnostic: InteractionDiagnostic,
    ) -> Result<(), AdapterError> {
        let (code, message) = refused_server_request_error();
        if let Some(turn) = self.turn.as_ref() {
            turn.reply_error_async(id, code, message)
                .await
                .map_err(map_acp_error)?;
        }
        self.start_minus_32601_wait(diagnostic).await;
        Ok(())
    }

    /// Start (or tighten) the local bound after a `-32601`: repeated refusals
    /// never extend an earlier deadline, they only pull it closer.
    async fn start_minus_32601_wait(&mut self, diagnostic: InteractionDiagnostic) {
        let candidate = bounded_wait_after_minus_32601(self.ctx.permission_wait, self.deadline);
        self.minus_32601_deadline = Some(match self.minus_32601_deadline {
            Some(existing) => existing.min(candidate),
            None => candidate,
        });
        self.ctx.inner.state.lock().await.last_diagnostic = Some(diagnostic.code());
    }

    /// The agent moved past the refused request (a valid permission/form was
    /// registered, a tool started or assistant text arrived): the `-32601`
    /// stall bound no longer applies, only the turn deadline does. Otherwise
    /// the user's reading time for a later approval card would be cut short.
    fn recover_from_minus_32601(&mut self) {
        self.minus_32601_deadline = None;
    }

    /// R2 timeout: stop waiting, record `permission_timeout_after_minus_32601`,
    /// end the turn as `Incomplete` (the server then expires pending
    /// interactions) and tear down this session's process tree. Never replies
    /// twice and never produces a tool side effect.
    async fn finish_permission_timeout(&mut self) -> AdapterError {
        self.clear_pending().await;
        self.ctx.cancel.mark_terminal();
        let turn_handle = self.ctx.turn_handle.clone();
        let inner = Arc::clone(&self.ctx.inner);
        inner.state.lock().await.active_cancels.remove(&turn_handle);
        inner.state.lock().await.last_diagnostic =
            Some(InteractionDiagnostic::PermissionTimeoutAfterMinus32601.code());
        self.status = Some(TurnStatus::Incomplete {
            reason: InteractionDiagnostic::PermissionTimeoutAfterMinus32601
                .code()
                .to_owned(),
        });
        self.turn = None;
        inner.teardown().await;
        AdapterError::Unknown("hermes permission wait timed out after -32601".into())
    }

    /// Prompt deadline reached (including after a `session/cancel` the agent
    /// never answered): end the turn `Incomplete`, then the gated teardown
    /// closes the client and runs the bounded cleanup of the whole session
    /// tree so no tool child or gateway outlives the turn.
    async fn fail_timeout(&mut self) -> AdapterError {
        self.complete_without_events("timeout").await;
        self.ctx.inner.teardown().await;
        AdapterError::Unknown("hermes prompt timed out".into())
    }

    /// Stream failure (`Closed`, `Incomplete`, write error, malformed
    /// terminal): the connection is unusable, so end `Incomplete` and tear
    /// the session tree down through the same gated entry.
    async fn fail_stream(&mut self, error: AdapterError) -> AdapterError {
        self.complete_without_events("stream_error").await;
        self.ctx.inner.teardown().await;
        error
    }

    /// R1 terminal for `stopReason=cancelled`: persist the cancelled-turn
    /// ledger entry first, run the bounded cleanup of processes this turn
    /// spawned, then project each unfinished tool as `ToolFailed` followed by
    /// the cancelled terminal exactly once.
    async fn finish_cancelled(&mut self) {
        let record = CancelledTurnRecord {
            turn: self.ctx.turn_handle.clone(),
            session_sha256: session_id_sha256(&self.session_id),
            user_sha256: Some(self.ctx.user_sha256.clone()),
            user_chars: self.ctx.user_chars,
            assistant_message_id: self.assistant_message_id.clone(),
            tools: self
                .tools
                .iter()
                .map(|tool| CancelledToolRecord {
                    id_sha256: tool
                        .id
                        .strip_prefix("hermes-tool-")
                        .unwrap_or(&tool.id)
                        .to_owned(),
                    kind: tool.name.clone(),
                })
                .collect(),
            projected: false,
            residual: false,
        };
        let session_hash = record.session_sha256.clone();
        let turn_handle = self.ctx.turn_handle.clone();
        // Every ledger failure below is a fail-closed terminal *and* a
        // teardown: a cancelled turn whose persisted counterpart cannot be
        // written or claimed must not leave the agent running.
        if self
            .ctx
            .inner
            .ledger
            .lock()
            .await
            .record_cancelled(record)
            .is_err()
        {
            // Without the persisted counterpart the turn can never be
            // verified later; fail closed instead of projecting a terminal.
            self.fail_closed("ledger_unavailable").await;
            return;
        }
        self.ctx.cancel.mark_terminal();
        let hermes_home = self.ctx.inner.hermes_home.clone();
        let baseline = std::mem::take(&mut self.ctx.baseline);
        let cleanup = tokio::task::spawn_blocking(move || {
            cleanup_turn_descendants(
                &hermes_home,
                &baseline,
                HERMES_CANCEL_SETTLE_GRACE,
                HERMES_CANCEL_TERM_GRACE,
            )
        })
        .await
        .ok();
        let residual = cleanup
            .as_ref()
            .is_none_or(|report| !report.residual.is_empty());
        if residual {
            // Record the residual first; if that cannot be persisted the turn
            // is `ledger_unavailable` (also not recoverable). Either way the
            // session tree is torn down so nothing keeps running.
            let recorded = self
                .ctx
                .inner
                .ledger
                .lock()
                .await
                .mark_residual(&session_hash, &turn_handle);
            let reason = if recorded.is_err() {
                "ledger_unavailable"
            } else {
                RecoveryDiagnostic::ProcessResidual.code()
            };
            self.fail_closed(reason).await;
            return;
        }
        // Atomically claim the single projection right *before* any event is
        // queued (state first, then public events). A concurrent recovery that
        // already claimed it, or a failed persist, ends the turn without a
        // projection and tears the session down.
        let claim = self
            .ctx
            .inner
            .ledger
            .lock()
            .await
            .claim_projection(&session_hash, &turn_handle);
        match claim {
            Ok(Some(ProjectionClaim::Claimed)) => {}
            Ok(Some(ProjectionClaim::AlreadyProjected)) | Ok(None) => {
                self.fail_closed(RecoveryDiagnostic::CancelledTurnAlreadyProjected.code())
                    .await;
                return;
            }
            Ok(Some(ProjectionClaim::Residual)) => {
                self.fail_closed(RecoveryDiagnostic::ProcessResidual.code())
                    .await;
                return;
            }
            Err(_) => {
                self.fail_closed("ledger_unavailable").await;
                return;
            }
        }
        for tool in &mut self.tools {
            if tool.state != ToolState::Failed {
                // Keep the `TurnResult` consistent with the emitted events.
                tool.state = ToolState::Failed;
                self.queue.push_back(AdapterEvent::ToolFailed {
                    session_id: self.session_id.clone(),
                    assistant_message_id: self.assistant_message_id.clone(),
                    tool_call_id: tool.id.clone(),
                    error: SafeError::new(SafeErrorCategory::Aborted, None),
                });
            }
        }
        self.complete(TurnStatus::Interrupted {
            reason: "user".into(),
        })
        .await;
    }

    /// `Incomplete` without any public event, plus a teardown of the session
    /// tree: used when the persisted counterpart of a cancelled turn cannot be
    /// written or claimed, so the agent never keeps running an unverifiable
    /// turn.
    async fn fail_closed(&mut self, reason: &'static str) {
        self.complete_without_events(reason).await;
        self.ctx.inner.teardown().await;
        self.ctx.inner.state.lock().await.last_diagnostic = Some(reason);
    }

    /// Terminal without any public event (`Incomplete`): the caller's
    /// `next_event` returns `None` and `ChatService` emits `incomplete`.
    async fn complete_without_events(&mut self, reason: &'static str) {
        self.clear_pending().await;
        self.ctx.cancel.mark_terminal();
        let turn_handle = self.ctx.turn_handle.clone();
        self.ctx
            .inner
            .state
            .lock()
            .await
            .active_cancels
            .remove(&turn_handle);
        self.status = Some(TurnStatus::Incomplete {
            reason: reason.to_owned(),
        });
        self.turn = None;
    }

    fn handle_update(&mut self, params: Value) {
        if params.get("sessionId").and_then(Value::as_str) != Some(self.session_id.as_str()) {
            return;
        }
        let Some(update) = params.get("update").and_then(Value::as_object) else {
            return;
        };
        let Some(kind) = update.get("sessionUpdate").and_then(Value::as_str) else {
            return;
        };
        match kind {
            "agent_message_chunk" => {
                let Some(delta) = chunk_text(update.get("content")) else {
                    return;
                };
                if delta.is_empty() {
                    return;
                }
                self.recover_from_minus_32601();
                self.text.push_str(&delta);
                self.ordinal += 1;
                self.deltas.push(TextDelta {
                    session_id: self.session_id.clone(),
                    assistant_message_id: self.assistant_message_id.clone(),
                    ordinal: self.ordinal,
                    delta: delta.clone(),
                });
                self.queue.push_back(AdapterEvent::TextDelta {
                    session_id: self.session_id.clone(),
                    assistant_message_id: self.assistant_message_id.clone(),
                    ordinal: self.ordinal,
                    delta,
                });
            }
            "tool_call" => {
                let Some(native_id) = update.get("toolCallId").and_then(Value::as_str) else {
                    return;
                };
                if native_id.is_empty() || native_id.len() > 512 {
                    return;
                }
                let public_id = public_tool_call_id(native_id);
                if self.tools.iter().any(|tool| tool.id == public_id) {
                    // Hermes may repeat the same tool_call update; project once.
                    return;
                }
                let name = tool_name(update.get("kind").and_then(Value::as_str));
                self.recover_from_minus_32601();
                self.tools.push(ToolCall {
                    id: public_id.clone(),
                    assistant_message_id: self.assistant_message_id.clone(),
                    name: Some(name.clone()),
                    state: ToolState::Pending,
                    input: None,
                    input_text: None,
                    executed: None,
                    content: None,
                    error: None,
                });
                self.queue.push_back(AdapterEvent::ToolInputStarted {
                    session_id: self.session_id.clone(),
                    assistant_message_id: self.assistant_message_id.clone(),
                    tool_call_id: public_id,
                    name,
                });
            }
            "tool_call_update" => {
                let Some(native_id) = update.get("toolCallId").and_then(Value::as_str) else {
                    return;
                };
                if native_id.is_empty() || native_id.len() > 512 {
                    return;
                }
                let public_id = public_tool_call_id(native_id);
                if !self.tools.iter().any(|tool| tool.id == public_id) {
                    // An update without a prior tool_call still needs a
                    // `ToolInputStarted` so the public name mapping exists.
                    let name = tool_name(update.get("kind").and_then(Value::as_str));
                    self.tools.push(ToolCall {
                        id: public_id.clone(),
                        assistant_message_id: self.assistant_message_id.clone(),
                        name: Some(name.clone()),
                        state: ToolState::Pending,
                        input: None,
                        input_text: None,
                        executed: None,
                        content: None,
                        error: None,
                    });
                    self.queue.push_back(AdapterEvent::ToolInputStarted {
                        session_id: self.session_id.clone(),
                        assistant_message_id: self.assistant_message_id.clone(),
                        tool_call_id: public_id.clone(),
                        name,
                    });
                }
                let status = update.get("status").and_then(Value::as_str);
                let (state, event) = match status {
                    Some("completed") => (
                        ToolState::Succeeded,
                        Some(AdapterEvent::ToolSuccess {
                            session_id: self.session_id.clone(),
                            assistant_message_id: self.assistant_message_id.clone(),
                            tool_call_id: public_id.clone(),
                            content: Value::Null,
                        }),
                    ),
                    Some("failed") => (
                        ToolState::Failed,
                        Some(AdapterEvent::ToolFailed {
                            session_id: self.session_id.clone(),
                            assistant_message_id: self.assistant_message_id.clone(),
                            tool_call_id: public_id.clone(),
                            error: SafeError::new(SafeErrorCategory::Tool, None),
                        }),
                    ),
                    Some("in_progress") => (
                        ToolState::Called,
                        Some(AdapterEvent::ToolCalled {
                            session_id: self.session_id.clone(),
                            assistant_message_id: self.assistant_message_id.clone(),
                            tool_call_id: public_id.clone(),
                            input: Value::Null,
                            executed: None,
                        }),
                    ),
                    _ => (ToolState::Called, None),
                };
                if let Some(tool) = self.tools.iter_mut().find(|tool| tool.id == public_id) {
                    tool.state = state;
                }
                if let Some(event) = event {
                    self.queue.push_back(event);
                }
            }
            // Thought text, usage and metadata are intentionally not
            // projected on public events.
            _ => {}
        }
    }

    async fn handle_server_request(
        &mut self,
        id: Value,
        method: &str,
        params: Option<Value>,
    ) -> Result<(), AdapterError> {
        if self.ctx.cancel.phase() != CancelPhase::Running {
            // A server request arriving after the user stopped the turn is
            // never answered with a decision: refuse fail-closed and let the
            // bounded wait end the turn if the agent stalls.
            return self
                .refuse_server_request(&id, InteractionDiagnostic::RequestAfterCancel)
                .await;
        }
        // Check raw wire-id reuse before parsing or registering anything: a
        // raw id already registered in this turn is refused fail-closed with
        // `-32601` regardless of its JSON type or interaction method, with no
        // parse, no registration, no new event, no pending overwrite and no
        // reset of an existing `-32601` deadline (the refusal keeps `min`).
        let Some(wire_id_key) = normalize_wire_id(&id) else {
            // Invalid JSON-RPC ids never reach here through the transport;
            // refuse fail-closed without recording them.
            return self
                .refuse_server_request(&id, InteractionDiagnostic::UnknownServerRequest)
                .await;
        };
        let already_seen = {
            let state = self.ctx.inner.state.lock().await;
            state.turn_wire_id_seen(&self.ctx.turn_handle, &wire_id_key)
        };
        if already_seen {
            return self
                .refuse_server_request(&id, InteractionDiagnostic::DuplicateRequestId)
                .await;
        }
        let question_mode = self.ctx.inner.question_mode;
        match method {
            "session/request_permission" => {
                match parse_permission_request(
                    &id,
                    params.as_ref(),
                    &self.session_id,
                    &self.assistant_message_id,
                    &self.ctx.workspace,
                    question_mode,
                ) {
                    Ok(ParsedPermissionRequest::Permission {
                        request,
                        options,
                        tool_call_id: _,
                    }) => {
                        let wire_id = id.clone();
                        if let Err(diagnostic) = self
                            .register_pending(
                                id,
                                wire_id_key,
                                PendingKind::Permission {
                                    request: request.clone(),
                                    options,
                                },
                            )
                            .await
                        {
                            return self.refuse_server_request(&wire_id, diagnostic).await;
                        }
                        // Only a successfully registered request means the
                        // agent moved past an earlier `-32601` refusal; a
                        // duplicate/cancel refusal keeps the existing bound.
                        self.recover_from_minus_32601();
                        self.queue.push_back(AdapterEvent::PermissionAsked(request));
                    }
                    Ok(ParsedPermissionRequest::Question {
                        info,
                        options,
                        skip_option_id,
                    }) => {
                        let wire_id = id.clone();
                        if let Err(diagnostic) = self
                            .register_pending(
                                id,
                                wire_id_key,
                                PendingKind::Card {
                                    info: info.clone(),
                                    options,
                                    skip_option_id,
                                },
                            )
                            .await
                        {
                            return self.refuse_server_request(&wire_id, diagnostic).await;
                        }
                        self.recover_from_minus_32601();
                        self.queue.push_back(AdapterEvent::FormCreated(info));
                    }
                    Ok(ParsedPermissionRequest::Unsupported) => {
                        self.refuse_server_request(&id, InteractionDiagnostic::ApprovalUnsupported)
                            .await?;
                    }
                    Err(diagnostic) => {
                        self.refuse_server_request(&id, diagnostic).await?;
                    }
                }
            }
            "elicitation/create" => {
                match parse_elicitation_create(
                    &id,
                    params.as_ref(),
                    &self.session_id,
                    &self.assistant_message_id,
                    question_mode,
                ) {
                    Ok(form) => {
                        let wire_id = id.clone();
                        if let Err(diagnostic) = self
                            .register_pending(
                                id,
                                wire_id_key,
                                PendingKind::Elicitation { form: form.clone() },
                            )
                            .await
                        {
                            return self.refuse_server_request(&wire_id, diagnostic).await;
                        }
                        self.recover_from_minus_32601();
                        self.queue.push_back(AdapterEvent::FormCreated(form.info));
                    }
                    Err(diagnostic) => {
                        self.refuse_server_request(&id, diagnostic).await?;
                    }
                }
            }
            other => {
                // The transport only surfaces the two methods above; anything
                // else is still refused fail-closed rather than answered.
                let _ = other;
                self.refuse_server_request(&id, InteractionDiagnostic::UnknownServerRequest)
                    .await?;
            }
        }
        Ok(())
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
            let now = Instant::now();
            let mut remaining = self.deadline.saturating_duration_since(now);
            if let Some(bounded) = self.minus_32601_deadline {
                remaining = remaining.min(bounded.saturating_duration_since(now));
            }
            if remaining.is_zero()
                && self
                    .minus_32601_deadline
                    .is_some_and(|deadline| now >= deadline)
            {
                return Err(self.finish_permission_timeout().await);
            }
            // Pass an expired prompt budget through ACP as well, so it marks
            // the transport closed before timeout cleanup awaits the state lock.
            let frame = match turn.next_frame(remaining).await {
                Ok(frame) => frame,
                Err(AcpError::Rpc { .. }) => {
                    let error = SafeError::new(SafeErrorCategory::Unknown, None);
                    self.complete(TurnStatus::Failed { error }).await;
                    continue;
                }
                Err(AcpError::Timeout) => {
                    let now = Instant::now();
                    if self
                        .minus_32601_deadline
                        .is_some_and(|deadline| now >= deadline)
                    {
                        return Err(self.finish_permission_timeout().await);
                    }
                    return Err(self.fail_timeout().await);
                }
                Err(error) => {
                    let mapped = map_acp_error(error);
                    return Err(self.fail_stream(mapped).await);
                }
            };
            match frame {
                AcpTurnFrame::Update(params) => self.handle_update(params),
                AcpTurnFrame::Response(result) => {
                    let cancelled =
                        result.get("stopReason").and_then(Value::as_str) == Some("cancelled");
                    match parse_prompt_terminal(&result) {
                        Ok(mut status) => {
                            if matches!(&status, TurnStatus::Interrupted { reason } if reason.is_empty())
                            {
                                status = TurnStatus::Interrupted {
                                    reason: "user".into(),
                                };
                            }
                            if cancelled {
                                self.finish_cancelled().await;
                            } else {
                                self.complete(status).await;
                            }
                            continue;
                        }
                        Err(error) => {
                            return Err(self.fail_stream(error).await);
                        }
                    }
                }
                AcpTurnFrame::ServerRequest { id, method, params } => {
                    if let Err(error) = self.handle_server_request(id, &method, params).await {
                        return Err(self.fail_stream(error).await);
                    }
                    continue;
                }
                AcpTurnFrame::ServerRequestRejected { .. } => {
                    // Hermes may wait for `approvals.timeout` after the
                    // transport's `-32601`; bound that wait locally.
                    self.start_minus_32601_wait(InteractionDiagnostic::UnknownServerRequest)
                        .await;
                    continue;
                }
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

    fn finish(mut self: Box<Self>, incomplete_reason: Option<String>) -> TurnResult {
        // `Drop` runs after this, so fields are taken/cloned rather than
        // moved out of `self`; the content is unchanged.
        let status = self
            .status
            .clone()
            .unwrap_or_else(|| TurnStatus::Incomplete {
                reason: incomplete_reason.unwrap_or_else(|| "stream_closed".into()),
            });
        TurnResult {
            session_id: self.session_id.clone(),
            inbox_id: self.turn_handle.as_str().to_owned(),
            status,
            final_texts: std::mem::take(&mut self.final_texts),
            deltas: std::mem::take(&mut self.deltas),
            tools: std::mem::take(&mut self.tools),
            permissions: Vec::new(),
            forms: Vec::new(),
            unknown_events: Vec::new(),
        }
    }
}

impl AgentAdapter for HermesAdapter {
    fn bot_memory(&self) -> Option<&clowder_protocol::BotMemory> {
        self.inner.bot_memory.as_ref()
    }

    fn bot_memory_proof<'a>(&'a self, def: &'a InstanceDef) -> AdapterFuture<'a, Option<String>> {
        Box::pin(async move {
            let proof = self.inner.probe_identity.as_ref()?;
            if memory::identity(def).await.as_ref() == Some(proof)
                && memory::can_mount(&self.inner.hermes_home).await
                && !self.process_exited()
            {
                Some(proof.clone())
            } else {
                None
            }
        })
    }

    fn process_exited(&self) -> bool {
        self.inner
            .teardown_started
            .load(std::sync::atomic::Ordering::Acquire)
            || self.inner.client.process_exited()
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
        native_session_id: &'a str,
        turn_handle: &'a NativeTurnHandle,
    ) -> AdapterFuture<'a, Result<bool, AdapterError>> {
        Box::pin(self.interrupt_impl(native_session_id, turn_handle))
    }

    fn get_permission<'a>(
        &'a self,
        native_session_id: &'a str,
        request_id: &'a str,
    ) -> AdapterFuture<'a, Result<PermissionRequest, AdapterError>> {
        Box::pin(self.get_permission_impl(native_session_id, request_id))
    }

    fn reply_permission<'a>(
        &'a self,
        native_session_id: &'a str,
        request_id: &'a str,
        decision: PermissionDecision,
        message: Option<&'a str>,
    ) -> AdapterFuture<'a, Result<(), AdapterError>> {
        Box::pin(self.reply_permission_impl(native_session_id, request_id, decision, message))
    }

    fn get_form<'a>(
        &'a self,
        native_session_id: &'a str,
        form_id: &'a str,
    ) -> AdapterFuture<'a, Result<FormDetail, AdapterError>> {
        Box::pin(self.get_form_impl(native_session_id, form_id))
    }

    fn reply_form<'a>(
        &'a self,
        native_session_id: &'a str,
        form_id: &'a str,
        answer: serde_json::Map<String, Value>,
    ) -> AdapterFuture<'a, Result<(), AdapterError>> {
        Box::pin(self.reply_form_impl(native_session_id, form_id, answer))
    }

    fn cancel_form<'a>(
        &'a self,
        native_session_id: &'a str,
        form_id: &'a str,
        message: Option<&'a str>,
    ) -> AdapterFuture<'a, Result<(), AdapterError>> {
        Box::pin(self.cancel_form_impl(native_session_id, form_id, message))
    }

    fn recover_turn<'a>(
        &'a self,
        native_session_id: &'a str,
        turn_handle: &'a NativeTurnHandle,
    ) -> AdapterFuture<'a, Result<TurnResult, AdapterError>> {
        Box::pin(self.recover_turn_impl(native_session_id, turn_handle))
    }

    fn shutdown(&self) -> AdapterFuture<'_, ()> {
        Box::pin(async move {
            let _ = self.inner.teardown().await;
        })
    }
}

const HERMES_LAUNCH_CANCEL_CLEANUP_GRACE: Duration = Duration::from_millis(500);

/// Owns the isolated-home generation token for the whole launch handshake.
///
/// While armed (before the `HermesAdapter` and its `Drop`/teardown exist),
/// dropping the launch future — e.g. a cancelled target probe or connection
/// teardown during a blocked `initialize` — synchronously terminates every
/// process attributed to this `HERMES_HOME` while the ownership token is still
/// held, including independent-session gateway children. Only after cleanup
/// converges does the token drop and release the generation.
struct HermesLaunchGuard {
    worker: crate::adapter::CleanupWorker,
    ownership: Option<HomeOwnership>,
    hermes_home: PathBuf,
    generation: u64,
    cleanup: Option<CleanupContext>,
    armed: bool,
}

impl HermesLaunchGuard {
    fn new(
        ownership: HomeOwnership,
        hermes_home: PathBuf,
        worker: crate::adapter::CleanupWorker,
    ) -> Self {
        let generation = ownership.generation();
        Self {
            worker,
            ownership: Some(ownership),
            hermes_home,
            generation,
            cleanup: current_cleanup_context(),
            armed: true,
        }
    }

    fn generation(&self) -> u64 {
        self.generation
    }

    fn mark_cleaned(&mut self) {
        self.armed = false;
    }

    fn disarm_into_ownership(mut self) -> HomeOwnership {
        self.armed = false;
        self.ownership
            .take()
            .expect("armed launch guard must still own its home generation")
    }
}

impl Drop for HermesLaunchGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let Some(ownership) = self.ownership.take() else {
            return;
        };
        // Move the blocking cleanup off the Tokio runtime thread. The
        // cleanup thread owns the generation token until convergence; the
        // coordinator/factory flush awaits this tracked entry before releasing
        // the execution permit.
        let entry = spawn_background_home_cleanup(
            &self.worker,
            "hermes_launch_cancel",
            self.hermes_home.clone(),
            self.generation,
            Some(ownership),
            HERMES_LAUNCH_CANCEL_CLEANUP_GRACE,
        );
        let completion = entry.completion_handle();
        if let Some(context) = &self.cleanup {
            context.register(completion);
        } else {
            register_cleanup(completion);
        }
    }
}

/// Launch and handshake one Hermes adapter according to the D3 layout, with
/// daemon-side options read from the environment.
pub async fn launch_hermes(
    request: AdapterLaunchRequest<'_>,
) -> Result<Arc<dyn AgentAdapter>, AdapterError> {
    launch_hermes_with(request, HermesLaunchOptions::from_env())
        .await
        .map(|adapter| adapter as Arc<dyn AgentAdapter>)
}

/// Launch and handshake one Hermes adapter with explicit launch options. The
/// programmatic seam exists for tests; production always goes through
/// `launch_hermes`, so neither option can be influenced by a client request.
pub async fn launch_hermes_with(
    request: AdapterLaunchRequest<'_>,
    options: HermesLaunchOptions,
) -> Result<Arc<HermesAdapter>, AdapterError> {
    let permission_wait = options.resolved_permission_wait();
    let prompt_timeout = options.resolved_prompt_timeout();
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

    let bot_memory = request.launch_options.bot_memory.as_ref();
    let launch_identity = if request.purpose == AdapterPurpose::Probe || bot_memory.is_some() {
        memory::identity(def).await
    } else {
        None
    };
    if let Some(memory) = bot_memory
        && (request.purpose != AdapterPurpose::Chat
            || !memory.is_valid()
            || launch_identity.as_ref() != Some(&memory.proof))
    {
        return Err(AdapterError::Unsupported(
            "Hermes Bot memory proof unavailable".into(),
        ));
    }
    let worker = crate::adapter::CleanupWorker::reserve().await?;
    let layout = build_layout(def, &request, &installs_source)?;
    // From here on this launch is the current generation of the isolated
    // home: any older generation's pending cleanup must leave it alone. When
    // a previous generation still held the home, whatever it left behind is
    // cleared now — before this generation starts its own agent, so nothing
    // of this generation is ever caught by that sweep.
    let ownership = HomeOwnership::acquire(&layout.hermes_home);
    let mut launch_guard = HermesLaunchGuard::new(ownership, layout.hermes_home.clone(), worker);
    let generation = launch_guard.generation();
    if launch_guard
        .ownership
        .as_ref()
        .is_some_and(HomeOwnership::taken_over)
    {
        let stale_home = layout.hermes_home.clone();
        let _ = cleanup_home_owned_async(
            "hermes_launch_takeover",
            stale_home,
            generation,
            HERMES_CLEANUP_TERM_GRACE,
        )
        .await;
    }
    let mut cmd = match bot_memory {
        Some(binding) => memory::command(def, &layout.hermes_home, binding)?,
        None => Command::new(&def.binary),
    };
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
    // B3: `clarify` is only explicit when the declared read-only config
    // enables it; the isolated config then projects exactly that allowlisted
    // toolset so the permission-card / elicitation branches are reachable.
    let clarify_explicit = config_source
        .as_deref()
        .is_some_and(config_declares_clarify_toolset);
    let question_mode =
        QuestionMode::resolve(clarify_explicit, options.resolved_elicitation_form());

    let existing_config = existing_isolated_config(&layout.hermes_home.join("config.yaml"));
    let placeholder = resolve_placeholder_token(&existing_config)?;
    let preferred_broker_port = existing_config.broker_port;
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
                let started = HermesBroker::start_with_preferred_port(
                    &upstream,
                    &credential,
                    &placeholder,
                    preferred_broker_port,
                )
                .await?;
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
    let mut config_text = hermes_config_text(
        &base_url,
        &placeholder,
        default_model.as_deref(),
        clarify_explicit,
    );
    if let Some(binding) = bot_memory {
        let enabled = binding.mode == clowder_protocol::BotMemoryMode::Native;
        config_text.push_str(&format!("memory:\n  memory_enabled: {enabled}\n  user_profile_enabled: {enabled}\n  provider: \"\"\n"));
    }
    if let Err(error) = write_private_config(&config_path, &config_text) {
        stop_broker(broker).await;
        return Err(error);
    }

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
    // The spawn happens inside the per-home operation lock: any stale
    // generation's home-wide scan/signal also runs under that lock and
    // re-checks ownership, so it can neither signal nor race this new agent.
    let home_lock = home_operation_lock(&layout.hermes_home);
    let spawn_result = {
        let _guard = home_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        BoundedStdioProcess::spawn(cmd, policy)
    };
    let process = match spawn_result {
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
    let client =
        AcpClient::with_probe_mode(process, stdout, request.purpose == AdapterPurpose::Probe);
    let initialized = client
        .initialize_with_elicitation_form(question_mode.declares_elicitation_form())
        .await;
    let supported = initialized.as_ref().is_ok_and(memory::supported);
    let probe_identity =
        launch_identity.filter(|_| supported && request.purpose == AdapterPurpose::Probe);
    let initialized = initialized.map_err(map_acp_error).and_then(|_| {
        if bot_memory.is_some() && !supported {
            Err(AdapterError::Unsupported(
                "Hermes Bot memory version unavailable".into(),
            ))
        } else {
            Ok(())
        }
    });
    if let Err(error) = initialized {
        let _ = client.shutdown().await;
        stop_broker(broker).await;
        let cleanup_home = layout.hermes_home.clone();
        let _ = cleanup_home_owned_async(
            "hermes_launch_error",
            cleanup_home,
            generation,
            HERMES_LAUNCH_CANCEL_CLEANUP_GRACE,
        )
        .await;
        launch_guard.mark_cleaned();
        return Err(error);
    }
    // The persisted replay ledger lives in the per-session isolated root so
    // cancelled-turn projections survive daemon restarts. A malformed ledger
    // fails the launch closed instead of being overwritten.
    let ledger = match ReplayLedger::open(&layout.session_root) {
        Ok(ledger) => ledger,
        Err(error) => {
            let hermes_home = layout.hermes_home.clone();
            let _ = client.shutdown().await;
            stop_broker(broker).await;
            let _ = cleanup_home_owned_async(
                "hermes_launch_error",
                hermes_home,
                generation,
                HERMES_LAUNCH_CANCEL_CLEANUP_GRACE,
            )
            .await;
            launch_guard.mark_cleaned();
            return Err(error);
        }
    };
    let inner = Arc::new(HermesAdapterInner {
        probe_identity,
        bot_memory: bot_memory.cloned(),
        worker: launch_guard.worker.clone(),
        client,
        allowed_directories: def.allowed_directories.clone(),
        hermes_home: layout.hermes_home,
        broker: TokioMutex::new(broker),
        state: TokioMutex::new(HermesState::default()),
        ledger: TokioMutex::new(ledger),
        load_gate: TokioMutex::new(()),
        teardown_started: std::sync::atomic::AtomicBool::new(false),
        teardown_complete: std::sync::atomic::AtomicBool::new(false),
        teardown_notify: Notify::new(),
        teardown_report: StdMutex::new(None),
        teardown_entry: StdMutex::new(None),
        cleanup_context: current_cleanup_context(),
        ownership: launch_guard.disarm_into_ownership(),
        torn_down: std::sync::atomic::AtomicBool::new(false),
        permission_wait,
        prompt_timeout,
        question_mode,
    });
    Ok(Arc::new(HermesAdapter { inner }))
}

async fn stop_broker(broker: Option<HermesBroker>) {
    if let Some(broker) = broker {
        broker.stop().await;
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

/// Per-session loopback credential broker. Binds `127.0.0.1` only (a fresh
/// port for a new session, or the isolated home's previously bound loopback
/// port for a resumed one), requires the session's placeholder token before
/// forwarding anything to the upstream, holds the real credential in memory,
/// replaces the client `Authorization` header upstream, and closes its listener
/// on stop/drop.
pub struct HermesBroker {
    listener: std::sync::Weak<TcpListener>,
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
    let target = target.split_once('?').map_or(target, |(path, _)| path);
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
        Self::start_with_preferred_port(upstream_base, api_key, placeholder, None).await
    }

    /// Start the loopback broker, preferring the isolated home's previously
    /// bound loopback port so a resumed Hermes session keeps its endpoint
    /// binding. The fallback stays a fresh loopback port.
    pub async fn start_with_preferred_port(
        upstream_base: &str,
        api_key: &str,
        placeholder: &str,
        preferred_port: Option<u16>,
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
        let listener = match preferred_port {
            Some(port) => match TcpListener::bind(("127.0.0.1", port)).await {
                Ok(listener) => listener,
                Err(_) => TcpListener::bind(("127.0.0.1", 0)).await.map_err(|_| {
                    AdapterError::StartFailed("hermes broker could not bind loopback".into())
                })?,
            },
            None => TcpListener::bind(("127.0.0.1", 0)).await.map_err(|_| {
                AdapterError::StartFailed("hermes broker could not bind loopback".into())
            })?,
        };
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
        let accepting = Arc::new(listener);
        let listener = Arc::downgrade(&accepting);
        let task = tokio::spawn(async move {
            let mut connections = JoinSet::new();
            loop {
                tokio::select! {
                    biased;
                    _ = &mut stop_rx => break,
                    joined = connections.join_next(), if !connections.is_empty() => {
                        let _ = joined;
                    }
                    accepted = accepting.accept() => {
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
            listener,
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

    fn request_stop(&mut self) {
        if let Some(stop) = self.stop.take() {
            // A concurrent fork can retain the socket until exec. Closing
            // just our descriptor leaves the broker reachable during that gap.
            if let Some(listener) = self.listener.upgrade() {
                use std::os::fd::AsRawFd;
                // SAFETY: the Arc holds the listener open throughout shutdown.
                unsafe {
                    libc::shutdown(listener.as_raw_fd(), libc::SHUT_RDWR);
                }
            }
            let _ = stop.send(());
        }
    }

    pub async fn stop(mut self) {
        self.request_stop();
        if let Some(task) = self.task.take() {
            let _ = tokio::time::timeout(Duration::from_secs(3), task).await;
        }
    }
}

impl Drop for HermesBroker {
    fn drop(&mut self) {
        self.request_stop();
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
    let mut parts = request_line.split(' ');
    let method = parts.next()?;
    let target = parts.next()?;
    let version = parts.next()?;
    if version != "HTTP/1.1"
        || parts.next().is_some()
        || method.is_empty()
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
        method: method.to_owned(),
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

    #[tokio::test]
    async fn broker_head_requires_exact_http_1_1_request_line() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        for (line, expected) in [
            ("GET /models HTTP/1.1", Some(("GET", "/models"))),
            (
                "POST /chat/completions HTTP/1.1",
                Some(("POST", "/chat/completions")),
            ),
            ("GET /models HTTP/1.1 extra", None),
            ("GET /models invalid HTTP/1.1", None),
            ("GET /models HTTP/2.0", None),
            ("GET /models", None),
        ] {
            let mut client = TcpStream::connect(addr).await.unwrap();
            let (mut server, _) = listener.accept().await.unwrap();
            client
                .write_all(format!("{line}\r\n\r\n").as_bytes())
                .await
                .unwrap();
            let head = read_broker_head(&mut server).await;
            assert_eq!(
                head.as_ref()
                    .map(|head| (head.method.as_str(), head.target.as_str())),
                expected,
                "{line}"
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn broker_stop_disables_listener_while_an_inherited_descriptor_is_open() {
        use std::os::fd::AsFd;

        let upstream = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let origin = format!("http://{}", upstream.local_addr().unwrap());
        let broker = HermesBroker::start(&origin, "fixture", "placeholder")
            .await
            .unwrap();
        let listener = broker.listener.upgrade().unwrap();
        let addr = listener.local_addr().unwrap();
        // Model the descriptor inherited between fork and exec without
        // forking a multithreaded test process.
        let inherited = listener.as_fd().try_clone_to_owned().unwrap();
        drop(listener);
        broker.stop().await;
        assert_eq!(
            TcpStream::connect(addr).await.unwrap_err().kind(),
            std::io::ErrorKind::ConnectionRefused
        );

        // Restart before exec releases the inherited descriptor.
        let restarted = HermesBroker::start_with_preferred_port(
            &origin,
            "fixture",
            "placeholder",
            Some(addr.port()),
        )
        .await
        .unwrap();
        assert_eq!(restarted.base_url(), format!("http://{addr}"));
        TcpStream::connect(addr).await.unwrap();
        drop(inherited);
        restarted.stop().await;
    }

    fn permission_request(id: &str) -> PermissionRequest {
        PermissionRequest {
            id: id.to_owned(),
            session_id: "s1".to_owned(),
            action: "edit".to_owned(),
            resources: Vec::new(),
            save: Vec::new(),
            metadata: None,
            source: None,
            message: None,
        }
    }

    fn state_with_pending(phase: Option<CancelPhase>) -> HermesState {
        let mut state = HermesState::default();
        state.bindings.insert(
            "s1".to_owned(),
            SessionBinding {
                directory: PathBuf::from("/tmp"),
                model: ModelSelection::new("hermes", "custom:fake-model", "default"),
                config_options: Vec::new(),
                turns: 0,
                turns_since_load: 0,
                last_replay: None,
                last_replay_truncated: false,
            },
        );
        state.pending.insert(
            "public-id".to_owned(),
            PendingInteraction {
                turn_handle: "turn-1".to_owned(),
                wire_id: json!(1),
                session_id: "s1".to_owned(),
                kind: PendingKind::Permission {
                    request: permission_request("public-id"),
                    options: PermissionOptions::default(),
                },
            },
        );
        let tracker = Arc::new(CancelTracker::new());
        match phase {
            Some(CancelPhase::Cancelling) => {
                tracker.request_cancel();
                state
                    .active_cancels
                    .insert("turn-1".to_owned(), Arc::clone(&tracker));
            }
            Some(CancelPhase::Terminal) => {
                tracker.mark_terminal();
                state
                    .active_cancels
                    .insert("turn-1".to_owned(), Arc::clone(&tracker));
            }
            Some(CancelPhase::Running) => {
                state
                    .active_cancels
                    .insert("turn-1".to_owned(), Arc::clone(&tracker));
            }
            None => {}
        }
        state
    }

    #[tokio::test]
    async fn hermes_prompt_deadline_between_chunks_closes_acp_before_turn_cleanup() {
        let worker = crate::adapter::CleanupWorker::reserve().await.unwrap();
        let home = tempfile::tempdir().unwrap();
        let ownership = HomeOwnership::acquire(home.path());
        let mut command = Command::new("/bin/sh");
        command.env_clear().env("HERMES_HOME", home.path()).args([
            "-c",
            r#"
                read -r initialize
                printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1}}'
                read -r initialized
                read -r prompt
                /bin/sleep 120 &
                for chunk in first second buffered; do
                    printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"%s"}}}}\n' "$chunk"
                done
                while read -r message; do :; done
                wait
            "#,
        ]);
        let process = BoundedStdioProcess::spawn(command, StdioShutdownPolicy::default()).unwrap();
        let stdout = process.take_stdout().unwrap();
        let client = AcpClient::new(process, stdout);
        client.initialize().await.unwrap();
        let deadline = Instant::now() + HERMES_PROMPT_TIMEOUT;
        let wire_turn = client
            .begin_turn_until("session/prompt", json!({}), Some(deadline))
            .await
            .unwrap();
        let mut state = state_with_pending(Some(CancelPhase::Running));
        state
            .turn_request_ids
            .insert("turn-1".into(), HashSet::from(["fixture-request".into()]));
        let cancel = Arc::clone(&state.active_cancels["turn-1"]);
        let inner = Arc::new(HermesAdapterInner {
            probe_identity: None,
            bot_memory: None,
            worker,
            client,
            allowed_directories: vec![home.path().to_owned()],
            hermes_home: home.path().to_owned(),
            broker: TokioMutex::new(None),
            state: TokioMutex::new(state),
            ledger: TokioMutex::new(ReplayLedger::open(home.path()).unwrap()),
            load_gate: TokioMutex::new(()),
            teardown_started: false.into(),
            teardown_complete: false.into(),
            teardown_notify: Notify::new(),
            teardown_report: StdMutex::new(None),
            teardown_entry: StdMutex::new(None),
            cleanup_context: current_cleanup_context(),
            ownership,
            torn_down: false.into(),
            permission_wait: Duration::from_secs(1),
            prompt_timeout: HERMES_PROMPT_TIMEOUT,
            question_mode: QuestionMode::Blocked,
        });
        let native_handle = NativeTurnHandle::new("turn-1");
        let mut turn = HermesActiveTurn::new(
            wire_turn,
            "s1".into(),
            native_handle.clone(),
            "msg-1".into(),
            TurnContext {
                inner: Arc::clone(&inner),
                turn_handle: "turn-1".into(),
                cancel: Arc::clone(&cancel),
                baseline: Vec::new(),
                user_sha256: text_sha256("fixture prompt"),
                user_chars: 14,
                permission_wait: inner.permission_wait,
                workspace: home.path().to_owned(),
            },
            deadline,
        );
        let adapter = HermesAdapter {
            inner: Arc::clone(&inner),
        };
        assert!(adapter.get_permission("s1", "public-id").await.is_ok());
        for chunk in ["first", "second"] {
            assert!(matches!(
                tokio::time::timeout(Duration::from_secs(5), turn.next_event()).await.unwrap().unwrap(),
                Some(AdapterEvent::TextDelta { delta, .. }) if delta == chunk
            ));
        }
        #[cfg(target_os = "linux")]
        assert!(find_hermes_home_processes(home.path()).len() >= 2);
        assert!(!inner.client.is_closed());

        // Model the consumer resuming after the full prompt deadline while
        // another frame is waiting. Hold the state lock to observe the ACP
        // connection before asynchronous turn cleanup can close it.
        turn.deadline -= Duration::from_secs(240);
        let state = inner.state.lock().await;
        let mut next = turn.next_event();
        assert!(futures_util::poll!(next.as_mut()).is_pending());
        assert!(
            inner.client.is_closed(),
            "ACP must close before waiting for turn cleanup"
        );
        assert!(matches!(
            inner.client.notify("session/cancel", None).await,
            Err(AcpError::Closed)
        ));
        drop(state);

        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(10), next).await.unwrap(),
            Err(AdapterError::Unknown(message)) if message == "hermes prompt timed out"
        ));
        assert!(
            matches!(turn.terminal(), Some(TurnStatus::Incomplete { reason }) if reason == "timeout")
        );
        assert!(turn.next_event().await.unwrap().is_none());
        assert_eq!(cancel.phase(), CancelPhase::Terminal);
        assert!(!adapter.interrupt("s1", &native_handle).await.unwrap());
        assert!(matches!(
            adapter.get_permission("s1", "public-id").await,
            Err(AdapterError::InteractionNotPending)
        ));
        assert!(inner.state.lock().await.turn_request_ids.is_empty());
        #[cfg(target_os = "linux")]
        assert!(find_hermes_home_processes(home.path()).is_empty());
        assert_eq!(
            adapter.last_gateway_residual().await,
            Some(GatewayResidual::Clean {
                stale_files: Vec::new()
            })
        );
    }

    #[test]
    fn pending_reply_target_fails_closed_for_missing_or_non_running_turn() {
        // Running tracker: the pending entry is a valid reply target.
        let running = state_with_pending(Some(CancelPhase::Running));
        assert!(running.pending_reply_target("s1", "public-id").is_ok());
        // A missing tracker, a cancelling turn and a terminal turn all fail
        // closed: no reply may reach the wire.
        for state in [
            state_with_pending(None),
            state_with_pending(Some(CancelPhase::Cancelling)),
            state_with_pending(Some(CancelPhase::Terminal)),
        ] {
            assert!(matches!(
                state.pending_reply_target("s1", "public-id"),
                Err(AdapterError::InteractionNotPending)
            ));
            // Validation alone never removes the pending entry.
            assert!(state.pending.contains_key("public-id"));
        }
        let mut state = state_with_pending(Some(CancelPhase::Running));
        assert!(matches!(
            state.pending_reply_target("other-session", "public-id"),
            Err(AdapterError::SessionNotOwned(_))
        ));
        state.pending.get_mut("public-id").unwrap().session_id = "other".to_owned();
        assert!(matches!(
            state.pending_reply_target("s1", "public-id"),
            Err(AdapterError::InteractionNotPending)
        ));
        assert!(matches!(
            state.pending_reply_target("s1", "missing"),
            Err(AdapterError::InteractionNotPending)
        ));
    }

    #[tokio::test]
    async fn pending_cleanup_flush_explicitly_surfaces_residual_and_failure_reports() {
        let residual_entry = HermesPendingCleanup::new(None);
        HERMES_PENDING_CLEANUPS
            .lock()
            .unwrap()
            .push(Arc::clone(&residual_entry));
        residual_entry.complete(HermesCleanupOutcome {
            context: "residual_unit_test",
            residual: vec![101, 202],
            platform_supported: true,
            failed: false,
        });
        let failed_entry = HermesPendingCleanup::new(None);
        HERMES_PENDING_CLEANUPS
            .lock()
            .unwrap()
            .push(Arc::clone(&failed_entry));
        failed_entry.complete(HermesCleanupOutcome::failed("failed_unit_test"));
        let outcomes = wait_pending_hermes_cleanups().await;
        assert!(
            outcomes.iter().any(
                |(context, residual, failed)| context == "residual_unit_test"
                    && *residual == 2
                    && !*failed
            ),
            "{outcomes:?}"
        );
        assert!(
            outcomes
                .iter()
                .any(|(context, _, failed)| context == "failed_unit_test" && *failed),
            "{outcomes:?}"
        );
    }

    #[test]
    fn turn_request_ids_track_normalized_wire_ids_per_turn() {
        let mut state = HermesState::default();
        let number_key = normalize_wire_id(&json!(424242)).unwrap();
        let string_key = normalize_wire_id(&json!("424242")).unwrap();
        assert_ne!(number_key, string_key);
        assert!(!state.turn_wire_id_seen("turn-1", &number_key));
        state
            .turn_request_ids
            .entry("turn-1".to_owned())
            .or_default()
            .insert(number_key.clone());
        // The same typed wire id is rejected for every interaction type; a
        // differently typed id is not, and other turns keep fresh sets.
        assert!(state.turn_wire_id_seen("turn-1", &number_key));
        assert!(!state.turn_wire_id_seen("turn-1", &string_key));
        assert!(!state.turn_wire_id_seen("turn-2", &number_key));
        state
            .turn_request_ids
            .entry("turn-2".to_owned())
            .or_default()
            .insert(string_key.clone());
        assert!(state.turn_wire_id_seen("turn-2", &string_key));
        state.turn_request_ids.remove("turn-1");
        assert!(!state.turn_wire_id_seen("turn-1", &number_key));
        assert!(state.turn_wire_id_seen("turn-2", &string_key));
    }
}
