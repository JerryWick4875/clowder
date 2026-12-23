//! Hermes interaction projection: permission requests, clarify questions and
//! the local bounded wait after a fail-closed `-32601` (#102).
//!
//! Wire facts absorbed from the real Hermes 1.0.0 probe (`hermes-102`):
//! `session/request_permission` offers `allow_once`/`deny` (`reject_once`)
//! with no reject-message field; a clarify question is either a choice/skip
//! permission card or an `elicitation/create` form (string enum) depending on
//! the explicitly configured toolset and the client's declared capabilities;
//! after a `-32601` reply Hermes keeps waiting for `approvals.timeout`
//! (default 300 s) instead of failing fast, so the daemon bounds that wait
//! itself. Browser/client input never influences the bound.

use std::path::Path;
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::acp::jsonrpc::RPC_METHOD_NOT_FOUND;
use crate::opencode::{
    AdapterError, FormField, FormInfo, FormOption, PermissionDecision, PermissionRequest,
    PermissionSource,
};

/// Default local wait for a terminal frame after the adapter answered a
/// server request with `-32601` (R2). Browser/client input cannot change it.
pub const HERMES_PERMISSION_WAIT_DEFAULT: Duration = Duration::from_secs(15);
/// Hard upper bound for the configured wait; larger values fall back to the
/// default instead of being clamped up.
pub const HERMES_PERMISSION_WAIT_MAX: Duration = Duration::from_secs(30);
/// Daemon-side environment override (milliseconds). Invalid, zero or
/// above-the-cap values fall back to the default, mirroring the
/// `CLOWDER_DAEMON_PROBE_TIMEOUT_SECS` precedent.
pub const HERMES_PERMISSION_WAIT_ENV: &str = "CLOWDER_HERMES_PERMISSION_WAIT_MS";
/// Daemon-side explicit opt-in to declare `elicitation.form` (B3 branch 3).
pub const HERMES_ELICITATION_FORM_ENV: &str = "CLOWDER_HERMES_ELICITATION_FORM";

const MAX_PERMISSION_RESOURCES: usize = 64;
const MAX_INTERACTION_STRING_BYTES: usize = 8 * 1024;
const MAX_QUESTION_OPTIONS: usize = 64;
/// Single field key used for every projected Hermes question.
pub const QUESTION_FIELD_KEY: &str = "answer";

/// Validate a configured wait: only positive values up to the hard cap are
/// accepted; everything else falls back to the default (fail-closed shorter).
pub fn sanitize_permission_wait(configured: Option<Duration>) -> Duration {
    match configured {
        Some(value) if !value.is_zero() && value <= HERMES_PERMISSION_WAIT_MAX => value,
        _ => HERMES_PERMISSION_WAIT_DEFAULT,
    }
}

/// Read the daemon-side permission wait override. The value is read once at
/// adapter launch and never from a request, so the browser cannot widen it.
pub fn permission_wait_from_env() -> Duration {
    let configured = std::env::var(HERMES_PERMISSION_WAIT_ENV)
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .map(Duration::from_millis);
    sanitize_permission_wait(configured)
}

/// Whether the daemon opted into declaring `elicitation.form` (default off).
pub fn elicitation_form_from_env() -> bool {
    std::env::var(HERMES_ELICITATION_FORM_ENV)
        .map(|value| matches!(value.trim(), "1" | "true"))
        .unwrap_or(false)
}

/// Deadline for the local wait after a `-32601`: always clamped by the turn's
/// own remaining budget so it can never outlive the turn.
pub fn bounded_wait_after_minus_32601(configured: Duration, turn_deadline: Instant) -> Instant {
    let local = Instant::now()
        .checked_add(configured)
        .unwrap_or(turn_deadline);
    local.min(turn_deadline)
}

/// The three mutually exclusive question branches (B3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuestionMode {
    /// Default `hermes-acp` toolset has no `clarify`: questions are BLOCKED
    /// regardless of whether the client declared `elicitation.form`.
    Blocked,
    /// Explicit `platform_toolsets.acp: [hermes-acp, clarify]` without the
    /// `elicitation.form` declaration: clarify arrives as a choice/skip
    /// `session/request_permission` card.
    PermissionCard,
    /// Explicit `clarify` plus the `elicitation.form` declaration: clarify
    /// arrives as `elicitation/create` (`mode=form`, string enum).
    ElicitationForm,
}

impl QuestionMode {
    pub fn resolve(clarify_explicit: bool, elicitation_form: bool) -> Self {
        match (clarify_explicit, elicitation_form) {
            (false, _) => Self::Blocked,
            (true, false) => Self::PermissionCard,
            (true, true) => Self::ElicitationForm,
        }
    }

    pub fn supported(self) -> bool {
        !matches!(self, Self::Blocked)
    }

    pub fn declares_elicitation_form(self) -> bool {
        matches!(self, Self::ElicitationForm)
    }

    /// Private diagnostic code (never a public field).
    pub fn code(self) -> &'static str {
        match self {
            Self::Blocked => "question_blocked",
            Self::PermissionCard => "question_permission_card",
            Self::ElicitationForm => "question_elicitation_form",
        }
    }
}

/// Private interaction diagnostics. They only choose existing public
/// projections (`InteractionOutcome`, `TurnStatus::Incomplete`) and are never
/// serialized into protocol frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InteractionDiagnostic {
    /// A `-32601` was answered and no terminal frame arrived within the bound.
    PermissionTimeoutAfterMinus32601,
    /// The permission card shape could not be mapped onto allow/deny options.
    ApprovalUnsupported,
    /// A question-shaped server request arrived while questions are BLOCKED,
    /// or with a shape outside the verified enum form.
    QuestionUnavailable,
    /// A server request outside the surfaced set was rejected fail-closed.
    UnknownServerRequest,
    /// A server request arrived after the user stopped the turn; it is
    /// refused like any other unanswerable request and never decided.
    RequestAfterCancel,
    /// An upstream server request repeated a raw wire id already registered
    /// in the same turn: refused instead of overwriting the earlier request.
    DuplicateRequestId,
}

impl InteractionDiagnostic {
    pub fn code(self) -> &'static str {
        match self {
            Self::PermissionTimeoutAfterMinus32601 => "permission_timeout_after_minus_32601",
            Self::ApprovalUnsupported => "approval_unsupported",
            Self::QuestionUnavailable => "question_unavailable",
            Self::UnknownServerRequest => "unknown_server_request",
            Self::RequestAfterCancel => "server_request_after_cancel",
            Self::DuplicateRequestId => "duplicate_server_request_id",
        }
    }
}

/// Mapping from ACP option kinds onto the public `once`/`reject` decisions.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PermissionOptions {
    /// Every `allow_once` option id in wire order (tool approvals have one).
    pub allow_once: Vec<String>,
    pub allow_always: Option<String>,
    pub reject_once: Option<String>,
}

impl PermissionOptions {
    fn from_wire(options: &Value) -> Self {
        let mut parsed = Self::default();
        let Some(list) = options.as_array() else {
            return parsed;
        };
        for option in list {
            let Some(option) = option.as_object() else {
                continue;
            };
            let (Some(option_id), Some(kind)) = (
                option.get("optionId").and_then(Value::as_str),
                option.get("kind").and_then(Value::as_str),
            ) else {
                continue;
            };
            if !valid_text(option_id, MAX_INTERACTION_STRING_BYTES) {
                continue;
            }
            match kind {
                "allow_once" => {
                    if !parsed
                        .allow_once
                        .iter()
                        .any(|existing| existing == option_id)
                    {
                        parsed.allow_once.push(option_id.to_owned());
                    }
                }
                "allow_always" => {
                    if parsed.allow_always.is_none() {
                        parsed.allow_always = Some(option_id.to_owned());
                    }
                }
                "reject_once" if parsed.reject_once.is_none() => {
                    parsed.reject_once = Some(option_id.to_owned());
                }
                _ => {}
            }
        }
        parsed
    }

    /// Exactly one `allow_once` plus a `reject_once`: the verified tool
    /// approval shape (`allow_once`/`deny`).
    fn is_tool_approval(&self) -> bool {
        self.allow_once.len() == 1 && self.reject_once.is_some()
    }

    /// At least two `allow_once` options and exactly one `reject_once`: the
    /// clarify choice/skip card shape (`choice-N`/`skip`).
    fn is_choice_skip_card(&self) -> bool {
        self.allow_always.is_none() && self.reject_once.is_some() && self.allow_once.len() >= 2
    }
}

