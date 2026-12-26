use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use clowder_protocol::ChatEventData;
use serde::Serialize;

use super::{AppState, AuthContext, error_response};
use crate::db::{Store, StoreError};

#[derive(Serialize)]
struct SessionActivity {
    items: Vec<Activity>,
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
    processing_count: usize,
    needs_verification: bool,
}

#[derive(Serialize)]
struct Pending {
    interaction_id: String,
    kind: String,
    #[serde(skip)]
    generation: i64,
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
    SELECT r.session_id, r.request_id, r.state, r.environment_id,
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
       i.interaction_id, i.kind, i.state AS interaction_state, coalesce(r.progress, 0) AS progress,
       s.environment_id, s.instance_id, i.connection_generation,
       CASE WHEN i.state = 'pending' AND i.kind = 'question' THEN i.spec_json END AS question,
       r.state AS request_state, terminal.payload AS terminal,
       coalesce(rec.needs_verification, 0) AS recovery,
       d.id AS delegation_id, d.parent_session_id, d.controller_epoch,
       coalesce(identity.status = 'active' AND s.environment_id IN (
           SELECT environment_id FROM pairing_invitations
           WHERE created_by_account_id = ?1 AND status = 'consumed'
       ) AND (d.id IS NULL OR (
           ?2 AND d.account_id = s.account_id AND parent.account_id = s.account_id
           AND d.controller_kind = 'http_browser' AND d.controller_id = 'account:' || s.account_id
           AND d.controller_epoch > 0 AND d.terminal_at IS NULL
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
WHERE s.account_id = ?1
  AND EXISTS (SELECT 1 FROM chat_requests r WHERE r.session_id = s.id AND r.state != 'failed')
ORDER BY activity_time DESC, s.id, i.created_at, i.interaction_id";

impl Store {
    fn session_activity(&self, account_id: i64) -> Result<Vec<Activity>, StoreError> {
        let mut conn = self.conn.lock().expect("database mutex poisoned");
        let tx = conn.transaction()?;
        let raw: String = tx.query_row(
            "SELECT capabilities FROM accounts WHERE id = ?1",
            [account_id],
            |row| row.get(0),
        )?;
        let delegation =
            Self::parse_capabilities(&raw)?.contains(&crate::token::Capability::Delegation);
        let items = read_activity(&tx, account_id, delegation)?;
        tx.commit()?;
        Ok(items)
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
                    interaction_id,
                    kind: row.get("kind")?,
                    generation: row.get("connection_generation")?,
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
        self.pending.retain(|entry| {
            u64::try_from(entry.generation) == Ok(generation)
                && capabilities.interactions.contains(&entry.kind)
        });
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
    if context.browser().is_none()
        || headers
            .get_all("sec-fetch-site")
            .iter()
            .any(|site| site != "same-origin")
        || headers.get_all(header::ORIGIN).iter().count() > 1
        || (headers.contains_key(header::ORIGIN) && !super::same_origin(&headers, &uri))
    {
        return error_response(StatusCode::FORBIDDEN, "forbidden");
    }
    match state.store.session_activity(context.account_id) {
        Ok(mut items) => {
            // The generation gate precedes the store lock on write paths.
            // Never acquire it until the entire SQLite snapshot has been released.
            for item in &mut items {
                item.filter_live_pending(&state);
            }
            Json(SessionActivity { items }).into_response()
        }
        Err(_) => error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error"),
    }
}
