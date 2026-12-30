use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use clowder_protocol::{ChatEventData, TargetResponse};
use serde::Serialize;
use tokio::sync::OnceCell;

use super::{AppState, AuthContext, error_response};
use crate::db::{BotReminder, ChatSessionRecord, Store, StoreError};
use crate::targets::{PendingProbeCheck, PendingProbeGroup, PendingProbeUpdate, PendingTurn};
use crate::token::Capability;

#[derive(Serialize)]
struct SessionActivity {
    items: Vec<Activity>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    due_reminders: Vec<DueReminder>,
}

#[derive(Serialize)]
struct DueReminder {
    bot_id: String,
    name: String,
    environment_id: String,
    status: String,
    revision: i64,
    due_at: i64,
}

fn read_due_reminders(
    tx: &rusqlite::Transaction<'_>,
    account_id: i64,
    now: i64,
) -> Result<Vec<DueReminder>, StoreError> {
    let mut stmt = tx.prepare(
        "SELECT b.id, b.name, b.environment_id, b.status,
                r.minute_utc, r.enabled, r.revision, r.effective_at
         FROM bots b JOIN bot_reminders r ON b.id = r.bot_id
         WHERE b.account_id = ?1 AND b.status != 'deleted' AND b.deleted_at IS NULL
         ORDER BY b.id",
    )?;
    let mut rows = stmt.query([account_id])?;
    let mut due = Vec::new();
    while let Some(row) = rows.next()? {
        let plan = BotReminder {
            minute_utc: row.get(4)?,
            enabled: row.get(5)?,
            revision: row.get(6)?,
            effective_at: row.get(7)?,
        };
        if let Some(due_at) = plan.due_at(now) {
            due.push(DueReminder {
                bot_id: row.get(0)?,
                name: row.get(1)?,
                environment_id: row.get(2)?,
                status: row.get(3)?,
                revision: plan.revision,
                due_at,
            });
        }
    }
    due.sort_by_key(|item| std::cmp::Reverse(item.due_at));
    Ok(due)
}

#[derive(Serialize)]
struct Activity {
    session_id: String,
    #[serde(skip)]
    environment_id: String,
    #[serde(skip)]
    instance_id: String,
    updated_at: i64,
    phase: &'static str,
    pending: Vec<Pending>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    takeover_checks: Vec<Pending>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    capability_checks: Vec<CapabilityCheck>,
    processing_count: usize,
    needs_verification: bool,
}

#[derive(Serialize)]
struct CapabilityCheck {
    connection_generation: u64,
    #[serde(flatten)]
    item: Pending,
}

#[derive(Serialize)]
struct Pending {
    #[serde(skip)]
    needs_takeover: bool,
    interaction_id: String,
    kind: String,
    #[serde(skip)]
    generation: i64,
    #[serde(skip)]
    request_id: String,
    #[serde(flatten)]
    controller: Option<Controller>,
}

#[derive(Serialize)]
struct Controller {
    delegation_id: String,
    parent_session_id: String,
    controller_epoch: i64,
}