/// Opaque public interaction id derived from the upstream JSON-RPC request
/// id. No native id (numeric or string) ever crosses verbatim: the id is a
/// keyed hash of `(session, assistant message, wire id)`, so the same wire
/// request keeps a stable public id while equal wire ids in other sessions or
/// turns never collide. Format: `<prefix>-<16 hex>` (bounded, no control
/// characters), matching `valid_interaction_id`.
pub fn public_interaction_id(
    prefix: &str,
    session_id: &str,
    assistant_message_id: &str,
    wire_id: &Value,
) -> String {
    format!(
        "{prefix}-{}",
        hash_prefix(&keyed_id_hash(
            session_id,
            assistant_message_id,
            &wire_id.to_string()
        ))
    )
}

/// Canonical per-turn key for a raw JSON-RPC request id. The JSON type is
/// tagged so `1` (number) and `"1"` (string) never collide, while the same
/// number or the same string yields the same key across every interaction
/// type (`session/request_permission`, permission cards and
/// `elicitation/create`) and across their different public-id prefixes.
/// Integral JSON numbers are normalised (`1.0` and `1e0` equal `1`); `None`
/// for values that are not valid JSON-RPC request ids.
pub(crate) fn normalize_wire_id(wire_id: &Value) -> Option<String> {
    match wire_id {
        Value::String(value) => Some(format!("string:{value}")),
        Value::Number(number) => Some(format!("number:{}", canonical_number(number))),
        Value::Null => Some("null".to_owned()),
        _ => None,
    }
}

fn canonical_number(number: &serde_json::Number) -> String {
    if let Some(value) = number.as_i64() {
        return value.to_string();
    }
    if let Some(value) = number.as_u64() {
        return value.to_string();
    }
    if let Some(value) = number.as_f64()
        && value.is_finite()
        && value.fract() == 0.0
        && value.abs() <= 9_007_199_254_740_992.0
    {
        return if value == 0.0 {
            "0".to_owned()
        } else {
            format!("{value:.0}")
        };
    }
    number.to_string()
}

/// Opaque public choice value for a question option: the upstream `optionId`
/// (or enum value) never becomes a public id; the adapter maps the public
/// value back through its private pending entry when replying.
pub fn public_option_value(
    session_id: &str,
    assistant_message_id: &str,
    wire_id: &Value,
    upstream_value: &str,
) -> String {
    format!(
        "hermes-opt-{}",
        hash_prefix(&keyed_id_hash(
            session_id,
            assistant_message_id,
            &format!("{wire_id}\u{0}{upstream_value}")
        ))
    )
}

fn keyed_id_hash(session_id: &str, assistant_message_id: &str, wire_id: &str) -> Vec<u8> {
    let mut hasher = Sha256::new();
    hasher.update(session_id.as_bytes());
    hasher.update(b"\0");
    hasher.update(assistant_message_id.as_bytes());
    hasher.update(b"\0");
    hasher.update(wire_id.as_bytes());
    hasher.finalize().to_vec()
}

/// Prepare upstream free text (question title/message, option label) for a
/// public event. Only these whitelisted fields are ever projected, and only
/// after normalisation: whitespace/control characters collapse to single
/// spaces, absolute or home paths, URLs and credential-like tokens are
/// replaced by fixed markers, and the result is bounded. `None` when nothing
/// presentable remains.
pub fn sanitize_public_text(text: &str, max_bytes: usize) -> Option<String> {
    let lower_text = text.to_ascii_lowercase();
    if lower_text.contains("-----begin") && lower_text.contains("private key-----") {
        return Some("[redacted]".to_owned());
    }
    let mut out = String::new();
    let mut awaiting_bearer = false;
    for token in text.split(|ch: char| ch.is_whitespace() || ch.is_control()) {
        if token.is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push(' ');
        }
        // Classify the token without its surrounding delimiters so a secret or
        // path glued to Markdown/quotes/sentence punctuation is still
        // recognised; a redacted token is replaced wholesale.
        let core = token.trim_matches(|ch: char| {
            matches!(
                ch,
                '(' | ')'
                    | '['
                    | ']'
                    | '{'
                    | '}'
                    | ','
                    | ';'
                    | '"'
                    | '\''
                    | '<'
                    | '>'
                    | '`'
                    | '*'
                    | '_'
                    | '?'
                    | '!'
                    | '.'
                    | ':'
            )
        });
        if awaiting_bearer
            && core
                .chars()
                .any(|ch| ch.is_ascii_alphanumeric() || !ch.is_ascii())
        {
            out.push_str("[redacted]");
            awaiting_bearer = false;
            continue;
        }
        let lower_core = core.to_ascii_lowercase();
        let bearer_marker = lower_core == "bearer"
            || lower_core.ends_with(":bearer")
            || lower_core.ends_with("=bearer");
        if bearer_marker {
            if lower_core == "bearer" {
                out.push_str(token);
            } else if redact_token(core).is_some() {
                out.push_str("[redacted]");
            } else {
                out.push_str(&sanitize_embedded(token));
            }
            awaiting_bearer = true;
            continue;
        }
        match redact_token(core) {
            Some(marker) => out.push_str(marker),
            None => out.push_str(&sanitize_embedded(token)),
        }
    }
    if out.len() > max_bytes {
        let mut cut = max_bytes;
        while !out.is_char_boundary(cut) {
            cut -= 1;
        }
        out.truncate(cut);
    }
    (!out.is_empty()).then_some(out)
}

/// Whole-token classification: the fixed marker a token must be replaced
/// with, or `None` when the token itself carries no sensitive shape.
fn redact_token(token: &str) -> Option<&'static str> {
    if token.is_empty() {
        return None;
    }
    let lower = token.to_ascii_lowercase();
    // URL anywhere in the token (including `key=https://...`).
    if token.contains("://") {
        return Some("[url]");
    }
    // Windows drive paths require `[A-Za-z]:[/\\]`, so plain labels such as
    // `A:` or `Q:` stay untouched.
    if is_windows_drive_path(token)
        || token.starts_with('/')
        || token.starts_with("~/")
        || token.starts_with("~\\")
        || token.starts_with("$HOME")
        || token.starts_with("$home")
        || token.starts_with("%USERPROFILE%")
        || token.starts_with("%userprofile%")
        || token.starts_with("../")
        || token.starts_with("..\\")
    {
        return Some("[path]");
    }
    let secret_prefix = [
        "sk-",
        "ghp_",
        "gho_",
        "ghu_",
        "github_pat_",
        "xoxb-",
        "xoxp-",
        "akia",
        "aiza",
        "glpat-",
        "npm_",
        "hf_",
        "bearer=",
        "token=",
        "-----begin",
    ]
    .iter()
    .any(|prefix| {
        lower.starts_with(prefix) && (prefix == &"-----begin" || token.len() >= prefix.len() + 4)
    }) || (lower.starts_with("ey")
        && token.split('.').count() >= 3
        && token.len() >= 20);
    let key_value = credential_assignment(token);
    let long_opaque = token.len() >= 32
        && token
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '+' | '/' | '=' | '_' | '-'));
    if secret_prefix || key_value || long_opaque {
        return Some("[redacted]");
    }
    None
}

fn is_windows_drive_path(token: &str) -> bool {
    let bytes = token.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'/' | b'\\')
}

/// `k=v` / `k:v` where the key is a credential name (or ends with a credential
/// suffix such as `_key`, `_token`, `_secret`, `_password`, `_credential`).
fn credential_assignment(token: &str) -> bool {
    let Some((name, value)) = token.split_once(['=', ':']) else {
        return false;
    };
    if value.is_empty() {
        return false;
    }
    let normalized = name.trim().to_ascii_lowercase().replace('-', "_");
    matches!(
        normalized.as_str(),
        "key"
            | "api_key"
            | "apikey"
            | "token"
            | "password"
            | "passwd"
            | "secret"
            | "auth"
            | "authorization"
            | "credential"
            | "credentials"
    ) || normalized.ends_with("_key")
        || normalized.ends_with("_token")
        || normalized.ends_with("_secret")
        || normalized.ends_with("_password")
        || normalized.ends_with("_credential")
}

