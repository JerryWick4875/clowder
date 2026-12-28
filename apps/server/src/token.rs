use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::auth;

pub const TOKEN_TTL_SECS: i64 = 300;
pub const MAX_ACTIVE_TOKENS_PER_OWNER: i64 = 8;
pub const MAX_TOKEN_NAME_CHARS: usize = 64;
pub const MAX_TOKEN_SCOPES: usize = Capability::IMPLEMENTED.len();
pub const TOKEN_CREATE_LIMIT: u32 = 16;
pub const TOKEN_REVOKE_LIMIT: u32 = 32;
pub const TOKEN_VALIDATION_LIMIT: u32 = 120;
pub const TOKEN_RATE_LIMIT_WINDOW_SECS: u64 = 60;
pub const TOKEN_RATE_LIMIT_MAX_ENTRIES: usize = 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Capability {
    ReadTargets,
    WriteSessions,
    ControlInteractions,
    ControlStop,
    ManageTokens,
    Files,
    Bot,
    Delegation,
}

impl Capability {
    pub const IMPLEMENTED: [Self; 8] = [
        Self::ReadTargets,
        Self::WriteSessions,
        Self::ControlInteractions,
        Self::ControlStop,
        Self::ManageTokens,
        Self::Files,
        Self::Bot,
        Self::Delegation,
    ];
    pub const RESERVED: [&'static str; 0] = [];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::ReadTargets => "read_targets",
            Self::WriteSessions => "write_sessions",
            Self::ControlInteractions => "control_interactions",
            Self::ControlStop => "control_stop",
            Self::ManageTokens => "manage_tokens",
            Self::Files => "files",
            Self::Bot => "bot",
            Self::Delegation => "delegation",
        }
    }

    pub fn implemented(name: &str) -> Option<Self> {
        Self::IMPLEMENTED
            .into_iter()
            .find(|capability| capability.as_str() == name)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScopeSelection {
    Full,
    Explicit(BTreeSet<Capability>),
}

pub fn generate_token_id() -> String {
    format!("tok_{}", &auth::generate_token()[..24])
}

pub fn generate_token_secret() -> String {
    format!("clw_token_{}", auth::generate_token())
}

pub fn valid_token_name(name: &str) -> bool {
    let length = name.chars().count();
    (1..=MAX_TOKEN_NAME_CHARS).contains(&length)
        && name.trim() == name
        && !name.chars().any(char::is_control)
}

/// Central route registry for external Bearer authorization. `None` is
/// fail-closed: the route is browser-only, public, Daemon-only, or unknown.
pub fn required_capability(method: &str, path: &str) -> Option<Capability> {
    if path == "/api/capabilities" && method == "GET" {
        return Some(Capability::ManageTokens);
    }
    if path == "/api/bots" && matches!(method, "GET" | "POST") {
        return Some(Capability::Bot);
    }
    if let Some(rest) = path.strip_prefix("/api/bots/") {
        if !rest.is_empty() && !rest.contains('/') && matches!(method, "GET" | "PATCH" | "DELETE") {
            return Some(Capability::Bot);
        }
        if method == "GET"
            && rest
                .strip_suffix("/sessions")
                .is_some_and(|id| !id.is_empty() && !id.contains('/'))
        {
            return Some(Capability::Bot);
        }
        if method == "POST"
            && (rest
                .strip_suffix("/disable")
                .is_some_and(|id| !id.is_empty() && !id.contains('/'))
                || rest
                    .strip_suffix("/enable")
                    .is_some_and(|id| !id.is_empty() && !id.contains('/')))
        {
            return Some(Capability::Bot);
        }
    }
    if matches!(method, "GET" | "POST") && path == "/api/tokens" {
        return Some(Capability::ManageTokens);
    }
    if method == "POST"
        && path
            .strip_prefix("/api/tokens/")
            .and_then(|rest| rest.strip_suffix("/revoke"))
            .is_some_and(|id| !id.is_empty() && !id.contains('/'))
    {
        return Some(Capability::ManageTokens);
    }
    if path == "/api/environments" && method == "GET" {
        return Some(Capability::ReadTargets);
    }
    if let Some(rest) = path.strip_prefix("/api/environments/") {
        if method == "GET"
            && rest
                .strip_suffix("/schedulability")
                .is_some_and(|id| !id.is_empty() && !id.contains('/'))
        {
            return Some(Capability::ReadTargets);
        }
        if method == "GET"
            && rest
                .strip_suffix("/instances")
                .is_some_and(|id| !id.is_empty() && !id.contains('/'))
        {
            return Some(Capability::ReadTargets);
        }
        if method == "POST"
            && rest
                .strip_suffix("/target/check")
                .is_some_and(|id| !id.is_empty() && !id.contains('/'))
        {
            return Some(Capability::ReadTargets);
        }
    }
    if path == "/api/sessions" {
        return match method {
            "GET" => Some(Capability::ReadTargets),
            "POST" => Some(Capability::WriteSessions),
            _ => None,
        };
    }
    if let Some(rest) = path.strip_prefix("/api/sessions/") {
        if method == "GET" && !rest.is_empty() && !rest.contains('/') {
            return Some(Capability::ReadTargets);
        }
        if method == "GET"
            && rest
                .strip_suffix("/events")
                .is_some_and(|id| !id.is_empty() && !id.contains('/'))
        {
            return Some(Capability::ReadTargets);
        }
        if method == "GET"
            && rest
                .strip_suffix("/delegations")
                .is_some_and(|id| !id.is_empty() && !id.contains('/'))
        {
            return Some(Capability::Delegation);
        }
        if method == "GET"
            && rest
                .strip_suffix("/files/tree")
                .is_some_and(|id| !id.is_empty() && !id.contains('/'))
        {
            return Some(Capability::Files);
        }
        if method == "GET"
            && rest
                .strip_suffix("/files/read")
                .is_some_and(|id| !id.is_empty() && !id.contains('/'))
        {
            return Some(Capability::Files);
        }
        if method == "GET"
            && rest
                .strip_suffix("/git/status")
                .is_some_and(|id| !id.is_empty() && !id.contains('/'))
        {
            return Some(Capability::Files);
        }
        if method == "GET"
            && rest
                .strip_suffix("/git/diff")
                .is_some_and(|id| !id.is_empty() && !id.contains('/'))
        {
            return Some(Capability::Files);
        }
        if method == "POST"
            && rest
                .strip_suffix("/stop")
                .is_some_and(|id| !id.is_empty() && !id.contains('/'))
        {
            return Some(Capability::ControlStop);
        }
        if method == "POST"
            && rest
                .split_once("/interactions/")
                .is_some_and(|(session_id, interaction)| {
                    !session_id.is_empty()
                        && !session_id.contains('/')
                        && interaction
                            .strip_suffix("/reply")
                            .is_some_and(|id| !id.is_empty() && !id.contains('/'))
                })
        {
            return Some(Capability::ControlInteractions);
        }
    }
    if method == "GET"
        && path
            .strip_prefix("/api/requests/")
            .is_some_and(|id| !id.is_empty() && !id.contains('/'))
    {
        return Some(Capability::ReadTargets);
    }
    if path == "/api/delegations" && method == "POST" {
        return Some(Capability::Delegation);
    }
    if let Some(rest) = path.strip_prefix("/api/delegations/") {
        if method == "POST"
            && rest
                .strip_suffix("/takeover")
                .is_some_and(|id| !id.is_empty() && !id.contains('/'))
        {
            return Some(Capability::Delegation);
        }
        if method == "POST"
            && rest
                .strip_suffix("/cancel")
                .is_some_and(|id| !id.is_empty() && !id.contains('/'))
        {
            return Some(Capability::Delegation);
        }
        if method == "POST"
            && rest
                .strip_suffix("/supplements")
                .is_some_and(|id| !id.is_empty() && !id.contains('/'))
        {
            return Some(Capability::Delegation);
        }
        if method == "GET" && !rest.is_empty() && !rest.contains('/') {
            return Some(Capability::Delegation);
        }
        if method == "GET"
            && rest
                .strip_suffix("/events")
                .is_some_and(|id| !id.is_empty() && !id.contains('/'))
        {
            return Some(Capability::Delegation);
        }
        if method == "GET"
            && rest
                .strip_suffix("/tree")
                .is_some_and(|id| !id.is_empty() && !id.contains('/'))
        {
            return Some(Capability::Delegation);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_registered_api_route_has_an_explicit_external_scope_policy() {
        let registered_routes = [
            ("POST", "/api/auth/login", None),
            ("GET", "/api/auth/session", None),
            ("POST", "/api/auth/logout", None),
            ("POST", "/api/device/flow", None),
            ("POST", "/api/device/flow/poll", None),
            ("POST", "/api/device/flow/cancel", None),
            ("POST", "/api/device/flow/confirm", None),
            ("GET", "/api/device/flow", None),
            ("GET", "/api/tokens", Some(Capability::ManageTokens)),
            ("POST", "/api/tokens", Some(Capability::ManageTokens)),
            (
                "POST",
                "/api/tokens/tok_example/revoke",
                Some(Capability::ManageTokens),
            ),
            ("GET", "/api/capabilities", Some(Capability::ManageTokens)),
            ("GET", "/api/bots", Some(Capability::Bot)),
            ("POST", "/api/bots", Some(Capability::Bot)),
            ("GET", "/api/bots/bot_example", Some(Capability::Bot)),
            ("PATCH", "/api/bots/bot_example", Some(Capability::Bot)),
            ("DELETE", "/api/bots/bot_example", Some(Capability::Bot)),
            (
                "POST",
                "/api/bots/bot_example/disable",
                Some(Capability::Bot),
            ),
            (
                "POST",
                "/api/bots/bot_example/enable",
                Some(Capability::Bot),
            ),
            (
                "GET",
                "/api/bots/bot_example/sessions",
                Some(Capability::Bot),
            ),
            ("POST", "/api/bots/bot_example/reminder", None),
            ("GET", "/api/pairing", None),
            ("POST", "/api/pairing/invitations", None),
            ("POST", "/api/pairing/pair_example/approve", None),
            ("POST", "/api/pairing/pair_example/reject", None),
            ("GET", "/api/environments", Some(Capability::ReadTargets)),
            ("POST", "/api/environments/env_example/revoke", None),
            (
                "GET",
                "/api/environments/env_example/schedulability",
                Some(Capability::ReadTargets),
            ),
            (
                "GET",
                "/api/environments/env_example/instances",
                Some(Capability::ReadTargets),
            ),
            (
                "POST",
                "/api/environments/env_example/target/check",
                Some(Capability::ReadTargets),
            ),
            ("GET", "/api/sessions", Some(Capability::ReadTargets)),
            ("POST", "/api/sessions", Some(Capability::WriteSessions)),
            (
                "GET",
                "/api/sessions/ses_example",
                Some(Capability::ReadTargets),
            ),
            (
                "GET",
                "/api/requests/req_example",
                Some(Capability::ReadTargets),
            ),
            (
                "GET",
                "/api/sessions/ses_example/events",
                Some(Capability::ReadTargets),
            ),
            (
                "GET",
                "/api/sessions/ses_example/delegations",
                Some(Capability::Delegation),
            ),
            (
                "GET",
                "/api/sessions/ses_example/files/tree",
                Some(Capability::Files),
            ),
            (
                "GET",
                "/api/sessions/ses_example/files/read",
                Some(Capability::Files),
            ),
            (
                "GET",
                "/api/sessions/ses_example/git/status",
                Some(Capability::Files),
            ),
            (
                "GET",
                "/api/sessions/ses_example/git/diff",
                Some(Capability::Files),
            ),
            (
                "POST",
                "/api/sessions/ses_example/stop",
                Some(Capability::ControlStop),
            ),
            (
                "POST",
                "/api/sessions/ses_example/interactions/permission:item/reply",
                Some(Capability::ControlInteractions),
            ),
            ("POST", "/api/delegations", Some(Capability::Delegation)),
            (
                "POST",
                "/api/delegations/dlg_example/takeover",
                Some(Capability::Delegation),
            ),
            (
                "POST",
                "/api/delegations/dlg_example/cancel",
                Some(Capability::Delegation),
            ),
            (
                "POST",
                "/api/delegations/dlg_example/supplements",
                Some(Capability::Delegation),
            ),
            ("OPTIONS", "/api/sessions", None),
            ("OPTIONS", "/api/sessions/ses_example/stop", None),
            (
                "OPTIONS",
                "/api/sessions/ses_example/interactions/item/reply",
                None,
            ),
            ("OPTIONS", "/api/delegations", None),
            ("OPTIONS", "/api/delegations/dlg_example/takeover", None),
            ("GET", "/api/delegations/dlg_example/takeover", None),
            ("PUT", "/api/delegations/dlg_example/takeover", None),
            ("DELETE", "/api/delegations/dlg_example/takeover", None),
            ("POST", "/api/delegations//takeover", None),
            ("POST", "/api/delegations/dlg_example/takeover/extra", None),
            ("OPTIONS", "/api/delegations/dlg_example/cancel", None),
            ("GET", "/api/delegations/dlg_example/cancel", None),
            ("PUT", "/api/delegations/dlg_example/cancel", None),
            ("DELETE", "/api/delegations/dlg_example/cancel", None),
            ("POST", "/api/delegations//cancel", None),
            ("POST", "/api/delegations/dlg_example/cancel/extra", None),
            ("OPTIONS", "/api/delegations/dlg_example/supplements", None),
            ("GET", "/api/delegations/dlg_example/supplements", None),
            ("PUT", "/api/delegations/dlg_example/supplements", None),
            ("DELETE", "/api/delegations/dlg_example/supplements", None),
            ("POST", "/api/delegations//supplements", None),
            (
                "POST",
                "/api/delegations/dlg_example/supplements/extra",
                None,
            ),
            ("GET", "/api/delegations", None),
            (
                "GET",
                "/api/delegations/dlg_example",
                Some(Capability::Delegation),
            ),
            (
                "GET",
                "/api/delegations/dlg_example/events",
                Some(Capability::Delegation),
            ),
            (
                "GET",
                "/api/delegations/dlg_example/tree",
                Some(Capability::Delegation),
            ),
            ("POST", "/api/daemon/pairing/claim", None),
            ("POST", "/api/daemon/pairing/status", None),
            ("POST", "/api/daemon/pairing/complete", None),
            ("GET", "/api/daemon/ws", None),
            ("GET", "/api/ws", None),
        ];
        for (method, path, expected) in registered_routes {
            assert_eq!(
                required_capability(method, path),
                expected,
                "{method} {path}"
            );
        }

        for (method, path) in [
            ("DELETE", "/api/tokens"),
            ("PUT", "/api/sessions"),
            ("POST", "/api/tokens//revoke"),
            ("POST", "/api/tokens/tok_example/extra/revoke"),
            ("GET", "/api/environments/env_example/unknown"),
            ("GET", "/api/sessions/ses_example/unknown"),
            ("POST", "/api/sessions/ses_example/files/read"),
            ("POST", "/api/sessions/ses_example/files/tree"),
            ("GET", "/api/sessions/ses_example/files/unknown"),
            ("GET", "/api/sessions//files/read"),
            ("POST", "/api/sessions/ses_example/git/status"),
            ("POST", "/api/sessions/ses_example/git/diff"),
            ("GET", "/api/sessions/ses_example/git/unknown"),
            ("GET", "/api/sessions//git/status"),
            ("GET", "/api/sessions//git/diff"),
            ("POST", "/api/requests/req_example"),
            ("GET", "/api/requests/"),
            ("GET", "/api/requests/req_example/extra"),
            (
                "POST",
                "/api/sessions/ses_example/interactions/item/reply/extra",
            ),
            ("GET", "/api/not-registered"),
            ("GET", "/api/delegations"),
            ("DELETE", "/api/delegations/dlg_example"),
            ("POST", "/api/delegations/dlg_example/events"),
            ("GET", "/api/delegations/"),
            ("GET", "/api/delegations//events"),
            ("GET", "/api/delegations/dlg_example/unknown"),
            ("POST", "/api/sessions/ses_example/delegations"),
            ("GET", "/api/sessions//delegations"),
            ("GET", "/api/sessions/ses_example/delegations/extra"),
            ("GET", "/api/sessions/ses_example/delegations//extra"),
            ("POST", "/api/delegations/dlg_example/tree"),
            ("DELETE", "/api/delegations/dlg_example/tree"),
            ("GET", "/api/delegations//tree"),
            ("GET", "/api/delegations/dlg_example/tree/extra"),
        ] {
            assert_eq!(
                required_capability(method, path),
                None,
                "fail-closed {method} {path}"
            );
        }
    }

    #[test]
    fn bot_route_scope_policy_is_fail_closed_for_mutations_and_extra_segments() {
        assert_eq!(
            required_capability("POST", "/api/bots"),
            Some(Capability::Bot)
        );
        assert_eq!(
            required_capability("GET", "/api/bots"),
            Some(Capability::Bot)
        );
        assert_eq!(
            required_capability("GET", "/api/bots/bot_example"),
            Some(Capability::Bot)
        );
        assert_eq!(
            required_capability("GET", "/api/bots/bot_example/sessions"),
            Some(Capability::Bot)
        );
        assert_eq!(
            required_capability("PATCH", "/api/bots/bot_example"),
            Some(Capability::Bot)
        );
        assert_eq!(
            required_capability("DELETE", "/api/bots/bot_example"),
            Some(Capability::Bot)
        );
        assert_eq!(
            required_capability("POST", "/api/bots/bot_example/disable"),
            Some(Capability::Bot)
        );
        assert_eq!(
            required_capability("POST", "/api/bots/bot_example/enable"),
            Some(Capability::Bot)
        );
        for (method, path) in [
            ("PUT", "/api/bots/bot_example"),
            ("POST", "/api/bots/bot_example"),
            ("GET", "/api/bots/"),
            ("GET", "/api/bots/bot_example/extra"),
            ("PATCH", "/api/bots/bot_example/extra"),
            ("GET", "/api/bots/bot_example/disable"),
            ("GET", "/api/bots/bot_example/enable"),
            ("POST", "/api/bots//disable"),
            ("POST", "/api/bots//enable"),
            ("POST", "/api/bots/bot_example/disable/extra"),
            ("POST", "/api/bots/bot_example/enable/extra"),
            ("DELETE", "/api/bots/"),
            ("DELETE", "/api/bots/bot_example/sessions"),
        ] {
            assert_eq!(
                required_capability(method, path),
                None,
                "fail-closed {method} {path}"
            );
        }
    }
}