const ACTIVITY_SQL: &str = "
WITH events AS (
    SELECT e.session_id, e.request_id, max(e.created_at) AS last_event,
           max(e.seq) FILTER (WHERE e.kind = 'terminal') AS terminal_seq,
           max(e.kind IN ('status','delta','text','tool','permission','question')) AS progress
    FROM chat_sessions s JOIN chat_events e ON e.session_id = s.id
    WHERE s.account_id = ?1 GROUP BY e.session_id, e.request_id
), turns AS (
    SELECT r.session_id, r.request_id, r.attempt_id, r.state, r.environment_id,
           ev.progress, ev.terminal_seq,
           max(max(r.updated_at, coalesce(ev.last_event, r.updated_at))) OVER by_session AS last_turn,
           -- Match chat_session_detail: first active accepted turn, otherwise the last insertion.
           row_number() OVER (
               PARTITION BY r.session_id
               ORDER BY CASE WHEN r.state = 'accepted' AND ev.terminal_seq IS NULL THEN r.rowid END
                        ASC NULLS LAST, r.rowid DESC
           ) AS priority
    FROM chat_sessions s JOIN chat_requests r ON r.session_id = s.id AND r.account_id = s.account_id
    LEFT JOIN events ev ON ev.session_id = s.id AND ev.request_id = r.request_id
    WHERE s.account_id = ?1
    WINDOW by_session AS (PARTITION BY r.session_id)
), interactions AS (
    SELECT i.session_id, max(i.updated_at) AS last_interaction
    FROM chat_sessions s JOIN chat_interactions i ON i.session_id = s.id
    WHERE s.account_id = ?1 GROUP BY i.session_id
)
SELECT s.id AS session_id, max(s.updated_at, r.last_turn, coalesce(t.last_interaction, s.updated_at)) AS activity_time,
       i.interaction_id, i.kind, i.request_id, i.state AS interaction_state, coalesce(r.progress, 0) AS progress,
       s.environment_id, s.instance_id, i.connection_generation,
       CASE WHEN i.state = 'pending' AND i.kind = 'question' THEN i.spec_json END AS question,
       r.state AS request_state, terminal.payload AS terminal,
       coalesce(rec.needs_verification, 0) OR coalesce(d.id=r.attempt_id AND d.needs_verification,0) AS recovery,
       d.id AS delegation_id, d.parent_session_id, d.controller_epoch,
       coalesce(d.controller_kind = 'parent_session', 0) AS needs_takeover,
       coalesce(identity.status = 'active' AND s.environment_id IN (
           SELECT environment_id FROM pairing_invitations
           WHERE created_by_account_id = ?1 AND status = 'consumed'
       ) AND (d.id IS NULL OR (
           ?2 AND d.account_id = s.account_id AND parent.account_id = s.account_id
           AND d.controller_epoch > 0 AND d.terminal_at IS NULL
           AND ((d.controller_kind = 'http_browser' AND d.controller_id = 'account:' || s.account_id)
             OR (d.child_request_id = r.request_id AND r.attempt_id = d.id
               AND d.controller_kind = 'parent_session' AND d.controller_id = d.parent_session_id AND d.controller_epoch = 1))
           AND (d.child_request_id <> r.request_id OR r.attempt_id <> d.id OR (
               d.state = 'waiting' AND d.needs_verification = 0
               AND d.caller_kind = 'http_browser' AND d.parent_delegation_id IS NULL
               AND d.caller_id = 'account:' || s.account_id AND d.controller_epoch IN (1,2)
               AND NOT EXISTS(SELECT 1 FROM cancel_operation_targets WHERE delegation_id = d.id)
               AND coalesce((SELECT kind FROM chat_events WHERE session_id = s.id AND request_id = r.request_id
                   AND kind IN ('stop_requested','stop_failed') ORDER BY seq DESC LIMIT 1), '') <> 'stop_requested'
           ))
           AND d.target_connection_generation = i.connection_generation
           AND d.target_system_account = identity.system_account
           AND d.target_environment_id = s.environment_id AND d.target_instance_id = s.instance_id
           AND d.target_directory = s.directory AND d.target_canonical_directory = s.canonical_directory
           AND d.target_provider_id = s.provider_id AND d.target_model_id = s.model_id
           AND d.target_variant = s.variant
       )), 0) AS can_reply
FROM chat_sessions s
JOIN environments e ON e.id = s.environment_id
LEFT JOIN environment_identities identity ON identity.environment_id = s.environment_id
-- Bind by child ID before authorizing. A mismatched child must never fall back to an ordinary session.
LEFT JOIN delegations d ON d.child_session_id = s.id
LEFT JOIN chat_sessions parent ON parent.id = d.parent_session_id
JOIN turns r ON r.session_id = s.id AND r.priority = 1
LEFT JOIN interactions t ON t.session_id = s.id
LEFT JOIN chat_session_recovery rec ON rec.session_id = s.id
LEFT JOIN chat_events terminal ON terminal.session_id = s.id AND terminal.seq = r.terminal_seq
LEFT JOIN chat_interactions i ON i.session_id = s.id AND i.request_id = r.request_id
    AND r.state = 'accepted' AND r.terminal_seq IS NULL
    AND i.environment_id = s.environment_id AND r.environment_id = s.environment_id
    AND i.state IN ('pending','claimed','uncertain')
    AND (i.state != 'pending' OR json_extract(i.spec_json, '$.kind') = i.kind)