const ABSOLUTE_PATH_PREFIXES: &[&str] = &[
    "/home/",
    "/Users/",
    "/root/",
    "/etc/",
    "/var/",
    "/tmp/",
    "/opt/",
    "/usr/",
    "/bin/",
    "/sbin/",
    "/srv/",
    "/mnt/",
    "/media/",
    "/private/",
    "/proc/",
    "/sys/",
    "/dev/",
    "/run/",
    "/Library/",
];

fn path_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric()
        || matches!(
            ch,
            '.' | '_' | '-' | '/' | '\\' | '~' | '$' | '%' | '@' | '+'
        )
}

/// Safely redact sensitive substrings embedded in a token without whitespace
/// (e.g. `path=/home/x`, Chinese text glued to a path, or `../` traversal). Non
/// sensitive context such as `A:`, `src/old.rs` or normal prose is preserved.
fn sanitize_embedded(token: &str) -> String {
    let mut out = String::new();
    let mut index = 0usize;
    while index < token.len() {
        let rest = &token[index..];
        if let Some(end) = url_span_end(token, index) {
            out.push_str("[url]");
            index = end;
            continue;
        }
        if let Some(end) = path_span_end(token, index) {
            out.push_str("[path]");
            index = end;
            continue;
        }
        if let Some(end) = secret_span_end(token, index) {
            out.push_str("[redacted]");
            index = end;
            continue;
        }
        let ch = rest.chars().next().expect("index is on a char boundary");
        out.push(ch);
        index += ch.len_utf8();
    }
    out
}

fn previous_char(token: &str, index: usize) -> Option<char> {
    token[..index].chars().next_back()
}

/// `scheme://...` starting exactly at `index`.
fn url_span_end(token: &str, index: usize) -> Option<usize> {
    let rest = &token[index..];
    let bytes = rest.as_bytes();
    let first = *bytes.first()?;
    if !first.is_ascii_alphabetic() {
        return None;
    }
    let mut cursor = index + 1;
    while cursor < token.len() {
        let byte = token.as_bytes()[cursor];
        if byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'-' | b'.') {
            cursor += 1;
        } else {
            break;
        }
    }
    if !token[cursor..].starts_with("://") {
        return None;
    }
    let mut end = cursor + 3;
    while end < token.len() {
        let byte = token.as_bytes()[end];
        let stop = !byte.is_ascii()
            || byte.is_ascii_whitespace()
            || byte.is_ascii_control()
            || matches!(
                byte,
                b'"' | b'\''
                    | b'`'
                    | b'<'
                    | b'>'
                    | b'('
                    | b')'
                    | b'['
                    | b']'
                    | b'{'
                    | b'}'
                    | b','
                    | b';'
            );
        if stop {
            break;
        }
        end += 1;
    }
    Some(end)
}

/// Path spans at `index`: known personal/system absolute prefixes, home
/// shorthands, traversal, Windows drive paths, or a standalone `/` path after
/// an assignment/delimiter/non-ASCII prefix.
fn path_span_end(token: &str, index: usize) -> Option<usize> {
    let rest = &token[index..];
    let starts_known = ABSOLUTE_PATH_PREFIXES
        .iter()
        .any(|prefix| rest.starts_with(prefix))
        || rest.starts_with("~/")
        || rest.starts_with("~\\")
        || rest.starts_with("$HOME")
        || rest.starts_with("$home")
        || rest.starts_with("%USERPROFILE%")
        || rest.starts_with("%userprofile%")
        || rest.starts_with("../")
        || rest.starts_with("..\\")
        || is_windows_drive_path(rest);
    let starts_standalone_slash = rest.starts_with('/')
        && previous_char(token, index).is_none_or(|prev| {
            !prev.is_ascii_alphanumeric()
                && !matches!(prev, '.' | '/' | '\\' | '_' | '-' | '~' | '$' | '%')
        });
    if !starts_known && !starts_standalone_slash {
        return None;
    }
    let mut end = index;
    while end < token.len() {
        let ch = token[end..].chars().next()?;
        if !path_char(ch) {
            break;
        }
        end += ch.len_utf8();
    }
    if end == index {
        return None;
    }
    Some(end)
}

/// Secret prefixes and JWT/login tokens embedded at a word boundary.
fn secret_span_end(token: &str, index: usize) -> Option<usize> {
    let rest = &token[index..];
    let lower = rest.to_ascii_lowercase();
    let boundary =
        previous_char(token, index).is_none_or(|prev| !prev.is_ascii_alphanumeric() && prev != '_');
    if !boundary {
        return None;
    }
    const PREFIXES: &[&str] = &[
        "sk-",
        "ghp_",
        "gho_",
        "ghu_",
        "github_pat_",
        "xoxb-",
        "xoxp-",
        "akia",
        "aiza",
        "glpat-",
        "npm_",
        "hf_",
        "-----begin",
    ];
    let matched_prefix = PREFIXES.iter().any(|prefix| {
        lower.starts_with(prefix) && (prefix == &"-----begin" || rest.len() >= prefix.len() + 4)
    });
    let jwt = lower.starts_with("ey") && rest.len() >= 20;
    if !matched_prefix && !jwt {
        return None;
    }
    let mut end = index;
    while end < token.len() {
        let ch = token[end..].chars().next()?;
        if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.' | '+' | '/' | '=') {
            end += ch.len_utf8();
        } else {
            break;
        }
    }
    if end == index {
        return None;
    }
    if jwt && token[index..end].split('.').count() < 3 {
        return None;
    }
    Some(end)
}

/// Project an upstream `toolCall.content[].path` onto a public resource: only
/// a path that resolves inside the canonical workspace (no traversal, no
/// symlink escape, glob meta or home shorthand; the final component may be a
/// new file) is projected, and only as its workspace-relative form. Absolute,
/// external or unresolvable paths are never projected.
pub fn project_resource(workspace: &Path, raw: &str) -> Option<String> {
    if !valid_text(raw, MAX_INTERACTION_STRING_BYTES) {
        return None;
    }
    let base = std::fs::canonicalize(workspace).ok()?;
    let resolved = crate::opencode::resolve_resource_in_directory(&base, raw)?;
    let relative = resolved.strip_prefix(&base).ok()?;
    let text = relative.to_str()?;
    (valid_text(text, MAX_INTERACTION_STRING_BYTES)).then(|| text.to_owned())
}

/// Opaque public tool-call id: the upstream `toolCallId` is hashed so no
/// native id reaches public events, logs or the persisted ledger.
pub fn public_tool_call_id(native: &str) -> String {
    format!("hermes-tool-{}", hash_prefix(native.as_bytes()))
}

/// Stable hash of a native id for ledger records and replay matching.
pub fn native_id_hash(native: &str) -> String {
    hash_prefix(native.as_bytes())
}

fn hash_prefix(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest
        .iter()
        .take(8)
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

pub(crate) fn valid_text(value: &str, max_bytes: usize) -> bool {
    !value.is_empty()
        && value.len() <= max_bytes
        && !value
            .chars()
            .any(|ch| ch.is_control() && !matches!(ch, '\n' | '\r' | '\t'))
}

/// Public permission action projected from the ACP `toolCall.kind`; unknown
/// kinds collapse to the shared `unknown` category.
fn permission_action(kind: Option<&str>) -> &'static str {
    match kind {
        Some("read" | "search") => "read",
        Some("edit") => "edit",
        Some("patch") => "patch",
        Some("delete") => "delete",
        Some("write") => "write",
        Some("execute") => "command",
        Some("fetch") => "webfetch",
        _ => "unknown",
    }
}

/// A `session/request_permission` server request parsed into either a tool
/// permission or, in the permission-card question mode, a clarify question.
#[derive(Debug, Clone, PartialEq)]
pub enum ParsedPermissionRequest {
    Permission {
        request: PermissionRequest,
        options: PermissionOptions,
        tool_call_id: Option<String>,
    },
    Question {
        info: FormInfo,
        /// `(opaque public option value, upstream optionId)`; the reply maps
        /// the public value back to the upstream id through the private
        /// pending entry, so no upstream id is ever a public id.
        options: Vec<(String, String)>,
        skip_option_id: Option<String>,
    },
    /// Refuse fail-closed: no allow/reject mapping exists for this shape.
    Unsupported,
}

struct WireOption<'a> {
    id: &'a str,
    kind: &'a str,
    label: Option<&'a str>,
}

fn wire_options<'a>(params: &'a Map<String, Value>) -> Vec<WireOption<'a>> {
    params
        .get("options")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default()
        .iter()
        .filter_map(|option| option.as_object())
        .filter_map(|option| {
            let id = option.get("optionId").and_then(Value::as_str)?;
            // Option ids become public choice values and skip ids; refuse
            // malformed ids (empty, oversized, control characters) outright
            // instead of letting them reach the card.
            valid_text(id, MAX_INTERACTION_STRING_BYTES).then_some(WireOption {
                id,
                kind: option.get("kind").and_then(Value::as_str)?,
                label: option
                    .get("name")
                    .or_else(|| option.get("label"))
                    .and_then(Value::as_str),
            })
        })
        .collect()
}

/// `sessionId` must be absent, `null` or the bound session id. Any other
/// JSON type (number, object, ...) is a malformed request and fails closed.
fn session_id_matches(params: &Map<String, Value>, session_id: &str) -> bool {
    match params.get("sessionId") {
        None | Some(Value::Null) => true,
        Some(Value::String(value)) => value == session_id,
        Some(_) => false,
    }
}

pub fn parse_permission_request(
    wire_id: &Value,
    params: Option<&Value>,
    session_id: &str,
    assistant_message_id: &str,
    workspace: &Path,
    question_mode: QuestionMode,
) -> Result<ParsedPermissionRequest, InteractionDiagnostic> {
    let Some(params) = params.and_then(Value::as_object) else {
        return Err(InteractionDiagnostic::ApprovalUnsupported);
    };
    if !session_id_matches(params, session_id) {
        return Err(InteractionDiagnostic::ApprovalUnsupported);
    }
    let tool_call = params.get("toolCall").and_then(Value::as_object);
    let native_tool_call_id = tool_call
        .and_then(|call| call.get("toolCallId"))
        .and_then(Value::as_str);
    let kind = tool_call
        .and_then(|call| call.get("kind"))
        .and_then(Value::as_str);
    let title = tool_call
        .and_then(|call| call.get("title"))
        .and_then(Value::as_str);
    let options = PermissionOptions::from_wire(params.get("options").unwrap_or(&Value::Null));
    let public_id = public_interaction_id("hermes-perm", session_id, assistant_message_id, wire_id);

    if question_mode == QuestionMode::PermissionCard
        && kind == Some("other")
        && options.is_choice_skip_card()
    {
        // Upstream text is projected only through the whitelisted, sanitised
        // title/label fields; upstream option ids become opaque public values.
        let Some(title) =
            title.and_then(|title| sanitize_public_text(title, MAX_INTERACTION_STRING_BYTES))
        else {
            return Err(InteractionDiagnostic::QuestionUnavailable);
        };
        let mut choices: Vec<FormOption> = Vec::new();
        let mut options: Vec<(String, String)> = Vec::new();
        let mut skip_option_id = None;
        for option in wire_options(params) {
            match option.kind {
                "allow_once" => {
                    let Some(label) = option.label.and_then(|label| {
                        sanitize_public_text(label, MAX_INTERACTION_STRING_BYTES)
                    }) else {
                        return Err(InteractionDiagnostic::QuestionUnavailable);
                    };
                    if choices.len() >= MAX_QUESTION_OPTIONS {
                        return Err(InteractionDiagnostic::QuestionUnavailable);
                    }
                    let value =
                        public_option_value(session_id, assistant_message_id, wire_id, option.id);
                    if choices
                        .iter()
                        .any(|choice: &FormOption| choice.value == value)
                    {
                        return Err(InteractionDiagnostic::QuestionUnavailable);
                    }
                    choices.push(FormOption {
                        value: value.clone(),
                        label,
                        description: None,
                    });
                    options.push((value, option.id.to_owned()));
                }
                "reject_once" => skip_option_id = Some(option.id.to_owned()),
                _ => {}
            }
        }
        if choices.len() < 2 {
            return Err(InteractionDiagnostic::QuestionUnavailable);
        }
        let info = FormInfo {
            id: public_id,
            session_id: session_id.to_owned(),
            title,
            metadata: None,
            fields: vec![FormField {
                key: QUESTION_FIELD_KEY.to_owned(),
                kind: "string".to_owned(),
                title: None,
                description: None,
                required: true,
                custom: false,
                options: choices,
            }],
        };
        return Ok(ParsedPermissionRequest::Question {
            info,
            options,
            skip_option_id,
        });
    }

    if !options.is_tool_approval() {
        return Err(InteractionDiagnostic::ApprovalUnsupported);
    }
    // Resources are only ever workspace-relative paths proven to resolve
    // inside the canonical workspace; absolute, external, home or symlink
    // escaping paths are dropped rather than projected.
    let mut resources: Vec<String> = Vec::new();
    if let Some(content) = tool_call
        .and_then(|call| call.get("content"))
        .and_then(Value::as_array)
    {
        for item in content {
            let Some(path) = item.get("path").and_then(Value::as_str) else {
                continue;
            };
            let Some(projected) = project_resource(workspace, path) else {
                continue;
            };
            if resources.len() >= MAX_PERMISSION_RESOURCES || resources.contains(&projected) {
                continue;
            }
            resources.push(projected);
        }
    }
    let tool_call_id = native_tool_call_id
        .filter(|id| valid_text(id, 512))
        .map(public_tool_call_id);
    let request = PermissionRequest {
        id: public_id,
        session_id: session_id.to_owned(),
        action: permission_action(kind).to_owned(),
        resources,
        save: Vec::new(),
        metadata: None,
        source: tool_call_id.as_ref().map(|tool_call_id| PermissionSource {
            message_id: assistant_message_id.to_owned(),
            tool_call_id: tool_call_id.clone(),
        }),
        // Titles repeat the resource path or the raw command; neither is
        // projected verbatim.
        message: None,
    };
    Ok(ParsedPermissionRequest::Permission {
        request,
        options,
        tool_call_id,
    })
}

/// Build the JSON-RPC result for a permission decision. Hermes offers only
/// `allow_once`/`deny`; `always` is unsupported and the optional reject
/// message is intentionally ignored (no wire field exists for it).
pub fn permission_decision_result(
    options: &PermissionOptions,
    decision: PermissionDecision,
) -> Result<Value, AdapterError> {
    // `always` is never offered to Hermes (ADR-0017): even a card that
    // advertises `allow_always` is answered fail-closed, never with a
    // persistent grant.
    let option_id = match decision {
        PermissionDecision::Once => options.allow_once.first().map(String::as_str),
        PermissionDecision::Always => {
            return Err(AdapterError::Unsupported(
                "hermes permission decision always is not supported".into(),
            ));
        }
        PermissionDecision::Reject => options.reject_once.as_deref(),
    };
    let Some(option_id) = option_id else {
        return Err(AdapterError::Unsupported(
            "hermes permission option is not offered".into(),
        ));
    };
    Ok(json!({"outcome": {"outcome": "selected", "optionId": option_id}}))
}

/// Build the JSON-RPC result for answering a clarify permission card.
pub fn permission_card_reply(
    options: &[(String, String)],
    value: &str,
) -> Result<Value, AdapterError> {
    let Some((_, option_id)) = options.iter().find(|(candidate, _)| candidate == value) else {
        return Err(AdapterError::Unsupported(
            "hermes clarify choice is not offered".into(),
        ));
    };
    Ok(json!({"outcome": {"outcome": "selected", "optionId": option_id}}))
}

/// Build the JSON-RPC result for skipping a clarify permission card: the
/// `reject_once` option when present, otherwise an explicit `cancelled`
/// outcome.
pub fn permission_card_skip(skip_option_id: Option<&str>) -> Value {
    match skip_option_id {
        Some(option_id) => json!({"outcome": {"outcome": "selected", "optionId": option_id}}),
        None => json!({"outcome": {"outcome": "cancelled"}}),
    }
}

/// A parsed `elicitation/create` form: exactly one required string enum field.
#[derive(Debug, Clone, PartialEq)]
pub struct ElicitationForm {
    pub info: FormInfo,
    /// `(opaque public option value, upstream enum value)`; the reply maps
    /// the public value back to the upstream value.
    pub values: Vec<(String, String)>,
}