WHERE s.account_id = ?1 AND NOT (s.id GLOB 'dev_*' AND s.provider_id='codex' AND s.model_id='')
  AND EXISTS (SELECT 1 FROM chat_requests r WHERE r.session_id = s.id AND r.state != 'failed')
ORDER BY activity_time DESC, s.id, i.created_at, i.interaction_id";

impl Store {
    fn session_activity(
        &self,
        account_id: i64,
        include_reminders: bool,
    ) -> Result<SessionActivity, StoreError> {
        let mut conn = self.conn.lock().expect("database mutex poisoned");
        let tx = conn.transaction()?;
        let raw: String = tx.query_row(
            "SELECT capabilities FROM accounts WHERE id = ?1",
            [account_id],
            |row| row.get(0),
        )?;
        let capabilities = Self::parse_capabilities(&raw)?;
        let items = read_activity(
            &tx,
            account_id,
            capabilities.contains(&Capability::Delegation),
        )?;
        let due_reminders = if include_reminders && capabilities.contains(&Capability::Bot) {
            read_due_reminders(&tx, account_id, crate::auth::now_unix_secs())?
        } else {
            Vec::new()
        };
        tx.commit()?;
        Ok(SessionActivity {
            items,
            due_reminders,
        })
    }
}

fn turn_phase(row: &rusqlite::Row<'_>) -> rusqlite::Result<(&'static str, bool)> {
    match row.get::<_, Option<String>>("request_state")?.as_deref() {
        None => return Ok(("idle", false)),
        Some("uncertain") => return Ok(("unknown", true)),
        Some("failed") => return Ok(("failed", false)),
        Some("accepted") => {}
        _ => return Ok(("unknown", false)),
    }
    let Some(payload) = row.get::<_, Option<String>>("terminal")? else {
        return Ok((
            if row.get("progress")? {
                "running"
            } else {
                "unknown"
            },
            false,
        ));
    };
    let Ok(ChatEventData::Terminal { status, error }) = serde_json::from_str(&payload) else {
        return Ok(("unknown", false));
    };
    Ok(match status.as_str() {
        "succeeded" if error.is_none() => ("completed", false),
        "failed" => ("failed", false),
        "interrupted" => ("interrupted", false),
        "incomplete" => ("failed", true),
        _ => ("unknown", false),
    })
}

// Mirror validate_question_decision: required strings need a nonempty value,
// whereas multiselect requires at least one listed choice, even with custom set.
fn question_has_decision(spec: &str) -> bool {
    let Ok(ChatEventData::Question {
        cancellable,
        unsupported,
        fields,
        ..
    }) = serde_json::from_str(spec)
    else {
        return false;
    };
    cancellable
        || (!unsupported
            && fields.iter().filter(|field| field.required).all(|field| {
                match field.kind.as_str() {
                    "string" => {
                        field.custom || field.options.iter().any(|option| !option.value.is_empty())
                    }
                    "multiselect" => !field.options.is_empty(),
                    _ => false,
                }
            }))
}

fn read_activity(
    tx: &rusqlite::Transaction<'_>,
    account_id: i64,
    delegation: bool,
) -> Result<Vec<Activity>, StoreError> {
    let mut stmt = tx.prepare(ACTIVITY_SQL)?;
    let mut rows = stmt.query(rusqlite::params![account_id, delegation])?;
    let mut items = Vec::<Activity>::new();
    while let Some(row) = rows.next()? {
        let session_id: String = row.get("session_id")?;
        if items
            .last()
            .is_none_or(|item| item.session_id != session_id)
        {
            let (phase, verify) = turn_phase(row)?;
            items.push(Activity {
                session_id,
                environment_id: row.get("environment_id")?,
                instance_id: row.get("instance_id")?,
                updated_at: row.get("activity_time")?,
                phase,
                pending: Vec::new(),
                takeover_checks: Vec::new(),
                capability_checks: Vec::new(),
                processing_count: 0,
                needs_verification: verify || row.get::<_, bool>("recovery")?,
            });
        }
        let item = items.last_mut().expect("session just added");
        match row
            .get::<_, Option<String>>("interaction_state")?
            .as_deref()
        {
            Some("uncertain") => item.needs_verification = true,
            Some("claimed") => {
                item.processing_count += 1;
            }
            Some("pending") if row.get("can_reply")? => {
                if let Some(question) = row.get::<_, Option<String>>("question")?
                    && !question_has_decision(&question)
                {
                    continue;
                }
                let controller = match row.get("delegation_id")? {
                    Some(delegation_id) => Some(Controller {
                        delegation_id,
                        parent_session_id: row.get("parent_session_id")?,
                        controller_epoch: row.get("controller_epoch")?,
                    }),
                    None => None,
                };
                let interaction_id = row.get("interaction_id")?;
                item.pending.push(Pending {
                    needs_takeover: row.get("needs_takeover")?,
                    interaction_id,
                    kind: row.get("kind")?,
                    generation: row.get("connection_generation")?,
                    request_id: row.get("request_id")?,
                    controller,
                });
            }
            _ => {}
        }
    }
    Ok(items)
}

impl Activity {
    fn filter_live_pending(&mut self, state: &AppState) {
        if self.pending.is_empty() {
            return;
        }
        let Some(generation) = state.presence.current_generation(&self.environment_id) else {
            self.pending.clear();
            return;
        };
        let capabilities = state.targets.session_capabilities_view(
            &self.environment_id,
            generation,
            &self.instance_id,
            Some(&self.session_id),
        );
        self.pending
            .retain(|entry| u64::try_from(entry.generation) == Ok(generation));
        for item in self
            .pending
            .extract_if(.., |entry| !capabilities.interactions.contains(&entry.kind))
        {
            if !item.needs_takeover && capabilities.unconfirmed.contains(&item.kind) {
                self.needs_verification = true;
                self.capability_checks.push(CapabilityCheck {
                    connection_generation: generation,
                    item,
                });
            }
        }
        // Parent-controlled prompts are navigation hints only. They do not
        // become actionable until the browser explicitly takes control.
        self.takeover_checks
            .extend(self.pending.extract_if(.., |entry| entry.needs_takeover));
        if !self.pending.is_empty() {
            self.phase = "waiting";
        }
    }
}

pub(super) async fn list(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    // A same-origin GET may omit Origin. Reject contradictory fetch metadata.
    let Some(browser) = context.browser() else {
        return error_response(StatusCode::FORBIDDEN, "forbidden");
    };
    if headers
        .get_all("sec-fetch-site")
        .iter()
        .any(|site| site != "same-origin")
        || headers.get_all(header::ORIGIN).iter().count() > 1
        || (headers.contains_key(header::ORIGIN)
            && !super::same_origin(browser.transport, &headers, &uri))
    {
        return error_response(StatusCode::FORBIDDEN, "forbidden");
    }
    match state.store.session_activity(context.account_id, true) {
        Ok(mut snapshot) => {
            // The generation gate precedes the store lock on write paths.
            // Never acquire it until the entire SQLite snapshot has been released.
            for item in &mut snapshot.items {
                item.filter_live_pending(&state);
            }
            Json(snapshot).into_response()
        }
        Err(_) => error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error"),
    }
}

// Use the same ownership, controller and turn checks as the inbox, before
// the capability filter. Never hold the database lock over a network await.
fn pending_requests(
    store: &Store,
    owner: i64,
    generation: u64,
    group: &PendingProbeGroup,
) -> Result<HashMap<String, PendingTurn>, StoreError> {
    Ok(store
        .session_activity(owner, false)?
        .items
        .into_iter()
        .filter_map(|item| {
            let mut pending = item
                .pending
                .into_iter()
                .filter(|p| u64::try_from(p.generation) == Ok(generation))
                .filter(|p| {
                    group.selection.as_ref().is_none_or(|(id, epoch)| {
                        p.interaction_id == *id
                            && p.controller.as_ref().map(|c| c.controller_epoch) == *epoch
                    })
                })
                .peekable();
            let request_id = pending.peek()?.request_id.clone();
            let kinds = pending.map(|entry| entry.kind).collect();
            Some((item.session_id, PendingTurn { request_id, kinds }))
        })
        .collect())
}