pub fn parse_elicitation_create(
    wire_id: &Value,
    params: Option<&Value>,
    session_id: &str,
    assistant_message_id: &str,
    question_mode: QuestionMode,
) -> Result<ElicitationForm, InteractionDiagnostic> {
    if question_mode != QuestionMode::ElicitationForm {
        return Err(InteractionDiagnostic::QuestionUnavailable);
    }
    let unavailable = Err(InteractionDiagnostic::QuestionUnavailable);
    let Some(params) = params.and_then(Value::as_object) else {
        return unavailable;
    };
    if params.get("mode").and_then(Value::as_str) != Some("form") {
        return unavailable;
    }
    if !session_id_matches(params, session_id) {
        return unavailable;
    }
    // The message is the only whitelisted text field and is sanitised before
    // it becomes the public title.
    let Some(message) = params
        .get("message")
        .and_then(Value::as_str)
        .and_then(|message| sanitize_public_text(message, MAX_INTERACTION_STRING_BYTES))
    else {
        return unavailable;
    };
    let Some(schema) = params.get("requestedSchema").and_then(Value::as_object) else {
        return unavailable;
    };
    if schema.get("type").and_then(Value::as_str) != Some("object") {
        return unavailable;
    }
    let Some(properties) = schema.get("properties").and_then(Value::as_object) else {
        return unavailable;
    };
    let Some((key, property)) = properties.iter().next() else {
        return unavailable;
    };
    if properties.len() != 1
        || key != QUESTION_FIELD_KEY
        || property.get("type").and_then(Value::as_str) != Some("string")
    {
        return unavailable;
    }
    let required = schema
        .get("required")
        .and_then(Value::as_array)
        .is_some_and(|items| {
            items
                .iter()
                .any(|item| item.as_str() == Some(QUESTION_FIELD_KEY))
        });
    let Some(values) = property.get("enum").and_then(Value::as_array) else {
        return unavailable;
    };
    let mut options: Vec<FormOption> = Vec::new();
    let mut mapped: Vec<(String, String)> = Vec::new();
    for value in values {
        let Some(value) = value
            .as_str()
            .filter(|value| valid_text(value, MAX_INTERACTION_STRING_BYTES))
        else {
            return unavailable;
        };
        if options.len() >= MAX_QUESTION_OPTIONS {
            return unavailable;
        }
        let public = public_option_value(session_id, assistant_message_id, wire_id, value);
        // A repeated upstream value maps onto the same public value.
        if mapped.iter().any(|(existing, _)| *existing == public) {
            return unavailable;
        }
        let Some(label) = sanitize_public_text(value, MAX_INTERACTION_STRING_BYTES) else {
            return unavailable;
        };
        options.push(FormOption {
            value: public.clone(),
            label,
            description: None,
        });
        mapped.push((public, value.to_owned()));
    }
    if options.is_empty() {
        return unavailable;
    }
    let public_id = public_interaction_id("hermes-q", session_id, assistant_message_id, wire_id);
    let values = mapped;
    let info = FormInfo {
        id: public_id,
        session_id: session_id.to_owned(),
        title: message.to_owned(),
        metadata: None,
        fields: vec![FormField {
            key: QUESTION_FIELD_KEY.to_owned(),
            kind: "string".to_owned(),
            title: None,
            description: None,
            required,
            custom: false,
            options,
        }],
    };
    Ok(ElicitationForm { info, values })
}

/// Build the JSON-RPC result for an `elicitation/create` answer; the value
/// must be one of the enum values and is echoed under the field key.
pub fn elicitation_accept_result(
    values: &[(String, String)],
    answer: &Map<String, Value>,
) -> Result<Value, AdapterError> {
    if answer.len() != 1 {
        return Err(AdapterError::Unsupported(
            "hermes elicitation answer must have exactly one field".into(),
        ));
    }
    let Some(value) = answer
        .get(QUESTION_FIELD_KEY)
        .and_then(Value::as_str)
        .filter(|value| valid_text(value, MAX_INTERACTION_STRING_BYTES))
    else {
        return Err(AdapterError::Unsupported(
            "hermes elicitation answer field is invalid".into(),
        ));
    };
    let Some((_, upstream)) = values.iter().find(|(candidate, _)| candidate == value) else {
        return Err(AdapterError::Unsupported(
            "hermes elicitation answer is not an offered choice".into(),
        ));
    };
    let mut content = Map::new();
    content.insert(
        QUESTION_FIELD_KEY.to_owned(),
        Value::String(upstream.to_owned()),
    );
    Ok(json!({"action": "accept", "content": content}))
}

/// Build the JSON-RPC result for declining an `elicitation/create`; Hermes
/// maps a decline onto the same skip semantics as the permission card.
pub fn elicitation_decline_result() -> Value {
    json!({"action": "decline"})
}