#[derive(Default)]
struct PendingProbe {
    group: Arc<PendingProbeGroup>,
    response: OnceCell<Option<TargetResponse>>,
}

// One reader owns the entire recovery round. Dropping the reader aborts
// outstanding checks. OnceCell coalesces a target even across sync chunks.
#[derive(Default)]
pub(super) struct PendingRecovery {
    awaiting: HashMap<String, String>,
    reserved: HashMap<String, String>,
    probes: HashMap<(String, String), Arc<PendingProbe>>,
    tasks: tokio::task::JoinSet<()>,
}

impl PendingRecovery {
    pub(super) fn new(cursors: Vec<crate::db::SyncSessionCursorRecord>) -> Self {
        Self {
            awaiting: cursors
                .into_iter()
                .filter(|c| c.unverified_request_id.is_none())
                .filter_map(|c| Some((c.session_id, c.active_request_id?)))
                .collect(),
            ..Default::default()
        }
    }

    pub(super) fn confirm(
        &mut self,
        state: &AppState,
        environment_id: &str,
        account: &str,
        generation: u64,
        rebound: Vec<(i64, String, bool)>,
    ) {
        let mut owners = HashMap::<_, HashMap<_, _>>::new();
        for (owner, id, needs_probe) in rebound {
            if let Some(instance) = self.reserved.remove(&id) {
                state.targets.update_pending_probe(
                    environment_id,
                    generation,
                    &instance,
                    &id,
                    PendingProbeUpdate::Invalidate,
                );
            } else if let Some(request) = self.awaiting.remove(&id)
                && needs_probe
            {
                owners.entry(owner).or_default().insert(id, request);
            }
        }
        for (owner, ids) in owners {
            let Ok(mut pending) = pending_requests(
                &state.store,
                owner,
                generation,
                &PendingProbeGroup::default(),
            ) else {
                continue;
            };
            let mut groups = HashMap::<_, Vec<_>>::new();
            for (id, request) in ids {
                let Some(turn) = pending
                    .remove(&id)
                    .filter(|turn| turn.request_id == request)
                else {
                    continue;
                };
                let Ok(Some(session)) = state.store.find_chat_session_for_account(&id, owner)
                else {
                    continue;
                };
                if session.environment_id == environment_id
                    && session.system_account == account
                    && session.continuation_unavailable_reason.is_none()
                {
                    groups
                        .entry((session.instance_id.clone(), session.directory.clone()))
                        .or_default()
                        .push((session, turn));
                }
            }
            for (key, mut sessions) in groups {
                if self.tasks.len() >= super::MAX_CHAT_SYNC_SESSIONS {
                    return;
                }
                let probe = self.probes.entry(key).or_default().clone();
                sessions.retain(|(session, turn)| {
                    if !state.targets.update_pending_probe(
                        environment_id,
                        generation,
                        &session.instance_id,
                        &session.id,
                        PendingProbeUpdate::Reserve(&probe.group, turn),
                    ) {
                        return false;
                    }
                    self.reserved
                        .insert(session.id.clone(), session.instance_id.clone());
                    true
                });
                // A denied chunk must not consume the shared check for a
                // subsequent session whose projection permits its request.
                if sessions.is_empty() {
                    continue;
                }
                self.tasks
                    .spawn(restore_pending(state.clone(), sessions, generation, probe));
            }
        }
        if self.awaiting.is_empty() {
            self.probes.clear();
        }
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct CheckRequest {
    connection_generation: u64,
}

pub(super) async fn check(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    axum::extract::Path((session_id, interaction_id)): axum::extract::Path<(String, String)>,
    headers: HeaderMap,
    uri: Uri,
    payload: Result<Json<CheckRequest>, axum::extract::rejection::JsonRejection>,
) -> Response {
    if context.browser().is_none() {
        return error_response(StatusCode::FORBIDDEN, "forbidden");
    }
    if let Err(response) = super::require_browser_mutation(&headers, &uri, &context) {
        return response;
    }
    let Ok(Json(request)) = payload else {
        return error_response(StatusCode::BAD_REQUEST, "invalid_request");
    };
    let epoch = match crate::delegation::parse_optional_controller_epoch(&headers) {
        Ok(epoch) => epoch,
        Err(response) => return response,
    };
    let owner = context.account_id;
    let generation = request.connection_generation;
    let session = match state
        .store
        .find_chat_session_for_account(&session_id, owner)
    {
        Ok(Some(session)) => session,
        Ok(None) => return error_response(StatusCode::NOT_FOUND, "not_found"),
        Err(_) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error"),
    };
    let probe = Arc::new(PendingProbe {
        group: Arc::new(PendingProbeGroup {
            selection: Some((interaction_id, epoch)),
        }),
        ..Default::default()
    });
    let current = || state.presence.current_generation(&session.environment_id) == Some(generation);
    if !current() {
        return error_response(StatusCode::CONFLICT, "target_generation_mismatch");
    }
    let Ok(mut pending) = pending_requests(&state.store, owner, generation, &probe.group) else {
        return error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error");
    };
    if let Some(turn) = pending.remove(&session_id)
        && session.continuation_unavailable_reason.is_none()
        && state.targets.update_pending_probe(
            &session.environment_id,
            generation,
            &session.instance_id,
            &session.id,
            PendingProbeUpdate::Reserve(&probe.group, &turn),
        )
    {
        restore_pending(
            state.clone(),
            vec![(session.clone(), turn)],
            generation,
            probe,
        )
        .await;
    }
    // A successful read never asserts the interaction is still pending.
    if !current() {
        return error_response(StatusCode::CONFLICT, "target_generation_mismatch");
    }
    StatusCode::NO_CONTENT.into_response()
}

async fn restore_pending(
    state: AppState,
    sessions: Vec<(ChatSessionRecord, PendingTurn)>,
    generation: u64,
    probe: Arc<PendingProbe>,
) {
    let first = &sessions[0].0;
    let Some(response) = probe
        .response
        .get_or_init(|| probe_pending(&state, first, generation, &probe.group))
        .await
    else {
        return;
    };
    let Ok(pending) = pending_requests(&state.store, first.account_id, generation, &probe.group)
    else {
        return;
    };
    for (session, turn) in sessions {
        if pending
            .get(&session.id)
            .is_some_and(|current| current.request_id == turn.request_id)
            && response.canonical_directory.as_ref() == Some(&session.canonical_directory)
            && response.models.iter().any(|m| {
                m.provider_id == session.provider_id
                    && m.id == session.model_id
                    && m.tools
                    && (m.variants.contains(&session.variant)
                        || m.variants.is_empty() && session.variant == "default")
            })
        {
            state.targets.update_pending_probe(
                &session.environment_id,
                generation,
                &session.instance_id,
                &session.id,
                PendingProbeUpdate::Confirm(&probe.group, response),
            );
        }
    }
}

async fn probe_pending(
    state: &AppState,
    session: &ChatSessionRecord,
    generation: u64,
    group: &Arc<PendingProbeGroup>,
) -> Option<TargetResponse> {
    // An empty catalog can be a cold start. Never retry an explicit denial.
    for delay in [0, 1200, 2200] {
        if delay > 0 {
            tokio::time::sleep(Duration::from_millis(delay)).await;
        }
        let (_, response, _, rejected) = state
            .targets
            .check_directory_wire_if_pending(
                &session.environment_id,
                &session.instance_id,
                &session.directory,
                generation,
                &session.system_account,
                Some(PendingProbeCheck {
                    group,
                    active_requests: &|| {
                        pending_requests(&state.store, session.account_id, generation, group).ok()
                    },
                }),
            )
            .await
            .ok()?;
        if rejected
            || !response.ok
            || super::validate_model_catalog(&response).is_err()
            || !response
                .canonical_directory
                .as_deref()
                .is_some_and(super::valid_canonical_directory)
        {
            return None;
        }
        if !response.models.is_empty() {
            return Some(response);
        }
    }
    None
}