/// The JSON-RPC error the adapter answers when it refuses a surfaced server
/// request (`-32601`, identical to the transport's own fail-closed reply).
pub fn refused_server_request_error() -> (i64, &'static str) {
    (RPC_METHOD_NOT_FOUND, "Method not found")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wire_params(kind: &str, options: Value) -> Value {
        json!({
            "sessionId": "s1",
            "toolCall": {"toolCallId": "native-tool-1", "title": "Approve edit: f.txt", "kind": kind,
                         "content": [{"type": "diff", "path": "f.txt"}]},
            "options": options
        })
    }

    fn choice_card() -> Value {
        json!([
            {"optionId": "choice-0", "kind": "allow_once", "name": "red (Recommended)"},
            {"optionId": "choice-1", "kind": "allow_once", "name": "blue"},
            {"optionId": "skip", "kind": "reject_once", "name": "Skip"}
        ])
    }

    fn workspace() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    /// `<prefix>-<16 lower hex>`: opaque, bounded, no native id or control
    /// characters.
    fn is_opaque_id(id: &str, prefix: &str) -> bool {
        id.strip_prefix(prefix)
            .and_then(|rest| rest.strip_prefix('-'))
            .is_some_and(|hash| {
                hash.len() == 16
                    && hash
                        .chars()
                        .all(|ch| ch.is_ascii_digit() || ('a'..='f').contains(&ch))
            })
    }

    #[test]
    fn wire_id_normalization_is_type_tagged_and_cross_type_public_ids_differ() {
        // Normalised raw JSON-RPC ids keep number and string types apart:
        // `1` and `"1"` may coexist in one turn, while repeated numbers or
        // repeated strings are the same wire id.
        let number_one = normalize_wire_id(&json!(1)).unwrap();
        let string_one = normalize_wire_id(&json!("1")).unwrap();
        assert_eq!(number_one, "number:1");
        assert_eq!(string_one, "string:1");
        assert_ne!(number_one, string_one);
        assert_eq!(normalize_wire_id(&json!(1.0)).unwrap(), number_one);
        assert_eq!(normalize_wire_id(&json!(1u64)).unwrap(), number_one);
        assert_eq!(normalize_wire_id(&json!(424242)).unwrap(), "number:424242");
        assert_eq!(
            normalize_wire_id(&json!("424242")).unwrap(),
            "string:424242"
        );
        assert_eq!(normalize_wire_id(&json!(null)).unwrap(), "null");
        assert_eq!(normalize_wire_id(&json!("null")).unwrap(), "string:null");
        // A raw string that looks like a tagged number cannot collide with a
        // real number key.
        assert_ne!(normalize_wire_id(&json!("number:1")).unwrap(), number_one);
        assert_eq!(normalize_wire_id(&json!(true)), None);
        assert_eq!(normalize_wire_id(&json!([1])), None);
        assert_eq!(normalize_wire_id(&json!({"id": 1})), None);
        // The same raw wire id hashes to different public ids depending on
        // the interaction type; tracking the public id alone would miss the
        // cross-type reuse that this key catches.
        let perm = public_interaction_id("hermes-perm", "s1", "hermes-msg-1", &json!(424242));
        let elicit = public_interaction_id("hermes-q", "s1", "hermes-msg-1", &json!(424242));
        assert_ne!(perm, elicit);
    }

    #[test]
    fn question_branches_are_mutually_exclusive() {
        assert_eq!(QuestionMode::resolve(false, false), QuestionMode::Blocked);
        assert_eq!(QuestionMode::resolve(false, true), QuestionMode::Blocked);
        assert_eq!(
            QuestionMode::resolve(true, false),
            QuestionMode::PermissionCard
        );
        assert_eq!(
            QuestionMode::resolve(true, true),
            QuestionMode::ElicitationForm
        );
        assert!(!QuestionMode::Blocked.supported());
        assert!(QuestionMode::PermissionCard.supported());
        assert!(QuestionMode::ElicitationForm.supported());
        assert!(QuestionMode::ElicitationForm.declares_elicitation_form());
        assert!(!QuestionMode::PermissionCard.declares_elicitation_form());
    }

    #[test]
    fn permission_wait_is_bounded_and_clamped_by_the_turn() {
        assert_eq!(
            sanitize_permission_wait(None),
            HERMES_PERMISSION_WAIT_DEFAULT
        );
        assert_eq!(
            sanitize_permission_wait(Some(Duration::ZERO)),
            HERMES_PERMISSION_WAIT_DEFAULT
        );
        assert_eq!(
            sanitize_permission_wait(Some(HERMES_PERMISSION_WAIT_MAX + Duration::from_millis(1))),
            HERMES_PERMISSION_WAIT_DEFAULT
        );
        assert_eq!(
            sanitize_permission_wait(Some(Duration::from_millis(250))),
            Duration::from_millis(250)
        );
        let turn_deadline = Instant::now() + Duration::from_millis(100);
        let bounded = bounded_wait_after_minus_32601(HERMES_PERMISSION_WAIT_DEFAULT, turn_deadline);
        assert!(bounded <= turn_deadline);
    }

    #[test]
    fn permission_allow_and_deny_map_onto_offered_options_without_message() {
        let work = workspace();
        let options = json!([
            {"optionId": "allow_once", "kind": "allow_once", "name": "Allow once"},
            {"optionId": "deny", "kind": "reject_once", "name": "Deny"}
        ]);
        let parsed = parse_permission_request(
            &json!(41),
            Some(&wire_params("edit", options)),
            "s1",
            "hermes-msg-1",
            work.path(),
            QuestionMode::Blocked,
        )
        .unwrap();
        let ParsedPermissionRequest::Permission {
            request,
            options,
            tool_call_id,
        } = parsed
        else {
            panic!("expected a permission");
        };
        // The public id is an opaque derivation: no native id, stable.
        assert!(is_opaque_id(&request.id, "hermes-perm"));
        assert_ne!(request.id, "hermes-perm-41");
        assert_eq!(
            request.id,
            public_interaction_id("hermes-perm", "s1", "hermes-msg-1", &json!(41))
        );
        assert_ne!(
            request.id,
            public_interaction_id("hermes-perm", "s2", "hermes-msg-1", &json!(41))
        );
        assert_ne!(
            request.id,
            public_interaction_id("hermes-perm", "s1", "hermes-msg-2", &json!(41))
        );
        assert_ne!(
            request.id,
            public_interaction_id("hermes-perm", "s1", "hermes-msg-1", &json!(42))
        );
        assert_eq!(request.action, "edit");
        // A workspace-relative path is projected as such.
        assert_eq!(request.resources, vec!["f.txt".to_owned()]);
        assert!(request.message.is_none());
        assert!(!format!("{request:?}").contains("native-tool-1"));
        assert_eq!(
            request.source.map(|source| source.tool_call_id),
            tool_call_id
        );
        assert_eq!(
            permission_decision_result(&options, PermissionDecision::Once).unwrap(),
            json!({"outcome": {"outcome": "selected", "optionId": "allow_once"}})
        );
        assert_eq!(
            permission_decision_result(&options, PermissionDecision::Reject).unwrap(),
            json!({"outcome": {"outcome": "selected", "optionId": "deny"}})
        );
        assert!(matches!(
            permission_decision_result(&options, PermissionDecision::Always),
            Err(AdapterError::Unsupported(_))
        ));
    }

    /// B1: upstream paths are only projected as safe workspace-relative
    /// paths; absolute, external, home, traversal and symlink-escaping paths
    /// never reach a public event.
    #[test]
    fn resources_are_workspace_relative_and_outside_paths_are_dropped() {
        let work = workspace();
        let base = work.path().canonicalize().unwrap();
        std::fs::create_dir_all(base.join("src")).unwrap();
        std::fs::write(base.join("src/old.rs"), "x").unwrap();
        let outside = tempfile::tempdir().unwrap();
        let outside_file = outside.path().join("secret.txt");
        std::fs::write(&outside_file, "token").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(outside.path(), base.join("escape")).unwrap();
        let absolute_inside = base.join("src/new.rs");
        let mut params = wire_params(
            "edit",
            json!([
                {"optionId": "allow_once", "kind": "allow_once", "name": "Allow once"},
                {"optionId": "deny", "kind": "reject_once", "name": "Deny"}
            ]),
        );
        let paths = vec![
            json!({"type": "diff", "path": "src/old.rs"}),
            json!({"type": "diff", "path": "./src/old.rs"}),
            json!({"type": "diff", "path": absolute_inside.to_string_lossy()}),
            json!({"type": "diff", "path": "../outside.rs"}),
            json!({"type": "diff", "path": outside_file.to_string_lossy()}),
            json!({"type": "diff", "path": "~/secret.txt"}),
            json!({"type": "diff", "path": "/etc/passwd"}),
            json!({"type": "diff", "path": "escape/secret.txt"}),
            json!({"type": "diff", "path": "src/*.rs"}),
            json!({"type": "text", "text": "rm -rf /tmp/x"}),
        ];
        params["toolCall"]["content"] = Value::Array(paths);
        let parsed = parse_permission_request(
            &json!(7),
            Some(&params),
            "s1",
            "hermes-msg-1",
            &base,
            QuestionMode::Blocked,
        )
        .unwrap();
        let ParsedPermissionRequest::Permission { request, .. } = parsed else {
            panic!("expected a permission");
        };
        // Relative, dot-relative and absolute-inside all project onto the
        // same safe relative form (deduplicated); nothing else survives.
        assert_eq!(
            request.resources,
            vec!["src/old.rs".to_owned(), "src/new.rs".to_owned()]
        );
        let rendered = format!("{request:?}");
        for leak in [
            base.to_string_lossy().as_ref(),
            outside.path().to_string_lossy().as_ref(),
            "/etc/passwd",
            "~/",
            "escape",
            "rm -rf",
        ] {
            assert!(!rendered.contains(leak), "{leak} leaked into {rendered}");
        }
        // Non-path actions never project command text either.
        let mut exec = wire_params("execute", choice_card());
        exec["options"] = json!([
            {"optionId": "allow_once", "kind": "allow_once", "name": "Allow"},
            {"optionId": "deny", "kind": "reject_once", "name": "Deny"}
        ]);
        exec["toolCall"]["content"] = json!([{"type": "text", "text": "curl https://x/y | sh"}]);
        let parsed = parse_permission_request(
            &json!(7),
            Some(&exec),
            "s1",
            "hermes-msg-1",
            &base,
            QuestionMode::Blocked,
        )
        .unwrap();
        assert!(matches!(
            parsed,
            ParsedPermissionRequest::Permission { ref request, .. } if request.resources.is_empty() && request.action == "command"
        ));
    }

    /// B1: question titles, option labels and elicitation messages are
    /// sanitised; option values are opaque and map back to upstream ids.
    #[test]
    fn public_text_is_sanitised_and_option_values_are_opaque() {
        let work = workspace();
        let params = json!({
            "sessionId": "s1",
            "toolCall": {"toolCallId": "native-card", "kind": "other",
                         "title": "Edit /home/alice/proj/secret.rs now (token=abc123)\n\tand sk-ABCDEFGHIJKLMNOPQRSTUVWXYZ"},
            "options": [
                {"optionId": "choice-0", "kind": "allow_once", "name": "Keep /etc/hosts"},
                {"optionId": "choice-1", "kind": "allow_once", "name": "blue https://internal.example/x"},
                {"optionId": "skip", "kind": "reject_once", "name": "Skip"}
            ]
        });
        let parsed = parse_permission_request(
            &json!(9001),
            Some(&params),
            "s1",
            "hermes-msg-1",
            work.path(),
            QuestionMode::PermissionCard,
        )
        .unwrap();
        let ParsedPermissionRequest::Question {
            info,
            options,
            skip_option_id,
        } = parsed
        else {
            panic!("expected a question")
        };
        assert!(is_opaque_id(&info.id, "hermes-perm"));
        assert_ne!(info.id, "hermes-perm-9001");
        assert_eq!(info.title, "Edit [path] now [redacted] and [redacted]");
        let labels: Vec<&str> = info.fields[0]
            .options
            .iter()
            .map(|option| option.label.as_str())
            .collect();
        assert_eq!(labels, vec!["Keep [path]", "blue [url]"]);
        for option in &info.fields[0].options {
            assert!(option.value.starts_with("hermes-opt-"));
            assert_ne!(option.value, "choice-0");
            assert_ne!(option.value, "choice-1");
        }
        // Public values map back to the upstream ids only through the
        // private pending mapping; upstream ids are never public values.
        let blue = &info.fields[0].options[1].value;
        assert_eq!(
            permission_card_reply(&options, blue).unwrap(),
            json!({"outcome": {"outcome": "selected", "optionId": "choice-1"}})
        );
        assert!(permission_card_reply(&options, "choice-1").is_err());
        assert_eq!(skip_option_id.as_deref(), Some("skip"));
        let rendered = format!("{info:?}");
        for leak in [
            "/home/alice",
            "/etc/hosts",
            "https://",
            "abc123",
            "sk-",
            "choice-0",
        ] {
            assert!(!rendered.contains(leak), "{leak} leaked into {rendered}");
        }

        let elicitation = json!({
            "sessionId": "s1",
            "mode": "form",
            "message": "Delete ~/.ssh/id_rsa? api_key=ZZZZZZZZZZZZZZZZ Bearer eyJhbGciOi.payload.sig",
            "requestedSchema": {
                "type": "object",
                "properties": {"answer": {"type": "string", "enum": ["yes", "no $HOME/x"]}},
                "required": ["answer"]
            }
        });
        let form = parse_elicitation_create(
            &json!("wid"),
            Some(&elicitation),
            "s1",
            "hermes-msg-1",
            QuestionMode::ElicitationForm,
        )
        .unwrap();
        assert!(is_opaque_id(&form.info.id, "hermes-q"));
        assert_ne!(form.info.id, "hermes-q-wid");
        assert_eq!(
            form.info.title,
            "Delete [path] [redacted] Bearer [redacted]"
        );
        let labels: Vec<&str> = form.info.fields[0]
            .options
            .iter()
            .map(|option| option.label.as_str())
            .collect();
        assert_eq!(labels, vec!["yes", "no [path]"]);
        for (public, upstream) in &form.values {
            assert!(public.starts_with("hermes-opt-"));
            assert_ne!(public, upstream);
        }
        let mut answer = Map::new();
        answer.insert(
            QUESTION_FIELD_KEY.to_owned(),
            Value::String(form.values[0].0.clone()),
        );
        assert_eq!(
            elicitation_accept_result(&form.values, &answer).unwrap(),
            json!({"action": "accept", "content": {"answer": "yes"}})
        );
        // The upstream enum value itself is not an accepted public answer.
        answer.insert(QUESTION_FIELD_KEY.to_owned(), json!("yes"));
        assert!(elicitation_accept_result(&form.values, &answer).is_err());
        answer.insert(QUESTION_FIELD_KEY.to_owned(), json!("green"));
        assert!(elicitation_accept_result(&form.values, &answer).is_err());
        assert_eq!(elicitation_decline_result(), json!({"action": "decline"}));
    }

    #[test]
    fn sanitize_public_text_markers() {
        assert_eq!(
            sanitize_public_text("  a\tb\n\nc  ", 64).as_deref(),
            Some("a b c")
        );
        assert_eq!(
            sanitize_public_text("C:\\Users\\bob\\x y", 64).as_deref(),
            Some("[path] y")
        );
        assert_eq!(
            sanitize_public_text("password=hunter2 user", 64).as_deref(),
            Some("[redacted] user")
        );
        assert_eq!(
            sanitize_public_text("ghp_0123456789abcdefXYZ", 64).as_deref(),
            Some("[redacted]")
        );
        assert_eq!(
            sanitize_public_text("0123456789abcdef0123456789abcdef", 64).as_deref(),
            Some("[redacted]")
        );
        assert_eq!(sanitize_public_text(" \t\n", 64), None);
        let long = "word ".repeat(2000);
        let bounded = sanitize_public_text(&long, 100).unwrap();
        assert!(bounded.len() <= 100);
        assert!(bounded.starts_with("word word"));
    }

    #[test]
    fn sanitize_public_text_blocks_delimiters_assignments_embedded_and_bearer() {
        // Delimiters around paths/secrets (Markdown backticks, emphasis,
        // sentence punctuation) must not bypass classification.
        let backtick = sanitize_public_text("Edit `/home/alice/.ssh/id_rsa`?", 1024).unwrap();
        assert_eq!(backtick, "Edit [path]");
        assert!(!backtick.contains("/home/alice"));
        let star = sanitize_public_text("*~/.env* _/root/secret_ !(/Users/bob/x)", 1024).unwrap();
        assert_eq!(star, "[path] [path] [path]");
        assert!(!star.contains("~/") && !star.contains("/root/") && !star.contains("/Users/"));

        // Assignment right-hand sides and embedded non-space sensitive spans.
        for (input, marker) in [
            ("path=/home/alice/.env", "[path]"),
            ("file=~/.ssh/id_rsa", "[path]"),
            ("OPENAI_API_KEY=sk-123456", "[redacted]"),
            ("LITELLM_API_KEY=secret123", "[redacted]"),
            ("access_token=abc123", "[redacted]"),
            ("client_secret=short", "[redacted]"),
            ("db_password=short", "[redacted]"),
            ("service_credential=short", "[redacted]"),
            ("Authorization: Bearer abcdef123456", "[redacted]"),
            ("Authorization:Bearer abcdef123456", "[redacted]"),
            ("../secret/.env", "[path]"),
            ("url=https://internal.example/x", "[url]"),
            ("C:\\Users\\bob\\x", "[path]"),
            ("A:/secret", "[path]"),
            ("ghp_0123456789abcdef", "[redacted]"),
            ("sk-1234567890abcdef", "[redacted]"),
            ("eyJhbGciOi.payload.sig", "[redacted]"),
            ("-----BEGIN RSA PRIVATE KEY----- secret", "[redacted]"),
            ("是否删除/home/alice/.env？", "[path]"),
            ("中文../secret/.env", "[path]"),
        ] {
            let sanitized = sanitize_public_text(input, 1024).unwrap();
            assert!(
                sanitized.contains(marker),
                "{input:?} -> {sanitized:?} should contain {marker:?}"
            );
            for leak in [
                "/home/alice",
                "~/.ssh",
                "/root/",
                "/Users/",
                "../",
                "://",
                "sk-123456",
                "secret123",
                "abc123",
                "ghp_0123",
                "eyJhbGci",
                "C:\\Users",
                "A:/secret",
            ] {
                assert!(
                    !sanitized.contains(leak),
                    "{leak:?} leaked from {input:?}: {sanitized:?}"
                );
            }
        }
        // Embedded in Chinese text without whitespace keeps the non-sensitive
        // context and only replaces the path span.
        let chinese = sanitize_public_text("是否删除/home/alice/.env？", 1024).unwrap();
        assert_eq!(chinese, "是否删除[path]？");
        // Cross-space Bearer token of any short length is redacted.
        let bearer = sanitize_public_text("Bearer abcdef123456 tail", 1024).unwrap();
        assert_eq!(bearer, "Bearer [redacted] tail");
        // Short `A:` / `Q:` labels and normal prose/options are not
        // over-redacted; relative workspace paths stay readable.
        let normal = "A: Q: red (Recommended) src/old.rs thing=value";
        assert_eq!(sanitize_public_text(normal, 1024).as_deref(), Some(normal));
        assert_eq!(sanitize_public_text("A:", 64).as_deref(), Some("A:"));
        assert_eq!(sanitize_public_text("Q:", 64).as_deref(), Some("Q:"));
    }

    /// S2: malformed option ids and non-string `sessionId` values fail
    /// closed; `always` is unsupported even when a card advertises it.
    #[test]
    fn malformed_option_and_session_ids_fail_closed() {
        let work = workspace();
        // A control character in the only reject option: neither a choice/skip
        // card nor a tool approval.
        let mut options = choice_card();
        options[2]["optionId"] = json!("bad\u{1}id");
        for mode in [QuestionMode::PermissionCard, QuestionMode::Blocked] {
            assert_eq!(
                parse_permission_request(
                    &json!(7),
                    Some(&wire_params("other", options.clone())),
                    "s1",
                    "hermes-msg-1",
                    work.path(),
                    mode
                )
                .unwrap_err(),
                InteractionDiagnostic::ApprovalUnsupported
            );
        }
        // An oversized allow option is dropped, leaving a single allow_once
        // plus the reject: the tool-approval shape, never a question card.
        let mut oversized = choice_card();
        oversized[0]["optionId"] = json!(format!(
            "choice-{}",
            "x".repeat(MAX_INTERACTION_STRING_BYTES)
        ));
        match parse_permission_request(
            &json!(7),
            Some(&wire_params("other", oversized)),
            "s1",
            "hermes-msg-1",
            work.path(),
            QuestionMode::PermissionCard,
        )
        .unwrap()
        {
            ParsedPermissionRequest::Permission { request, .. } => {
                // `other` collapses onto the shared unknown category.
                assert_eq!(request.action, "unknown");
            }
            other => panic!("expected the tool-approval shape, got {other:?}"),
        }
        // `sessionId`: absent/null/matching are fine; any other type or value
        // is malformed.
        for session_id in [json!(12345), json!({"id": "s1"}), json!(["s1"])] {
            let mut params = wire_params("edit", choice_card());
            params["sessionId"] = session_id.clone();
            assert_eq!(
                parse_permission_request(
                    &json!(7),
                    Some(&params),
                    "s1",
                    "hermes-msg-1",
                    work.path(),
                    QuestionMode::Blocked
                )
                .unwrap_err(),
                InteractionDiagnostic::ApprovalUnsupported,
                "{session_id}"
            );
        }
        let approval = json!([
            {"optionId": "allow_once", "kind": "allow_once", "name": "Allow once"},
            {"optionId": "deny", "kind": "reject_once", "name": "Deny"}
        ]);
        for session_id in [Value::Null, json!("s1")] {
            let mut params = wire_params("edit", approval.clone());
            params["sessionId"] = session_id;
            assert!(
                parse_permission_request(
                    &json!(7),
                    Some(&params),
                    "s1",
                    "hermes-msg-1",
                    work.path(),
                    QuestionMode::Blocked
                )
                .is_ok()
            );
        }
        let mut elicitation = json!({
            "sessionId": 7,
            "mode": "form",
            "message": "Pick",
            "requestedSchema": {"type": "object", "properties": {"answer": {"type": "string", "enum": ["a", "b"]}}, "required": ["answer"]}
        });
        assert_eq!(
            parse_elicitation_create(
                &json!(9),
                Some(&elicitation),
                "s1",
                "hermes-msg-1",
                QuestionMode::ElicitationForm
            )
            .unwrap_err(),
            InteractionDiagnostic::QuestionUnavailable
        );
        elicitation["sessionId"] = json!("s1");
        assert!(
            parse_elicitation_create(
                &json!(9),
                Some(&elicitation),
                "s1",
                "hermes-msg-1",
                QuestionMode::ElicitationForm
            )
            .is_ok()
        );
        // `always` is never answered, even when advertised.
        let options = PermissionOptions::from_wire(&json!([
            {"optionId": "allow_once", "kind": "allow_once", "name": "Allow once"},
            {"optionId": "allow_always", "kind": "allow_always", "name": "Always"},
            {"optionId": "deny", "kind": "reject_once", "name": "Deny"}
        ]));
        assert!(options.allow_always.is_some());
        assert!(matches!(
            permission_decision_result(&options, PermissionDecision::Always),
            Err(AdapterError::Unsupported(_))
        ));
    }

    #[test]
    fn default_toolset_question_shapes_are_blocked_even_when_card_like() {
        let work = workspace();
        assert_eq!(
            parse_permission_request(
                &json!(7),
                Some(&wire_params("other", choice_card())),
                "s1",
                "hermes-msg-1",
                work.path(),
                QuestionMode::Blocked,
            )
            .unwrap_err(),
            InteractionDiagnostic::ApprovalUnsupported
        );
    }

    #[test]
    fn explicit_clarify_card_projects_as_a_question_and_replies_by_option_id() {
        let work = workspace();
        let parsed = parse_permission_request(
            &json!("wire-id"),
            Some(&wire_params("other", choice_card())),
            "s1",
            "hermes-msg-1",
            work.path(),
            QuestionMode::PermissionCard,
        )
        .unwrap();
        let ParsedPermissionRequest::Question {
            info,
            options,
            skip_option_id,
        } = parsed
        else {
            panic!("expected a question");
        };
        assert!(is_opaque_id(&info.id, "hermes-perm"));
        assert_ne!(info.id, "hermes-perm-wire-id");
        assert_eq!(info.fields.len(), 1);
        assert_eq!(info.fields[0].key, QUESTION_FIELD_KEY);
        assert_eq!(info.fields[0].kind, "string");
        assert_eq!(info.fields[0].options[1].label, "blue");
        let (public_choice_1, upstream_choice_1) = &options[1];
        assert_eq!(upstream_choice_1, "choice-1");
        assert_ne!(public_choice_1, "choice-1");
        assert_eq!(
            permission_card_reply(&options, public_choice_1).unwrap(),
            json!({"outcome": {"outcome": "selected", "optionId": "choice-1"}})
        );
        assert!(permission_card_reply(&options, "green").is_err());
        assert!(permission_card_reply(&options, "choice-1").is_err());
        assert_eq!(
            permission_card_skip(skip_option_id.as_deref()),
            json!({"outcome": {"outcome": "selected", "optionId": "skip"}})
        );
        assert_eq!(
            permission_card_skip(None),
            json!({"outcome": {"outcome": "cancelled"}})
        );
        // A real edit approval in permission-card mode is still a permission.
        let approval = json!([
            {"optionId": "allow_once", "kind": "allow_once", "name": "Allow once"},
            {"optionId": "deny", "kind": "reject_once", "name": "Deny"}
        ]);
        assert!(matches!(
            parse_permission_request(
                &json!(3),
                Some(&wire_params("edit", approval)),
                "s1",
                "hermes-msg-1",
                work.path(),
                QuestionMode::PermissionCard
            )
            .unwrap(),
            ParsedPermissionRequest::Permission { .. }
        ));
    }

    #[test]
    fn elicitation_form_requires_single_string_enum_and_replies_with_accept_or_decline() {
        let params = json!({
            "sessionId": "s1",
            "mode": "form",
            "message": "Which color do you prefer?",
            "requestedSchema": {
                "type": "object",
                "properties": {"answer": {"type": "string", "enum": ["red (Recommended)", "blue"]}},
                "required": ["answer"]
            }
        });
        let form = parse_elicitation_create(
            &json!(5),
            Some(&params),
            "s1",
            "hermes-msg-1",
            QuestionMode::ElicitationForm,
        )
        .unwrap();
        assert_eq!(
            form.info.id,
            public_interaction_id("hermes-q", "s1", "hermes-msg-1", &json!(5))
        );
        assert!(is_opaque_id(&form.info.id, "hermes-q"));
        assert_ne!(form.info.id, "hermes-q-5");
        assert_eq!(
            form.values
                .iter()
                .map(|(_, upstream)| upstream.as_str())
                .collect::<Vec<_>>(),
            vec!["red (Recommended)", "blue"]
        );
        assert!(form.info.fields[0].required);
        let mut answer = Map::new();
        answer.insert("answer".to_owned(), Value::String(form.values[1].0.clone()));
        assert_eq!(
            elicitation_accept_result(&form.values, &answer).unwrap(),
            json!({"action": "accept", "content": {"answer": "blue"}})
        );
        answer.insert("answer".to_owned(), json!("green"));
        assert!(elicitation_accept_result(&form.values, &answer).is_err());
        // The raw upstream enum value is not a public answer.
        answer.insert("answer".to_owned(), json!("blue"));
        assert!(elicitation_accept_result(&form.values, &answer).is_err());
        assert_eq!(elicitation_decline_result(), json!({"action": "decline"}));
        // Two properties or a non-enum string are outside the verified shape.
        let two = json!({"mode": "form", "message": "q", "requestedSchema": {"type": "object", "properties": {"answer": {"type": "string"}, "x": {"type": "string"}}}});
        assert!(
            parse_elicitation_create(
                &json!(1),
                Some(&two),
                "s1",
                "hermes-msg-1",
                QuestionMode::ElicitationForm
            )
            .is_err()
        );
        let free_text = json!({"mode": "form", "message": "q", "requestedSchema": {"type": "object", "properties": {"answer": {"type": "string"}}}});
        assert!(
            parse_elicitation_create(
                &json!(1),
                Some(&free_text),
                "s1",
                "hermes-msg-1",
                QuestionMode::ElicitationForm
            )
            .is_err()
        );
    }
}
