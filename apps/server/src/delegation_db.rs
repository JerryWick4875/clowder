//! Server SQLite v8 delegation schema, strict schema validation and
//! transactional invariants (S5 #100).

use std::collections::{HashMap, HashSet, VecDeque};

use clowder_protocol::{
    ChatStopAck, DELEGATION_EVENT_ACK_TYPE, DelegationCancelAck, DelegationCancelAckOutcome,
    DelegationCancelScope, DelegationEventAck, DelegationEventData, DelegationEventFrame,
    DelegationPrincipalKind, DelegationResultDeliveryState, DelegationState, DelegationSyncBatch,
    DelegationSyncCursor, DelegationSyncDone, DelegationSyncState, DelegationTerminalState,
    MAX_ACTIVE_CHILDREN_PER_PARENT, MAX_DELEGATION_DEPTH, MAX_DELEGATION_EVENTS_PER_DELEGATION,
    MAX_DELEGATION_SYNC_CURSORS, MAX_PRINCIPAL_ID_CHARS, MAX_QUEUED_SUPPLEMENT_TEXT_BYTES,
    MAX_QUEUED_SUPPLEMENTS_PER_DELEGATION, MAX_TOTAL_DELEGATIONS_PER_PARENT, StopOutcome,
    is_valid_chat_request_id, is_valid_delegation_directory, is_valid_delegation_error_code,
    is_valid_delegation_event_identity, is_valid_delegation_id, is_valid_delegation_label,
    is_valid_delegation_task_text, is_valid_delegation_variant, is_valid_environment_id,
    is_valid_instance_id, is_valid_request_key, is_valid_sha256_hex, is_valid_system_account,
    parse_chat_references_json, validate_chat_stop_ack, validate_delegation_cancel_ack,
    validate_delegation_event_data, validate_delegation_result_summary,
    validate_delegation_sync_batch, validate_delegation_sync_done,
};
use rusqlite::{
    Connection, OptionalExtension, TransactionBehavior, params, params_from_iter, types::Value,
};

use crate::db::{BearerControlAuth, ChatEventRecord, DirectoryRecord, Store, StoreError};
use crate::token::Capability;

/// All 5 delegation tables and 18 explicit named indexes added in schema v8.
pub(crate) const DELEGATION_SCHEMA_OBJECTS: &[&str] = &[
    "delegations",
    "idx_delegations_idempotency",
    "idx_delegations_child_session",
    "idx_delegations_result_event_id",
    "idx_delegations_account_parent",
    "idx_delegations_account_root",
    "idx_delegations_parent_delegation",
    "idx_delegations_target_env_state",
    "delegation_events",
    "idx_delegation_events_daemon_seq",
    "idx_delegation_events_event_id",
    "cancel_operations",
    "idx_cancel_operations_idem",
    "idx_cancel_operations_target",
    "idx_cancel_operations_root",
    "cancel_operation_targets",
    "idx_cancel_operation_targets_delegation",
    "queued_supplements",
    "idx_queued_supplements_fifo",
    "idx_queued_supplements_idem",
    "idx_queued_supplements_state",
    "idx_queued_supplements_child_session",
    "idx_queued_supplements_materialized_request",
];

pub(crate) const V8_SCHEMA_SQL: &str = "
    CREATE TABLE IF NOT EXISTS delegations (
        id TEXT PRIMARY KEY
            CHECK (length(id) BETWEEN 16 AND 64
                   AND id NOT GLOB '*[^A-Za-z0-9_-]*'),
        account_id INTEGER NOT NULL
            REFERENCES accounts(id) ON DELETE CASCADE,
        parent_session_id TEXT NOT NULL
            REFERENCES chat_sessions(id) ON DELETE CASCADE
            CHECK (length(parent_session_id) BETWEEN 16 AND 64
                   AND parent_session_id NOT GLOB '*[^A-Za-z0-9_-]*'),
        parent_delegation_id TEXT
            REFERENCES delegations(id) ON DELETE CASCADE
            CHECK (parent_delegation_id IS NULL OR (
                length(parent_delegation_id) BETWEEN 16 AND 64
                AND parent_delegation_id NOT GLOB '*[^A-Za-z0-9_-]*'
            )),
        root_delegation_id TEXT NOT NULL
            CHECK (length(root_delegation_id) BETWEEN 16 AND 64
                   AND root_delegation_id NOT GLOB '*[^A-Za-z0-9_-]*'),
        depth INTEGER NOT NULL
            CHECK (depth BETWEEN 1 AND 3),
        caller_kind TEXT NOT NULL
            CHECK (caller_kind IN ('parent_session', 'http_browser', 'http_token')),
        caller_id TEXT NOT NULL
            CHECK (length(caller_id) BETWEEN 1 AND 128
                   AND trim(caller_id) = caller_id
                   AND caller_id NOT GLOB '*[^A-Za-z0-9_:-]*'),
        parent_environment_id TEXT
            CHECK (parent_environment_id IS NULL OR (
                length(parent_environment_id) BETWEEN 1 AND 64
                AND parent_environment_id NOT GLOB '*[^A-Za-z0-9_-]*'
            )),
        request_key TEXT NOT NULL
            CHECK (length(request_key) BETWEEN 1 AND 200
                   AND trim(request_key) = request_key
                   AND request_key NOT GLOB ('*[' || char(1) || '-' || char(31) || char(127) || ']*')
                   AND instr(CAST(request_key AS BLOB), X'00') = 0),
        fingerprint TEXT NOT NULL
            CHECK (length(fingerprint) = 64
                   AND fingerprint NOT GLOB '*[^0-9a-f]*'),
        target_environment_id TEXT NOT NULL
            CHECK (length(target_environment_id) BETWEEN 1 AND 64
                   AND target_environment_id NOT GLOB '*[^A-Za-z0-9_-]*'),
        target_instance_id TEXT NOT NULL
            CHECK (length(target_instance_id) BETWEEN 1 AND 64
                   AND target_instance_id NOT IN ('.', '..')
                   AND target_instance_id NOT GLOB '*[^A-Za-z0-9._-]*'),
        target_system_account TEXT NOT NULL
            CHECK (length(target_system_account) BETWEEN 1 AND 64
                   AND trim(target_system_account) = target_system_account
                   AND target_system_account NOT GLOB ('*[' || char(1) || '-' || char(31) || char(127) || ']*')
                   AND instr(CAST(target_system_account AS BLOB), X'00') = 0),
        target_directory TEXT NOT NULL
            CHECK (length(CAST(target_directory AS BLOB)) BETWEEN 1 AND 4096
                   AND trim(target_directory) != ''
                   AND target_directory NOT GLOB ('*[' || char(1) || '-' || char(31) || char(127) || ']*')
                   AND instr(CAST(target_directory AS BLOB), X'00') = 0),
        target_canonical_directory TEXT NOT NULL
            CHECK (length(CAST(target_canonical_directory AS BLOB)) BETWEEN 1 AND 4096
                   AND trim(target_canonical_directory) != ''
                   AND target_canonical_directory NOT GLOB ('*[' || char(1) || '-' || char(31) || char(127) || ']*')
                   AND instr(CAST(target_canonical_directory AS BLOB), X'00') = 0),
        target_provider_id TEXT NOT NULL
            CHECK (length(target_provider_id) BETWEEN 1 AND 256
                   AND trim(target_provider_id) = target_provider_id
                   AND target_provider_id NOT GLOB ('*[' || char(1) || '-' || char(31) || char(127) || ']*')
                   AND instr(CAST(target_provider_id AS BLOB), X'00') = 0),
        target_model_id TEXT NOT NULL
            CHECK (length(target_model_id) BETWEEN 1 AND 256
                   AND trim(target_model_id) = target_model_id
                   AND target_model_id NOT GLOB ('*[' || char(1) || '-' || char(31) || char(127) || ']*')
                   AND instr(CAST(target_model_id AS BLOB), X'00') = 0),
        target_variant TEXT NOT NULL
            CHECK (length(target_variant) BETWEEN 0 AND 128
                   AND target_variant NOT GLOB ('*[' || char(1) || '-' || char(31) || char(127) || ']*')
                   AND instr(CAST(target_variant AS BLOB), X'00') = 0),
        task_text TEXT NOT NULL
            CHECK (length(CAST(task_text AS BLOB)) BETWEEN 1 AND 6000
                   AND trim(task_text) != ''
                   AND instr(CAST(task_text AS BLOB), X'00') = 0),
        references_json TEXT NOT NULL DEFAULT '[]'
            CHECK (length(CAST(references_json AS BLOB)) BETWEEN 2 AND 32768
                   AND instr(CAST(references_json AS BLOB), X'00') = 0),
        child_request_id TEXT NOT NULL UNIQUE
            CHECK (length(child_request_id) BETWEEN 16 AND 128
                   AND child_request_id NOT GLOB '*[^A-Za-z0-9_-]*'),
        reserved_child_session_id TEXT NOT NULL UNIQUE
            CHECK (length(reserved_child_session_id) BETWEEN 16 AND 64
                   AND reserved_child_session_id NOT GLOB '*[^A-Za-z0-9_-]*'),
        child_session_id TEXT
            REFERENCES chat_sessions(id) ON DELETE CASCADE
            CHECK (child_session_id IS NULL OR (
                length(child_session_id) BETWEEN 16 AND 64
                AND child_session_id NOT GLOB '*[^A-Za-z0-9_-]*'
            )),
        child_confirmed_at INTEGER,
        target_connection_generation INTEGER NOT NULL
            CHECK (target_connection_generation > 0),
        state TEXT NOT NULL
            CHECK (state IN ('submitting', 'running', 'waiting', 'uncertain', 'succeeded', 'failed', 'cancelled', 'incomplete')),
        uncertain_reason TEXT
            CHECK (uncertain_reason IS NULL OR uncertain_reason IN (
                'submit_timeout', 'sync_wait_timeout', 'target_disconnected',
                'server_restarted', 'daemon_restarted', 'buffer_truncated',
                'history_incomplete', 'session_mapping_missing',
                'session_binding_changed', 'snapshot_unavailable',
                'result_delivery_unconfirmed'
            )),
        needs_verification INTEGER NOT NULL DEFAULT 0
            CHECK (needs_verification IN (0, 1)),
        error_code TEXT
            CHECK (error_code IS NULL OR (
                length(error_code) BETWEEN 1 AND 64
                AND error_code NOT GLOB '*[^a-z0-9_]*'
            )),
        result_delivery_state TEXT NOT NULL DEFAULT 'none'
            CHECK (result_delivery_state IN ('none', 'pending', 'delivering', 'delivered', 'uncertain', 'failed')),
        result_event_id TEXT
            CHECK (result_event_id IS NULL OR result_event_id = id || ':result'),
        result_summary_json TEXT
            CHECK (result_summary_json IS NULL OR (
                length(CAST(result_summary_json AS BLOB)) BETWEEN 2 AND 16384
                AND instr(CAST(result_summary_json AS BLOB), X'00') = 0
            )),
        result_delivered_at INTEGER,
        last_event_seq INTEGER NOT NULL DEFAULT 0
            CHECK (last_event_seq >= 0),
        last_daemon_seq INTEGER NOT NULL DEFAULT 0
            CHECK (last_daemon_seq >= 0),
        controller_kind TEXT NOT NULL DEFAULT 'parent_session'
            CHECK (controller_kind IN ('parent_session', 'http_browser', 'http_token')),
        controller_id TEXT NOT NULL
            CHECK (length(controller_id) BETWEEN 1 AND 128
                   AND trim(controller_id) = controller_id
                   AND controller_id NOT GLOB '*[^A-Za-z0-9_:-]*'),
        controller_epoch INTEGER NOT NULL DEFAULT 1
            CHECK (controller_epoch >= 1),
        created_at INTEGER NOT NULL,
        updated_at INTEGER NOT NULL,
        terminal_at INTEGER,
        CHECK (
            (parent_delegation_id IS NULL AND root_delegation_id = id AND depth = 1)
            OR (parent_delegation_id IS NOT NULL AND parent_delegation_id != id AND depth > 1)
        ),
        CHECK (
            (caller_kind = 'parent_session' AND parent_environment_id IS NOT NULL AND caller_id = parent_session_id)
            OR (caller_kind = 'http_browser' AND parent_environment_id IS NULL AND caller_id = 'account:' || account_id)
            OR (caller_kind = 'http_token' AND parent_environment_id IS NULL AND caller_id GLOB 'token:tok_*')
        ),
        CHECK (
            (controller_kind = 'parent_session' AND controller_id = parent_session_id)
            OR (controller_kind = 'http_browser' AND controller_id = 'account:' || account_id)
            OR (controller_kind = 'http_token' AND controller_id GLOB 'token:tok_*')
        ),
        CHECK (child_session_id IS NULL OR child_session_id = reserved_child_session_id),
        CHECK ((child_session_id IS NULL) = (child_confirmed_at IS NULL)),
        CHECK (state != 'submitting' OR child_session_id IS NULL),
        CHECK (
            (state IN ('succeeded', 'failed', 'cancelled', 'incomplete') AND terminal_at IS NOT NULL)
            OR (state NOT IN ('succeeded', 'failed', 'cancelled', 'incomplete') AND terminal_at IS NULL)
        ),
        CHECK (state != 'uncertain' OR (needs_verification = 1 AND uncertain_reason IS NOT NULL AND uncertain_reason != 'result_delivery_unconfirmed')),
        CHECK (result_delivery_state != 'uncertain' OR (needs_verification = 1 AND uncertain_reason = 'result_delivery_unconfirmed')),
        CHECK (
            (state NOT IN ('succeeded', 'failed', 'cancelled', 'incomplete')
                AND result_delivery_state = 'none'
                AND result_event_id IS NULL
                AND result_delivered_at IS NULL)
            OR (state IN ('succeeded', 'failed', 'cancelled', 'incomplete')
                AND result_delivery_state IN ('pending', 'delivering', 'uncertain', 'failed')
                AND result_event_id = id || ':result'
                AND result_delivered_at IS NULL)
            OR (state IN ('succeeded', 'failed', 'cancelled', 'incomplete')
                AND result_delivery_state = 'delivered'
                AND result_event_id = id || ':result'
                AND result_delivered_at IS NOT NULL)
        )
    );
    CREATE UNIQUE INDEX IF NOT EXISTS idx_delegations_idempotency
        ON delegations(account_id, caller_kind, caller_id, parent_session_id, request_key);
    CREATE UNIQUE INDEX IF NOT EXISTS idx_delegations_child_session
        ON delegations(child_session_id) WHERE child_session_id IS NOT NULL;
    CREATE UNIQUE INDEX IF NOT EXISTS idx_delegations_result_event_id
        ON delegations(result_event_id) WHERE result_event_id IS NOT NULL;
    CREATE INDEX IF NOT EXISTS idx_delegations_account_parent
        ON delegations(account_id, parent_session_id, created_at);
    CREATE INDEX IF NOT EXISTS idx_delegations_account_root
        ON delegations(account_id, root_delegation_id, depth, created_at);
    CREATE INDEX IF NOT EXISTS idx_delegations_parent_delegation
        ON delegations(parent_delegation_id) WHERE parent_delegation_id IS NOT NULL;
    CREATE INDEX IF NOT EXISTS idx_delegations_target_env_state
        ON delegations(target_environment_id, state);

    CREATE TABLE IF NOT EXISTS delegation_events (
        delegation_id TEXT NOT NULL
            REFERENCES delegations(id) ON DELETE CASCADE
            CHECK (length(delegation_id) BETWEEN 16 AND 64
                   AND delegation_id NOT GLOB '*[^A-Za-z0-9_-]*'),
        seq INTEGER NOT NULL
            CHECK (seq >= 1),
        daemon_seq INTEGER
            CHECK (daemon_seq IS NULL OR daemon_seq > 0),
        event_id TEXT
            CHECK (event_id IS NULL OR (
                length(event_id) BETWEEN 18 AND 160
                AND event_id NOT GLOB '*[^A-Za-z0-9_:-]*'
            )),
        kind TEXT NOT NULL
            CHECK (kind IN (
                'status', 'progress', 'waiting', 'result_summary', 'terminal',
                'result_delivered', 'verification_required', 'controller_changed',
                'cancel_requested', 'cancel_outcome', 'supplement_queued',
                'supplement_materialized'
            )),
        payload_json TEXT NOT NULL
            CHECK (length(CAST(payload_json AS BLOB)) BETWEEN 2 AND 16896
                   AND instr(CAST(payload_json AS BLOB), X'00') = 0),
        created_at INTEGER NOT NULL,
        PRIMARY KEY (delegation_id, seq),
        CHECK ((daemon_seq IS NULL) = (event_id IS NULL))
    );
    CREATE UNIQUE INDEX IF NOT EXISTS idx_delegation_events_daemon_seq
        ON delegation_events(delegation_id, daemon_seq) WHERE daemon_seq IS NOT NULL;
    CREATE UNIQUE INDEX IF NOT EXISTS idx_delegation_events_event_id
        ON delegation_events(delegation_id, event_id) WHERE event_id IS NOT NULL;

    CREATE TABLE IF NOT EXISTS cancel_operations (
        cancel_id TEXT PRIMARY KEY
            CHECK (length(cancel_id) BETWEEN 16 AND 64
                   AND cancel_id NOT GLOB '*[^A-Za-z0-9_-]*'),
        account_id INTEGER NOT NULL
            REFERENCES accounts(id) ON DELETE CASCADE,
        root_delegation_id TEXT NOT NULL
            REFERENCES delegations(id) ON DELETE CASCADE
            CHECK (length(root_delegation_id) BETWEEN 16 AND 64
                   AND root_delegation_id NOT GLOB '*[^A-Za-z0-9_-]*'),
        target_delegation_id TEXT NOT NULL
            REFERENCES delegations(id) ON DELETE CASCADE
            CHECK (length(target_delegation_id) BETWEEN 16 AND 64
                   AND target_delegation_id NOT GLOB '*[^A-Za-z0-9_-]*'),
        scope TEXT NOT NULL
            CHECK (scope IN ('current_turn', 'child', 'tree')),
        requested_by_controller_kind TEXT NOT NULL
            CHECK (requested_by_controller_kind IN ('parent_session', 'http_browser', 'http_token')),
        requested_by_controller_id TEXT NOT NULL
            CHECK (length(requested_by_controller_id) BETWEEN 1 AND 128
                   AND trim(requested_by_controller_id) = requested_by_controller_id
                   AND requested_by_controller_id NOT GLOB '*[^A-Za-z0-9_:-]*'),
        expected_controller_epoch INTEGER NOT NULL
            CHECK (expected_controller_epoch >= 1),
        idempotency_key TEXT NOT NULL
            CHECK (length(idempotency_key) BETWEEN 1 AND 200
                   AND trim(idempotency_key) = idempotency_key
                   AND idempotency_key NOT GLOB ('*[' || char(1) || '-' || char(31) || char(127) || ']*')
                   AND instr(CAST(idempotency_key AS BLOB), X'00') = 0),
        status TEXT NOT NULL
            CHECK (status IN ('accepted', 'partially_confirmed', 'confirmed', 'unconfirmed', 'failed')),
        created_at INTEGER NOT NULL,
        updated_at INTEGER NOT NULL
    );
    CREATE UNIQUE INDEX IF NOT EXISTS idx_cancel_operations_idem
        ON cancel_operations(account_id, target_delegation_id, idempotency_key);
    CREATE INDEX IF NOT EXISTS idx_cancel_operations_target
        ON cancel_operations(target_delegation_id, created_at);
    CREATE INDEX IF NOT EXISTS idx_cancel_operations_root
        ON cancel_operations(root_delegation_id);

    CREATE TABLE IF NOT EXISTS cancel_operation_targets (
        cancel_id TEXT NOT NULL
            REFERENCES cancel_operations(cancel_id) ON DELETE CASCADE
            CHECK (length(cancel_id) BETWEEN 16 AND 64
                   AND cancel_id NOT GLOB '*[^A-Za-z0-9_-]*'),
        delegation_id TEXT NOT NULL
            REFERENCES delegations(id) ON DELETE CASCADE
            CHECK (length(delegation_id) BETWEEN 16 AND 64
                   AND delegation_id NOT GLOB '*[^A-Za-z0-9_-]*'),
        outcome TEXT NOT NULL
            CHECK (outcome IN ('pending', 'cancelled', 'cancelling', 'epoch_fenced', 'unconfirmed', 'already_terminal', 'failed')),
        error_code TEXT
            CHECK (error_code IS NULL OR (
                length(error_code) BETWEEN 1 AND 64
                AND error_code NOT GLOB '*[^a-z0-9_]*'
            )),
        updated_at INTEGER NOT NULL,
        PRIMARY KEY (cancel_id, delegation_id)
    );
    CREATE INDEX IF NOT EXISTS idx_cancel_operation_targets_delegation
        ON cancel_operation_targets(delegation_id);

    CREATE TABLE IF NOT EXISTS queued_supplements (
        queue_id TEXT PRIMARY KEY
            CHECK (length(queue_id) BETWEEN 16 AND 64
                   AND queue_id NOT GLOB '*[^A-Za-z0-9_-]*'),
        account_id INTEGER NOT NULL
            REFERENCES accounts(id) ON DELETE CASCADE,
        delegation_id TEXT NOT NULL
            REFERENCES delegations(id) ON DELETE CASCADE
            CHECK (length(delegation_id) BETWEEN 16 AND 64
                   AND delegation_id NOT GLOB '*[^A-Za-z0-9_-]*'),
        child_session_id TEXT NOT NULL
            REFERENCES chat_sessions(id) ON DELETE CASCADE
            CHECK (length(child_session_id) BETWEEN 16 AND 64
                   AND child_session_id NOT GLOB '*[^A-Za-z0-9_-]*'),
        seq INTEGER NOT NULL
            CHECK (seq >= 1),
        controller_kind TEXT NOT NULL
            CHECK (controller_kind IN ('parent_session', 'http_browser', 'http_token')),
        controller_id TEXT NOT NULL
            CHECK (length(controller_id) BETWEEN 1 AND 128
                   AND trim(controller_id) = controller_id
                   AND controller_id NOT GLOB '*[^A-Za-z0-9_:-]*'),
        controller_epoch INTEGER NOT NULL
            CHECK (controller_epoch >= 1),
        idempotency_key TEXT NOT NULL
            CHECK (length(idempotency_key) BETWEEN 1 AND 200
                   AND trim(idempotency_key) = idempotency_key
                   AND idempotency_key NOT GLOB ('*[' || char(1) || '-' || char(31) || char(127) || ']*')
                   AND instr(CAST(idempotency_key AS BLOB), X'00') = 0),
        text TEXT NOT NULL
            CHECK (length(CAST(text AS BLOB)) BETWEEN 1 AND 6000
                   AND trim(text) != ''
                   AND instr(CAST(text AS BLOB), X'00') = 0),
        state TEXT NOT NULL
            CHECK (state IN ('queued', 'dispatching', 'materialized', 'cancelled', 'epoch_invalidated', 'uncertain', 'failed')),
        materialized_request_id TEXT
            REFERENCES chat_requests(request_id) ON DELETE CASCADE
            CHECK (materialized_request_id IS NULL OR (
                length(materialized_request_id) BETWEEN 16 AND 128
                AND materialized_request_id NOT GLOB '*[^A-Za-z0-9_-]*'
            )),
        error_code TEXT
            CHECK (error_code IS NULL OR (
                length(error_code) BETWEEN 1 AND 64
                AND error_code NOT GLOB '*[^a-z0-9_]*'
            )),
        created_at INTEGER NOT NULL,
        updated_at INTEGER NOT NULL,
        CHECK (state != 'materialized' OR materialized_request_id IS NOT NULL)
    );
    CREATE UNIQUE INDEX IF NOT EXISTS idx_queued_supplements_fifo
        ON queued_supplements(delegation_id, seq);
    CREATE UNIQUE INDEX IF NOT EXISTS idx_queued_supplements_idem
        ON queued_supplements(account_id, delegation_id, idempotency_key);
    CREATE INDEX IF NOT EXISTS idx_queued_supplements_state
        ON queued_supplements(delegation_id, state, seq);
    CREATE INDEX IF NOT EXISTS idx_queued_supplements_child_session
        ON queued_supplements(child_session_id);
    CREATE INDEX IF NOT EXISTS idx_queued_supplements_materialized_request
        ON queued_supplements(materialized_request_id) WHERE materialized_request_id IS NOT NULL;
";

const DELEGATIONS_TABLE_DEF: &str = "CREATE TABLE delegations (
    id TEXT PRIMARY KEY
        CHECK (length(id) BETWEEN 16 AND 64
               AND id NOT GLOB '*[^A-Za-z0-9_-]*'),
    account_id INTEGER NOT NULL
        REFERENCES accounts(id) ON DELETE CASCADE,
    parent_session_id TEXT NOT NULL
        REFERENCES chat_sessions(id) ON DELETE CASCADE
        CHECK (length(parent_session_id) BETWEEN 16 AND 64
               AND parent_session_id NOT GLOB '*[^A-Za-z0-9_-]*'),
    parent_delegation_id TEXT
        REFERENCES delegations(id) ON DELETE CASCADE
        CHECK (parent_delegation_id IS NULL OR (
            length(parent_delegation_id) BETWEEN 16 AND 64
            AND parent_delegation_id NOT GLOB '*[^A-Za-z0-9_-]*'
        )),
    root_delegation_id TEXT NOT NULL
        CHECK (length(root_delegation_id) BETWEEN 16 AND 64
               AND root_delegation_id NOT GLOB '*[^A-Za-z0-9_-]*'),
    depth INTEGER NOT NULL
        CHECK (depth BETWEEN 1 AND 3),
    caller_kind TEXT NOT NULL
        CHECK (caller_kind IN ('parent_session', 'http_browser', 'http_token')),
    caller_id TEXT NOT NULL
        CHECK (length(caller_id) BETWEEN 1 AND 128
               AND trim(caller_id) = caller_id
               AND caller_id NOT GLOB '*[^A-Za-z0-9_:-]*'),
    parent_environment_id TEXT
        CHECK (parent_environment_id IS NULL OR (
            length(parent_environment_id) BETWEEN 1 AND 64
            AND parent_environment_id NOT GLOB '*[^A-Za-z0-9_-]*'
        )),
    request_key TEXT NOT NULL
        CHECK (length(request_key) BETWEEN 1 AND 200
               AND trim(request_key) = request_key
               AND request_key NOT GLOB ('*[' || char(1) || '-' || char(31) || char(127) || ']*')
               AND instr(CAST(request_key AS BLOB), X'00') = 0),
    fingerprint TEXT NOT NULL
        CHECK (length(fingerprint) = 64
               AND fingerprint NOT GLOB '*[^0-9a-f]*'),
    target_environment_id TEXT NOT NULL
        CHECK (length(target_environment_id) BETWEEN 1 AND 64
               AND target_environment_id NOT GLOB '*[^A-Za-z0-9_-]*'),
    target_instance_id TEXT NOT NULL
        CHECK (length(target_instance_id) BETWEEN 1 AND 64
               AND target_instance_id NOT IN ('.', '..')
               AND target_instance_id NOT GLOB '*[^A-Za-z0-9._-]*'),
    target_system_account TEXT NOT NULL
        CHECK (length(target_system_account) BETWEEN 1 AND 64
               AND trim(target_system_account) = target_system_account
               AND target_system_account NOT GLOB ('*[' || char(1) || '-' || char(31) || char(127) || ']*')
               AND instr(CAST(target_system_account AS BLOB), X'00') = 0),
    target_directory TEXT NOT NULL
        CHECK (length(CAST(target_directory AS BLOB)) BETWEEN 1 AND 4096
               AND trim(target_directory) != ''
               AND target_directory NOT GLOB ('*[' || char(1) || '-' || char(31) || char(127) || ']*')
               AND instr(CAST(target_directory AS BLOB), X'00') = 0),
    target_canonical_directory TEXT NOT NULL
        CHECK (length(CAST(target_canonical_directory AS BLOB)) BETWEEN 1 AND 4096
               AND trim(target_canonical_directory) != ''
               AND target_canonical_directory NOT GLOB ('*[' || char(1) || '-' || char(31) || char(127) || ']*')
               AND instr(CAST(target_canonical_directory AS BLOB), X'00') = 0),
    target_provider_id TEXT NOT NULL
        CHECK (length(target_provider_id) BETWEEN 1 AND 256
               AND trim(target_provider_id) = target_provider_id
               AND target_provider_id NOT GLOB ('*[' || char(1) || '-' || char(31) || char(127) || ']*')
               AND instr(CAST(target_provider_id AS BLOB), X'00') = 0),
    target_model_id TEXT NOT NULL
        CHECK (length(target_model_id) BETWEEN 1 AND 256
               AND trim(target_model_id) = target_model_id
               AND target_model_id NOT GLOB ('*[' || char(1) || '-' || char(31) || char(127) || ']*')
               AND instr(CAST(target_model_id AS BLOB), X'00') = 0),
    target_variant TEXT NOT NULL
        CHECK (length(target_variant) BETWEEN 0 AND 128
               AND target_variant NOT GLOB ('*[' || char(1) || '-' || char(31) || char(127) || ']*')
               AND instr(CAST(target_variant AS BLOB), X'00') = 0),
    task_text TEXT NOT NULL
        CHECK (length(CAST(task_text AS BLOB)) BETWEEN 1 AND 6000
               AND trim(task_text) != ''
               AND instr(CAST(task_text AS BLOB), X'00') = 0),
    references_json TEXT NOT NULL DEFAULT '[]'
        CHECK (length(CAST(references_json AS BLOB)) BETWEEN 2 AND 32768
               AND instr(CAST(references_json AS BLOB), X'00') = 0),
    child_request_id TEXT NOT NULL UNIQUE
        CHECK (length(child_request_id) BETWEEN 16 AND 128
               AND child_request_id NOT GLOB '*[^A-Za-z0-9_-]*'),
    reserved_child_session_id TEXT NOT NULL UNIQUE
        CHECK (length(reserved_child_session_id) BETWEEN 16 AND 64
               AND reserved_child_session_id NOT GLOB '*[^A-Za-z0-9_-]*'),
    child_session_id TEXT
        REFERENCES chat_sessions(id) ON DELETE CASCADE
        CHECK (child_session_id IS NULL OR (
            length(child_session_id) BETWEEN 16 AND 64
            AND child_session_id NOT GLOB '*[^A-Za-z0-9_-]*'
        )),
    child_confirmed_at INTEGER,
    target_connection_generation INTEGER NOT NULL
        CHECK (target_connection_generation > 0),
    state TEXT NOT NULL
        CHECK (state IN ('submitting', 'running', 'waiting', 'uncertain', 'succeeded', 'failed', 'cancelled', 'incomplete')),
    uncertain_reason TEXT
        CHECK (uncertain_reason IS NULL OR uncertain_reason IN (
            'submit_timeout', 'sync_wait_timeout', 'target_disconnected',
            'server_restarted', 'daemon_restarted', 'buffer_truncated',
            'history_incomplete', 'session_mapping_missing',
            'session_binding_changed', 'snapshot_unavailable',
            'result_delivery_unconfirmed'
        )),
    needs_verification INTEGER NOT NULL DEFAULT 0
        CHECK (needs_verification IN (0, 1)),
    error_code TEXT
        CHECK (error_code IS NULL OR (
            length(error_code) BETWEEN 1 AND 64
            AND error_code NOT GLOB '*[^a-z0-9_]*'
        )),
    result_delivery_state TEXT NOT NULL DEFAULT 'none'
        CHECK (result_delivery_state IN ('none', 'pending', 'delivering', 'delivered', 'uncertain', 'failed')),
    result_event_id TEXT
        CHECK (result_event_id IS NULL OR result_event_id = id || ':result'),
    result_summary_json TEXT
        CHECK (result_summary_json IS NULL OR (
            length(CAST(result_summary_json AS BLOB)) BETWEEN 2 AND 16384
            AND instr(CAST(result_summary_json AS BLOB), X'00') = 0
        )),
    result_delivered_at INTEGER,
    last_event_seq INTEGER NOT NULL DEFAULT 0
        CHECK (last_event_seq >= 0),
    last_daemon_seq INTEGER NOT NULL DEFAULT 0
        CHECK (last_daemon_seq >= 0),
    controller_kind TEXT NOT NULL DEFAULT 'parent_session'
        CHECK (controller_kind IN ('parent_session', 'http_browser', 'http_token')),
    controller_id TEXT NOT NULL
        CHECK (length(controller_id) BETWEEN 1 AND 128
               AND trim(controller_id) = controller_id
               AND controller_id NOT GLOB '*[^A-Za-z0-9_:-]*'),
    controller_epoch INTEGER NOT NULL DEFAULT 1
        CHECK (controller_epoch >= 1),
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    terminal_at INTEGER,
    CHECK (
        (parent_delegation_id IS NULL AND root_delegation_id = id AND depth = 1)
        OR (parent_delegation_id IS NOT NULL AND parent_delegation_id != id AND depth > 1)
    ),
    CHECK (
        (caller_kind = 'parent_session' AND parent_environment_id IS NOT NULL AND caller_id = parent_session_id)
        OR (caller_kind = 'http_browser' AND parent_environment_id IS NULL AND caller_id = 'account:' || account_id)
        OR (caller_kind = 'http_token' AND parent_environment_id IS NULL AND caller_id GLOB 'token:tok_*')
    ),
    CHECK (
        (controller_kind = 'parent_session' AND controller_id = parent_session_id)
        OR (controller_kind = 'http_browser' AND controller_id = 'account:' || account_id)
        OR (controller_kind = 'http_token' AND controller_id GLOB 'token:tok_*')
    ),
    CHECK (child_session_id IS NULL OR child_session_id = reserved_child_session_id),
    CHECK ((child_session_id IS NULL) = (child_confirmed_at IS NULL)),
    CHECK (state != 'submitting' OR child_session_id IS NULL),
    CHECK (
        (state IN ('succeeded', 'failed', 'cancelled', 'incomplete') AND terminal_at IS NOT NULL)
        OR (state NOT IN ('succeeded', 'failed', 'cancelled', 'incomplete') AND terminal_at IS NULL)
    ),
    CHECK (state != 'uncertain' OR (needs_verification = 1 AND uncertain_reason IS NOT NULL AND uncertain_reason != 'result_delivery_unconfirmed')),
    CHECK (result_delivery_state != 'uncertain' OR (needs_verification = 1 AND uncertain_reason = 'result_delivery_unconfirmed')),
    CHECK (
        (state NOT IN ('succeeded', 'failed', 'cancelled', 'incomplete')
            AND result_delivery_state = 'none'
            AND result_event_id IS NULL
            AND result_delivered_at IS NULL)
        OR (state IN ('succeeded', 'failed', 'cancelled', 'incomplete')
            AND result_delivery_state IN ('pending', 'delivering', 'uncertain', 'failed')
            AND result_event_id = id || ':result'
            AND result_delivered_at IS NULL)
        OR (state IN ('succeeded', 'failed', 'cancelled', 'incomplete')
            AND result_delivery_state = 'delivered'
            AND result_event_id = id || ':result'
            AND result_delivered_at IS NOT NULL)
    )
)";

const DELEGATION_EVENTS_TABLE_DEF: &str = "CREATE TABLE delegation_events (
    delegation_id TEXT NOT NULL
        REFERENCES delegations(id) ON DELETE CASCADE
        CHECK (length(delegation_id) BETWEEN 16 AND 64
               AND delegation_id NOT GLOB '*[^A-Za-z0-9_-]*'),
    seq INTEGER NOT NULL
        CHECK (seq >= 1),
    daemon_seq INTEGER
        CHECK (daemon_seq IS NULL OR daemon_seq > 0),
    event_id TEXT
        CHECK (event_id IS NULL OR (
            length(event_id) BETWEEN 18 AND 160
            AND event_id NOT GLOB '*[^A-Za-z0-9_:-]*'
        )),
    kind TEXT NOT NULL
        CHECK (kind IN (
            'status', 'progress', 'waiting', 'result_summary', 'terminal',
            'result_delivered', 'verification_required', 'controller_changed',
            'cancel_requested', 'cancel_outcome', 'supplement_queued',
            'supplement_materialized'
        )),
    payload_json TEXT NOT NULL
        CHECK (length(CAST(payload_json AS BLOB)) BETWEEN 2 AND 16896
               AND instr(CAST(payload_json AS BLOB), X'00') = 0),
    created_at INTEGER NOT NULL,
    PRIMARY KEY (delegation_id, seq),
    CHECK ((daemon_seq IS NULL) = (event_id IS NULL))
)";

const CANCEL_OPERATIONS_TABLE_DEF: &str = "CREATE TABLE cancel_operations (
    cancel_id TEXT PRIMARY KEY
        CHECK (length(cancel_id) BETWEEN 16 AND 64
               AND cancel_id NOT GLOB '*[^A-Za-z0-9_-]*'),
    account_id INTEGER NOT NULL
        REFERENCES accounts(id) ON DELETE CASCADE,
    root_delegation_id TEXT NOT NULL
        REFERENCES delegations(id) ON DELETE CASCADE
        CHECK (length(root_delegation_id) BETWEEN 16 AND 64
               AND root_delegation_id NOT GLOB '*[^A-Za-z0-9_-]*'),
    target_delegation_id TEXT NOT NULL
        REFERENCES delegations(id) ON DELETE CASCADE
        CHECK (length(target_delegation_id) BETWEEN 16 AND 64
               AND target_delegation_id NOT GLOB '*[^A-Za-z0-9_-]*'),
    scope TEXT NOT NULL
        CHECK (scope IN ('current_turn', 'child', 'tree')),
    requested_by_controller_kind TEXT NOT NULL
        CHECK (requested_by_controller_kind IN ('parent_session', 'http_browser', 'http_token')),
    requested_by_controller_id TEXT NOT NULL
        CHECK (length(requested_by_controller_id) BETWEEN 1 AND 128
               AND trim(requested_by_controller_id) = requested_by_controller_id
               AND requested_by_controller_id NOT GLOB '*[^A-Za-z0-9_:-]*'),
    expected_controller_epoch INTEGER NOT NULL
        CHECK (expected_controller_epoch >= 1),
    idempotency_key TEXT NOT NULL
        CHECK (length(idempotency_key) BETWEEN 1 AND 200
               AND trim(idempotency_key) = idempotency_key
               AND idempotency_key NOT GLOB ('*[' || char(1) || '-' || char(31) || char(127) || ']*')
               AND instr(CAST(idempotency_key AS BLOB), X'00') = 0),
    status TEXT NOT NULL
        CHECK (status IN ('accepted', 'partially_confirmed', 'confirmed', 'unconfirmed', 'failed')),
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
)";

const CANCEL_OPERATION_TARGETS_TABLE_DEF: &str = "CREATE TABLE cancel_operation_targets (
    cancel_id TEXT NOT NULL
        REFERENCES cancel_operations(cancel_id) ON DELETE CASCADE
        CHECK (length(cancel_id) BETWEEN 16 AND 64
               AND cancel_id NOT GLOB '*[^A-Za-z0-9_-]*'),
    delegation_id TEXT NOT NULL
        REFERENCES delegations(id) ON DELETE CASCADE
        CHECK (length(delegation_id) BETWEEN 16 AND 64
               AND delegation_id NOT GLOB '*[^A-Za-z0-9_-]*'),
    outcome TEXT NOT NULL
        CHECK (outcome IN ('pending', 'cancelled', 'cancelling', 'epoch_fenced', 'unconfirmed', 'already_terminal', 'failed')),
    error_code TEXT
        CHECK (error_code IS NULL OR (
            length(error_code) BETWEEN 1 AND 64
            AND error_code NOT GLOB '*[^a-z0-9_]*'
        )),
    updated_at INTEGER NOT NULL,
    PRIMARY KEY (cancel_id, delegation_id)
)";

const QUEUED_SUPPLEMENTS_TABLE_DEF: &str = "CREATE TABLE queued_supplements (
    queue_id TEXT PRIMARY KEY
        CHECK (length(queue_id) BETWEEN 16 AND 64
               AND queue_id NOT GLOB '*[^A-Za-z0-9_-]*'),
    account_id INTEGER NOT NULL
        REFERENCES accounts(id) ON DELETE CASCADE,
    delegation_id TEXT NOT NULL
        REFERENCES delegations(id) ON DELETE CASCADE
        CHECK (length(delegation_id) BETWEEN 16 AND 64
               AND delegation_id NOT GLOB '*[^A-Za-z0-9_-]*'),
    child_session_id TEXT NOT NULL
        REFERENCES chat_sessions(id) ON DELETE CASCADE
        CHECK (length(child_session_id) BETWEEN 16 AND 64
               AND child_session_id NOT GLOB '*[^A-Za-z0-9_-]*'),
    seq INTEGER NOT NULL
        CHECK (seq >= 1),
    controller_kind TEXT NOT NULL
        CHECK (controller_kind IN ('parent_session', 'http_browser', 'http_token')),
    controller_id TEXT NOT NULL
        CHECK (length(controller_id) BETWEEN 1 AND 128
               AND trim(controller_id) = controller_id
               AND controller_id NOT GLOB '*[^A-Za-z0-9_:-]*'),
    controller_epoch INTEGER NOT NULL
        CHECK (controller_epoch >= 1),
    idempotency_key TEXT NOT NULL
        CHECK (length(idempotency_key) BETWEEN 1 AND 200
               AND trim(idempotency_key) = idempotency_key
               AND idempotency_key NOT GLOB ('*[' || char(1) || '-' || char(31) || char(127) || ']*')
               AND instr(CAST(idempotency_key AS BLOB), X'00') = 0),
    text TEXT NOT NULL
        CHECK (length(CAST(text AS BLOB)) BETWEEN 1 AND 6000
               AND trim(text) != ''
               AND instr(CAST(text AS BLOB), X'00') = 0),
    state TEXT NOT NULL
        CHECK (state IN ('queued', 'dispatching', 'materialized', 'cancelled', 'epoch_invalidated', 'uncertain', 'failed')),
    materialized_request_id TEXT
        REFERENCES chat_requests(request_id) ON DELETE CASCADE
        CHECK (materialized_request_id IS NULL OR (
            length(materialized_request_id) BETWEEN 16 AND 128
            AND materialized_request_id NOT GLOB '*[^A-Za-z0-9_-]*'
        )),
    error_code TEXT
        CHECK (error_code IS NULL OR (
            length(error_code) BETWEEN 1 AND 64
            AND error_code NOT GLOB '*[^a-z0-9_]*'
        )),
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    CHECK (state != 'materialized' OR materialized_request_id IS NOT NULL)
)";

const PARTIAL_INDEX_DEFS: &[(&str, &str)] = &[
    (
        "idx_delegations_child_session",
        "CREATE UNIQUE INDEX idx_delegations_child_session ON delegations(child_session_id) WHERE child_session_id IS NOT NULL",
    ),
    (
        "idx_delegations_result_event_id",
        "CREATE UNIQUE INDEX idx_delegations_result_event_id ON delegations(result_event_id) WHERE result_event_id IS NOT NULL",
    ),
    (
        "idx_delegations_parent_delegation",
        "CREATE INDEX idx_delegations_parent_delegation ON delegations(parent_delegation_id) WHERE parent_delegation_id IS NOT NULL",
    ),
    (
        "idx_delegation_events_daemon_seq",
        "CREATE UNIQUE INDEX idx_delegation_events_daemon_seq ON delegation_events(delegation_id, daemon_seq) WHERE daemon_seq IS NOT NULL",
    ),
    (
        "idx_delegation_events_event_id",
        "CREATE UNIQUE INDEX idx_delegation_events_event_id ON delegation_events(delegation_id, event_id) WHERE event_id IS NOT NULL",
    ),
    (
        "idx_queued_supplements_materialized_request",
        "CREATE INDEX idx_queued_supplements_materialized_request ON queued_supplements(materialized_request_id) WHERE materialized_request_id IS NOT NULL",
    ),
];

fn validate_table_indexes(
    conn: &Connection,
    table: &str,
    pk_columns: &[&str],
    inline_uniques: &[&[&str]],
    named_indexes: &[(&str, &[&str], bool, bool)],
) -> Result<(), StoreError> {
    let mut stmt = conn.prepare(&format!("PRAGMA index_list(\"{table}\")"))?;
    let indexes = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)? != 0,
                row.get::<_, String>(3)?,
                row.get::<_, i64>(4)? != 0,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let mut pk_count = 0usize;
    let mut seen_uniques: Vec<Vec<String>> = Vec::new();
    let mut seen_named = std::collections::HashSet::new();
    for (name, unique, origin, partial) in indexes {
        if origin == "pk" {
            pk_count += 1;
            if !unique || partial {
                return Err(StoreError::InvalidSchema);
            }
            let cols = Store::chat_index_key_columns(conn, &name)?;
            let want: Vec<String> = pk_columns.iter().map(|c| (*c).to_owned()).collect();
            if cols != want {
                return Err(StoreError::InvalidSchema);
            }
        } else if origin == "u" {
            if !unique || partial {
                return Err(StoreError::InvalidSchema);
            }
            seen_uniques.push(Store::chat_index_key_columns(conn, &name)?);
        } else if let Some((_, want_cols, want_unique, want_partial)) =
            named_indexes.iter().find(|(n, _, _, _)| *n == name)
        {
            if !seen_named.insert(name.clone())
                || unique != *want_unique
                || origin != "c"
                || partial != *want_partial
            {
                return Err(StoreError::InvalidSchema);
            }
            let cols = Store::chat_index_key_columns(conn, &name)?;
            let want: Vec<String> = want_cols.iter().map(|c| (*c).to_owned()).collect();
            if cols != want {
                return Err(StoreError::InvalidSchema);
            }
        } else {
            return Err(StoreError::InvalidSchema);
        }
    }
    let mut want_uniques: Vec<Vec<String>> = inline_uniques
        .iter()
        .map(|cols| cols.iter().map(|c| (*c).to_owned()).collect())
        .collect();
    seen_uniques.sort();
    want_uniques.sort();
    if pk_count != 1 || seen_uniques != want_uniques || seen_named.len() != named_indexes.len() {
        return Err(StoreError::InvalidSchema);
    }
    Ok(())
}

/// Strictly validate all 5 delegation tables, 14 ON DELETE CASCADE FKs,
/// exact DDL definitions (including `delegations.references_json` BLOB CHECK),
/// and all 18 named + partial indexes.
pub(crate) fn validate_delegation_schema(conn: &Connection) -> Result<(), StoreError> {
    let delegations_cols = [
        ("id", "TEXT", false, false, 1),
        ("account_id", "INTEGER", true, false, 0),
        ("parent_session_id", "TEXT", true, false, 0),
        ("parent_delegation_id", "TEXT", false, false, 0),
        ("root_delegation_id", "TEXT", true, false, 0),
        ("depth", "INTEGER", true, false, 0),
        ("caller_kind", "TEXT", true, false, 0),
        ("caller_id", "TEXT", true, false, 0),
        ("parent_environment_id", "TEXT", false, false, 0),
        ("request_key", "TEXT", true, false, 0),
        ("fingerprint", "TEXT", true, false, 0),
        ("target_environment_id", "TEXT", true, false, 0),
        ("target_instance_id", "TEXT", true, false, 0),
        ("target_system_account", "TEXT", true, false, 0),
        ("target_directory", "TEXT", true, false, 0),
        ("target_canonical_directory", "TEXT", true, false, 0),
        ("target_provider_id", "TEXT", true, false, 0),
        ("target_model_id", "TEXT", true, false, 0),
        ("target_variant", "TEXT", true, false, 0),
        ("task_text", "TEXT", true, false, 0),
        ("references_json", "TEXT", true, true, 0),
        ("child_request_id", "TEXT", true, false, 0),
        ("reserved_child_session_id", "TEXT", true, false, 0),
        ("child_session_id", "TEXT", false, false, 0),
        ("child_confirmed_at", "INTEGER", false, false, 0),
        ("target_connection_generation", "INTEGER", true, false, 0),
        ("state", "TEXT", true, false, 0),
        ("uncertain_reason", "TEXT", false, false, 0),
        ("needs_verification", "INTEGER", true, true, 0),
        ("error_code", "TEXT", false, false, 0),
        ("result_delivery_state", "TEXT", true, true, 0),
        ("result_event_id", "TEXT", false, false, 0),
        ("result_summary_json", "TEXT", false, false, 0),
        ("result_delivered_at", "INTEGER", false, false, 0),
        ("last_event_seq", "INTEGER", true, true, 0),
        ("last_daemon_seq", "INTEGER", true, true, 0),
        ("controller_kind", "TEXT", true, true, 0),
        ("controller_id", "TEXT", true, false, 0),
        ("controller_epoch", "INTEGER", true, true, 0),
        ("created_at", "INTEGER", true, false, 0),
        ("updated_at", "INTEGER", true, false, 0),
        ("terminal_at", "INTEGER", false, false, 0),
    ];
    let delegation_events_cols = [
        ("delegation_id", "TEXT", true, false, 1),
        ("seq", "INTEGER", true, false, 2),
        ("daemon_seq", "INTEGER", false, false, 0),
        ("event_id", "TEXT", false, false, 0),
        ("kind", "TEXT", true, false, 0),
        ("payload_json", "TEXT", true, false, 0),
        ("created_at", "INTEGER", true, false, 0),
    ];
    let cancel_ops_cols = [
        ("cancel_id", "TEXT", false, false, 1),
        ("account_id", "INTEGER", true, false, 0),
        ("root_delegation_id", "TEXT", true, false, 0),
        ("target_delegation_id", "TEXT", true, false, 0),
        ("scope", "TEXT", true, false, 0),
        ("requested_by_controller_kind", "TEXT", true, false, 0),
        ("requested_by_controller_id", "TEXT", true, false, 0),
        ("expected_controller_epoch", "INTEGER", true, false, 0),
        ("idempotency_key", "TEXT", true, false, 0),
        ("status", "TEXT", true, false, 0),
        ("created_at", "INTEGER", true, false, 0),
        ("updated_at", "INTEGER", true, false, 0),
    ];
    let cancel_targets_cols = [
        ("cancel_id", "TEXT", true, false, 1),
        ("delegation_id", "TEXT", true, false, 2),
        ("outcome", "TEXT", true, false, 0),
        ("error_code", "TEXT", false, false, 0),
        ("updated_at", "INTEGER", true, false, 0),
    ];
    let queued_cols = [
        ("queue_id", "TEXT", false, false, 1),
        ("account_id", "INTEGER", true, false, 0),
        ("delegation_id", "TEXT", true, false, 0),
        ("child_session_id", "TEXT", true, false, 0),
        ("seq", "INTEGER", true, false, 0),
        ("controller_kind", "TEXT", true, false, 0),
        ("controller_id", "TEXT", true, false, 0),
        ("controller_epoch", "INTEGER", true, false, 0),
        ("idempotency_key", "TEXT", true, false, 0),
        ("text", "TEXT", true, false, 0),
        ("state", "TEXT", true, false, 0),
        ("materialized_request_id", "TEXT", false, false, 0),
        ("error_code", "TEXT", false, false, 0),
        ("created_at", "INTEGER", true, false, 0),
        ("updated_at", "INTEGER", true, false, 0),
    ];

    Store::check_table(conn, "delegations", &delegations_cols)?;
    Store::check_table(conn, "delegation_events", &delegation_events_cols)?;
    Store::check_table(conn, "cancel_operations", &cancel_ops_cols)?;
    Store::check_table(conn, "cancel_operation_targets", &cancel_targets_cols)?;
    Store::check_table(conn, "queued_supplements", &queued_cols)?;

    // All 14 foreign keys across the 5 delegation tables must be ON DELETE CASCADE (0 SET NULL).
    Store::check_foreign_keys(
        conn,
        "delegations",
        &[
            ("accounts", "account_id", "id", "CASCADE"),
            ("chat_sessions", "parent_session_id", "id", "CASCADE"),
            ("delegations", "parent_delegation_id", "id", "CASCADE"),
            ("chat_sessions", "child_session_id", "id", "CASCADE"),
        ],
    )?;
    Store::check_foreign_keys(
        conn,
        "delegation_events",
        &[("delegations", "delegation_id", "id", "CASCADE")],
    )?;
    Store::check_foreign_keys(
        conn,
        "cancel_operations",
        &[
            ("accounts", "account_id", "id", "CASCADE"),
            ("delegations", "root_delegation_id", "id", "CASCADE"),
            ("delegations", "target_delegation_id", "id", "CASCADE"),
        ],
    )?;
    Store::check_foreign_keys(
        conn,
        "cancel_operation_targets",
        &[
            ("cancel_operations", "cancel_id", "cancel_id", "CASCADE"),
            ("delegations", "delegation_id", "id", "CASCADE"),
        ],
    )?;
    Store::check_foreign_keys(
        conn,
        "queued_supplements",
        &[
            ("accounts", "account_id", "id", "CASCADE"),
            ("delegations", "delegation_id", "id", "CASCADE"),
            ("chat_sessions", "child_session_id", "id", "CASCADE"),
            (
                "chat_requests",
                "materialized_request_id",
                "request_id",
                "CASCADE",
            ),
        ],
    )?;

    for (table, expected) in [
        ("delegations", DELEGATIONS_TABLE_DEF),
        ("delegation_events", DELEGATION_EVENTS_TABLE_DEF),
        ("cancel_operations", CANCEL_OPERATIONS_TABLE_DEF),
        (
            "cancel_operation_targets",
            CANCEL_OPERATION_TARGETS_TABLE_DEF,
        ),
        ("queued_supplements", QUEUED_SUPPLEMENTS_TABLE_DEF),
    ] {
        let actual: String = conn.query_row(
            "SELECT sql FROM sqlite_schema WHERE type = 'table' AND name = ?1",
            params![table],
            |row| row.get(0),
        )?;
        if Store::normalize_chat_sql(&actual) != Store::normalize_chat_sql(expected) {
            return Err(StoreError::InvalidSchema);
        }
    }

    for (index, expected) in PARTIAL_INDEX_DEFS {
        let actual: String = conn.query_row(
            "SELECT sql FROM sqlite_schema WHERE type = 'index' AND name = ?1",
            params![index],
            |row| row.get(0),
        )?;
        if Store::normalize_chat_sql(&actual) != Store::normalize_chat_sql(expected) {
            return Err(StoreError::InvalidSchema);
        }
    }

    validate_table_indexes(
        conn,
        "delegations",
        &["id"],
        &[&["child_request_id"], &["reserved_child_session_id"]],
        &[
            (
                "idx_delegations_idempotency",
                &[
                    "account_id",
                    "caller_kind",
                    "caller_id",
                    "parent_session_id",
                    "request_key",
                ],
                true,
                false,
            ),
            (
                "idx_delegations_child_session",
                &["child_session_id"],
                true,
                true,
            ),
            (
                "idx_delegations_result_event_id",
                &["result_event_id"],
                true,
                true,
            ),
            (
                "idx_delegations_account_parent",
                &["account_id", "parent_session_id", "created_at"],
                false,
                false,
            ),
            (
                "idx_delegations_account_root",
                &["account_id", "root_delegation_id", "depth", "created_at"],
                false,
                false,
            ),
            (
                "idx_delegations_parent_delegation",
                &["parent_delegation_id"],
                false,
                true,
            ),
            (
                "idx_delegations_target_env_state",
                &["target_environment_id", "state"],
                false,
                false,
            ),
        ],
    )?;
    validate_table_indexes(
        conn,
        "delegation_events",
        &["delegation_id", "seq"],
        &[],
        &[
            (
                "idx_delegation_events_daemon_seq",
                &["delegation_id", "daemon_seq"],
                true,
                true,
            ),
            (
                "idx_delegation_events_event_id",
                &["delegation_id", "event_id"],
                true,
                true,
            ),
        ],
    )?;
    validate_table_indexes(
        conn,
        "cancel_operations",
        &["cancel_id"],
        &[],
        &[
            (
                "idx_cancel_operations_idem",
                &["account_id", "target_delegation_id", "idempotency_key"],
                true,
                false,
            ),
            (
                "idx_cancel_operations_target",
                &["target_delegation_id", "created_at"],
                false,
                false,
            ),
            (
                "idx_cancel_operations_root",
                &["root_delegation_id"],
                false,
                false,
            ),
        ],
    )?;
    validate_table_indexes(
        conn,
        "cancel_operation_targets",
        &["cancel_id", "delegation_id"],
        &[],
        &[(
            "idx_cancel_operation_targets_delegation",
            &["delegation_id"],
            false,
            false,
        )],
    )?;
    validate_table_indexes(
        conn,
        "queued_supplements",
        &["queue_id"],
        &[],
        &[
            (
                "idx_queued_supplements_fifo",
                &["delegation_id", "seq"],
                true,
                false,
            ),
            (
                "idx_queued_supplements_idem",
                &["account_id", "delegation_id", "idempotency_key"],
                true,
                false,
            ),
            (
                "idx_queued_supplements_state",
                &["delegation_id", "state", "seq"],
                false,
                false,
            ),
            (
                "idx_queued_supplements_child_session",
                &["child_session_id"],
                false,
                false,
            ),
            (
                "idx_queued_supplements_materialized_request",
                &["materialized_request_id"],
                false,
                true,
            ),
        ],
    )?;

    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DelegationRecord {
    pub id: String,
    pub account_id: i64,
    pub parent_session_id: String,
    pub parent_delegation_id: Option<String>,
    pub root_delegation_id: String,
    pub depth: i64,
    pub caller_kind: DelegationPrincipalKind,
    pub caller_id: String,
    pub parent_environment_id: Option<String>,
    pub request_key: String,
    pub fingerprint: String,
    pub target_environment_id: String,
    pub target_instance_id: String,
    pub target_system_account: String,
    pub target_directory: String,
    pub target_canonical_directory: String,
    pub target_provider_id: String,
    pub target_model_id: String,
    pub target_variant: String,
    pub task_text: String,
    pub references_json: String,
    pub child_request_id: String,
    pub reserved_child_session_id: String,
    pub child_session_id: Option<String>,
    pub child_confirmed_at: Option<i64>,
    pub target_connection_generation: u64,
    pub state: DelegationState,
    pub uncertain_reason: Option<String>,
    pub needs_verification: bool,
    pub error_code: Option<String>,
    pub result_delivery_state: DelegationResultDeliveryState,
    pub result_event_id: Option<String>,
    pub result_summary_json: Option<String>,
    pub result_delivered_at: Option<i64>,
    pub last_event_seq: i64,
    pub last_daemon_seq: i64,
    pub controller_kind: DelegationPrincipalKind,
    pub controller_id: String,
    pub controller_epoch: i64,
    pub created_at: i64,
    pub updated_at: i64,
    pub terminal_at: Option<i64>,
}

impl DelegationRecord {
    pub(crate) fn manual_interactions_allowed(&self) -> bool {
        self.caller_kind == DelegationPrincipalKind::HttpBrowser
            && self.parent_delegation_id.is_none()
            && self.caller_id == format!("account:{}", self.account_id)
            && ((self.controller_kind == DelegationPrincipalKind::ParentSession
                && self.controller_id == self.parent_session_id
                && self.controller_epoch == 1)
                || (self.controller_kind == DelegationPrincipalKind::HttpBrowser
                    && self.controller_id == self.caller_id
                    && self.controller_epoch == 2))
            && !self.needs_verification
            && !self.state.is_terminal()
    }

    pub(crate) fn may_answer_first_turn(&self, tx: &Connection) -> Result<bool, rusqlite::Error> {
        Ok(self.controller_kind == DelegationPrincipalKind::HttpBrowser
            && self.state == DelegationState::Waiting
            && self.can_receive_first_turn_prompt(tx)?)
    }

    fn can_receive_first_turn_prompt(&self, tx: &Connection) -> Result<bool, rusqlite::Error> {
        if !self.manual_interactions_allowed() {
            return Ok(false);
        }
        tx.query_row(
            "SELECT NOT EXISTS(SELECT 1 FROM cancel_operation_targets WHERE delegation_id = ?1)
               AND coalesce((SELECT kind FROM chat_events
                    WHERE session_id = ?2 AND request_id = ?3
                      AND kind IN ('stop_requested','stop_failed','terminal')
                    ORDER BY seq DESC LIMIT 1), '') NOT IN ('stop_requested','terminal')",
            params![
                self.id,
                self.reserved_child_session_id,
                self.child_request_id
            ],
            |row| row.get(0),
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ControllerIdentity<'a> {
    pub(crate) kind: DelegationPrincipalKind,
    pub(crate) id: &'a str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ControllerExpectation<'a> {
    pub(crate) identity: ControllerIdentity<'a>,
    pub(crate) expected_epoch: Option<i64>,
    pub(crate) bearer_token_id: Option<&'a str>,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct ControllerGuardOptions {
    pub(crate) reject_terminal: bool,
    pub(crate) verify_child_consistency: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TakeoverDelegationOutcome {
    pub(crate) delegation_id: String,
    pub(crate) controller_kind: DelegationPrincipalKind,
    pub(crate) controller_id: String,
    pub(crate) controller_epoch: i64,
    pub(crate) previous_controller_kind: DelegationPrincipalKind,
    pub(crate) previous_controller_id: String,
    pub(crate) previous_epoch: i64,
    pub(crate) changed: bool,
    pub(crate) event_seq: i64,
    pub(crate) updated_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DelegationEventRecord {
    pub delegation_id: String,
    pub seq: i64,
    pub daemon_seq: Option<i64>,
    pub event_id: Option<String>,
    pub kind: String,
    pub payload_json: String,
    pub created_at: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DelegationEventCursor {
    Latest,
    After(i64),
    Before(i64),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DelegationEventsPage {
    pub events: Vec<DelegationEventRecord>,
    pub min_available_seq: i64,
    pub last_seq: i64,
    pub has_more: bool,
    pub next_cursor: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DelegationEventsQueryResult {
    Page(DelegationEventsPage),
    CursorExpired {
        min_available_seq: i64,
        last_seq: i64,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DelegationQueuedSupplementRecord {
    pub queue_id: String,
    pub seq: i64,
    pub state: String,
    pub text: String,
    pub controller_epoch: i64,
    pub error_code: Option<String>,
    pub materialized_request_id: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct EnqueueSupplementParams<'a> {
    pub(crate) queue_id: &'a str,
    pub(crate) account_id: i64,
    pub(crate) delegation_id: &'a str,
    pub(crate) expectation: ControllerExpectation<'a>,
    pub(crate) expected_controller_epoch: i64,
    pub(crate) idempotency_key: &'a str,
    pub(crate) text: &'a str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EnqueueSupplementOutcome {
    pub(crate) delegation_id: String,
    pub(crate) child_session_id: String,
    pub(crate) record: DelegationQueuedSupplementRecord,
    pub(crate) idempotent_replay: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum EnqueueSupplementError {
    DelegationUncertain,
    Db(DelegationDbError),
}

impl From<DelegationDbError> for EnqueueSupplementError {
    fn from(err: DelegationDbError) -> Self {
        Self::Db(err)
    }
}

impl From<rusqlite::Error> for EnqueueSupplementError {
    fn from(err: rusqlite::Error) -> Self {
        Self::Db(DelegationDbError::from(err))
    }
}

impl From<StoreError> for EnqueueSupplementError {
    fn from(err: StoreError) -> Self {
        Self::Db(DelegationDbError::from(err))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ClaimedSupplementDispatch {
    pub(crate) delegation: DelegationRecord,
    pub(crate) child_session_id: String,
    pub(crate) queue_id: String,
    pub(crate) seq: i64,
    pub(crate) text: String,
    pub(crate) materialized_request_id: String,
    pub(crate) attempt_id: String,
    pub(crate) live_generation: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SupplementConvergenceOutcome {
    pub(crate) delegation_id: String,
    pub(crate) target_connection_generation: u64,
    pub(crate) converged_to_materialized: bool,
    pub(crate) recovery_blocked: bool,
    pub(crate) should_schedule_followup: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct ProjectedDelegationResult {
    pub(crate) delegation: DelegationRecord,
    pub(crate) chat_event: Option<ChatEventRecord>,
    pub(crate) transitioned_to_delivered: bool,
    pub(crate) has_claimable_queued_supplement: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct DelegationStartupRecoveryOutcome {
    pub(crate) report: DelegationStartupRecoveryReport,
    pub(crate) delivered_with_queued_supplements: Vec<String>,
}

pub(crate) fn map_chat_ack_error_to_delegation_code(chat_code: &str) -> &'static str {
    match chat_code {
        "session_mapping_missing"
        | "session_binding_changed"
        | "session_mismatch"
        | "session_not_owned"
        | "account_mismatch" => "binding_mismatch",
        "environment_mismatch" => "environment_mismatch",
        "execution_account_mismatch" | "execution_account_unavailable" => {
            "execution_account_mismatch"
        }
        "tool_unavailable" | "instance_not_found" | "login_unavailable" => "target_unavailable",
        "request_conflict" => "request_conflict",
        "invalid_request" | "invalid_directory" => "invalid_request",
        "rate_limited" => "limit_exceeded",
        _ => "query_failed",
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DelegationCancelTargetRecord {
    pub delegation_id: String,
    pub outcome: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DelegationCancelOperationRecord {
    pub cancel_id: String,
    pub scope: String,
    pub status: String,
    pub expected_controller_epoch: i64,
    pub error_code: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
    pub targets: Vec<DelegationCancelTargetRecord>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DelegationReadNode {
    pub delegation: DelegationRecord,
    pub queued_supplements: Vec<DelegationQueuedSupplementRecord>,
    pub cancel_operations: Vec<DelegationCancelOperationRecord>,
    pub children: Vec<DelegationReadNode>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DelegationRootsPage {
    pub roots: Vec<DelegationReadNode>,
    pub has_more: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum CancelOperationStatus {
    Accepted,
    PartiallyConfirmed,
    Confirmed,
    Unconfirmed,
    Failed,
}

impl CancelOperationStatus {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Accepted => "accepted",
            Self::PartiallyConfirmed => "partially_confirmed",
            Self::Confirmed => "confirmed",
            Self::Unconfirmed => "unconfirmed",
            Self::Failed => "failed",
        }
    }

    pub(crate) fn from_db_str(raw: &str) -> Option<Self> {
        match raw {
            "accepted" => Some(Self::Accepted),
            "partially_confirmed" => Some(Self::PartiallyConfirmed),
            "confirmed" => Some(Self::Confirmed),
            "unconfirmed" => Some(Self::Unconfirmed),
            "failed" => Some(Self::Failed),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum CancelTargetOutcome {
    Pending,
    Cancelled,
    Cancelling,
    EpochFenced,
    Unconfirmed,
    AlreadyTerminal,
    Failed,
}

impl CancelTargetOutcome {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Cancelled => "cancelled",
            Self::Cancelling => "cancelling",
            Self::EpochFenced => "epoch_fenced",
            Self::Unconfirmed => "unconfirmed",
            Self::AlreadyTerminal => "already_terminal",
            Self::Failed => "failed",
        }
    }

    pub(crate) fn from_db_str(raw: &str) -> Option<Self> {
        match raw {
            "pending" => Some(Self::Pending),
            "cancelled" => Some(Self::Cancelled),
            "cancelling" => Some(Self::Cancelling),
            "epoch_fenced" => Some(Self::EpochFenced),
            "unconfirmed" => Some(Self::Unconfirmed),
            "already_terminal" => Some(Self::AlreadyTerminal),
            "failed" => Some(Self::Failed),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CurrentTurnKind {
    InitialDelegation,
    Continuation,
}

impl CurrentTurnKind {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::InitialDelegation => "initial_delegation_turn",
            Self::Continuation => "continuation_turn",
        }
    }

    pub(crate) fn terminates_delegation_on_interrupt(self) -> bool {
        matches!(self, Self::InitialDelegation)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CurrentTurnStopBinding {
    pub(crate) request_id: String,
    pub(crate) stop_requested_seq: i64,
    pub(crate) is_initial_delegation_turn: bool,
    pub(crate) is_marker_still_active: bool,
}

impl CurrentTurnStopBinding {
    pub(crate) fn turn_kind(&self) -> CurrentTurnKind {
        if self.is_initial_delegation_turn {
            CurrentTurnKind::InitialDelegation
        } else {
            CurrentTurnKind::Continuation
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CancelTargetDetailRecord {
    pub(crate) delegation_id: String,
    pub(crate) outcome: CancelTargetOutcome,
    pub(crate) error_code: Option<String>,
    pub(crate) updated_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CancelOperationDetail {
    pub(crate) cancel_id: String,
    pub(crate) root_delegation_id: String,
    pub(crate) target_delegation_id: String,
    pub(crate) scope: DelegationCancelScope,
    pub(crate) status: CancelOperationStatus,
    pub(crate) expected_controller_epoch: i64,
    pub(crate) created_at: i64,
    pub(crate) updated_at: i64,
    pub(crate) targets: Vec<CancelTargetDetailRecord>,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct CancelLiveSnapshot {
    pub(crate) env_generations: HashMap<String, u64>,
    pub(crate) root_supports_interrupt: bool,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct BeginCancelParams<'a> {
    pub(crate) cancel_id: &'a str,
    pub(crate) account_id: i64,
    pub(crate) target_delegation_id: &'a str,
    pub(crate) scope: DelegationCancelScope,
    pub(crate) expectation: ControllerExpectation<'a>,
    pub(crate) expected_controller_epoch: i64,
    pub(crate) idempotency_key: &'a str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CancelDispatchItem {
    ChatStop {
        delegation_id: String,
        environment_id: String,
        connection_generation: u64,
        expected_system_account: String,
        session_id: String,
        request_id: String,
    },
    DelegationCancel {
        delegation_id: String,
        environment_id: String,
        connection_generation: u64,
        expected_system_account: String,
        child_request_id: String,
        child_session_id: String,
        scope: DelegationCancelScope,
    },
}

#[derive(Debug, Clone)]
pub(crate) enum BeginCancelResult {
    IdempotentHit {
        detail: CancelOperationDetail,
        turn_hint: Option<CurrentTurnKind>,
    },
    Created {
        detail: CancelOperationDetail,
        turn_hint: Option<CurrentTurnKind>,
        cancelled_supplements_count: usize,
        dispatch_plan: Vec<CancelDispatchItem>,
        immediate_project_ids: Vec<String>,
        stop_chat_event: Option<(i64, ChatEventRecord)>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum BeginCancelError {
    Db(DelegationDbError),
    CapabilityUnsupported,
}

impl From<DelegationDbError> for BeginCancelError {
    fn from(err: DelegationDbError) -> Self {
        Self::Db(err)
    }
}

impl From<rusqlite::Error> for BeginCancelError {
    fn from(err: rusqlite::Error) -> Self {
        Self::Db(DelegationDbError::from(err))
    }
}

impl From<StoreError> for BeginCancelError {
    fn from(err: StoreError) -> Self {
        Self::Db(DelegationDbError::from(err))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CancelTransportFailure {
    Timeout,
    GenerationMismatch,
    Unavailable,
    ConcurrencyLimit,
    Mismatch,
    InvalidResponse,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CancelTargetSettlementInput {
    ChatStopAck(StopOutcome),
    /// Late same-generation `chat_stop_ack` consumed only after timeout
    /// settlement. Rejections from a late ACK always converge to `failed`; the
    /// in-flight `NotActive` lifecycle-derived branches must never be reused.
    LateChatStopAck(StopOutcome),
    ChatStopTransportError(CancelTransportFailure),
    DelegationCancelAck {
        outcome: DelegationCancelAckOutcome,
        error: Option<String>,
    },
    DelegationCancelTransportError(CancelTransportFailure),
}

#[derive(Debug, Clone)]
pub(crate) struct SettleCancelTargetResult {
    pub(crate) updated: bool,
    pub(crate) stop_failed_event: Option<(i64, ChatEventRecord)>,
}

/// `(delegation_id, optional exclusive stop_failed event)` returned after a
/// same-generation late `chat_stop_ack` converges a `current_turn` target.
pub(crate) type LateChatStopAckConvergence = (String, Option<(i64, ChatEventRecord)>);

/// Delegation target / cancel_outcome error code whitelist (S5-100 §5.4).
pub(crate) fn validate_cancel_target_error_code(
    error_code: Option<&str>,
) -> Result<(), DelegationDbError> {
    if let Some(code) = error_code
        && !is_valid_delegation_error_code(code)
    {
        return Err(DelegationDbError::InvalidRequest);
    }
    Ok(())
}

/// ADR-0018 chat_events(stop_failed) payload error whitelist (strictly distinct
/// from delegation target whitelist).
pub(crate) fn validate_chat_stop_failed_error_code(code: &str) -> Result<(), DelegationDbError> {
    if matches!(
        code,
        "not_active"
            | "unauthorized"
            | "conflict"
            | "stop_failed"
            | "target_generation_mismatch"
            | "target_unavailable"
            | "target_mismatch"
    ) {
        Ok(())
    } else {
        Err(DelegationDbError::InvalidRequest)
    }
}

/// Total deterministic aggregation over non-empty `CancelTargetOutcome` sets.
/// Enforces the non-empty target set invariant: empty slice MUST fail closed
/// with `DelegationDbError::InvalidRequest` (never silently `Failed`).
pub(crate) fn aggregate_cancel_status(
    outcomes: &[CancelTargetOutcome],
) -> Result<CancelOperationStatus, DelegationDbError> {
    if outcomes.is_empty() {
        return Err(DelegationDbError::InvalidRequest);
    }
    let has_confirmed = outcomes.iter().any(|o| {
        matches!(
            o,
            CancelTargetOutcome::Cancelled | CancelTargetOutcome::AlreadyTerminal
        )
    });
    let has_in_flight = outcomes.iter().any(|o| {
        matches!(
            o,
            CancelTargetOutcome::Pending | CancelTargetOutcome::Cancelling
        )
    });
    let has_unconfirmed = outcomes
        .iter()
        .any(|o| matches!(o, CancelTargetOutcome::Unconfirmed));
    let has_non_confirmed = outcomes.iter().any(|o| {
        matches!(
            o,
            CancelTargetOutcome::Pending
                | CancelTargetOutcome::Cancelling
                | CancelTargetOutcome::EpochFenced
                | CancelTargetOutcome::Unconfirmed
                | CancelTargetOutcome::Failed
        )
    });

    let status = if has_confirmed && !has_non_confirmed {
        CancelOperationStatus::Confirmed
    } else if has_confirmed {
        CancelOperationStatus::PartiallyConfirmed
    } else if has_in_flight {
        CancelOperationStatus::Accepted
    } else if has_unconfirmed {
        CancelOperationStatus::Unconfirmed
    } else {
        CancelOperationStatus::Failed
    };
    Ok(status)
}

pub(crate) fn cancel_queued_supplements_for_delegation_tx(
    tx: &Connection,
    account_id: i64,
    delegation_id: &str,
    now: i64,
) -> Result<usize, DelegationDbError> {
    let changed = tx.execute(
        "UPDATE queued_supplements
         SET state = 'cancelled', updated_at = ?1
         WHERE account_id = ?2 AND delegation_id = ?3 AND state = 'queued'",
        params![now, account_id, delegation_id],
    )?;
    Ok(changed)
}

fn has_unsettled_child_or_tree_cancel_tx(
    tx: &Connection,
    account_id: i64,
    delegation_id: &str,
) -> Result<bool, rusqlite::Error> {
    let exists: i64 = tx.query_row(
        "SELECT EXISTS(
             SELECT 1
             FROM cancel_operation_targets t
             JOIN cancel_operations c ON c.cancel_id = t.cancel_id
             WHERE c.account_id = ?1
               AND t.delegation_id = ?2
               AND c.scope IN ('child', 'tree')
               AND (t.outcome IN ('pending', 'cancelling')
                    OR (t.outcome = 'unconfirmed'
                        AND t.error_code = 'cancel_unconfirmed'))
         )",
        params![account_id, delegation_id],
        |row| row.get(0),
    )?;
    Ok(exists != 0)
}

fn has_claimable_queued_supplement_tx(
    tx: &Connection,
    delegation: &DelegationRecord,
) -> Result<bool, rusqlite::Error> {
    let blocked: i64 = tx.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM queued_supplements
             WHERE delegation_id = ?1 AND state IN ('dispatching', 'uncertain')
         )",
        params![delegation.id],
        |row| row.get(0),
    )?;
    if blocked != 0 {
        return Ok(false);
    }
    let has_queued: i64 = tx.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM queued_supplements
             WHERE account_id = ?1 AND delegation_id = ?2
               AND state = 'queued' AND controller_epoch = ?3
         )",
        params![
            delegation.account_id,
            delegation.id,
            delegation.controller_epoch
        ],
        |row| row.get(0),
    )?;
    Ok(has_queued != 0)
}

fn child_session_recovery_blocked_tx(
    tx: &Connection,
    child_session_id: &str,
) -> Result<bool, rusqlite::Error> {
    let blocked: i64 = tx.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM chat_session_recovery
             WHERE session_id = ?1
               AND (needs_verification != 0 OR continuation_unavailable_reason IS NOT NULL)
         )",
        params![child_session_id],
        |row| row.get(0),
    )?;
    Ok(blocked != 0)
}

pub(crate) fn request_has_succeeded_terminal_tx(
    tx: &Connection,
    session_id: &str,
    request_id: &str,
) -> Result<bool, rusqlite::Error> {
    let terminal_payload: Option<String> = tx
        .query_row(
            "SELECT payload FROM chat_events
             WHERE session_id = ?1 AND request_id = ?2 AND kind = 'terminal'
             ORDER BY seq DESC LIMIT 1",
            params![session_id, request_id],
            |row| row.get(0),
        )
        .optional()?;
    let Some(raw) = terminal_payload else {
        return Ok(false);
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return Ok(false);
    };
    let status_ok = value
        .get("status")
        .and_then(|s| s.as_str())
        .is_some_and(|s| s == "succeeded");
    let not_needs_verification =
        value.get("error").and_then(|e| e.as_str()) != Some("needs_verification");
    Ok(status_ok && not_needs_verification)
}

fn is_descendant_taken_over(node: &DelegationRecord) -> bool {
    !(node.controller_kind == DelegationPrincipalKind::ParentSession
        && node.controller_epoch == 1
        && node.controller_id == node.parent_session_id)
}

fn cancel_stop_requested_event_id(cancel_id: &str) -> String {
    format!("cancel:{cancel_id}:stop_requested")
}

fn cancel_stop_failed_event_id(cancel_id: &str) -> String {
    format!("cancel:{cancel_id}:stop_failed")
}

fn is_target_unsettled(outcome: CancelTargetOutcome, error_code: Option<&str>) -> bool {
    matches!(
        outcome,
        CancelTargetOutcome::Pending | CancelTargetOutcome::Cancelling
    ) || (outcome == CancelTargetOutcome::Unconfirmed && error_code == Some("cancel_unconfirmed"))
}

fn lookup_current_turn_binding_tx(
    tx: &Connection,
    delegation: &DelegationRecord,
    cancel_id: &str,
    ignore_terminal_for_marker_activity: bool,
) -> Result<Option<CurrentTurnStopBinding>, DelegationDbError> {
    let Some(child_session_id) = delegation.child_session_id.as_deref() else {
        return Ok(None);
    };
    let req_event_id = cancel_stop_requested_event_id(cancel_id);
    let Some((request_id, stop_requested_seq)): Option<(String, i64)> = tx
        .query_row(
            "SELECT request_id, seq
             FROM chat_events
             WHERE session_id = ?1
               AND event_id = ?2
               AND kind = 'stop_requested'",
            params![child_session_id, req_event_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?
    else {
        return Ok(None);
    };
    let latest_sql = if ignore_terminal_for_marker_activity {
        "SELECT seq, kind, event_id
         FROM chat_events
         WHERE session_id = ?1 AND request_id = ?2
           AND kind IN ('stop_requested', 'stop_failed')
         ORDER BY seq DESC LIMIT 1"
    } else {
        "SELECT seq, kind, event_id
         FROM chat_events
         WHERE session_id = ?1 AND request_id = ?2
           AND kind IN ('stop_requested', 'stop_failed', 'terminal')
         ORDER BY seq DESC LIMIT 1"
    };
    let latest: Option<(i64, String, Option<String>)> = tx
        .query_row(latest_sql, params![child_session_id, request_id], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })
        .optional()?;
    let is_marker_still_active = matches!(
        latest,
        Some((seq, ref kind, ref eid))
            if seq == stop_requested_seq
                && kind == "stop_requested"
                && eid.as_deref() == Some(req_event_id.as_str())
    );
    Ok(Some(CurrentTurnStopBinding {
        is_initial_delegation_turn: request_id == delegation.child_request_id,
        request_id,
        stop_requested_seq,
        is_marker_still_active,
    }))
}

fn read_chat_terminal_status_tx(
    tx: &Connection,
    session_id: &str,
    request_id: &str,
) -> Result<Option<String>, DelegationDbError> {
    let payload: Option<String> = tx
        .query_row(
            "SELECT payload
             FROM chat_events
             WHERE session_id = ?1 AND request_id = ?2 AND kind = 'terminal'
             ORDER BY seq DESC LIMIT 1",
            params![session_id, request_id],
            |row| row.get(0),
        )
        .optional()?;
    let Some(payload) = payload else {
        return Ok(None);
    };
    let parsed: serde_json::Value = serde_json::from_str(&payload)
        .map_err(|err| DelegationDbError::Internal(err.to_string()))?;
    Ok(parsed
        .get("status")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned))
}

fn parse_cancel_scope_db(raw: &str) -> Result<DelegationCancelScope, DelegationDbError> {
    match raw {
        "current_turn" => Ok(DelegationCancelScope::CurrentTurn),
        "child" => Ok(DelegationCancelScope::Child),
        "tree" => Ok(DelegationCancelScope::Tree),
        _ => Err(DelegationDbError::Internal(format!(
            "invalid cancel scope in db: {raw}"
        ))),
    }
}

fn read_cancel_operation_detail_tx(
    tx: &Connection,
    cancel_id: &str,
) -> Result<Option<CancelOperationDetail>, DelegationDbError> {
    let header: Option<(String, String, String, String, i64, i64, i64)> = tx
        .query_row(
            "SELECT root_delegation_id, target_delegation_id, scope, status,
                    expected_controller_epoch, created_at, updated_at
             FROM cancel_operations
             WHERE cancel_id = ?1",
            params![cancel_id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                ))
            },
        )
        .optional()?;
    let Some((
        root_delegation_id,
        target_delegation_id,
        scope_raw,
        status_raw,
        expected_controller_epoch,
        created_at,
        updated_at,
    )) = header
    else {
        return Ok(None);
    };
    let scope = parse_cancel_scope_db(&scope_raw)?;
    let status = CancelOperationStatus::from_db_str(&status_raw).ok_or_else(|| {
        DelegationDbError::Internal(format!("invalid cancel status in db: {status_raw}"))
    })?;
    let mut stmt = tx.prepare(
        "SELECT delegation_id, outcome, error_code, updated_at
         FROM cancel_operation_targets
         WHERE cancel_id = ?1
         ORDER BY delegation_id ASC",
    )?;
    let raw_targets = stmt
        .query_map(params![cancel_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, i64>(3)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let mut targets = Vec::with_capacity(raw_targets.len());
    for (delegation_id, outcome_raw, error_code, target_updated_at) in raw_targets {
        let outcome = CancelTargetOutcome::from_db_str(&outcome_raw).ok_or_else(|| {
            DelegationDbError::Internal(format!(
                "invalid cancel target outcome in db: {outcome_raw}"
            ))
        })?;
        targets.push(CancelTargetDetailRecord {
            delegation_id,
            outcome,
            error_code,
            updated_at: target_updated_at,
        });
    }
    Ok(Some(CancelOperationDetail {
        cancel_id: cancel_id.to_owned(),
        root_delegation_id,
        target_delegation_id,
        scope,
        status,
        expected_controller_epoch,
        created_at,
        updated_at,
        targets,
    }))
}

fn recompute_and_update_cancel_operation_status_tx(
    tx: &rusqlite::Transaction<'_>,
    cancel_id: &str,
    now: i64,
) -> Result<CancelOperationStatus, DelegationDbError> {
    let outcomes: Vec<CancelTargetOutcome> = {
        let mut stmt = tx.prepare(
            "SELECT outcome FROM cancel_operation_targets
             WHERE cancel_id = ?1
             ORDER BY delegation_id ASC",
        )?;
        let raw = stmt
            .query_map(params![cancel_id], |row| row.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        let mut parsed = Vec::with_capacity(raw.len());
        for value in raw {
            let outcome = CancelTargetOutcome::from_db_str(&value).ok_or_else(|| {
                DelegationDbError::Internal(format!("invalid cancel target outcome: {value}"))
            })?;
            parsed.push(outcome);
        }
        parsed
    };
    let status = aggregate_cancel_status(&outcomes)?;
    tx.execute(
        "UPDATE cancel_operations SET status = ?1, updated_at = ?2 WHERE cancel_id = ?3",
        params![status.as_str(), now, cancel_id],
    )?;
    Ok(status)
}

fn append_cancel_outcome_event_tx(
    tx: &rusqlite::Transaction<'_>,
    delegation_id: &str,
    cancel_id: &str,
    scope: DelegationCancelScope,
    outcome: CancelTargetOutcome,
    error_code: Option<&str>,
    now: i64,
) -> Result<(), DelegationDbError> {
    validate_cancel_target_error_code(error_code)?;
    let payload = serde_json::json!({
        "kind": "cancel_outcome",
        "cancel_id": cancel_id,
        "scope": scope.as_str(),
        "outcome": outcome.as_str(),
        "error_code": error_code,
    })
    .to_string();
    append_delegation_event_fifo_tx(
        tx,
        delegation_id,
        None,
        None,
        "cancel_outcome",
        &payload,
        now,
    )?;
    Ok(())
}

fn write_cancel_stop_failed_if_active_tx(
    tx: &rusqlite::Transaction<'_>,
    delegation: &DelegationRecord,
    cancel_id: &str,
    stop_failed_error: &str,
    now: i64,
) -> Result<Option<(i64, ChatEventRecord)>, DelegationDbError> {
    validate_chat_stop_failed_error_code(stop_failed_error)?;
    let Some(child_session_id) = delegation.child_session_id.as_deref() else {
        return Ok(None);
    };
    let Some(binding) = lookup_current_turn_binding_tx(tx, delegation, cancel_id, false)? else {
        return Ok(None);
    };
    if !binding.is_marker_still_active {
        return Ok(None);
    }
    let event_id = cancel_stop_failed_event_id(cancel_id);
    let payload = serde_json::json!({
        "kind": "stop_failed",
        "error": stop_failed_error,
    })
    .to_string();
    let record = Store::append_event_with_identity_tx(
        tx,
        child_session_id,
        &binding.request_id,
        None,
        Some(&event_id),
        "stop_failed",
        &payload,
        now,
    )
    .map_err(|err| DelegationDbError::Internal(err.to_string()))?;
    Ok(Some((delegation.account_id, record)))
}

fn nb01_error_code(err: &DelegationDbError) -> &'static str {
    match err {
        DelegationDbError::EnvironmentRevoked => "environment_revoked",
        DelegationDbError::ExecutionAccountMismatch => "execution_account_mismatch",
        DelegationDbError::BindingMismatch => "binding_mismatch",
        DelegationDbError::NotFound => "not_found",
        _ => "binding_mismatch",
    }
}

fn environment_status_tx(
    tx: &Connection,
    environment_id: &str,
) -> Result<Option<String>, DelegationDbError> {
    Ok(tx
        .query_row(
            "SELECT status FROM environment_identities WHERE environment_id = ?1",
            params![environment_id],
            |row| row.get(0),
        )
        .optional()?)
}

fn converge_cancel_targets_on_delegation_terminal_tx(
    tx: &rusqlite::Transaction<'_>,
    delegation: &DelegationRecord,
    terminal_state: DelegationTerminalState,
    now: i64,
) -> Result<Vec<(i64, ChatEventRecord)>, DelegationDbError> {
    let rows: Vec<(String, String)> = {
        let mut stmt = tx.prepare(
            "SELECT t.cancel_id, c.scope
             FROM cancel_operation_targets t
             JOIN cancel_operations c ON c.cancel_id = t.cancel_id
             WHERE t.delegation_id = ?1
               AND (t.outcome IN ('pending', 'cancelling')
                    OR (t.outcome = 'unconfirmed' AND t.error_code = 'cancel_unconfirmed'))
             ORDER BY c.created_at ASC, t.cancel_id ASC",
        )?;
        stmt.query_map(params![delegation.id], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<Result<Vec<_>, _>>()?
    };
    let mut chat_events = Vec::new();
    for (cancel_id, scope_raw) in rows {
        let scope = parse_cancel_scope_db(&scope_raw)?;
        let (new_outcome, new_error, stop_failed_code) = match scope {
            DelegationCancelScope::Child | DelegationCancelScope::Tree => {
                if terminal_state == DelegationTerminalState::Cancelled {
                    (CancelTargetOutcome::Cancelled, None, None)
                } else {
                    (CancelTargetOutcome::AlreadyTerminal, None, None)
                }
            }
            DelegationCancelScope::CurrentTurn => {
                match lookup_current_turn_binding_tx(tx, delegation, &cancel_id, false)? {
                    Some(binding) if binding.is_initial_delegation_turn => {
                        if binding.is_marker_still_active {
                            if terminal_state == DelegationTerminalState::Cancelled {
                                (CancelTargetOutcome::Cancelled, None, None)
                            } else {
                                (CancelTargetOutcome::AlreadyTerminal, None, None)
                            }
                        } else {
                            (
                                CancelTargetOutcome::Unconfirmed,
                                Some("already_terminal"),
                                None,
                            )
                        }
                    }
                    Some(binding) => {
                        let child_session_id = delegation.child_session_id.as_deref();
                        let chat_terminal = match child_session_id {
                            Some(sid) => {
                                read_chat_terminal_status_tx(tx, sid, &binding.request_id)?
                            }
                            None => None,
                        };
                        match chat_terminal.as_deref() {
                            Some("interrupted") => (CancelTargetOutcome::Cancelled, None, None),
                            Some(_) => (CancelTargetOutcome::AlreadyTerminal, None, None),
                            None => (
                                CancelTargetOutcome::Unconfirmed,
                                Some("already_terminal"),
                                Some("not_active"),
                            ),
                        }
                    }
                    None => (
                        CancelTargetOutcome::Unconfirmed,
                        Some("already_terminal"),
                        None,
                    ),
                }
            }
        };
        validate_cancel_target_error_code(new_error)?;
        tx.execute(
            "UPDATE cancel_operation_targets
             SET outcome = ?1, error_code = ?2, updated_at = ?3
             WHERE cancel_id = ?4 AND delegation_id = ?5",
            params![
                new_outcome.as_str(),
                new_error,
                now,
                cancel_id,
                delegation.id
            ],
        )?;
        recompute_and_update_cancel_operation_status_tx(tx, &cancel_id, now)?;
        append_cancel_outcome_event_tx(
            tx,
            &delegation.id,
            &cancel_id,
            scope,
            new_outcome,
            new_error,
            now,
        )?;
        if let Some(code) = stop_failed_code
            && let Some(ev) =
                write_cancel_stop_failed_if_active_tx(tx, delegation, &cancel_id, code, now)?
        {
            chat_events.push(ev);
        }
    }
    Ok(chat_events)
}

fn converge_or_seal_unsettled_cancel_targets_tx(
    tx: &rusqlite::Transaction<'_>,
    delegation_filter: Option<&str>,
    now: i64,
) -> Result<(), DelegationDbError> {
    let rows: Vec<(String, String, String)> = match delegation_filter {
        Some(delegation_id) => {
            let mut stmt = tx.prepare(
                "SELECT t.cancel_id, t.delegation_id, c.scope
                 FROM cancel_operation_targets t
                 JOIN cancel_operations c ON c.cancel_id = t.cancel_id
                 WHERE t.delegation_id = ?1
                   AND (t.outcome IN ('pending', 'cancelling')
                        OR (t.outcome = 'unconfirmed' AND t.error_code = 'cancel_unconfirmed'))
                 ORDER BY c.created_at ASC, t.cancel_id ASC, t.delegation_id ASC",
            )?;
            stmt.query_map(params![delegation_id], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })?
            .collect::<Result<Vec<_>, _>>()?
        }
        None => {
            let mut stmt = tx.prepare(
                "SELECT t.cancel_id, t.delegation_id, c.scope
                 FROM cancel_operation_targets t
                 JOIN cancel_operations c ON c.cancel_id = t.cancel_id
                 WHERE t.outcome IN ('pending', 'cancelling')
                    OR (t.outcome = 'unconfirmed' AND t.error_code = 'cancel_unconfirmed')
                 ORDER BY c.created_at ASC, t.cancel_id ASC, t.delegation_id ASC",
            )?;
            stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
                .collect::<Result<Vec<_>, _>>()?
        }
    };

    for (cancel_id, delegation_id, scope_raw) in rows {
        let scope = parse_cancel_scope_db(&scope_raw)?;
        let Some(delegation) = read_delegation_tx(tx, &delegation_id)? else {
            continue;
        };
        let (new_outcome, new_error, stop_failed_code) = match scope {
            DelegationCancelScope::Child | DelegationCancelScope::Tree => match delegation.state {
                DelegationState::Cancelled => (CancelTargetOutcome::Cancelled, None, None),
                DelegationState::Succeeded
                | DelegationState::Failed
                | DelegationState::Incomplete => (CancelTargetOutcome::AlreadyTerminal, None, None),
                _ => (
                    CancelTargetOutcome::Unconfirmed,
                    Some("delegation_uncertain"),
                    None,
                ),
            },
            DelegationCancelScope::CurrentTurn => {
                match lookup_current_turn_binding_tx(tx, &delegation, &cancel_id, false)? {
                    Some(binding) if binding.is_initial_delegation_turn => match delegation.state {
                        DelegationState::Cancelled => (CancelTargetOutcome::Cancelled, None, None),
                        DelegationState::Succeeded
                        | DelegationState::Failed
                        | DelegationState::Incomplete => {
                            (CancelTargetOutcome::AlreadyTerminal, None, None)
                        }
                        _ => (
                            CancelTargetOutcome::Unconfirmed,
                            Some("delegation_uncertain"),
                            Some("target_unavailable"),
                        ),
                    },
                    Some(binding) => {
                        // Continuation turn: NEVER settle as cancelled/already_terminal
                        // purely from D.state — require exact (child_session_id, owned_request_id)
                        // chat_events(kind='terminal').
                        let child_session_id = delegation.child_session_id.as_deref();
                        let chat_terminal = match child_session_id {
                            Some(sid) => {
                                read_chat_terminal_status_tx(tx, sid, &binding.request_id)?
                            }
                            None => None,
                        };
                        match chat_terminal.as_deref() {
                            Some("interrupted") => (CancelTargetOutcome::Cancelled, None, None),
                            Some(_) => (CancelTargetOutcome::AlreadyTerminal, None, None),
                            None if delegation.state.is_terminal() => (
                                CancelTargetOutcome::Unconfirmed,
                                Some("already_terminal"),
                                Some("not_active"),
                            ),
                            None => (
                                CancelTargetOutcome::Unconfirmed,
                                Some("delegation_uncertain"),
                                Some("target_unavailable"),
                            ),
                        }
                    }
                    None => (
                        CancelTargetOutcome::Unconfirmed,
                        Some("delegation_uncertain"),
                        None,
                    ),
                }
            }
        };
        validate_cancel_target_error_code(new_error)?;
        tx.execute(
            "UPDATE cancel_operation_targets
             SET outcome = ?1, error_code = ?2, updated_at = ?3
             WHERE cancel_id = ?4 AND delegation_id = ?5",
            params![
                new_outcome.as_str(),
                new_error,
                now,
                cancel_id,
                delegation_id
            ],
        )?;
        recompute_and_update_cancel_operation_status_tx(tx, &cancel_id, now)?;
        append_cancel_outcome_event_tx(
            tx,
            &delegation_id,
            &cancel_id,
            scope,
            new_outcome,
            new_error,
            now,
        )?;
        if let Some(code) = stop_failed_code {
            let _ = write_cancel_stop_failed_if_active_tx(tx, &delegation, &cancel_id, code, now)?;
        }
    }
    Ok(())
}

const DELEGATION_READ_CANCEL_LIMIT: i64 = 20;

fn delegation_root_in_placeholders(count: usize) -> String {
    (0..count)
        .map(|index| format!("?{}", index + 2))
        .collect::<Vec<_>>()
        .join(", ")
}

fn read_delegation_rows_by_roots_tx(
    tx: &Connection,
    account_id: i64,
    root_ids: &[String],
) -> Result<Vec<DelegationRecord>, rusqlite::Error> {
    if root_ids.is_empty() {
        return Ok(Vec::new());
    }
    let placeholders = delegation_root_in_placeholders(root_ids.len());
    let sql = format!(
        "{DELEGATION_SELECT}
         WHERE account_id = ?1 AND root_delegation_id IN ({placeholders})
         ORDER BY root_delegation_id ASC, created_at ASC, id ASC"
    );
    let mut values: Vec<Value> = Vec::with_capacity(root_ids.len() + 1);
    values.push(Value::Integer(account_id));
    values.extend(root_ids.iter().cloned().map(Value::Text));
    let mut stmt = tx.prepare(&sql)?;
    stmt.query_map(params_from_iter(values.iter()), read_delegation_row)?
        .collect::<Result<Vec<_>, _>>()
}

fn read_queued_supplements_for_roots_tx(
    tx: &Connection,
    account_id: i64,
    root_ids: &[String],
) -> Result<std::collections::HashMap<String, Vec<DelegationQueuedSupplementRecord>>, rusqlite::Error>
{
    let mut grouped: std::collections::HashMap<String, Vec<DelegationQueuedSupplementRecord>> =
        std::collections::HashMap::new();
    if root_ids.is_empty() {
        return Ok(grouped);
    }
    let placeholders = delegation_root_in_placeholders(root_ids.len());
    let sql = format!(
        "SELECT q.delegation_id, q.queue_id, q.seq, q.state, q.text, q.controller_epoch,
                q.error_code, q.materialized_request_id, q.created_at, q.updated_at
         FROM queued_supplements q
         JOIN delegations d ON d.id = q.delegation_id AND d.account_id = q.account_id
         WHERE q.account_id = ?1 AND d.account_id = ?1
           AND d.root_delegation_id IN ({placeholders})
         ORDER BY q.delegation_id ASC, q.seq ASC"
    );
    let mut values: Vec<Value> = Vec::with_capacity(root_ids.len() + 1);
    values.push(Value::Integer(account_id));
    values.extend(root_ids.iter().cloned().map(Value::Text));
    let mut stmt = tx.prepare(&sql)?;
    let rows = stmt
        .query_map(params_from_iter(values.iter()), |row| {
            Ok((
                row.get::<_, String>(0)?,
                DelegationQueuedSupplementRecord {
                    queue_id: row.get(1)?,
                    seq: row.get(2)?,
                    state: row.get(3)?,
                    text: row.get(4)?,
                    controller_epoch: row.get(5)?,
                    error_code: row.get(6)?,
                    materialized_request_id: row.get(7)?,
                    created_at: row.get(8)?,
                    updated_at: row.get(9)?,
                },
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    for (delegation_id, record) in rows {
        grouped.entry(delegation_id).or_default().push(record);
    }
    Ok(grouped)
}

fn read_cancel_operations_for_roots_tx(
    tx: &Connection,
    account_id: i64,
    root_ids: &[String],
) -> Result<std::collections::HashMap<String, Vec<DelegationCancelOperationRecord>>, rusqlite::Error>
{
    let mut grouped: std::collections::HashMap<String, Vec<DelegationCancelOperationRecord>> =
        std::collections::HashMap::new();
    if root_ids.is_empty() {
        return Ok(grouped);
    }
    let placeholders = delegation_root_in_placeholders(root_ids.len());
    let sql = format!(
        "SELECT node_id, cancel_id, scope, status, expected_controller_epoch, created_at, updated_at
         FROM (
             SELECT d.id AS node_id, c.cancel_id, c.scope, c.status,
                    c.expected_controller_epoch, c.created_at, c.updated_at,
                    ROW_NUMBER() OVER (
                        PARTITION BY d.id
                        ORDER BY c.created_at DESC, c.cancel_id DESC
                    ) AS row_number
             FROM delegations d
             JOIN cancel_operations c
               ON c.account_id = d.account_id
              AND c.root_delegation_id = d.root_delegation_id
              AND (
                  c.target_delegation_id = d.id
                  OR EXISTS (
                      SELECT 1 FROM cancel_operation_targets t
                      WHERE t.cancel_id = c.cancel_id AND t.delegation_id = d.id
                  )
              )
             WHERE d.account_id = ?1
               AND d.root_delegation_id IN ({placeholders})
         )
         WHERE row_number <= ?{}
         ORDER BY node_id ASC, created_at DESC, cancel_id DESC",
        root_ids.len() + 2
    );
    let mut values: Vec<Value> = Vec::with_capacity(root_ids.len() + 2);
    values.push(Value::Integer(account_id));
    values.extend(root_ids.iter().cloned().map(Value::Text));
    values.push(Value::Integer(DELEGATION_READ_CANCEL_LIMIT));
    let mut stmt = tx.prepare(&sql)?;
    let rows = stmt
        .query_map(params_from_iter(values.iter()), |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, i64>(4)?,
                row.get::<_, i64>(5)?,
                row.get::<_, i64>(6)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;

    let mut cancel_ids: Vec<String> = rows.iter().map(|row| row.1.clone()).collect();
    cancel_ids.sort();
    cancel_ids.dedup();
    let mut targets_by_cancel: std::collections::HashMap<
        String,
        Vec<DelegationCancelTargetRecord>,
    > = std::collections::HashMap::new();
    if !cancel_ids.is_empty() {
        let target_placeholders: String = (0..cancel_ids.len())
            .map(|index| format!("?{}", index + 2))
            .collect::<Vec<_>>()
            .join(", ");
        let target_sql = format!(
            "SELECT t.cancel_id, t.delegation_id, t.outcome
             FROM cancel_operation_targets t
             JOIN cancel_operations c ON c.cancel_id = t.cancel_id
             JOIN delegations d ON d.id = t.delegation_id AND d.account_id = c.account_id
             WHERE c.account_id = ?1
               AND d.root_delegation_id = c.root_delegation_id
               AND t.cancel_id IN ({target_placeholders})
             ORDER BY t.cancel_id ASC, t.delegation_id ASC"
        );
        let mut target_values: Vec<Value> = Vec::with_capacity(cancel_ids.len() + 1);
        target_values.push(Value::Integer(account_id));
        target_values.extend(cancel_ids.iter().cloned().map(Value::Text));
        let mut target_stmt = tx.prepare(&target_sql)?;
        let targets = target_stmt
            .query_map(params_from_iter(target_values.iter()), |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    DelegationCancelTargetRecord {
                        delegation_id: row.get(1)?,
                        outcome: row.get(2)?,
                    },
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        for (cancel_id, target) in targets {
            targets_by_cancel.entry(cancel_id).or_default().push(target);
        }
    }

    for (node_id, cancel_id, scope, status, expected_controller_epoch, created_at, updated_at) in
        rows
    {
        let targets = targets_by_cancel
            .get(&cancel_id)
            .cloned()
            .unwrap_or_default();
        grouped
            .entry(node_id)
            .or_default()
            .push(DelegationCancelOperationRecord {
                cancel_id,
                scope,
                status,
                expected_controller_epoch,
                error_code: None,
                created_at,
                updated_at,
                targets,
            });
    }
    Ok(grouped)
}

fn build_delegation_read_node(
    id: &str,
    level: usize,
    rows_by_id: &std::collections::HashMap<String, DelegationRecord>,
    children_by_parent: &std::collections::HashMap<String, Vec<String>>,
    queued_by_delegation: &std::collections::HashMap<String, Vec<DelegationQueuedSupplementRecord>>,
    cancels_by_delegation: &std::collections::HashMap<String, Vec<DelegationCancelOperationRecord>>,
    visited: &mut std::collections::HashSet<String>,
) -> Option<DelegationReadNode> {
    if level > MAX_DELEGATION_DEPTH as usize {
        return None;
    }
    let delegation = rows_by_id.get(id)?;
    if delegation.depth > MAX_DELEGATION_DEPTH || !visited.insert(id.to_owned()) {
        return None;
    }
    let mut children = Vec::new();
    if level < MAX_DELEGATION_DEPTH as usize
        && let Some(child_ids) = children_by_parent.get(id)
    {
        for child_id in child_ids {
            if let Some(child) = build_delegation_read_node(
                child_id,
                level + 1,
                rows_by_id,
                children_by_parent,
                queued_by_delegation,
                cancels_by_delegation,
                visited,
            ) {
                children.push(child);
            }
        }
    }
    Some(DelegationReadNode {
        delegation: delegation.clone(),
        queued_supplements: queued_by_delegation.get(id).cloned().unwrap_or_default(),
        cancel_operations: cancels_by_delegation.get(id).cloned().unwrap_or_default(),
        children,
    })
}

fn build_delegation_read_roots(
    root_ids: &[String],
    rows: &[DelegationRecord],
    queued_by_delegation: &std::collections::HashMap<String, Vec<DelegationQueuedSupplementRecord>>,
    cancels_by_delegation: &std::collections::HashMap<String, Vec<DelegationCancelOperationRecord>>,
) -> Vec<DelegationReadNode> {
    let mut rows_by_id = std::collections::HashMap::with_capacity(rows.len());
    let mut children_by_parent: std::collections::HashMap<String, Vec<String>> =
        std::collections::HashMap::new();
    for row in rows {
        if let Some(parent_id) = &row.parent_delegation_id {
            children_by_parent
                .entry(parent_id.clone())
                .or_default()
                .push(row.id.clone());
        }
        rows_by_id.insert(row.id.clone(), row.clone());
    }
    let mut visited = std::collections::HashSet::new();
    let mut roots = Vec::with_capacity(root_ids.len());
    for root_id in root_ids {
        if let Some(node) = build_delegation_read_node(
            root_id,
            1,
            &rows_by_id,
            &children_by_parent,
            queued_by_delegation,
            cancels_by_delegation,
            &mut visited,
        ) {
            roots.push(node);
        }
    }
    roots
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DelegationStartupRecoveryReport {
    pub converged_submitting: usize,
    pub converged_running_waiting: usize,
    pub converged_delivering_to_uncertain: usize,
    pub converged_delivering_to_delivered: usize,
    pub converged_dispatching_supplements: usize,
    pub retried_uncertain_deliveries: usize,
    pub retained_failed_deliveries: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DelegationDbError {
    Unauthenticated,
    Forbidden,
    NotFound,
    InvalidRequest,
    BindingMismatch,
    EnvironmentRevoked,
    ExecutionAccountMismatch,
    IdempotencyConflict,
    RequestKeyConflict,
    GenerationMismatch,
    StaleControllerEpoch,
    InvalidStateTransition,
    AlreadyTerminal,
    DepthLimitExceeded,
    QuotaLimitExceeded,
    EventConflict,
    Internal(String),
}

impl From<rusqlite::Error> for DelegationDbError {
    fn from(err: rusqlite::Error) -> Self {
        Self::Internal(err.to_string())
    }
}

impl std::fmt::Display for DelegationDbError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let code = match self {
            Self::Unauthenticated => "unauthenticated",
            Self::Forbidden => "forbidden",
            Self::NotFound => "not_found",
            Self::InvalidRequest => "invalid_request",
            Self::BindingMismatch => "binding_mismatch",
            Self::EnvironmentRevoked => "environment_revoked",
            Self::ExecutionAccountMismatch => "execution_account_mismatch",
            Self::IdempotencyConflict => "idempotency_conflict",
            Self::RequestKeyConflict => "request_key_conflict",
            Self::GenerationMismatch => "generation_mismatch",
            Self::StaleControllerEpoch => "stale_controller_epoch",
            Self::InvalidStateTransition => "invalid_state_transition",
            Self::AlreadyTerminal => "already_terminal",
            Self::DepthLimitExceeded => "depth_limit_exceeded",
            Self::QuotaLimitExceeded => "quota_limit_exceeded",
            Self::EventConflict => "event_conflict",
            Self::Internal(_) => "delegation persistence failed",
        };
        f.write_str(code)
    }
}

impl std::error::Error for DelegationDbError {}

impl From<DelegationDbError> for StoreError {
    fn from(err: DelegationDbError) -> Self {
        Self::Io(std::io::Error::other(err))
    }
}

impl From<StoreError> for DelegationDbError {
    fn from(err: StoreError) -> Self {
        match err {
            StoreError::TokenNotFound | StoreError::TokenAlreadyRevoked => Self::Unauthenticated,
            StoreError::TokenScopeExceeded | StoreError::TokenInvalidScope => Self::Forbidden,
            StoreError::EnvironmentNotFound => Self::NotFound,
            StoreError::IdempotencyConflict => Self::IdempotencyConflict,
            other => Self::Internal(other.to_string()),
        }
    }
}

pub struct NewDelegation<'a> {
    pub id: &'a str,
    pub account_id: i64,
    pub parent_session_id: &'a str,
    pub caller_kind: DelegationPrincipalKind,
    pub caller_id: &'a str,
    pub parent_environment_id: Option<&'a str>,
    pub request_key: &'a str,
    pub fingerprint: &'a str,
    pub target_environment_id: &'a str,
    pub target_instance_id: &'a str,
    pub target_system_account: &'a str,
    pub target_directory: &'a str,
    pub target_canonical_directory: &'a str,
    pub target_provider_id: &'a str,
    pub target_model_id: &'a str,
    pub target_variant: &'a str,
    pub task_text: &'a str,
    pub references_json: &'a str,
    pub child_request_id: &'a str,
    pub reserved_child_session_id: &'a str,
    pub target_connection_generation: u64,
}

#[derive(Debug, Clone)]
pub enum StartDelegationResult {
    Created(DelegationRecord),
    IdempotencyHit(DelegationRecord),
}

#[derive(Debug, Clone)]
pub enum AppendDelegationEventResult {
    Inserted {
        delegation: DelegationRecord,
        event: DelegationEventRecord,
        became_terminal: bool,
    },
    Duplicate {
        delegation: DelegationRecord,
    },
    IgnoredStaleOrTerminal {
        delegation: DelegationRecord,
    },
}

const DELEGATION_SELECT: &str = "
    SELECT id, account_id, parent_session_id, parent_delegation_id, root_delegation_id,
           depth, caller_kind, caller_id, parent_environment_id, request_key, fingerprint,
           target_environment_id, target_instance_id, target_system_account, target_directory,
           target_canonical_directory, target_provider_id, target_model_id, target_variant,
           task_text, references_json, child_request_id, reserved_child_session_id,
           child_session_id, child_confirmed_at, target_connection_generation, state,
           uncertain_reason, needs_verification, error_code, result_delivery_state,
           result_event_id, result_summary_json, result_delivered_at, last_event_seq,
           last_daemon_seq, controller_kind, controller_id, controller_epoch,
           created_at, updated_at, terminal_at
    FROM delegations
";

fn read_delegation_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<DelegationRecord> {
    let caller_kind_raw: String = row.get(6)?;
    let state_raw: String = row.get(26)?;
    let delivery_raw: String = row.get(30)?;
    let controller_kind_raw: String = row.get(36)?;
    let target_gen: i64 = row.get(25)?;
    let caller_kind = DelegationPrincipalKind::from_db_str(&caller_kind_raw).ok_or_else(|| {
        rusqlite::Error::FromSqlConversionFailure(
            6,
            rusqlite::types::Type::Text,
            "invalid caller_kind".into(),
        )
    })?;
    let state = DelegationState::from_db_str(&state_raw).ok_or_else(|| {
        rusqlite::Error::FromSqlConversionFailure(
            26,
            rusqlite::types::Type::Text,
            "invalid delegation state".into(),
        )
    })?;
    let result_delivery_state = DelegationResultDeliveryState::from_db_str(&delivery_raw)
        .ok_or_else(|| {
            rusqlite::Error::FromSqlConversionFailure(
                30,
                rusqlite::types::Type::Text,
                "invalid result_delivery_state".into(),
            )
        })?;
    let controller_kind =
        DelegationPrincipalKind::from_db_str(&controller_kind_raw).ok_or_else(|| {
            rusqlite::Error::FromSqlConversionFailure(
                36,
                rusqlite::types::Type::Text,
                "invalid controller_kind".into(),
            )
        })?;
    Ok(DelegationRecord {
        id: row.get(0)?,
        account_id: row.get(1)?,
        parent_session_id: row.get(2)?,
        parent_delegation_id: row.get(3)?,
        root_delegation_id: row.get(4)?,
        depth: row.get(5)?,
        caller_kind,
        caller_id: row.get(7)?,
        parent_environment_id: row.get(8)?,
        request_key: row.get(9)?,
        fingerprint: row.get(10)?,
        target_environment_id: row.get(11)?,
        target_instance_id: row.get(12)?,
        target_system_account: row.get(13)?,
        target_directory: row.get(14)?,
        target_canonical_directory: row.get(15)?,
        target_provider_id: row.get(16)?,
        target_model_id: row.get(17)?,
        target_variant: row.get(18)?,
        task_text: row.get(19)?,
        references_json: row.get(20)?,
        child_request_id: row.get(21)?,
        reserved_child_session_id: row.get(22)?,
        child_session_id: row.get(23)?,
        child_confirmed_at: row.get(24)?,
        target_connection_generation: u64::try_from(target_gen).unwrap_or(0),
        state,
        uncertain_reason: row.get(27)?,
        needs_verification: row.get::<_, i64>(28)? != 0,
        error_code: row.get(29)?,
        result_delivery_state,
        result_event_id: row.get(31)?,
        result_summary_json: row.get(32)?,
        result_delivered_at: row.get(33)?,
        last_event_seq: row.get(34)?,
        last_daemon_seq: row.get(35)?,
        controller_kind,
        controller_id: row.get(37)?,
        controller_epoch: row.get(38)?,
        created_at: row.get(39)?,
        updated_at: row.get(40)?,
        terminal_at: row.get(41)?,
    })
}

fn read_delegation_tx(
    conn: &Connection,
    delegation_id: &str,
) -> Result<Option<DelegationRecord>, rusqlite::Error> {
    let sql = format!("{DELEGATION_SELECT} WHERE id = ?1");
    conn.query_row(&sql, params![delegation_id], read_delegation_row)
        .optional()
}

fn append_delegation_event_fifo_tx(
    tx: &rusqlite::Transaction<'_>,
    delegation_id: &str,
    daemon_seq: Option<i64>,
    event_id: Option<&str>,
    kind: &str,
    payload_json: &str,
    now: i64,
) -> Result<DelegationEventRecord, DelegationDbError> {
    let last_seq: i64 = tx.query_row(
        "SELECT last_event_seq FROM delegations WHERE id = ?1",
        params![delegation_id],
        |row| row.get(0),
    )?;
    let new_seq = last_seq + 1;
    tx.execute(
        "UPDATE delegations
         SET last_event_seq = ?1,
             last_daemon_seq = CASE WHEN ?2 IS NOT NULL AND ?2 > last_daemon_seq THEN ?2 ELSE last_daemon_seq END,
             updated_at = ?3
         WHERE id = ?4",
        params![new_seq, daemon_seq, now, delegation_id],
    )?;
    tx.execute(
        "INSERT INTO delegation_events
            (delegation_id, seq, daemon_seq, event_id, kind, payload_json, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            delegation_id,
            new_seq,
            daemon_seq,
            event_id,
            kind,
            payload_json,
            now
        ],
    )?;
    if new_seq > MAX_DELEGATION_EVENTS_PER_DELEGATION as i64 {
        let cutoff = new_seq - MAX_DELEGATION_EVENTS_PER_DELEGATION as i64;
        tx.execute(
            "DELETE FROM delegation_events WHERE delegation_id = ?1 AND seq <= ?2",
            params![delegation_id, cutoff],
        )?;
    }
    Ok(DelegationEventRecord {
        delegation_id: delegation_id.to_owned(),
        seq: new_seq,
        daemon_seq,
        event_id: event_id.map(str::to_owned),
        kind: kind.to_owned(),
        payload_json: payload_json.to_owned(),
        created_at: now,
    })
}

pub(crate) fn check_owner_has_capability_tx(
    tx: &Connection,
    account_id: i64,
    capability: Capability,
) -> Result<(), DelegationDbError> {
    let raw: Option<String> = tx
        .query_row(
            "SELECT capabilities FROM accounts WHERE id = ?1",
            params![account_id],
            |row| row.get(0),
        )
        .optional()?;
    let Some(raw) = raw else {
        return Err(DelegationDbError::NotFound);
    };
    let caps = Store::parse_capabilities(&raw)?;
    if !caps.contains(&capability) {
        return Err(DelegationDbError::Forbidden);
    }
    Ok(())
}

fn validate_new_delegation_code_level(new: &NewDelegation<'_>) -> Result<(), DelegationDbError> {
    if !is_valid_delegation_id(new.id)
        || !is_valid_delegation_id(new.parent_session_id)
        || !is_valid_request_key(new.request_key)
        || !is_valid_sha256_hex(new.fingerprint)
        || !is_valid_environment_id(new.target_environment_id)
        || !is_valid_instance_id(new.target_instance_id)
        || !is_valid_system_account(new.target_system_account)
        || !is_valid_delegation_directory(new.target_directory)
        || !is_valid_delegation_directory(new.target_canonical_directory)
        || !is_valid_delegation_label(new.target_provider_id, 256)
        || !is_valid_delegation_label(new.target_model_id, 256)
        || !is_valid_delegation_variant(new.target_variant)
        || !is_valid_delegation_task_text(new.task_text)
        || !is_valid_chat_request_id(new.child_request_id)
        || !is_valid_delegation_id(new.reserved_child_session_id)
        || new.target_connection_generation == 0
    {
        return Err(DelegationDbError::InvalidRequest);
    }
    if let Some(parent_env) = new.parent_environment_id
        && !is_valid_environment_id(parent_env)
    {
        return Err(DelegationDbError::InvalidRequest);
    }
    // Fail-closed verification that references_json is strictly canonical #94 JSON.
    parse_chat_references_json(new.references_json)
        .map_err(|_| DelegationDbError::InvalidRequest)?;
    Ok(())
}

/// Transaction-level 4-table child session consistency check (NB-01 §5.2 B #5).
fn verify_child_consistency_tx(
    tx: &Connection,
    delegation_id: &str,
    caller_account_id: i64,
) -> Result<DelegationRecord, DelegationDbError> {
    let Some(delegation) = read_delegation_tx(tx, delegation_id)? else {
        return Err(DelegationDbError::NotFound);
    };
    if delegation.account_id != caller_account_id {
        return Err(DelegationDbError::NotFound);
    }
    if delegation.child_session_id.is_none() {
        return Err(DelegationDbError::BindingMismatch);
    }
    let row = tx
        .query_row(
            "SELECT
                d.account_id,
                ps.account_id,
                cs.account_id,
                ei.status,
                ei.system_account,
                d.target_system_account,
                (cs.environment_id = d.target_environment_id
                 AND cs.instance_id = d.target_instance_id
                 AND cs.directory = d.target_directory
                 AND cs.canonical_directory = d.target_canonical_directory
                 AND cs.provider_id = d.target_provider_id
                 AND cs.model_id = d.target_model_id
                 AND cs.variant = d.target_variant) AS target_7_match
             FROM delegations d
             JOIN chat_sessions cs ON cs.id = d.child_session_id
             JOIN chat_sessions ps ON ps.id = d.parent_session_id
             JOIN environment_identities ei ON ei.environment_id = d.target_environment_id
             WHERE d.id = ?1",
            params![delegation_id],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, i64>(6)?,
                ))
            },
        )
        .optional()?;
    let Some((d_acc, ps_acc, cs_acc, ei_status, ei_sys, d_sys, target_7_match)) = row else {
        return Err(DelegationDbError::BindingMismatch);
    };
    if ei_status != "active" {
        return Err(DelegationDbError::EnvironmentRevoked);
    }
    if ei_sys != d_sys {
        return Err(DelegationDbError::ExecutionAccountMismatch);
    }
    if ps_acc != d_acc || cs_acc != d_acc || target_7_match != 1 {
        return Err(DelegationDbError::BindingMismatch);
    }
    Ok(delegation)
}

pub(crate) fn ensure_delegation_controller_tx(
    tx: &Connection,
    delegation_id: &str,
    account_id: i64,
    expectation: ControllerExpectation<'_>,
    options: ControllerGuardOptions,
    now: i64,
) -> Result<DelegationRecord, DelegationDbError> {
    check_owner_has_capability_tx(tx, account_id, Capability::Delegation)?;
    if let Some(token_id) = expectation.bearer_token_id {
        Store::authorize_bearer_control_tx(
            tx,
            account_id,
            Some(BearerControlAuth {
                token_id,
                capabilities: vec![Capability::Delegation],
            }),
            now,
        )?;
    }
    let Some(record) = read_delegation_tx(tx, delegation_id)? else {
        return Err(DelegationDbError::NotFound);
    };
    if record.account_id != account_id {
        return Err(DelegationDbError::NotFound);
    }
    if expectation.expected_epoch != Some(record.controller_epoch)
        || expectation.identity.kind != record.controller_kind
        || expectation.identity.id != record.controller_id
    {
        return Err(DelegationDbError::StaleControllerEpoch);
    }
    if options.reject_terminal && record.state.is_terminal() {
        return Err(DelegationDbError::AlreadyTerminal);
    }
    if options.verify_child_consistency {
        verify_child_consistency_tx(tx, delegation_id, account_id)?;
    }
    Ok(record)
}

pub(crate) fn ensure_session_controller_tx(
    tx: &Connection,
    session_id: &str,
    account_id: i64,
    expectation: Option<ControllerExpectation<'_>>,
    now: i64,
) -> Result<Option<DelegationRecord>, DelegationDbError> {
    let delegation_id: Option<String> = tx
        .query_row(
            "SELECT id FROM delegations WHERE child_session_id = ?1",
            params![session_id],
            |row| row.get(0),
        )
        .optional()?;
    let Some(delegation_id) = delegation_id else {
        return Ok(None);
    };
    let Some(expectation) = expectation else {
        return Err(DelegationDbError::StaleControllerEpoch);
    };
    ensure_delegation_controller_tx(
        tx,
        &delegation_id,
        account_id,
        expectation,
        ControllerGuardOptions {
            reject_terminal: true,
            verify_child_consistency: true,
        },
        now,
    )
    .map(Some)
}

pub(crate) fn ensure_nested_wss_parent_delegation_tx(
    tx: &Connection,
    outer_delegation_id: &str,
    account_id: i64,
    child_session_id: &str,
    parent_environment_id: &str,
) -> Result<DelegationRecord, DelegationDbError> {
    check_owner_has_capability_tx(tx, account_id, Capability::Delegation)?;
    let Some(record) = read_delegation_tx(tx, outer_delegation_id)? else {
        return Err(DelegationDbError::NotFound);
    };
    if record.account_id != account_id {
        return Err(DelegationDbError::NotFound);
    }
    if record.child_session_id.as_deref() != Some(child_session_id)
        || record.target_environment_id != parent_environment_id
    {
        return Err(DelegationDbError::BindingMismatch);
    }
    if record.controller_kind != DelegationPrincipalKind::ParentSession
        || record.controller_epoch != 1
        || record.controller_id != record.parent_session_id
    {
        return Err(DelegationDbError::StaleControllerEpoch);
    }
    if record.state.is_terminal() {
        return Err(DelegationDbError::AlreadyTerminal);
    }
    verify_child_consistency_tx(tx, outer_delegation_id, account_id)
}

/// Outcome of read-only `resolve_delegation` lookup inside a single database
/// Outcome of an atomic, read-only authorization + lookup for parent Daemon WSS
/// `resolve_delegation` inside a single database mutex + SQLite read transaction (S5 #210).
#[derive(Debug, Clone)]
pub enum DelegationResolveLookup {
    Match(Box<DelegationRecord>),
    Conflict,
    NoRow,
    Forbidden,
    EnvironmentRevoked,
}

fn constant_time_eq_bytes(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

#[derive(Default)]
pub(crate) struct DelegationSyncOutcome {
    pub capabilities: Vec<(String, bool)>,
    pub events: Vec<(i64, ChatEventRecord)>,
    pub recovered: Vec<String>,
}

impl Store {
    /// Read-only upper bound of persisted delegation connection generations.
    /// Returns 0 when no delegations exist so an empty database still starts at
    /// connection generation 1.
    pub fn max_target_connection_generation(&self) -> Result<u64, DelegationDbError> {
        let conn = self.conn.lock().expect("database mutex poisoned");
        let max: i64 = conn.query_row(
            "SELECT COALESCE(MAX(target_connection_generation), 0) FROM delegations",
            [],
            |row| row.get(0),
        )?;
        u64::try_from(max).map_err(|_| {
            DelegationDbError::Internal(format!(
                "negative target_connection_generation maximum: {max}"
            ))
        })
    }

    pub(crate) fn create_delegation_with_controller(
        &self,
        new: NewDelegation<'_>,
        expected_controller_epoch: Option<i64>,
        bearer_token_id: Option<&str>,
        now: i64,
    ) -> Result<StartDelegationResult, DelegationDbError> {
        validate_new_delegation_code_level(&new)?;
        #[cfg(test)]
        self.run_control_authorization_hook();
        let mut conn = self.conn.lock().expect("database mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if new.caller_kind != DelegationPrincipalKind::ParentSession {
            let expectation = ControllerExpectation {
                identity: ControllerIdentity {
                    kind: new.caller_kind,
                    id: new.caller_id,
                },
                expected_epoch: expected_controller_epoch,
                bearer_token_id,
            };
            ensure_session_controller_tx(
                &tx,
                new.parent_session_id,
                new.account_id,
                Some(expectation),
                now,
            )?;
        } else {
            let id: Option<String> = tx
                .query_row(
                    "SELECT id FROM delegations WHERE child_session_id = ?1",
                    params![new.parent_session_id],
                    |row| row.get(0),
                )
                .optional()?;
            if let Some(id) = id {
                ensure_nested_wss_parent_delegation_tx(
                    &tx,
                    &id,
                    new.account_id,
                    new.parent_session_id,
                    new.parent_environment_id.unwrap_or_default(),
                )?;
            }
        }
        let result = Self::create_delegation_tx(&tx, new, bearer_token_id, now)?;
        tx.commit()?;
        Ok(result)
    }

    pub(crate) fn takeover_delegation(
        &self,
        delegation_id: &str,
        account_id: i64,
        new_controller: ControllerIdentity<'_>,
        expected_controller_epoch: i64,
        bearer_token_id: Option<&str>,
        now: i64,
    ) -> Result<TakeoverDelegationOutcome, DelegationDbError> {
        if !is_valid_delegation_id(delegation_id) || expected_controller_epoch < 1 {
            return Err(DelegationDbError::InvalidRequest);
        }
        match new_controller.kind {
            DelegationPrincipalKind::HttpBrowser
                if new_controller.id != format!("account:{account_id}") =>
            {
                return Err(DelegationDbError::InvalidRequest);
            }
            DelegationPrincipalKind::HttpToken
                if bearer_token_id.is_none()
                    || new_controller.id
                        != format!("token:{}", bearer_token_id.unwrap_or_default())
                    || !new_controller.id.starts_with("token:tok_")
                    || new_controller.id.len() > MAX_PRINCIPAL_ID_CHARS =>
            {
                return Err(DelegationDbError::InvalidRequest);
            }
            DelegationPrincipalKind::ParentSession => {
                return Err(DelegationDbError::InvalidRequest);
            }
            _ => {}
        }
        let mut conn = self.conn.lock().expect("database mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        check_owner_has_capability_tx(&tx, account_id, Capability::Delegation)?;
        if let Some(token_id) = bearer_token_id {
            Self::authorize_bearer_control_tx(
                &tx,
                account_id,
                Some(BearerControlAuth {
                    token_id,
                    capabilities: vec![Capability::Delegation],
                }),
                now,
            )?;
        }
        let Some(current) = read_delegation_tx(&tx, delegation_id)? else {
            return Err(DelegationDbError::NotFound);
        };
        if current.account_id != account_id {
            return Err(DelegationDbError::NotFound);
        }
        if current.state.is_terminal() {
            return Err(DelegationDbError::AlreadyTerminal);
        }
        if current.controller_epoch != expected_controller_epoch {
            return Err(DelegationDbError::StaleControllerEpoch);
        }
        let Some(epoch) = current.controller_epoch.checked_add(1) else {
            return Err(DelegationDbError::Internal(
                "controller_epoch overflow".into(),
            ));
        };
        let changed = tx.execute(
            "UPDATE delegations SET controller_kind = ?1, controller_id = ?2, controller_epoch = ?3, updated_at = ?4 WHERE id = ?5 AND account_id = ?6 AND controller_epoch = ?7 AND state NOT IN ('succeeded','failed','cancelled','incomplete')",
            params![new_controller.kind.as_str(), new_controller.id, epoch, now, delegation_id, account_id, expected_controller_epoch],
        )?;
        if changed != 1 {
            return Err(DelegationDbError::StaleControllerEpoch);
        }
        // Proactively invalidate any stale-epoch queued supplements in the same
        // IMMEDIATE transaction so `< 16` quota and `#110` projections update
        // immediately, while never touching `dispatching`/`uncertain`/terminal rows.
        tx.execute(
            "UPDATE queued_supplements
             SET state = 'epoch_invalidated', error_code = NULL, updated_at = ?1
             WHERE account_id = ?2 AND delegation_id = ?3
               AND state = 'queued' AND controller_epoch < ?4",
            params![now, account_id, delegation_id, epoch],
        )?;
        let payload = serde_json::json!({"kind":"controller_changed","controller_kind":new_controller.kind.as_str(),"controller_id":new_controller.id,"controller_epoch":epoch,"previous_epoch":current.controller_epoch}).to_string();
        let event = append_delegation_event_fifo_tx(
            &tx,
            delegation_id,
            None,
            None,
            "controller_changed",
            &payload,
            now,
        )?;
        tx.commit()?;
        Ok(TakeoverDelegationOutcome {
            delegation_id: delegation_id.to_owned(),
            controller_kind: new_controller.kind,
            controller_id: new_controller.id.to_owned(),
            controller_epoch: epoch,
            previous_controller_kind: current.controller_kind,
            previous_controller_id: current.controller_id,
            previous_epoch: current.controller_epoch,
            changed: true,
            event_seq: event.seq,
            updated_at: now,
        })
    }

    pub(crate) fn check_session_controller_access(
        &self,
        session_id: &str,
        account_id: i64,
        expectation: Option<ControllerExpectation<'_>>,
        now: i64,
    ) -> Result<Option<DelegationRecord>, DelegationDbError> {
        let conn = self.conn.lock().expect("database mutex poisoned");
        ensure_session_controller_tx(&conn, session_id, account_id, expectation, now)
    }

    pub(crate) fn check_nested_wss_parent_delegation(
        &self,
        child_session_id: &str,
        account_id: i64,
        parent_environment_id: &str,
    ) -> Result<Option<DelegationRecord>, DelegationDbError> {
        let conn = self.conn.lock().expect("database mutex poisoned");
        let id: Option<String> = conn
            .query_row(
                "SELECT id FROM delegations WHERE child_session_id = ?1",
                params![child_session_id],
                |row| row.get(0),
            )
            .optional()?;
        id.map(|id| {
            ensure_nested_wss_parent_delegation_tx(
                &conn,
                &id,
                account_id,
                child_session_id,
                parent_environment_id,
            )
        })
        .transpose()
    }
    /// Resolve the owner account and environment record for a paired environment.
    pub fn find_environment_owner(
        &self,
        environment_id: &str,
    ) -> Result<Option<(i64, String, DirectoryRecord)>, StoreError> {
        let conn = self.conn.lock().expect("database mutex poisoned");
        let row = conn
            .query_row(
                "SELECT a.id, a.username, e.id, e.name, COALESCE(i.device_name, e.name),
                        COALESCE(i.system_account, ''), i.status
                 FROM pairing_invitations p
                 JOIN accounts a ON a.id = p.created_by_account_id
                 JOIN environments e ON e.id = p.environment_id
                 LEFT JOIN environment_identities i ON i.environment_id = e.id
                 WHERE p.environment_id = ?1 AND p.status = 'consumed'
                 ORDER BY p.consumed_at DESC LIMIT 1",
                params![environment_id],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, String>(1)?,
                        DirectoryRecord {
                            id: row.get(2)?,
                            name: row.get(3)?,
                            device_name: row.get(4)?,
                            system_account: row.get(5)?,
                            identity_status: row.get(6)?,
                        },
                    ))
                },
            )
            .optional()?;
        Ok(row)
    }

    pub fn account_has_capability(
        &self,
        account_id: i64,
        capability: Capability,
    ) -> Result<bool, StoreError> {
        let conn = self.conn.lock().expect("database mutex poisoned");
        let raw: Option<String> = conn
            .query_row(
                "SELECT capabilities FROM accounts WHERE id = ?1",
                params![account_id],
                |row| row.get(0),
            )
            .optional()?;
        let Some(raw) = raw else {
            return Ok(false);
        };
        Ok(Self::parse_capabilities(&raw)?.contains(&capability))
    }

    pub fn find_delegation_by_idempotency(
        &self,
        account_id: i64,
        caller_kind: DelegationPrincipalKind,
        caller_id: &str,
        parent_session_id: &str,
        request_key: &str,
    ) -> Result<Option<DelegationRecord>, StoreError> {
        let conn = self.conn.lock().expect("database mutex poisoned");
        let sql = format!(
            "{DELEGATION_SELECT}
             WHERE account_id = ?1 AND caller_kind = ?2 AND caller_id = ?3
               AND parent_session_id = ?4 AND request_key = ?5"
        );
        let row = conn
            .query_row(
                &sql,
                params![
                    account_id,
                    caller_kind.as_str(),
                    caller_id,
                    parent_session_id,
                    request_key
                ],
                read_delegation_row,
            )
            .optional()?;
        Ok(row)
    }

    pub fn find_delegation_for_account(
        &self,
        delegation_id: &str,
        account_id: i64,
    ) -> Result<Option<DelegationRecord>, StoreError> {
        let conn = self.conn.lock().expect("database mutex poisoned");
        let sql = format!("{DELEGATION_SELECT} WHERE id = ?1 AND account_id = ?2");
        let row = conn
            .query_row(
                &sql,
                params![delegation_id, account_id],
                read_delegation_row,
            )
            .optional()?;
        Ok(row)
    }

    /// Lookup a delegation strictly bound to `(account_id, parent_session_id,
    /// parent_environment_id)` for parent Daemon WSS `GetDelegation` calls.
    /// Joins `chat_sessions` so HTTP-originated rows (`parent_environment_id IS NULL`)
    /// remain bound to their parent session's environment, while non-NULL
    /// `parent_environment_id` must match the active WSS `environment_id` verbatim.
    pub fn find_delegation_for_parent_session(
        &self,
        delegation_id: &str,
        account_id: i64,
        parent_session_id: &str,
        parent_environment_id: &str,
    ) -> Result<Option<DelegationRecord>, StoreError> {
        let conn = self.conn.lock().expect("database mutex poisoned");
        let sql = format!(
            "{DELEGATION_SELECT}
             WHERE id = ?1
               AND account_id = ?2
               AND parent_session_id = ?3
               AND (parent_environment_id IS NULL OR parent_environment_id = ?4)
               AND EXISTS (
                   SELECT 1 FROM chat_sessions cs
                   WHERE cs.id = delegations.parent_session_id
                     AND cs.account_id = ?2
                     AND cs.environment_id = ?4
               )"
        );
        let row = conn
            .query_row(
                &sql,
                params![
                    delegation_id,
                    account_id,
                    parent_session_id,
                    parent_environment_id
                ],
                read_delegation_row,
            )
            .optional()?;
        Ok(row)
    }

    pub(crate) fn lookup_browser_delegation(
        &self,
        account_id: i64,
        login_id: i64,
        csrf_token: &str,
        caller_id: &str,
        parent_session_id: &str,
        request_key: &str,
    ) -> Result<(String, DelegationState), DelegationDbError> {
        let mut conn = self.conn.lock().expect("database mutex poisoned");
        let tx = conn.transaction()?;
        // The login may have expired or been replaced while reading the request body.
        let active: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM login_sessions
                WHERE id = ?1 AND account_id = ?2 AND csrf_token = ?3 AND expires_at > ?4)",
            params![
                login_id,
                account_id,
                csrf_token,
                crate::auth::now_unix_secs()
            ],
            |row| row.get(0),
        )?;
        if !active {
            return Err(DelegationDbError::Unauthenticated);
        }
        check_owner_has_capability_tx(&tx, account_id, Capability::Delegation)?;
        let (id, state): (String, String) = tx.query_row(
            "SELECT d.id, d.state FROM delegations d
             JOIN chat_sessions p ON p.id = d.parent_session_id AND p.account_id = d.account_id
             WHERE d.account_id = ?1 AND d.caller_kind = 'http_browser'
               AND d.caller_id = ?2 AND d.parent_session_id = ?3 AND d.request_key = ?4
               AND d.parent_delegation_id IS NULL AND d.depth = 1
               AND NOT EXISTS (SELECT 1 FROM delegations outer_d WHERE outer_d.child_session_id = p.id)",
            params![account_id, caller_id, parent_session_id, request_key],
            |row| Ok((row.get(0)?, row.get(1)?)),
        ).optional()?.ok_or(DelegationDbError::NotFound)?;
        tx.commit()?;
        Ok((
            id,
            DelegationState::from_db_str(&state).ok_or(StoreError::InvalidSchema)?,
        ))
    }

    /// Dedicated atomic, read-only authorization + lookup for parent Daemon WSS
    /// `resolve_delegation` (S5 #210).
    /// Runs inside a single database mutex acquisition and SQLite read transaction,
    /// linearly combining:
    /// 1. Environment owner/account derivation + active `environment_identities` check
    /// 2. Owner `Capability::Delegation` check
    /// 3. `parent_session_id` ownership & environment binding check
    /// 4. Delegation lookup hitting `idx_delegations_idempotency(account_id,
    ///    caller_kind, caller_id, parent_session_id, request_key)` with non-NULL
    ///    `parent_environment_id = ?4`, `chat_sessions EXISTS`, and constant-time
    ///    fingerprint comparison.
    ///
    /// Never writes any table and introduces no parent-session credential.
    pub fn authorize_and_find_delegation_for_resolve(
        &self,
        parent_environment_id: &str,
        parent_session_id: &str,
        request_key: &str,
        fingerprint: &str,
    ) -> Result<DelegationResolveLookup, StoreError> {
        let mut conn = self.conn.lock().expect("database mutex poisoned");
        let tx = conn.transaction()?;

        let owner_row: Option<(i64, String, Option<String>)> = tx
            .query_row(
                "SELECT a.id, a.capabilities, i.status
                 FROM pairing_invitations p
                 JOIN accounts a ON a.id = p.created_by_account_id
                 JOIN environments e ON e.id = p.environment_id
                 LEFT JOIN environment_identities i ON i.environment_id = e.id
                 WHERE p.environment_id = ?1 AND p.status = 'consumed'
                 ORDER BY p.consumed_at DESC LIMIT 1",
                params![parent_environment_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        let Some((account_id, capabilities_raw, identity_status)) = owner_row else {
            tx.commit()?;
            return Ok(DelegationResolveLookup::NoRow);
        };
        if identity_status.as_deref() != Some("active") {
            tx.commit()?;
            return Ok(DelegationResolveLookup::EnvironmentRevoked);
        }
        if !Self::parse_capabilities(&capabilities_raw)?.contains(&Capability::Delegation) {
            tx.commit()?;
            return Ok(DelegationResolveLookup::Forbidden);
        }

        let session_env: Option<String> = tx
            .query_row(
                "SELECT environment_id FROM chat_sessions
                 WHERE id = ?1 AND account_id = ?2",
                params![parent_session_id, account_id],
                |row| row.get(0),
            )
            .optional()?;
        if session_env.as_deref() != Some(parent_environment_id) {
            tx.commit()?;
            return Ok(DelegationResolveLookup::NoRow);
        }

        let sql = format!(
            "{DELEGATION_SELECT}
             WHERE account_id = ?1
               AND caller_kind = 'parent_session'
               AND caller_id = ?2
               AND parent_session_id = ?2
               AND request_key = ?3
               AND parent_environment_id IS NOT NULL
               AND parent_environment_id = ?4
               AND EXISTS (
                   SELECT 1 FROM chat_sessions cs
                   WHERE cs.id = delegations.parent_session_id
                     AND cs.account_id = ?1
                     AND cs.environment_id = ?4
               )"
        );
        let row = tx
            .query_row(
                &sql,
                params![
                    account_id,
                    parent_session_id,
                    request_key,
                    parent_environment_id
                ],
                read_delegation_row,
            )
            .optional()?;
        let outcome = match row {
            None => DelegationResolveLookup::NoRow,
            Some(record) => {
                if constant_time_eq_bytes(record.fingerprint.as_bytes(), fingerprint.as_bytes()) {
                    DelegationResolveLookup::Match(Box::new(record))
                } else {
                    DelegationResolveLookup::Conflict
                }
            }
        };
        tx.commit()?;
        Ok(outcome)
    }

    pub fn find_delegation_by_child_session(
        &self,
        child_session_id: &str,
    ) -> Result<Option<DelegationRecord>, StoreError> {
        let conn = self.conn.lock().expect("database mutex poisoned");
        Self::child_delegation_tx(&conn, child_session_id)
    }

    pub(crate) fn child_delegation_tx(
        conn: &Connection,
        child_session_id: &str,
    ) -> Result<Option<DelegationRecord>, StoreError> {
        let sql = format!("{DELEGATION_SELECT} WHERE child_session_id = ?1");
        let row = conn
            .query_row(&sql, params![child_session_id], read_delegation_row)
            .optional()?;
        Ok(row)
    }

    /// Re-verify live Bearer scopes (e.g. `Files` on idempotency hit) inside a
    /// read transaction against current `external_tokens` + `accounts.capabilities`.
    pub fn authorize_delegation_bearer(
        &self,
        account_id: i64,
        authorization: Option<BearerControlAuth<'_>>,
        now: i64,
    ) -> Result<(), DelegationDbError> {
        let conn = self.conn.lock().expect("database mutex poisoned");
        Self::authorize_bearer_control_tx(&conn, account_id, authorization, now)?;
        Ok(())
    }

    /// Create a delegation atomically inside an IMMEDIATE transaction, checking
    /// auth/scope, parent session + environment ownership, concurrent idempotency
    /// (with Bearer `Files` recheck before fingerprint comparison), nesting depth,
    /// parent active/total quotas, and target identity.
    fn create_delegation_tx(
        tx: &rusqlite::Transaction<'_>,
        new: NewDelegation<'_>,
        bearer_token_id: Option<&str>,
        now: i64,
    ) -> Result<StartDelegationResult, DelegationDbError> {
        validate_new_delegation_code_level(&new)?;

        // Check owner has `delegation` capability and live Bearer token/scope.
        check_owner_has_capability_tx(tx, new.account_id, Capability::Delegation)?;
        let incoming_nonempty_refs = new.references_json != "[]";
        if let Some(token_id) = bearer_token_id {
            let mut required = vec![Capability::Delegation, Capability::WriteSessions];
            if incoming_nonempty_refs {
                required.push(Capability::Files);
            }
            Self::authorize_bearer_control_tx(
                tx,
                new.account_id,
                Some(BearerControlAuth {
                    token_id,
                    capabilities: required,
                }),
                now,
            )?;
        }

        // 1. Concurrent idempotency recheck inside the IMMEDIATE tx.
        let idem_sql = format!(
            "{DELEGATION_SELECT}
             WHERE account_id = ?1 AND caller_kind = ?2 AND caller_id = ?3
               AND parent_session_id = ?4 AND request_key = ?5"
        );
        if let Some(existing) = tx
            .query_row(
                &idem_sql,
                params![
                    new.account_id,
                    new.caller_kind.as_str(),
                    new.caller_id,
                    new.parent_session_id,
                    new.request_key
                ],
                read_delegation_row,
            )
            .optional()?
        {
            if new.caller_kind == DelegationPrincipalKind::ParentSession
                && existing.parent_environment_id.as_deref() != new.parent_environment_id
            {
                return Err(DelegationDbError::BindingMismatch);
            }
            if let Some(token_id) = bearer_token_id
                && (incoming_nonempty_refs || existing.references_json != "[]")
            {
                Self::authorize_bearer_control_tx(
                    tx,
                    new.account_id,
                    Some(BearerControlAuth {
                        token_id,
                        capabilities: vec![
                            Capability::Delegation,
                            Capability::WriteSessions,
                            Capability::Files,
                        ],
                    }),
                    now,
                )?;
            }
            if existing.fingerprint != new.fingerprint {
                return Err(DelegationDbError::IdempotencyConflict);
            }
            return Ok(StartDelegationResult::IdempotencyHit(existing));
        }

        // 2. Parent session ownership and persistent environment binding.
        let parent_env_id: Option<String> = tx
            .query_row(
                "SELECT environment_id FROM chat_sessions WHERE id = ?1 AND account_id = ?2",
                params![new.parent_session_id, new.account_id],
                |row| row.get(0),
            )
            .optional()?;
        let Some(parent_env_id) = parent_env_id else {
            return Err(DelegationDbError::NotFound);
        };
        let parent_env_owned: Option<String> = tx
            .query_row(
                "SELECT i.status
                 FROM environment_identities i
                 WHERE i.environment_id = ?1
                   AND EXISTS (
                       SELECT 1 FROM pairing_invitations p
                       WHERE p.environment_id = i.environment_id
                         AND p.created_by_account_id = ?2
                         AND p.status = 'consumed'
                   )",
                params![parent_env_id, new.account_id],
                |row| row.get(0),
            )
            .optional()?;
        match parent_env_owned.as_deref() {
            Some("active") => {}
            Some("revoked") => return Err(DelegationDbError::EnvironmentRevoked),
            _ => return Err(DelegationDbError::BindingMismatch),
        }
        if new.caller_kind == DelegationPrincipalKind::ParentSession {
            if new.parent_environment_id != Some(parent_env_id.as_str()) {
                return Err(DelegationDbError::BindingMismatch);
            }
        } else if new.parent_environment_id.is_some() {
            return Err(DelegationDbError::InvalidRequest);
        }

        // 3. Nesting derivation (depth 1..=3).
        let parent_delegation: Option<(String, i64, String, i64)> = tx
            .query_row(
                "SELECT id, account_id, root_delegation_id, depth
                 FROM delegations WHERE child_session_id = ?1",
                params![new.parent_session_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()?;
        let (parent_delegation_id, root_delegation_id, depth) = match parent_delegation {
            Some((pid, p_acc, root_id, p_depth)) => {
                if p_acc != new.account_id {
                    return Err(DelegationDbError::BindingMismatch);
                }
                let next_depth = p_depth + 1;
                if next_depth > MAX_DELEGATION_DEPTH {
                    return Err(DelegationDbError::DepthLimitExceeded);
                }
                (Some(pid), root_id, next_depth)
            }
            None => (None, new.id.to_owned(), 1),
        };

        // 4. Parent active concurrency (<= 4) and cumulative (<= 16) quotas.
        let active_count: i64 = tx.query_row(
            "SELECT COUNT(*) FROM delegations
             WHERE account_id = ?1 AND parent_session_id = ?2
               AND state IN ('submitting', 'running', 'waiting', 'uncertain')",
            params![new.account_id, new.parent_session_id],
            |row| row.get(0),
        )?;
        if active_count >= MAX_ACTIVE_CHILDREN_PER_PARENT as i64 {
            return Err(DelegationDbError::QuotaLimitExceeded);
        }
        let total_count: i64 = tx.query_row(
            "SELECT COUNT(*) FROM delegations
             WHERE account_id = ?1 AND parent_session_id = ?2",
            params![new.account_id, new.parent_session_id],
            |row| row.get(0),
        )?;
        if total_count >= MAX_TOTAL_DELEGATIONS_PER_PARENT as i64 {
            return Err(DelegationDbError::QuotaLimitExceeded);
        }

        // 5. Target environment ownership, active status and system_account match.
        let target_env: Option<(String, String)> = tx
            .query_row(
                "SELECT i.status, i.system_account
                 FROM environment_identities i
                 WHERE i.environment_id = ?1
                   AND EXISTS (
                       SELECT 1 FROM pairing_invitations p
                       WHERE p.environment_id = i.environment_id
                         AND p.created_by_account_id = ?2
                         AND p.status = 'consumed'
                   )",
                params![new.target_environment_id, new.account_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let Some((target_status, target_sys_account)) = target_env else {
            return Err(DelegationDbError::NotFound);
        };
        if target_status != "active" {
            return Err(DelegationDbError::EnvironmentRevoked);
        }
        if target_sys_account != new.target_system_account {
            return Err(DelegationDbError::ExecutionAccountMismatch);
        }

        let target_gen = i64::try_from(new.target_connection_generation)
            .map_err(|_| DelegationDbError::InvalidRequest)?;

        tx.execute(
            "INSERT INTO delegations (
                id, account_id, parent_session_id, parent_delegation_id, root_delegation_id,
                depth, caller_kind, caller_id, parent_environment_id, request_key, fingerprint,
                target_environment_id, target_instance_id, target_system_account, target_directory,
                target_canonical_directory, target_provider_id, target_model_id, target_variant,
                task_text, references_json, child_request_id, reserved_child_session_id,
                child_session_id, child_confirmed_at, target_connection_generation, state,
                uncertain_reason, needs_verification, error_code, result_delivery_state,
                result_event_id, result_summary_json, result_delivered_at, last_event_seq,
                last_daemon_seq, controller_kind, controller_id, controller_epoch,
                created_at, updated_at, terminal_at
             ) VALUES (
                ?1, ?2, ?3, ?4, ?5,
                ?6, ?7, ?8, ?9, ?10, ?11,
                ?12, ?13, ?14, ?15,
                ?16, ?17, ?18, ?19,
                ?20, ?21, ?22, ?23,
                NULL, NULL, ?24, 'submitting',
                NULL, 0, NULL, 'none',
                NULL, NULL, NULL, 0,
                0, 'parent_session', ?3, 1,
                ?25, ?25, NULL
             )",
            params![
                new.id,
                new.account_id,
                new.parent_session_id,
                parent_delegation_id,
                root_delegation_id,
                depth,
                new.caller_kind.as_str(),
                new.caller_id,
                new.parent_environment_id,
                new.request_key,
                new.fingerprint,
                new.target_environment_id,
                new.target_instance_id,
                new.target_system_account,
                new.target_directory,
                new.target_canonical_directory,
                new.target_provider_id,
                new.target_model_id,
                new.target_variant,
                new.task_text,
                new.references_json,
                new.child_request_id,
                new.reserved_child_session_id,
                target_gen,
                now,
            ],
        )?;
        let created = read_delegation_tx(tx, new.id)?.ok_or_else(|| {
            DelegationDbError::Internal("missing newly inserted delegation".into())
        })?;
        Ok(StartDelegationResult::Created(created))
    }

    pub fn create_delegation(
        &self,
        new: NewDelegation<'_>,
        bearer_token_id: Option<&str>,
        now: i64,
    ) -> Result<StartDelegationResult, DelegationDbError> {
        validate_new_delegation_code_level(&new)?;
        let mut conn = self.conn.lock().expect("database mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let result = Self::create_delegation_tx(&tx, new, bearer_token_id, now)?;
        tx.commit()?;
        Ok(result)
    }

    pub fn confirm_delegation_child_session(
        &self,
        delegation_id: &str,
        child_request_id: &str,
        reserved_child_session_id: &str,
        target_generation: u64,
        now: i64,
    ) -> Result<DelegationRecord, DelegationDbError> {
        let mut conn = self.conn.lock().expect("database mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let Some(delegation) = read_delegation_tx(&tx, delegation_id)? else {
            return Err(DelegationDbError::NotFound);
        };
        if delegation.child_request_id != child_request_id
            || delegation.reserved_child_session_id != reserved_child_session_id
        {
            return Err(DelegationDbError::RequestKeyConflict);
        }
        if delegation.target_connection_generation != target_generation {
            return Err(DelegationDbError::GenerationMismatch);
        }
        if delegation.child_session_id.as_deref() == Some(reserved_child_session_id)
            && delegation.state == DelegationState::Running
        {
            tx.commit()?;
            return Ok(delegation);
        }
        if delegation.state != DelegationState::Submitting {
            return Err(DelegationDbError::InvalidStateTransition);
        }
        Self::materialize_child_session_tx(&tx, &delegation, now)?;
        tx.execute(
            "UPDATE delegations
             SET child_session_id = reserved_child_session_id,
                 child_confirmed_at = ?1,
                 state = 'running',
                 uncertain_reason = NULL,
                 needs_verification = 0,
                 updated_at = ?1
             WHERE id = ?2 AND child_session_id IS NULL",
            params![now, delegation_id],
        )?;
        let updated = read_delegation_tx(&tx, delegation_id)?.ok_or_else(|| {
            DelegationDbError::Internal("delegation missing after confirm".into())
        })?;
        tx.commit()?;
        Ok(updated)
    }

    fn materialize_child_session_tx(
        tx: &rusqlite::Transaction<'_>,
        delegation: &DelegationRecord,
        now: i64,
    ) -> Result<(), DelegationDbError> {
        let parent_account: Option<i64> = tx
            .query_row(
                "SELECT account_id FROM chat_sessions WHERE id = ?1",
                params![delegation.parent_session_id],
                |row| row.get(0),
            )
            .optional()?;
        if parent_account != Some(delegation.account_id) {
            return Err(DelegationDbError::BindingMismatch);
        }
        let target_identity: Option<(String, String)> = tx
            .query_row(
                "SELECT status, system_account FROM environment_identities WHERE environment_id = ?1",
                params![delegation.target_environment_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let Some((ei_status, ei_sys)) = target_identity else {
            return Err(DelegationDbError::BindingMismatch);
        };
        if ei_status != "active" {
            return Err(DelegationDbError::EnvironmentRevoked);
        }
        if ei_sys != delegation.target_system_account {
            return Err(DelegationDbError::ExecutionAccountMismatch);
        }
        tx.execute(
            "INSERT INTO chat_sessions
                (id, account_id, environment_id, instance_id, directory,
                 canonical_directory, provider_id, model_id, variant,
                 created_at, updated_at, bot_id, bot_snapshot)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?10, NULL, NULL)",
            params![
                delegation.reserved_child_session_id,
                delegation.account_id,
                delegation.target_environment_id,
                delegation.target_instance_id,
                delegation.target_directory,
                delegation.target_canonical_directory,
                delegation.target_provider_id,
                delegation.target_model_id,
                delegation.target_variant,
                now,
            ],
        )?;
        Ok(())
    }

    /// NB-01 §5.2 B #5 4-table JOIN consistency check for child session continuation/control.
    pub fn verify_delegation_child_consistency(
        &self,
        delegation_id: &str,
        caller_account_id: i64,
    ) -> Result<DelegationRecord, DelegationDbError> {
        let mut conn = self.conn.lock().expect("database mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let delegation = verify_child_consistency_tx(&tx, delegation_id, caller_account_id)?;
        tx.commit()?;
        Ok(delegation)
    }

    /// Record a rejected `delegation_submit_ack(ok=false)` without creating `chat_sessions`.
    pub fn fail_delegation_submit(
        &self,
        delegation_id: &str,
        child_request_id: &str,
        target_generation: u64,
        error_code: &str,
        now: i64,
    ) -> Result<DelegationRecord, DelegationDbError> {
        if !is_valid_delegation_error_code(error_code) {
            return Err(DelegationDbError::InvalidRequest);
        }
        let mut conn = self.conn.lock().expect("database mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let Some(delegation) = read_delegation_tx(&tx, delegation_id)? else {
            return Err(DelegationDbError::NotFound);
        };
        if delegation.child_request_id != child_request_id {
            return Err(DelegationDbError::RequestKeyConflict);
        }
        if delegation.target_connection_generation != target_generation {
            return Err(DelegationDbError::GenerationMismatch);
        }
        if delegation.state.is_terminal() {
            tx.commit()?;
            return Ok(delegation);
        }
        if delegation.state != DelegationState::Submitting {
            return Err(DelegationDbError::InvalidStateTransition);
        }
        let result_event_id = format!("{delegation_id}:result");
        tx.execute(
            "UPDATE delegations
             SET state = 'failed',
                 error_code = ?1,
                 terminal_at = ?2,
                 result_delivery_state = 'pending',
                 result_event_id = ?3,
                 uncertain_reason = NULL,
                 needs_verification = 0,
                 updated_at = ?2
             WHERE id = ?4 AND state = 'submitting'",
            params![error_code, now, result_event_id, delegation_id],
        )?;
        let updated = read_delegation_tx(&tx, delegation_id)?
            .ok_or_else(|| DelegationDbError::Internal("delegation missing after fail".into()))?;
        tx.commit()?;
        Ok(updated)
    }

    /// Transition a non-terminal delegation into lifecycle `state = 'uncertain'`.
    /// Never regresses an already-terminal delegation.
    pub fn mark_delegation_lifecycle_uncertain(
        &self,
        delegation_id: &str,
        reason: &str,
        now: i64,
    ) -> Result<Option<DelegationRecord>, DelegationDbError> {
        if !matches!(
            reason,
            "submit_timeout"
                | "sync_wait_timeout"
                | "target_disconnected"
                | "server_restarted"
                | "daemon_restarted"
                | "buffer_truncated"
                | "history_incomplete"
                | "session_mapping_missing"
                | "session_binding_changed"
                | "snapshot_unavailable"
        ) {
            return Err(DelegationDbError::InvalidRequest);
        }
        let mut conn = self.conn.lock().expect("database mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let Some(delegation) = read_delegation_tx(&tx, delegation_id)? else {
            return Ok(None);
        };
        if delegation.state.is_terminal() {
            tx.commit()?;
            return Ok(Some(delegation));
        }
        if delegation.state == DelegationState::Uncertain {
            // Idempotent: preserve a more specific existing uncertain reason
            // and never append a second verification_required event.
            tx.commit()?;
            return Ok(Some(delegation));
        }
        tx.execute(
            "UPDATE delegations
             SET state = 'uncertain',
                 uncertain_reason = ?1,
                 needs_verification = 1,
                 updated_at = ?2
             WHERE id = ?3",
            params![reason, now, delegation_id],
        )?;
        let payload = serde_json::json!({
            "kind": "verification_required",
            "dimension": "lifecycle",
            "reason": reason,
        })
        .to_string();
        append_delegation_event_fifo_tx(
            &tx,
            delegation_id,
            None,
            None,
            "verification_required",
            &payload,
            now,
        )?;
        let updated = read_delegation_tx(&tx, delegation_id)?;
        tx.commit()?;
        Ok(updated)
    }

    /// Mark an in-flight delivery as `'delivering'` before projecting to parent `chat_events`.
    pub fn begin_delegation_result_delivery(
        &self,
        delegation_id: &str,
        now: i64,
    ) -> Result<bool, DelegationDbError> {
        let mut conn = self.conn.lock().expect("database mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let changed = tx.execute(
            "UPDATE delegations
             SET result_delivery_state = 'delivering', updated_at = ?1
             WHERE id = ?2
               AND state IN ('succeeded', 'failed', 'cancelled', 'incomplete')
               AND result_delivery_state IN ('pending', 'uncertain')",
            params![now, delegation_id],
        )?;
        tx.commit()?;
        Ok(changed == 1)
    }

    /// Mark a terminal delegation's parent projection as `result_delivery_state = 'uncertain'`
    /// while preserving the authoritative terminal `state` untouched.
    pub fn mark_delegation_delivery_uncertain(
        &self,
        delegation_id: &str,
        now: i64,
    ) -> Result<Option<DelegationRecord>, DelegationDbError> {
        let mut conn = self.conn.lock().expect("database mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let Some(delegation) = read_delegation_tx(&tx, delegation_id)? else {
            return Ok(None);
        };
        if !delegation.state.is_terminal()
            || matches!(
                delegation.result_delivery_state,
                DelegationResultDeliveryState::Delivered
                    | DelegationResultDeliveryState::Uncertain
                    | DelegationResultDeliveryState::Failed
            )
        {
            // Idempotent for already uncertain deliveries (no overwrite and no
            // duplicate verification event); failed deliveries stay untouched.
            tx.commit()?;
            return Ok(Some(delegation));
        }
        tx.execute(
            "UPDATE delegations
             SET result_delivery_state = 'uncertain',
                 uncertain_reason = 'result_delivery_unconfirmed',
                 needs_verification = 1,
                 updated_at = ?1
             WHERE id = ?2",
            params![now, delegation_id],
        )?;
        let payload = serde_json::json!({
            "kind": "verification_required",
            "dimension": "result_delivery",
            "reason": "result_delivery_unconfirmed",
        })
        .to_string();
        append_delegation_event_fifo_tx(
            &tx,
            delegation_id,
            None,
            None,
            "verification_required",
            &payload,
            now,
        )?;
        let updated = read_delegation_tx(&tx, delegation_id)?;
        tx.commit()?;
        Ok(updated)
    }

    fn project_initial_interaction(
        tx: &Connection,
        delegation: &DelegationRecord,
        interaction: &clowder_protocol::ChatEventData,
        now: i64,
    ) -> Result<ChatEventRecord, DelegationDbError> {
        use clowder_protocol::ChatEventData;
        verify_child_consistency_tx(tx, &delegation.id, delegation.account_id)?;
        let (kind, item) = match interaction {
            ChatEventData::Permission {
                permission_id,
                working_directory,
                ..
            } if working_directory == &delegation.target_canonical_directory => {
                ("permission", permission_id)
            }
            ChatEventData::Question { form_id, .. } => ("question", form_id),
            _ => return Err(DelegationDbError::InvalidRequest),
        };
        let session = &delegation.reserved_child_session_id;
        let request = &delegation.child_request_id;
        // The chat projection uses the real request key. Never attach to an
        // ordinary continuation, even on a request-id collision.
        tx.execute(
            "INSERT INTO chat_requests
                (request_id,session_id,account_id,environment_id,instance_id,directory,canonical_directory,
                 provider_id,model_id,variant,text,references_json,state,attempt_id,created_at,updated_at)
             SELECT child_request_id,child_session_id,account_id,target_environment_id,target_instance_id,
                    target_directory,target_canonical_directory,target_provider_id,target_model_id,target_variant,
                    task_text,'[]','accepted',id,created_at,?2
             FROM delegations WHERE id = ?1 AND NOT EXISTS
                (SELECT 1 FROM chat_requests WHERE session_id = ?3)",
            params![delegation.id, now, session])?;
        let payload =
            serde_json::to_string(interaction).map_err(|_| DelegationDbError::InvalidRequest)?;
        let inserted = tx.execute(
            "INSERT INTO chat_interactions
                (session_id, interaction_id, request_id, environment_id, connection_generation,
                 kind,item_id,state,spec_json,created_at,updated_at)
             SELECT session_id, ?1, request_id, environment_id, ?2, ?3, ?4, 'pending', ?5, ?6, ?6
             FROM chat_requests WHERE session_id = ?7 AND request_id = ?8 AND attempt_id = ?9
                AND state = 'accepted' AND NOT EXISTS
                   (SELECT 1 FROM chat_events WHERE session_id = ?7 AND request_id = ?8 AND kind = 'terminal')",
            params![format!("{kind}:{item}"),i64::try_from(delegation.target_connection_generation).map_err(|_| DelegationDbError::InvalidStateTransition)?,kind,item,payload,
                now,session,request,delegation.id])?;
        if inserted != 1 {
            return Err(DelegationDbError::BindingMismatch);
        }
        Ok(Self::append_event_with_identity_tx(
            tx, session, request, None, None, kind, &payload, now,
        )?)
    }

    /// Persist a validated Daemon `delegation_event` with 512-row FIFO retention,
    /// a strict 512-row exact-duplicate window, strict `last_daemon_seq + 1`
    /// continuity, terminal monotonicity and a lifecycle `uncertain` guard.
    pub fn append_daemon_delegation_event(
        &self,
        frame: &DelegationEventFrame,
        now: i64,
    ) -> Result<AppendDelegationEventResult, DelegationDbError> {
        let (result, _) = self.append_daemon_delegation_event_with_chat_events(frame, now)?;
        Ok(result)
    }

    pub(crate) fn append_daemon_delegation_event_with_chat_events(
        &self,
        frame: &DelegationEventFrame,
        now: i64,
    ) -> Result<(AppendDelegationEventResult, Vec<(i64, ChatEventRecord)>), DelegationDbError> {
        let mut conn = self.conn.lock().expect("database mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (result, chat_events) = Self::append_daemon_delegation_event_tx(&tx, frame, now)?;
        tx.commit()?;
        Ok((result, chat_events))
    }

    fn append_daemon_delegation_event_tx(
        tx: &rusqlite::Transaction<'_>,
        frame: &DelegationEventFrame,
        now: i64,
    ) -> Result<(AppendDelegationEventResult, Vec<(i64, ChatEventRecord)>), DelegationDbError> {
        if !is_valid_delegation_event_identity(
            &frame.child_request_id,
            &frame.event_id,
            frame.daemon_seq,
        ) {
            return Err(DelegationDbError::InvalidRequest);
        }
        validate_delegation_event_data(&frame.event)
            .map_err(|_| DelegationDbError::InvalidRequest)?;
        // Keep prompts out of delegation history and parent views. Compare
        // canonical digests in the bounded duplicate window.
        let payload_json = if matches!(&frame.event, DelegationEventData::Interaction { .. }) {
            use sha2::{Digest, Sha256};
            let bytes =
                serde_json::to_vec(&frame.event).map_err(|_| DelegationDbError::InvalidRequest)?;
            serde_json::json!({"kind":"status","state":"waiting","digest":format!("{:x}",Sha256::digest(bytes))}).to_string()
        } else {
            serde_json::to_string(&frame.event).map_err(|_| DelegationDbError::InvalidRequest)?
        };
        let kind = match &frame.event {
            DelegationEventData::Status { state } => match state {
                clowder_protocol::DelegationDaemonStatus::Running => "status",
                clowder_protocol::DelegationDaemonStatus::Waiting => "waiting",
            },
            DelegationEventData::Interaction { .. } => "waiting",
            DelegationEventData::Progress { .. } => "progress",
            DelegationEventData::ResultSummary { .. } => "result_summary",
            DelegationEventData::Terminal { .. } => "terminal",
        };
        let daemon_seq =
            i64::try_from(frame.daemon_seq).map_err(|_| DelegationDbError::InvalidRequest)?;

        let Some(delegation) = read_delegation_tx(tx, &frame.delegation_id)? else {
            return Err(DelegationDbError::NotFound);
        };
        if delegation.target_environment_id != frame.environment_id {
            return Err(DelegationDbError::BindingMismatch);
        }
        if delegation.child_request_id != frame.child_request_id
            || delegation.reserved_child_session_id != frame.child_session_id
        {
            return Err(DelegationDbError::RequestKeyConflict);
        }
        if delegation.target_connection_generation != frame.connection_generation {
            return Err(DelegationDbError::GenerationMismatch);
        }

        // Exact duplicate check within the current 512-row retention window.
        // Exact duplicates return the same precise ACK even when the lifecycle
        // is already terminal or uncertain.
        let existing_by_seq: Option<(Option<String>, String, String)> = tx
            .query_row(
                "SELECT event_id, kind, payload_json FROM delegation_events
                 WHERE delegation_id = ?1 AND daemon_seq = ?2",
                params![frame.delegation_id, daemon_seq],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        if let Some((existing_eid, existing_kind, existing_payload)) = existing_by_seq {
            if existing_eid.as_deref() == Some(frame.event_id.as_str())
                && existing_kind == kind
                && existing_payload == payload_json
            {
                return Ok((
                    AppendDelegationEventResult::Duplicate { delegation },
                    Vec::new(),
                ));
            }
            return Err(DelegationDbError::EventConflict);
        }
        let existing_by_id: Option<(Option<i64>, String, String)> = tx
            .query_row(
                "SELECT daemon_seq, kind, payload_json FROM delegation_events
                 WHERE delegation_id = ?1 AND event_id = ?2",
                params![frame.delegation_id, frame.event_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        if existing_by_id.is_some() {
            return Err(DelegationDbError::EventConflict);
        }

        // Evicted/over-window duplicates, regressions and cursor gaps never
        // write and never advance the high-water mark.
        if daemon_seq <= delegation.last_daemon_seq
            || daemon_seq != delegation.last_daemon_seq.saturating_add(1)
        {
            return Ok((
                AppendDelegationEventResult::IgnoredStaleOrTerminal { delegation },
                Vec::new(),
            ));
        }

        // Terminal rows only accept exact in-window duplicates (handled above).
        if delegation.state.is_terminal() {
            return Ok((
                AppendDelegationEventResult::IgnoredStaleOrTerminal { delegation },
                Vec::new(),
            ));
        }

        // Lifecycle `uncertain` is authoritative for recovery: no new ordinary
        // status/progress/result_summary/terminal event may clear it, write an
        // event, advance the high-water mark, or produce an ACK.
        if delegation.state == DelegationState::Uncertain {
            return Ok((
                AppendDelegationEventResult::IgnoredStaleOrTerminal { delegation },
                Vec::new(),
            ));
        }

        // Non-terminal events cannot transition `submitting` without child confirmation.
        if delegation.state == DelegationState::Submitting {
            return Err(DelegationDbError::InvalidStateTransition);
        }

        Self::append_first_turn_tx(
            tx,
            delegation,
            &frame.event,
            kind,
            &payload_json,
            Some((daemon_seq, &frame.event_id)),
            now,
        )
    }

    // Reconciliation records a server observation with no daemon sequence.
    // Live events must pass the original continuity and duplicate checks.
    fn append_first_turn_tx(
        tx: &rusqlite::Transaction<'_>,
        delegation: DelegationRecord,
        data: &DelegationEventData,
        kind: &str,
        payload_json: &str,
        identity: Option<(i64, &str)>,
        now: i64,
    ) -> Result<(AppendDelegationEventResult, Vec<(i64, ChatEventRecord)>), DelegationDbError> {
        let mut chat_events = Vec::new();
        let mut became_terminal = false;
        let mut terminal_state_reached: Option<DelegationTerminalState> = None;
        match data {
            DelegationEventData::Status { state } => {
                let target_state = match state {
                    clowder_protocol::DelegationDaemonStatus::Running => "running",
                    clowder_protocol::DelegationDaemonStatus::Waiting => "waiting",
                };
                tx.execute(
                    "UPDATE delegations
                     SET state = ?1, uncertain_reason = NULL, needs_verification = 0, updated_at = ?2
                     WHERE id = ?3 AND state IN ('running', 'waiting')",
                    params![target_state, now, delegation.id],
                )?;
            }
            DelegationEventData::Interaction { interaction } => {
                if delegation.caller_kind != DelegationPrincipalKind::HttpBrowser
                    || delegation.parent_delegation_id.is_some()
                {
                    return Err(DelegationDbError::InvalidStateTransition);
                }
                // A prompt in flight at takeover/cancellation cannot authorize a
                // new action. Consume its sequence so a terminal can still arrive.
                if delegation.can_receive_first_turn_prompt(tx)? {
                    let projected =
                        Self::project_initial_interaction(tx, &delegation, interaction, now)?;
                    chat_events.push((delegation.account_id, projected));
                }
                tx.execute(
                    "UPDATE delegations SET state='waiting',updated_at=?1 WHERE id=?2",
                    params![now, delegation.id],
                )?;
            }
            DelegationEventData::Progress { .. } => {}
            DelegationEventData::ResultSummary { summary } => {
                validate_delegation_result_summary(summary)
                    .map_err(|_| DelegationDbError::InvalidRequest)?;
                let summary_json = serde_json::to_string(summary)
                    .map_err(|_| DelegationDbError::InvalidRequest)?;
                tx.execute(
                    "UPDATE delegations SET result_summary_json = ?1, updated_at = ?2
                     WHERE id = ?3 AND state IN ('running', 'waiting')",
                    params![summary_json, now, delegation.id],
                )?;
            }
            DelegationEventData::Terminal {
                state,
                error_code,
                summary,
            } => {
                let summary_json = match summary {
                    Some(summary) => {
                        validate_delegation_result_summary(summary)
                            .map_err(|_| DelegationDbError::InvalidRequest)?;
                        Some(
                            serde_json::to_string(summary)
                                .map_err(|_| DelegationDbError::InvalidRequest)?,
                        )
                    }
                    None => delegation.result_summary_json.clone(),
                };
                let result_event_id = format!("{}:result", delegation.id);
                tx.execute(
                    "UPDATE delegations
                     SET state = ?1,
                         error_code = ?2,
                         result_summary_json = ?3,
                         terminal_at = ?4,
                         result_delivery_state = 'pending',
                         result_event_id = ?5,
                         uncertain_reason = NULL,
                         needs_verification = 0,
                         updated_at = ?4
                     WHERE id = ?6 AND state IN ('running', 'waiting')",
                    params![
                        state.as_str(),
                        error_code.as_deref(),
                        summary_json,
                        now,
                        result_event_id,
                        delegation.id
                    ],
                )?;
                became_terminal = true;
                terminal_state_reached = Some(*state);
            }
        }

        let event = append_delegation_event_fifo_tx(
            tx,
            &delegation.id,
            identity.map(|(seq, _)| seq),
            identity.map(|(_, id)| id),
            kind,
            payload_json,
            now,
        )?;
        let mut updated = read_delegation_tx(tx, &delegation.id)?
            .ok_or_else(|| DelegationDbError::Internal("delegation missing after event".into()))?;
        if let Some(term_state) = terminal_state_reached {
            if term_state == DelegationTerminalState::Cancelled {
                cancel_queued_supplements_for_delegation_tx(
                    tx,
                    updated.account_id,
                    &updated.id,
                    now,
                )?;
            }
            chat_events =
                converge_cancel_targets_on_delegation_terminal_tx(tx, &updated, term_state, now)?;
            let projected: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM chat_requests WHERE session_id=?1 AND request_id=?2 AND attempt_id=?3)
                  AND NOT EXISTS(SELECT 1 FROM chat_events WHERE session_id=?1 AND request_id=?2 AND kind='terminal')",
                params![delegation.reserved_child_session_id,delegation.child_request_id,updated.id], |row| row.get(0))?;
            if projected {
                let status = if term_state == DelegationTerminalState::Cancelled {
                    "interrupted"
                } else {
                    term_state.as_str()
                };
                let terminal = Self::append_event_with_identity_tx(
                    tx,
                    &delegation.reserved_child_session_id,
                    &delegation.child_request_id,
                    None,
                    None,
                    "terminal",
                    &serde_json::json!({"kind":"terminal","status":status}).to_string(),
                    now,
                )?;
                chat_events.push((updated.account_id, terminal));
                for event in Self::expire_open_interactions_tx(
                    tx,
                    &delegation.reserved_child_session_id,
                    &delegation.child_request_id,
                    now,
                )? {
                    chat_events.push((updated.account_id, event));
                }
            }
            updated = read_delegation_tx(tx, &delegation.id)?.ok_or_else(|| {
                DelegationDbError::Internal("delegation missing after cancel convergence".into())
            })?;
        }
        Ok((
            AppendDelegationEventResult::Inserted {
                delegation: updated,
                event,
                became_terminal,
            },
            chat_events,
        ))
    }

    /// Controlled test-only single-transaction batch helper. Production
    /// `delegation_sync_batch` frames are always rejected with zero ACK and
    /// zero writes; this helper exists so integration tests can prove that any
    /// item failure rolls back the entire batch and never clears `uncertain`.
    #[doc(hidden)]
    pub fn apply_delegation_sync_batch_transaction(
        &self,
        batch: &DelegationSyncBatch,
        now: i64,
    ) -> Result<Vec<DelegationEventAck>, DelegationDbError> {
        if !validate_delegation_sync_batch(batch) {
            return Err(DelegationDbError::InvalidRequest);
        }
        let mut conn = self.conn.lock().expect("database mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut acks = Vec::with_capacity(batch.events.len());
        for item in &batch.events {
            let frame = DelegationEventFrame {
                message_type: clowder_protocol::DELEGATION_EVENT_TYPE.to_owned(),
                delegation_id: item.delegation_id.clone(),
                child_request_id: item.child_request_id.clone(),
                child_session_id: item.child_session_id.clone(),
                environment_id: batch.environment_id.clone(),
                connection_generation: batch.connection_generation,
                event_id: item.event_id.clone(),
                daemon_seq: item.daemon_seq,
                event: item.event.clone(),
            };
            match Self::append_daemon_delegation_event_tx(&tx, &frame, now)? {
                (
                    AppendDelegationEventResult::Inserted { .. }
                    | AppendDelegationEventResult::Duplicate { .. },
                    _,
                ) => {
                    acks.push(DelegationEventAck {
                        message_type: DELEGATION_EVENT_ACK_TYPE.to_owned(),
                        environment_id: batch.environment_id.clone(),
                        connection_generation: batch.connection_generation,
                        delegation_id: item.delegation_id.clone(),
                        child_request_id: item.child_request_id.clone(),
                        child_session_id: item.child_session_id.clone(),
                        event_id: item.event_id.clone(),
                        through_daemon_seq: item.daemon_seq,
                    });
                }
                (AppendDelegationEventResult::IgnoredStaleOrTerminal { .. }, _) => {
                    return Err(DelegationDbError::InvalidStateTransition);
                }
            }
        }
        tx.commit()?;
        Ok(acks)
    }

    /// Append a Server-authoritative delegation event (never accepted from Daemon)
    /// while maintaining the exact 512-row FIFO retention window.
    pub fn append_server_delegation_event(
        &self,
        delegation_id: &str,
        kind: &str,
        payload_json: &str,
        now: i64,
    ) -> Result<DelegationEventRecord, DelegationDbError> {
        let mut conn = self.conn.lock().expect("database mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if read_delegation_tx(&tx, delegation_id)?.is_none() {
            return Err(DelegationDbError::NotFound);
        }
        let event = append_delegation_event_fifo_tx(
            &tx,
            delegation_id,
            None,
            None,
            kind,
            payload_json,
            now,
        )?;
        tx.commit()?;
        Ok(event)
    }

    /// Project a terminal delegation result into the parent session's `chat_events`
    /// strictly once using unique `event_id = "{delegation_id}:result"`, then
    /// atomically converge `result_delivery_state = 'delivered'`.
    pub fn project_delegation_result_to_parent(
        &self,
        delegation_id: &str,
        now: i64,
    ) -> Result<Option<(DelegationRecord, Option<ChatEventRecord>)>, DelegationDbError> {
        self.project_delegation_result_to_parent_with_transition(delegation_id, now)
            .map(|projected| projected.map(|item| (item.delegation, item.chat_event)))
    }

    pub(crate) fn project_delegation_result_to_parent_with_transition(
        &self,
        delegation_id: &str,
        now: i64,
    ) -> Result<Option<ProjectedDelegationResult>, DelegationDbError> {
        let mut conn = self.conn.lock().expect("database mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let Some(delegation) = read_delegation_tx(&tx, delegation_id)? else {
            return Ok(None);
        };
        if !delegation.state.is_terminal() {
            return Err(DelegationDbError::InvalidStateTransition);
        }
        let result_event_id = delegation
            .result_event_id
            .clone()
            .unwrap_or_else(|| format!("{delegation_id}:result"));

        let already_in_parent: bool = tx.query_row(
            "SELECT EXISTS(
                     SELECT 1 FROM chat_events
                     WHERE session_id = ?1 AND event_id = ?2
                 )",
            params![delegation.parent_session_id, result_event_id],
            |row| row.get::<_, i64>(0),
        )? != 0;

        let chat_event = if already_in_parent {
            None
        } else {
            let summary_val: serde_json::Value = delegation
                .result_summary_json
                .as_deref()
                .and_then(|raw| serde_json::from_str(raw).ok())
                .unwrap_or(serde_json::Value::Null);
            let payload = serde_json::json!({
                "kind": "delegation_result",
                "delegation_id": delegation.id,
                "state": delegation.state.as_str(),
                "error_code": delegation.error_code,
                "summary": summary_val,
                "child_session_id": delegation.child_session_id,
            })
            .to_string();
            let inserted = Self::append_event_with_identity_tx(
                &tx,
                &delegation.parent_session_id,
                &delegation.child_request_id,
                None,
                Some(&result_event_id),
                "delegation_result",
                &payload,
                now,
            )?;
            Some(inserted)
        };

        let was_delivered =
            delegation.result_delivery_state == DelegationResultDeliveryState::Delivered;
        tx.execute(
            "UPDATE delegations
             SET result_delivery_state = 'delivered',
                 result_delivered_at = COALESCE(result_delivered_at, ?1),
                 needs_verification = 0,
                 uncertain_reason = NULL,
                 updated_at = ?1
             WHERE id = ?2",
            params![now, delegation_id],
        )?;
        if !was_delivered {
            let delivered_payload = serde_json::json!({
                "kind": "result_delivered",
                "result_event_id": result_event_id,
                "parent_session_id": delegation.parent_session_id,
                "delivered_at": now,
            })
            .to_string();
            append_delegation_event_fifo_tx(
                &tx,
                delegation_id,
                None,
                None,
                "result_delivered",
                &delivered_payload,
                now,
            )?;
        }
        let updated = read_delegation_tx(&tx, delegation_id)?.ok_or_else(|| {
            DelegationDbError::Internal("delegation missing after delivery".into())
        })?;
        let has_claimable_queued_supplement = updated.state == DelegationState::Succeeded
            && !updated.needs_verification
            && updated.result_delivery_state == DelegationResultDeliveryState::Delivered
            && has_claimable_queued_supplement_tx(&tx, &updated)?;
        tx.commit()?;
        Ok(Some(ProjectedDelegationResult {
            delegation: updated,
            chat_event,
            transitioned_to_delivered: !was_delivered,
            has_claimable_queued_supplement,
        }))
    }

    /// Deterministic expected cursor selection for one delegation sync round.
    /// Total expected cursors per round are frozen at `MAX_DELEGATION_SYNC_CURSORS`
    /// (512). Terminal rows are excluded and rows already advanced to a newer
    /// generation sort last so the 513th+ rows are covered by later connections
    /// instead of starving behind an already-converged prefix.
    pub fn delegation_sync_expected_cursors(
        &self,
        environment_id: &str,
    ) -> Result<Vec<DelegationSyncCursor>, StoreError> {
        debug_assert_eq!(MAX_DELEGATION_SYNC_CURSORS, 512);
        let conn = self.conn.lock().expect("database mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT id, child_request_id, reserved_child_session_id, child_session_id,
                    last_daemon_seq, state, needs_verification
             FROM delegations
             WHERE target_environment_id = ?1
               AND state IN ('submitting', 'running', 'waiting', 'uncertain')
             ORDER BY target_connection_generation ASC, updated_at ASC, id ASC
             LIMIT 512",
        )?;
        let rows = stmt.query_map(params![environment_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, i64>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, i64>(6)?,
            ))
        })?;
        let mut cursors = Vec::new();
        for row in rows {
            let (
                id,
                child_request_id,
                reserved_child_session_id,
                child_session_id,
                last_daemon_seq,
                state_raw,
                needs_verification,
            ) = row?;
            let state =
                DelegationState::from_db_str(&state_raw).ok_or(StoreError::InvalidSchema)?;
            cursors.push(DelegationSyncCursor {
                delegation_id: id,
                child_request_id,
                child_session_id: reserved_child_session_id,
                child_confirmed: child_session_id.is_some(),
                last_daemon_seq: u64::try_from(last_daemon_seq.max(0)).unwrap_or(0),
                state,
                needs_verification: needs_verification != 0,
            });
        }
        Ok(cursors)
    }

    /// Converge non-terminal delegations of the old connection generation to
    /// `uncertain(target_disconnected)` on connection teardown. The SQL always
    /// fences on `target_connection_generation` so a late teardown after 4409
    /// connection replacement cannot touch rows already taken over by the new
    /// generation. Already-terminal rows and already-uncertain rows keep their
    /// more specific reason and are not rewritten.
    pub fn converge_delegations_on_connection_teardown(
        &self,
        environment_id: &str,
        generation: u64,
        now: i64,
    ) -> Result<usize, DelegationDbError> {
        self.converge_delegations_generation(
            environment_id,
            generation,
            "target_disconnected",
            None,
            false,
            now,
        )
    }

    /// Converge the still-current expected delegations of a timed-out sync
    /// round to `uncertain(sync_wait_timeout)`, fenced on environment and
    /// connection generation. Reconnected rounds run on a newer generation
    /// `G2` while the expected rows still carry the old generation `G1 < G2`
    /// until a valid `done(needs_verification)` advances them, so timeout
    /// convergence accepts `target_connection_generation <= generation` and
    /// never advances the stored generation itself.
    pub fn converge_delegations_on_sync_timeout(
        &self,
        environment_id: &str,
        generation: u64,
        delegation_ids: &[String],
        now: i64,
    ) -> Result<usize, DelegationDbError> {
        self.converge_delegations_generation(
            environment_id,
            generation,
            "sync_wait_timeout",
            Some(delegation_ids),
            true,
            now,
        )
    }

    fn converge_delegations_generation(
        &self,
        environment_id: &str,
        generation: u64,
        reason: &str,
        delegation_ids: Option<&[String]>,
        include_older_generations: bool,
        now: i64,
    ) -> Result<usize, DelegationDbError> {
        let gen_i64 = i64::try_from(generation).map_err(|_| DelegationDbError::InvalidRequest)?;
        let selected = delegation_ids.map(|ids| {
            ids.iter()
                .cloned()
                .collect::<std::collections::HashSet<String>>()
        });
        // Teardown stays strict `=` so a late 4409 teardown cannot touch rows
        // already taken over by a newer generation; timeout convergence uses
        // `<=` to cover reconnected rounds whose expected rows are still on
        // an older generation, while still fencing out future generations.
        let generation_op = if include_older_generations { "<=" } else { "=" };
        let select_sql = format!(
            "SELECT id FROM delegations
             WHERE target_environment_id = ?1
               AND target_connection_generation {generation_op} ?2
               AND state IN ('submitting', 'running', 'waiting')
             ORDER BY id"
        );
        let update_sql = format!(
            "UPDATE delegations
             SET state = 'uncertain',
                 uncertain_reason = ?1,
                 needs_verification = 1,
                 updated_at = ?2
             WHERE id = ?3
               AND target_environment_id = ?4
               AND target_connection_generation {generation_op} ?5
               AND state IN ('submitting', 'running', 'waiting')"
        );
        let mut conn = self.conn.lock().expect("database mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let ids: Vec<String> = {
            let mut stmt = tx.prepare(&select_sql)?;
            stmt.query_map(params![environment_id, gen_i64], |row| row.get(0))?
                .collect::<Result<Vec<String>, _>>()?
        };
        let mut converged = 0usize;
        for id in ids {
            if let Some(filter) = selected.as_ref()
                && !filter.contains(&id)
            {
                continue;
            }
            let changed = tx.execute(
                &update_sql,
                params![reason, now, id, environment_id, gen_i64],
            )?;
            if changed == 1 {
                let payload = serde_json::json!({
                    "kind": "verification_required",
                    "dimension": "lifecycle",
                    "reason": reason,
                })
                .to_string();
                append_delegation_event_fifo_tx(
                    &tx,
                    &id,
                    None,
                    None,
                    "verification_required",
                    &payload,
                    now,
                )?;
                converge_or_seal_unsettled_cancel_targets_tx(&tx, Some(&id), now)?;
                converged += 1;
            }
        }
        // Also seal any remaining unsettled cancel targets on delegations matching
        // the exact same environment/generation/selection filter (e.g. already uncertain/terminal).
        let extra_cancel_sql = format!(
            "SELECT DISTINCT d.id
             FROM delegations d
             JOIN cancel_operation_targets t ON t.delegation_id = d.id
             WHERE d.target_environment_id = ?1
               AND d.target_connection_generation {generation_op} ?2
               AND (t.outcome IN ('pending', 'cancelling')
                    OR (t.outcome = 'unconfirmed' AND t.error_code = 'cancel_unconfirmed'))
             ORDER BY d.id"
        );
        let extra_ids: Vec<String> = {
            let mut stmt = tx.prepare(&extra_cancel_sql)?;
            stmt.query_map(params![environment_id, gen_i64], |row| row.get(0))?
                .collect::<Result<Vec<String>, _>>()?
        };
        for id in extra_ids {
            if let Some(filter) = selected.as_ref()
                && !filter.contains(&id)
            {
                continue;
            }
            converge_or_seal_unsettled_cancel_targets_tx(&tx, Some(&id), now)?;
        }
        tx.commit()?;
        Ok(converged)
    }

    /// Startup recovery for delegation tables in two phases without nested
    /// transactions or held SQLite locks:
    ///
    /// Phase A (single IMMEDIATE transaction):
    /// - terminal `pending`/`delivering`/`uncertain` delivery rows check the
    ///   unique parent `chat_events("{delegation_id}:result")`; existing parent
    ///   events converge to `delivered`, while missing pending/delivering rows
    ///   become `delivering` candidates and prior `uncertain` rows become
    ///   one-shot retry candidates;
    /// - `submitting` and offline `running/waiting` rows converge to
    ///   `uncertain(server_restarted)` with one sanitized verification event;
    /// - `failed` deliveries stay unchanged and are logged without retry;
    /// - `queued_supplements.dispatching` converges to `uncertain`.
    ///
    /// Phase B (after Phase A commits and releases the DB lock):
    /// - each projection candidate calls `project_delegation_result_to_parent`
    ///   in its own independent IMMEDIATE transaction;
    /// - helper failures commit `delivering -> uncertain(result_delivery_unconfirmed)`
    ///   in a fresh independent transaction; if that write also fails the
    ///   startup error propagates so the Server never starts listening;
    /// - previously uncertain delivery rows are retried exactly once here and
    ///   failures stay uncertain without appending a duplicate event.
    pub fn recover_delegations_on_startup(
        &self,
        now: i64,
    ) -> Result<DelegationStartupRecoveryReport, StoreError> {
        self.recover_delegations_on_startup_with_followup(now)
            .map(|outcome| outcome.report)
    }

    pub(crate) fn recover_delegations_on_startup_with_followup(
        &self,
        now: i64,
    ) -> Result<DelegationStartupRecoveryOutcome, StoreError> {
        let mut report = DelegationStartupRecoveryReport::default();
        let mut candidates: Vec<(String, bool)> = Vec::new();
        let mut newly_delivered_ids: Vec<String> = Vec::new();
        {
            let mut conn = self.conn.lock().expect("database mutex poisoned");
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;

            let successful_states = "state IN ('succeeded', 'failed', 'cancelled', 'incomplete')";
            let delivery_rows: Vec<(String, String, Option<String>, String)> = {
                let sql = format!(
                    "SELECT id, parent_session_id, result_event_id, result_delivery_state
                     FROM delegations
                     WHERE {successful_states}
                       AND result_delivery_state IN ('pending', 'delivering', 'uncertain')
                     ORDER BY rowid"
                );
                let mut stmt = tx.prepare(&sql)?;
                stmt.query_map([], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
                })?
                .collect::<Result<Vec<_>, _>>()?
            };
            for (id, parent_session_id, result_event_id, delivery_state) in delivery_rows {
                let result_event_id = result_event_id.unwrap_or_else(|| format!("{id}:result"));
                let exists: bool = tx.query_row(
                    "SELECT EXISTS(
                             SELECT 1 FROM chat_events
                             WHERE session_id = ?1 AND event_id = ?2
                         )",
                    params![parent_session_id, result_event_id],
                    |row| row.get::<_, i64>(0),
                )? != 0;
                if exists {
                    let changed = tx.execute(
                        "UPDATE delegations
                         SET result_delivery_state = 'delivered',
                             result_delivered_at = COALESCE(result_delivered_at, ?1),
                             needs_verification = 0,
                             uncertain_reason = NULL,
                             updated_at = ?1
                         WHERE id = ?2
                           AND result_delivery_state IN ('pending', 'delivering', 'uncertain')",
                        params![now, id],
                    )?;
                    if changed == 1 {
                        let payload = serde_json::json!({
                            "kind": "result_delivered",
                            "result_event_id": result_event_id,
                            "parent_session_id": parent_session_id,
                            "delivered_at": now,
                        })
                        .to_string();
                        append_delegation_event_fifo_tx(
                            &tx,
                            &id,
                            None,
                            None,
                            "result_delivered",
                            &payload,
                            now,
                        )?;
                        report.converged_delivering_to_delivered += 1;
                        newly_delivered_ids.push(id);
                    }
                } else if delivery_state == "uncertain" {
                    candidates.push((id, true));
                } else {
                    let changed = tx.execute(
                        "UPDATE delegations
                         SET result_delivery_state = 'delivering',
                             updated_at = ?1
                         WHERE id = ?2
                           AND result_delivery_state IN ('pending', 'delivering')",
                        params![now, id],
                    )?;
                    if changed == 1 {
                        candidates.push((id, false));
                    }
                }
            }

            let failed_rows: Vec<String> = {
                let sql = format!(
                    "SELECT id FROM delegations
                     WHERE {successful_states} AND result_delivery_state = 'failed'
                     ORDER BY rowid"
                );
                let mut stmt = tx.prepare(&sql)?;
                stmt.query_map([], |row| row.get(0))?
                    .collect::<Result<Vec<_>, _>>()?
            };
            for id in failed_rows {
                report.retained_failed_deliveries += 1;
                tracing::info!(
                    delegation_id = %id,
                    dimension = "result_delivery",
                    reason = "failed",
                    "delegation result delivery failed retained without retry"
                );
            }

            let submitting_ids: Vec<String> = {
                let mut stmt = tx.prepare(
                    "SELECT id FROM delegations WHERE state = 'submitting' ORDER BY rowid",
                )?;
                stmt.query_map([], |row| row.get(0))?
                    .collect::<Result<Vec<_>, _>>()?
            };
            for id in submitting_ids {
                let changed = tx.execute(
                    "UPDATE delegations
                     SET state = 'uncertain',
                         uncertain_reason = 'server_restarted',
                         needs_verification = 1,
                         updated_at = ?1
                     WHERE id = ?2 AND state = 'submitting'",
                    params![now, id],
                )?;
                if changed == 1 {
                    let payload = serde_json::json!({
                        "kind": "verification_required",
                        "dimension": "lifecycle",
                        "reason": "server_restarted",
                    })
                    .to_string();
                    append_delegation_event_fifo_tx(
                        &tx,
                        &id,
                        None,
                        None,
                        "verification_required",
                        &payload,
                        now,
                    )?;
                    report.converged_submitting += 1;
                }
            }

            let stranded_ids: Vec<String> = {
                let mut stmt = tx.prepare(
                    "SELECT id FROM delegations
                     WHERE state IN ('running', 'waiting')
                     ORDER BY rowid",
                )?;
                stmt.query_map([], |row| row.get(0))?
                    .collect::<Result<Vec<_>, _>>()?
            };
            for id in stranded_ids {
                let changed = tx.execute(
                    "UPDATE delegations
                     SET state = 'uncertain',
                         uncertain_reason = 'server_restarted',
                         needs_verification = 1,
                         updated_at = ?1
                     WHERE id = ?2 AND state IN ('running', 'waiting')",
                    params![now, id],
                )?;
                if changed == 1 {
                    let payload = serde_json::json!({
                        "kind": "verification_required",
                        "dimension": "lifecycle",
                        "reason": "server_restarted",
                    })
                    .to_string();
                    append_delegation_event_fifo_tx(
                        &tx,
                        &id,
                        None,
                        None,
                        "verification_required",
                        &payload,
                        now,
                    )?;
                    report.converged_running_waiting += 1;
                }
            }

            let dispatching_request_ids: Vec<String> = {
                let mut stmt = tx.prepare(
                    "SELECT materialized_request_id FROM queued_supplements
                     WHERE state = 'dispatching' AND materialized_request_id IS NOT NULL
                     ORDER BY rowid",
                )?;
                stmt.query_map([], |row| row.get(0))?
                    .collect::<Result<Vec<String>, _>>()?
            };
            report.converged_dispatching_supplements = tx.execute(
                "UPDATE queued_supplements
                 SET state = 'uncertain',
                     error_code = COALESCE(error_code, 'delegation_uncertain'),
                     updated_at = ?1
                 WHERE state = 'dispatching'",
                params![now],
            )?;
            for req_id in dispatching_request_ids {
                tx.execute(
                    "UPDATE chat_requests
                     SET state = 'uncertain',
                         error = COALESCE(error, 'server_restarted'),
                         updated_at = ?1
                     WHERE request_id = ?2 AND state = 'submitting'",
                    params![now, req_id],
                )?;
            }

            converge_or_seal_unsettled_cancel_targets_tx(&tx, None, now).map_err(|err| {
                StoreError::Io(std::io::Error::other(format!(
                    "startup cancel target convergence failed: {err:?}"
                )))
            })?;

            tx.commit()?;
        }

        for (id, was_uncertain) in candidates {
            if was_uncertain {
                report.retried_uncertain_deliveries += 1;
            }
            if let Ok(Some(projected)) =
                self.project_delegation_result_to_parent_with_transition(&id, now)
            {
                report.converged_delivering_to_delivered += 1;
                if projected.transitioned_to_delivered {
                    newly_delivered_ids.push(id);
                }
                continue;
            }
            let marked = self.mark_delegation_delivery_uncertain(&id, now)?;
            let Some(_) = marked else {
                return Err(StoreError::Io(std::io::Error::other(
                    "delegation disappeared during startup delivery convergence",
                )));
            };
            if !was_uncertain {
                report.converged_delivering_to_uncertain += 1;
            }
        }

        // Phase C (read-only after all write transactions committed): filter newly
        // delivered delegations that have a claimable queued supplement and no
        // dispatching/uncertain head blocker.
        let mut delivered_with_queued_supplements = Vec::new();
        if !newly_delivered_ids.is_empty() {
            let conn = self.conn.lock().expect("database mutex poisoned");
            let mut seen = HashSet::new();
            for id in newly_delivered_ids {
                if !seen.insert(id.clone()) {
                    continue;
                }
                let Some(delegation) = read_delegation_tx(&conn, &id)? else {
                    continue;
                };
                if delegation.state == DelegationState::Succeeded
                    && !delegation.needs_verification
                    && delegation.result_delivery_state == DelegationResultDeliveryState::Delivered
                    && has_claimable_queued_supplement_tx(&conn, &delegation)?
                {
                    delivered_with_queued_supplements.push(id);
                }
            }
        }
        Ok(DelegationStartupRecoveryOutcome {
            report,
            delivered_with_queued_supplements,
        })
    }

    pub fn apply_delegation_sync_done(
        &self,
        environment_id: &str,
        generation: u64,
        done: &DelegationSyncDone,
        now: i64,
    ) -> Result<Vec<(String, bool)>, DelegationDbError> {
        self.apply_delegation_sync_with_events(environment_id, generation, done, now)
            .map(|result| result.capabilities)
    }

    pub(crate) fn apply_delegation_sync_with_events(
        &self,
        environment_id: &str,
        generation: u64,
        done: &DelegationSyncDone,
        now: i64,
    ) -> Result<DelegationSyncOutcome, DelegationDbError> {
        if !validate_delegation_sync_done(done)
            || done.environment_id != environment_id
            || done.connection_generation != generation
        {
            return Err(DelegationDbError::InvalidRequest);
        }
        for status in &done.delegations {
            if status.receipt.is_some() {
                continue;
            }
            if status.sync_state != DelegationSyncState::NeedsVerification
                || status.reason.is_none()
                || status.authoritative_state.is_some()
            {
                return Err(DelegationDbError::InvalidRequest);
            }
            let reason = status.reason.expect("checked above").as_str();
            if !matches!(
                reason,
                "daemon_restarted"
                    | "buffer_truncated"
                    | "history_incomplete"
                    | "session_mapping_missing"
                    | "session_binding_changed"
                    | "snapshot_unavailable"
            ) {
                return Err(DelegationDbError::InvalidRequest);
            }
        }
        let gen_i64 = i64::try_from(generation).map_err(|_| DelegationDbError::InvalidRequest)?;
        let mut conn = self.conn.lock().expect("database mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut outcome = DelegationSyncOutcome::default();
        for status in &done.delegations {
            let Some(delegation) = read_delegation_tx(&tx, &status.delegation_id)? else {
                continue;
            };
            if delegation.target_environment_id != environment_id
                || delegation.target_system_account != done.expected_system_account
            {
                continue;
            }
            if generation < delegation.target_connection_generation {
                // Old generation frame: zero side effects.
                continue;
            }
            outcome.capabilities.push((
                delegation.target_instance_id.clone(),
                status.supports_delegation,
            ));
            if delegation.state.is_terminal() {
                // Terminal lifecycle is strictly irreversible; never regress or
                // rewrite delivery here.
                continue;
            }
            // A replacement can finish sync before the old connection tears
            // down. Seal its outstanding stops before advancing the fence,
            // including on delegations that were already uncertain.
            if generation > delegation.target_connection_generation {
                converge_or_seal_unsettled_cancel_targets_tx(&tx, Some(&delegation.id), now)?;
            }
            if let Some(receipt) = &status.receipt {
                if generation <= delegation.target_connection_generation
                    || receipt.parent_session_id != delegation.parent_session_id
                    || receipt.child_session_id != delegation.reserved_child_session_id
                    || receipt.child_request_id != delegation.child_request_id
                    || receipt.instance_id != delegation.target_instance_id
                {
                    return Err(DelegationDbError::BindingMismatch);
                }
                let data = DelegationEventData::Terminal {
                    state: receipt.state,
                    error_code: (receipt.state == DelegationTerminalState::Failed)
                        .then(|| "query_failed".into()),
                    summary: receipt.summary.clone(),
                };
                validate_delegation_event_data(&data)
                    .map_err(|_| DelegationDbError::InvalidRequest)?;
                if let Some(summary) = &delegation.result_summary_json
                    && Some(
                        &serde_json::from_str(summary)
                            .map_err(|_| DelegationDbError::EventConflict)?,
                    ) != receipt.summary.as_ref()
                {
                    return Err(DelegationDbError::EventConflict);
                }
                if delegation.child_session_id.is_none() {
                    Self::materialize_child_session_tx(&tx, &delegation, now)?;
                }
                tx.execute("UPDATE delegations SET target_connection_generation=?1,
                    child_session_id=reserved_child_session_id, child_confirmed_at=coalesce(child_confirmed_at,?2),
                    state='running',uncertain_reason=NULL,needs_verification=0 WHERE id=?3",
                    params![gen_i64,now,delegation.id])?;
                let payload =
                    serde_json::to_string(&data).map_err(|_| DelegationDbError::InvalidRequest)?;
                let (_, events) = Self::append_first_turn_tx(
                    &tx, delegation, &data, "terminal", &payload, None, now,
                )?;
                outcome.events.extend(events);
                outcome.recovered.push(status.delegation_id.clone());
                continue;
            }
            let Some(reason) = status.reason else {
                continue;
            };
            if delegation.state == DelegationState::Uncertain {
                // Preserve a more specific existing uncertain reason and never
                // append a duplicate verification_required event; only advance
                // the generation fence atomically when it is newer.
                if generation > delegation.target_connection_generation {
                    tx.execute(
                        "UPDATE delegations
                         SET target_connection_generation = ?1, updated_at = ?2
                         WHERE id = ?3",
                        params![gen_i64, now, delegation.id],
                    )?;
                }
                continue;
            }
            if !matches!(
                delegation.state,
                DelegationState::Submitting | DelegationState::Running | DelegationState::Waiting
            ) {
                continue;
            }
            if delegation.state == DelegationState::Submitting && status.child_confirmed {
                Self::materialize_child_session_tx(&tx, &delegation, now)?;
                let changed = tx.execute(
                    "UPDATE delegations
                     SET state = 'uncertain',
                         child_session_id = reserved_child_session_id,
                         child_confirmed_at = ?1,
                         uncertain_reason = ?2,
                         needs_verification = 1,
                         target_connection_generation = ?3,
                         updated_at = ?1
                     WHERE id = ?4 AND state = 'submitting'",
                    params![now, reason.as_str(), gen_i64, delegation.id],
                )?;
                if changed != 1 {
                    return Err(DelegationDbError::InvalidStateTransition);
                }
            } else {
                let changed = tx.execute(
                    "UPDATE delegations
                     SET state = 'uncertain',
                         uncertain_reason = ?1,
                         needs_verification = 1,
                         target_connection_generation = ?2,
                         updated_at = ?3
                     WHERE id = ?4
                       AND state IN ('submitting', 'running', 'waiting')",
                    params![reason.as_str(), gen_i64, now, delegation.id],
                )?;
                if changed != 1 {
                    return Err(DelegationDbError::InvalidStateTransition);
                }
            }
            let payload = serde_json::json!({
                "kind": "verification_required",
                "dimension": "lifecycle",
                "reason": reason.as_str(),
            })
            .to_string();
            append_delegation_event_fifo_tx(
                &tx,
                &delegation.id,
                None,
                None,
                "verification_required",
                &payload,
                now,
            )?;
        }
        tx.commit()?;
        Ok(outcome)
    }

    /// Bounded event pagination with exact v0.6 §5.5 B `cursor_expired` formula:
    /// - `after_seq = K`: expired iff `K > 0 && K < min_available_seq`
    /// - `before_seq = B`: expired iff `min_available_seq > 1 && B <= min_available_seq`
    pub fn delegation_event_page(
        &self,
        delegation_id: &str,
        account_id: i64,
        cursor: DelegationEventCursor,
        limit: usize,
    ) -> Result<Option<DelegationEventsQueryResult>, StoreError> {
        let mut conn = self.conn.lock().expect("database mutex poisoned");
        let tx = conn.transaction()?;
        let row: Option<i64> = tx
            .query_row(
                "SELECT last_event_seq FROM delegations WHERE id = ?1 AND account_id = ?2",
                params![delegation_id, account_id],
                |row| row.get(0),
            )
            .optional()?;
        let Some(last_seq) = row else {
            return Ok(None);
        };
        let min_available_seq: i64 = tx.query_row(
            "SELECT COALESCE(MIN(seq), 0) FROM delegation_events WHERE delegation_id = ?1",
            params![delegation_id],
            |row| row.get(0),
        )?;
        if last_seq == 0 {
            tx.commit()?;
            return Ok(Some(DelegationEventsQueryResult::Page(
                DelegationEventsPage {
                    events: Vec::new(),
                    min_available_seq: 0,
                    last_seq: 0,
                    has_more: false,
                    next_cursor: None,
                },
            )));
        }

        let limit = limit.clamp(1, clowder_protocol::DELEGATION_EVENTS_MAX_LIMIT) as i64;
        let page = match cursor {
            DelegationEventCursor::Latest => {
                let mut stmt = tx.prepare(
                    "SELECT delegation_id, seq, daemon_seq, event_id, kind, payload_json, created_at
                     FROM delegation_events
                     WHERE delegation_id = ?1
                     ORDER BY seq DESC LIMIT ?2",
                )?;
                let mut events = stmt
                    .query_map(params![delegation_id, limit], |row| {
                        Ok(DelegationEventRecord {
                            delegation_id: row.get(0)?,
                            seq: row.get(1)?,
                            daemon_seq: row.get(2)?,
                            event_id: row.get(3)?,
                            kind: row.get(4)?,
                            payload_json: row.get(5)?,
                            created_at: row.get(6)?,
                        })
                    })?
                    .collect::<Result<Vec<_>, _>>()?;
                events.reverse();
                let first_seq = events.first().map(|e| e.seq).unwrap_or(min_available_seq);
                let has_more = !events.is_empty() && first_seq > min_available_seq;
                DelegationEventsQueryResult::Page(DelegationEventsPage {
                    events,
                    min_available_seq,
                    last_seq,
                    has_more,
                    next_cursor: if has_more { Some(first_seq) } else { None },
                })
            }
            DelegationEventCursor::After(k) => {
                if k > 0 && k < min_available_seq {
                    DelegationEventsQueryResult::CursorExpired {
                        min_available_seq,
                        last_seq,
                    }
                } else if k >= last_seq {
                    DelegationEventsQueryResult::Page(DelegationEventsPage {
                        events: Vec::new(),
                        min_available_seq,
                        last_seq,
                        has_more: false,
                        next_cursor: None,
                    })
                } else {
                    let mut stmt = tx.prepare(
                        "SELECT delegation_id, seq, daemon_seq, event_id, kind, payload_json, created_at
                         FROM delegation_events
                         WHERE delegation_id = ?1 AND seq > ?2
                         ORDER BY seq ASC LIMIT ?3",
                    )?;
                    let events = stmt
                        .query_map(params![delegation_id, k, limit], |row| {
                            Ok(DelegationEventRecord {
                                delegation_id: row.get(0)?,
                                seq: row.get(1)?,
                                daemon_seq: row.get(2)?,
                                event_id: row.get(3)?,
                                kind: row.get(4)?,
                                payload_json: row.get(5)?,
                                created_at: row.get(6)?,
                            })
                        })?
                        .collect::<Result<Vec<_>, _>>()?;
                    let last_returned = events.last().map(|e| e.seq).unwrap_or(last_seq);
                    let has_more = !events.is_empty() && last_returned < last_seq;
                    DelegationEventsQueryResult::Page(DelegationEventsPage {
                        events,
                        min_available_seq,
                        last_seq,
                        has_more,
                        next_cursor: if has_more { Some(last_returned) } else { None },
                    })
                }
            }
            DelegationEventCursor::Before(b) => {
                if min_available_seq > 1 && b <= min_available_seq {
                    DelegationEventsQueryResult::CursorExpired {
                        min_available_seq,
                        last_seq,
                    }
                } else if min_available_seq == 1 && b <= 1 {
                    DelegationEventsQueryResult::Page(DelegationEventsPage {
                        events: Vec::new(),
                        min_available_seq: 1,
                        last_seq,
                        has_more: false,
                        next_cursor: None,
                    })
                } else {
                    let mut stmt = tx.prepare(
                        "SELECT delegation_id, seq, daemon_seq, event_id, kind, payload_json, created_at
                         FROM delegation_events
                         WHERE delegation_id = ?1 AND seq < ?2
                         ORDER BY seq DESC LIMIT ?3",
                    )?;
                    let mut events = stmt
                        .query_map(params![delegation_id, b, limit], |row| {
                            Ok(DelegationEventRecord {
                                delegation_id: row.get(0)?,
                                seq: row.get(1)?,
                                daemon_seq: row.get(2)?,
                                event_id: row.get(3)?,
                                kind: row.get(4)?,
                                payload_json: row.get(5)?,
                                created_at: row.get(6)?,
                            })
                        })?
                        .collect::<Result<Vec<_>, _>>()?;
                    events.reverse();
                    let first_returned = events.first().map(|e| e.seq).unwrap_or(min_available_seq);
                    let has_more = !events.is_empty() && first_returned > min_available_seq;
                    DelegationEventsQueryResult::Page(DelegationEventsPage {
                        events,
                        min_available_seq,
                        last_seq,
                        has_more,
                        next_cursor: if has_more { Some(first_returned) } else { None },
                    })
                }
            }
        };
        tx.commit()?;
        Ok(Some(page))
    }

    /// Minimal persistent cancel operation insert enforcing cross-table
    /// account + `root_delegation_id` binding and controller epoch CAS (#100 base for #114).
    #[allow(clippy::too_many_arguments)]
    pub fn record_cancel_operation(
        &self,
        cancel_id: &str,
        account_id: i64,
        target_delegation_id: &str,
        target_node_ids: &[&str],
        scope: DelegationCancelScope,
        controller_kind: DelegationPrincipalKind,
        controller_id: &str,
        expected_controller_epoch: i64,
        idempotency_key: &str,
        now: i64,
    ) -> Result<(), DelegationDbError> {
        if !is_valid_delegation_id(cancel_id)
            || !is_valid_delegation_id(target_delegation_id)
            || !is_valid_request_key(idempotency_key)
            || target_node_ids.is_empty()
        {
            return Err(DelegationDbError::InvalidRequest);
        }
        let mut conn = self.conn.lock().expect("database mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let target = ensure_delegation_controller_tx(
            &tx,
            target_delegation_id,
            account_id,
            ControllerExpectation {
                identity: ControllerIdentity {
                    kind: controller_kind,
                    id: controller_id,
                },
                expected_epoch: Some(expected_controller_epoch),
                bearer_token_id: None,
            },
            ControllerGuardOptions {
                reject_terminal: true,
                verify_child_consistency: false,
            },
            now,
        )?;
        for node_id in target_node_ids {
            let Some(node) = read_delegation_tx(&tx, node_id)? else {
                return Err(DelegationDbError::BindingMismatch);
            };
            if node.account_id != account_id || node.root_delegation_id != target.root_delegation_id
            {
                return Err(DelegationDbError::BindingMismatch);
            }
        }
        tx.execute(
            "INSERT INTO cancel_operations (
                cancel_id, account_id, root_delegation_id, target_delegation_id,
                scope, requested_by_controller_kind, requested_by_controller_id,
                expected_controller_epoch, idempotency_key, status, created_at, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 'accepted', ?10, ?10)",
            params![
                cancel_id,
                account_id,
                target.root_delegation_id,
                target_delegation_id,
                scope.as_str(),
                controller_kind.as_str(),
                controller_id,
                expected_controller_epoch,
                idempotency_key,
                now
            ],
        )?;
        for node_id in target_node_ids {
            tx.execute(
                "INSERT INTO cancel_operation_targets
                    (cancel_id, delegation_id, outcome, error_code, updated_at)
                 VALUES (?1, ?2, 'pending', NULL, ?3)",
                params![cancel_id, node_id, now],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Stage 1 read-only snapshot of target delegation + environment IDs involved
    /// in a cancel request so the HTTP handler can sample live connection generations
    /// and `supports_interrupt` without holding the SQLite lock across `.await`.
    pub(crate) fn list_cancel_subtree_env_hints(
        &self,
        target_delegation_id: &str,
        account_id: i64,
        scope: DelegationCancelScope,
    ) -> Result<Option<(DelegationRecord, Vec<String>)>, DelegationDbError> {
        let conn = self.conn.lock().expect("database mutex poisoned");
        let Some(root) = read_delegation_tx(&conn, target_delegation_id)? else {
            return Ok(None);
        };
        if root.account_id != account_id {
            return Ok(None);
        }
        let mut envs = HashSet::new();
        envs.insert(root.target_environment_id.clone());
        if scope == DelegationCancelScope::Tree {
            let mut stmt = conn.prepare(
                "SELECT DISTINCT target_environment_id
                 FROM delegations
                 WHERE account_id = ?1 AND root_delegation_id = ?2",
            )?;
            let extra = stmt
                .query_map(params![account_id, root.root_delegation_id], |row| {
                    row.get::<_, String>(0)
                })?
                .collect::<Result<Vec<_>, _>>()?;
            envs.extend(extra);
        }
        Ok(Some((root, envs.into_iter().collect())))
    }

    /// Stage 2 single-`IMMEDIATE`-transaction admission for `POST /api/delegations/{id}/cancel`
    /// enforcing #112 controller epoch CAS (before idempotency replay), 4-column
    /// idempotency fingerprint, B1 1-to-1 `cancel:{cancel_id}:stop_requested`
    /// exclusive marker ownership, D5 cross-scope concurrency rules, and B3
    /// root-never-fenced BFS pruning with sibling continuation.
    pub(crate) fn begin_cancel_operation(
        &self,
        params: BeginCancelParams<'_>,
        live: &CancelLiveSnapshot,
        now: i64,
    ) -> Result<BeginCancelResult, BeginCancelError> {
        if !is_valid_delegation_id(params.cancel_id)
            || !is_valid_delegation_id(params.target_delegation_id)
            || !is_valid_request_key(params.idempotency_key)
            || params.expected_controller_epoch < 1
        {
            return Err(DelegationDbError::InvalidRequest.into());
        }

        #[cfg(test)]
        self.run_control_authorization_hook();

        let mut conn = self.conn.lock().expect("database mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;

        // 1. Live owner & External Bearer dual capability check (Delegation + ControlStop)
        check_owner_has_capability_tx(&tx, params.account_id, Capability::Delegation)?;
        if let Some(token_id) = params.expectation.bearer_token_id {
            Self::authorize_bearer_control_tx(
                &tx,
                params.account_id,
                Some(BearerControlAuth {
                    token_id,
                    capabilities: vec![Capability::Delegation, Capability::ControlStop],
                }),
                now,
            )?;
        }

        // 2. #112 controller identity + epoch CAS on ROOT target `D`
        //    STRICTLY BEFORE idempotency replay & terminal!
        //    Root `D` is NEVER marked `epoch_fenced` once this passes.
        let root_target = ensure_delegation_controller_tx(
            &tx,
            params.target_delegation_id,
            params.account_id,
            params.expectation,
            ControllerGuardOptions {
                reject_terminal: false,
                verify_child_consistency: false,
            },
            now,
        )?;

        // 3. Idempotency lookup (idempotent replay exception runs BEFORE unsettled & terminal!)
        let existing_idem: Option<(String, String, String, String, i64)> = tx
            .query_row(
                "SELECT cancel_id, scope, requested_by_controller_kind,
                        requested_by_controller_id, expected_controller_epoch
                 FROM cancel_operations
                 WHERE account_id = ?1 AND target_delegation_id = ?2 AND idempotency_key = ?3",
                params![
                    params.account_id,
                    params.target_delegation_id,
                    params.idempotency_key
                ],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                },
            )
            .optional()?;
        if let Some((
            existing_id,
            existing_scope,
            existing_kind,
            existing_ctrl_id,
            existing_epoch,
        )) = existing_idem
        {
            if existing_scope == params.scope.as_str()
                && existing_kind == params.expectation.identity.kind.as_str()
                && existing_ctrl_id == params.expectation.identity.id
                && existing_epoch == params.expected_controller_epoch
            {
                let detail =
                    read_cancel_operation_detail_tx(&tx, &existing_id)?.ok_or_else(|| {
                        DelegationDbError::Internal("cancel operation missing on replay".into())
                    })?;
                let turn_hint = if params.scope == DelegationCancelScope::CurrentTurn {
                    lookup_current_turn_binding_tx(&tx, &root_target, &existing_id, true)?
                        .map(|binding| binding.turn_kind())
                } else {
                    None
                };
                tx.commit()?;
                return Ok(BeginCancelResult::IdempotentHit { detail, turn_hint });
            }
            return Err(DelegationDbError::IdempotencyConflict.into());
        }

        // 4. Target terminal guard for NEW cancel operations
        if root_target.state.is_terminal() {
            return Err(DelegationDbError::AlreadyTerminal.into());
        }

        struct PlannedTarget {
            delegation_id: String,
            outcome: CancelTargetOutcome,
            error_code: Option<&'static str>,
            fenced: bool,
        }

        let mut planned_targets: Vec<PlannedTarget> = Vec::new();
        let mut dispatch_plan: Vec<CancelDispatchItem> = Vec::new();
        let mut immediate_project_ids: Vec<String> = Vec::new();
        let mut cancelled_supplements_count: usize = 0;
        let mut turn_hint: Option<CurrentTurnKind> = None;
        let mut stop_chat_event: Option<(i64, ChatEventRecord)> = None;

        match params.scope {
            DelegationCancelScope::CurrentTurn => {
                // Guard A: Single unsettled current_turn per (account_id, target_delegation_id)
                let has_unsettled_ct: Option<String> = tx
                    .query_row(
                        "SELECT c.cancel_id
                         FROM cancel_operations c
                         JOIN cancel_operation_targets t
                           ON t.cancel_id = c.cancel_id
                          AND t.delegation_id = c.target_delegation_id
                         WHERE c.account_id = ?1
                           AND c.target_delegation_id = ?2
                           AND c.scope = 'current_turn'
                           AND (t.outcome IN ('pending', 'cancelling')
                                OR (t.outcome = 'unconfirmed'
                                    AND t.error_code = 'cancel_unconfirmed'))
                         LIMIT 1",
                        params![params.account_id, root_target.id],
                        |row| row.get(0),
                    )
                    .optional()?;
                if has_unsettled_ct.is_some() {
                    return Err(DelegationDbError::InvalidStateTransition.into());
                }

                // Guard B (D5): No downgrade to current_turn while child/tree is unsettled on D
                let has_unsettled_upgrade: Option<String> = tx
                    .query_row(
                        "SELECT c.cancel_id
                         FROM cancel_operation_targets t
                         JOIN cancel_operations c ON c.cancel_id = t.cancel_id
                         WHERE c.account_id = ?1
                           AND t.delegation_id = ?2
                           AND c.scope IN ('child', 'tree')
                           AND (t.outcome IN ('pending', 'cancelling')
                                OR (t.outcome = 'unconfirmed'
                                    AND t.error_code = 'cancel_unconfirmed'))
                         LIMIT 1",
                        params![params.account_id, root_target.id],
                        |row| row.get(0),
                    )
                    .optional()?;
                if has_unsettled_upgrade.is_some() {
                    return Err(DelegationDbError::InvalidStateTransition.into());
                }

                // Guard C: submitting cannot use current_turn
                if root_target.state == DelegationState::Submitting {
                    return Err(DelegationDbError::InvalidStateTransition.into());
                }

                if root_target.state == DelegationState::Uncertain {
                    planned_targets.push(PlannedTarget {
                        delegation_id: root_target.id.clone(),
                        outcome: CancelTargetOutcome::Unconfirmed,
                        error_code: Some("delegation_uncertain"),
                        fenced: false,
                    });
                } else {
                    let env_status =
                        environment_status_tx(&tx, &root_target.target_environment_id)?;
                    if env_status.as_deref() != Some("active") {
                        planned_targets.push(PlannedTarget {
                            delegation_id: root_target.id.clone(),
                            outcome: CancelTargetOutcome::Unconfirmed,
                            error_code: Some("environment_revoked"),
                            fenced: false,
                        });
                    } else {
                        match live.env_generations.get(&root_target.target_environment_id) {
                            None => {
                                planned_targets.push(PlannedTarget {
                                    delegation_id: root_target.id.clone(),
                                    outcome: CancelTargetOutcome::Unconfirmed,
                                    error_code: Some("environment_offline"),
                                    fenced: false,
                                });
                            }
                            Some(&live_gen)
                                if live_gen != root_target.target_connection_generation =>
                            {
                                planned_targets.push(PlannedTarget {
                                    delegation_id: root_target.id.clone(),
                                    outcome: CancelTargetOutcome::Unconfirmed,
                                    error_code: Some("generation_mismatch"),
                                    fenced: false,
                                });
                            }
                            Some(_) => {
                                verify_child_consistency_tx(
                                    &tx,
                                    &root_target.id,
                                    params.account_id,
                                )?;
                                let child_session_id = root_target
                                    .child_session_id
                                    .as_deref()
                                    .ok_or(DelegationDbError::BindingMismatch)?;

                                // Active chat_requests check (LIMIT 2; >= 2 fails closed)
                                let active_requests: Vec<String> = {
                                    let mut stmt = tx.prepare(
                                        "SELECT r.request_id
                                         FROM chat_requests r
                                         WHERE r.session_id = ?1
                                           AND r.account_id = ?2
                                           AND r.state = 'accepted'
                                           AND NOT EXISTS (SELECT 1 FROM delegations d WHERE d.id=r.attempt_id AND d.child_request_id=r.request_id)
                                           AND NOT EXISTS (
                                               SELECT 1 FROM chat_events e
                                               WHERE e.session_id = r.session_id
                                                 AND e.request_id = r.request_id
                                                 AND e.kind = 'terminal'
                                           )
                                         ORDER BY r.rowid ASC
                                         LIMIT 2",
                                    )?;
                                    stmt.query_map(
                                        params![child_session_id, params.account_id],
                                        |row| row.get(0),
                                    )?
                                    .collect::<Result<Vec<_>, _>>()?
                                };
                                if active_requests.len() >= 2 {
                                    return Err(DelegationDbError::InvalidStateTransition.into());
                                }
                                let (target_request_id, kind) =
                                    if let Some(req_only) = active_requests.into_iter().next() {
                                        (req_only, CurrentTurnKind::Continuation)
                                    } else {
                                        (
                                            root_target.child_request_id.clone(),
                                            CurrentTurnKind::InitialDelegation,
                                        )
                                    };

                                if !live.root_supports_interrupt {
                                    return Err(BeginCancelError::CapabilityUnsupported);
                                }

                                // Guard D (B1-1): Exclusive stop marker ownership
                                let latest_marker: Option<String> = tx
                                    .query_row(
                                        "SELECT kind
                                         FROM chat_events
                                         WHERE session_id = ?1
                                           AND request_id = ?2
                                           AND kind IN ('stop_requested', 'stop_failed', 'terminal')
                                         ORDER BY seq DESC LIMIT 1",
                                        params![child_session_id, target_request_id],
                                        |row| row.get(0),
                                    )
                                    .optional()?;
                                if matches!(
                                    latest_marker.as_deref(),
                                    Some("stop_requested" | "terminal")
                                ) {
                                    return Err(DelegationDbError::InvalidStateTransition.into());
                                }

                                let marker_event_id =
                                    cancel_stop_requested_event_id(params.cancel_id);
                                let chat_event = Store::append_event_with_identity_tx(
                                    &tx,
                                    child_session_id,
                                    &target_request_id,
                                    None,
                                    Some(&marker_event_id),
                                    "stop_requested",
                                    r#"{"kind":"stop_requested"}"#,
                                    now,
                                )
                                .map_err(|err| DelegationDbError::Internal(err.to_string()))?;
                                stop_chat_event = Some((params.account_id, chat_event));
                                turn_hint = Some(kind);
                                planned_targets.push(PlannedTarget {
                                    delegation_id: root_target.id.clone(),
                                    outcome: CancelTargetOutcome::Pending,
                                    error_code: None,
                                    fenced: false,
                                });
                                dispatch_plan.push(CancelDispatchItem::ChatStop {
                                    delegation_id: root_target.id.clone(),
                                    environment_id: root_target.target_environment_id.clone(),
                                    connection_generation: root_target.target_connection_generation,
                                    expected_system_account: root_target
                                        .target_system_account
                                        .clone(),
                                    session_id: child_session_id.to_owned(),
                                    request_id: target_request_id,
                                });
                            }
                        }
                    }
                }
            }
            DelegationCancelScope::Child => {
                cancelled_supplements_count += cancel_queued_supplements_for_delegation_tx(
                    &tx,
                    params.account_id,
                    &root_target.id,
                    now,
                )?;
                match root_target.state {
                    DelegationState::Submitting => {
                        let result_event_id = format!("{}:result", root_target.id);
                        tx.execute(
                            "UPDATE delegations
                             SET state = 'cancelled',
                                 terminal_at = ?1,
                                 result_delivery_state = 'pending',
                                 result_event_id = ?2,
                                 uncertain_reason = NULL,
                                 needs_verification = 0,
                                 updated_at = ?1
                             WHERE id = ?3 AND state = 'submitting'",
                            params![now, result_event_id, root_target.id],
                        )?;
                        immediate_project_ids.push(root_target.id.clone());
                        planned_targets.push(PlannedTarget {
                            delegation_id: root_target.id.clone(),
                            outcome: CancelTargetOutcome::Cancelled,
                            error_code: None,
                            fenced: false,
                        });
                    }
                    DelegationState::Uncertain => {
                        planned_targets.push(PlannedTarget {
                            delegation_id: root_target.id.clone(),
                            outcome: CancelTargetOutcome::Unconfirmed,
                            error_code: Some("delegation_uncertain"),
                            fenced: false,
                        });
                    }
                    DelegationState::Running | DelegationState::Waiting => {
                        let env_status =
                            environment_status_tx(&tx, &root_target.target_environment_id)?;
                        if env_status.as_deref() != Some("active") {
                            planned_targets.push(PlannedTarget {
                                delegation_id: root_target.id.clone(),
                                outcome: CancelTargetOutcome::Unconfirmed,
                                error_code: Some("environment_revoked"),
                                fenced: false,
                            });
                        } else {
                            match live.env_generations.get(&root_target.target_environment_id) {
                                None => {
                                    planned_targets.push(PlannedTarget {
                                        delegation_id: root_target.id.clone(),
                                        outcome: CancelTargetOutcome::Unconfirmed,
                                        error_code: Some("environment_offline"),
                                        fenced: false,
                                    });
                                }
                                Some(&live_gen)
                                    if live_gen != root_target.target_connection_generation =>
                                {
                                    planned_targets.push(PlannedTarget {
                                        delegation_id: root_target.id.clone(),
                                        outcome: CancelTargetOutcome::Unconfirmed,
                                        error_code: Some("generation_mismatch"),
                                        fenced: false,
                                    });
                                }
                                Some(_) => {
                                    verify_child_consistency_tx(
                                        &tx,
                                        &root_target.id,
                                        params.account_id,
                                    )?;
                                    let child_session_id = root_target
                                        .child_session_id
                                        .clone()
                                        .ok_or(DelegationDbError::BindingMismatch)?;
                                    planned_targets.push(PlannedTarget {
                                        delegation_id: root_target.id.clone(),
                                        outcome: CancelTargetOutcome::Pending,
                                        error_code: None,
                                        fenced: false,
                                    });
                                    dispatch_plan.push(CancelDispatchItem::DelegationCancel {
                                        delegation_id: root_target.id.clone(),
                                        environment_id: root_target.target_environment_id.clone(),
                                        connection_generation: root_target
                                            .target_connection_generation,
                                        expected_system_account: root_target
                                            .target_system_account
                                            .clone(),
                                        child_request_id: root_target.child_request_id.clone(),
                                        child_session_id,
                                        scope: DelegationCancelScope::Child,
                                    });
                                }
                            }
                        }
                    }
                    _ => return Err(DelegationDbError::AlreadyTerminal.into()),
                }
            }
            DelegationCancelScope::Tree => {
                // Deterministic BFS starting at root_target (root NEVER fenced;
                // strict descendants fenced by `parent_fenced || is_descendant_taken_over`;
                // fenced subtree pruned without affecting any sibling).
                let all_rows = read_delegation_rows_by_roots_tx(
                    &tx,
                    params.account_id,
                    std::slice::from_ref(&root_target.root_delegation_id),
                )?;
                let mut rows_by_id: HashMap<String, DelegationRecord> =
                    HashMap::with_capacity(all_rows.len());
                let mut children_by_parent: HashMap<String, Vec<String>> = HashMap::new();
                for row in all_rows {
                    if let Some(parent_id) = &row.parent_delegation_id {
                        children_by_parent
                            .entry(parent_id.clone())
                            .or_default()
                            .push(row.id.clone());
                    }
                    rows_by_id.insert(row.id.clone(), row);
                }

                let mut visited: HashSet<String> = HashSet::new();
                let mut queue: VecDeque<(String, bool)> = VecDeque::new();
                visited.insert(root_target.id.clone());
                queue.push_back((root_target.id.clone(), false));

                while let Some((node_id, parent_fenced)) = queue.pop_front() {
                    let Some(node) = rows_by_id.get(&node_id) else {
                        continue;
                    };
                    if node.depth > MAX_DELEGATION_DEPTH {
                        continue;
                    }
                    let is_root = node.id == root_target.id;
                    let node_fenced = !is_root && (parent_fenced || is_descendant_taken_over(node));

                    if let Some(children) = children_by_parent.get(&node.id) {
                        for child_id in children {
                            if visited.insert(child_id.clone()) {
                                queue.push_back((child_id.clone(), node_fenced));
                            }
                        }
                    }

                    if node_fenced {
                        planned_targets.push(PlannedTarget {
                            delegation_id: node.id.clone(),
                            outcome: CancelTargetOutcome::EpochFenced,
                            error_code: Some("epoch_fenced"),
                            fenced: true,
                        });
                        continue;
                    }

                    cancelled_supplements_count += cancel_queued_supplements_for_delegation_tx(
                        &tx,
                        params.account_id,
                        &node.id,
                        now,
                    )?;

                    if node.state.is_terminal() {
                        planned_targets.push(PlannedTarget {
                            delegation_id: node.id.clone(),
                            outcome: CancelTargetOutcome::AlreadyTerminal,
                            error_code: None,
                            fenced: false,
                        });
                    } else if node.state == DelegationState::Submitting {
                        let result_event_id = format!("{}:result", node.id);
                        tx.execute(
                            "UPDATE delegations
                             SET state = 'cancelled',
                                 terminal_at = ?1,
                                 result_delivery_state = 'pending',
                                 result_event_id = ?2,
                                 uncertain_reason = NULL,
                                 needs_verification = 0,
                                 updated_at = ?1
                             WHERE id = ?3 AND state = 'submitting'",
                            params![now, result_event_id, node.id],
                        )?;
                        immediate_project_ids.push(node.id.clone());
                        planned_targets.push(PlannedTarget {
                            delegation_id: node.id.clone(),
                            outcome: CancelTargetOutcome::Cancelled,
                            error_code: None,
                            fenced: false,
                        });
                    } else if node.state == DelegationState::Uncertain {
                        planned_targets.push(PlannedTarget {
                            delegation_id: node.id.clone(),
                            outcome: CancelTargetOutcome::Unconfirmed,
                            error_code: Some("delegation_uncertain"),
                            fenced: false,
                        });
                    } else {
                        let env_status = environment_status_tx(&tx, &node.target_environment_id)?;
                        if env_status.as_deref() != Some("active") {
                            planned_targets.push(PlannedTarget {
                                delegation_id: node.id.clone(),
                                outcome: CancelTargetOutcome::Unconfirmed,
                                error_code: Some("environment_revoked"),
                                fenced: false,
                            });
                        } else {
                            match live.env_generations.get(&node.target_environment_id) {
                                None => {
                                    planned_targets.push(PlannedTarget {
                                        delegation_id: node.id.clone(),
                                        outcome: CancelTargetOutcome::Unconfirmed,
                                        error_code: Some("environment_offline"),
                                        fenced: false,
                                    });
                                }
                                Some(&live_gen)
                                    if live_gen != node.target_connection_generation =>
                                {
                                    planned_targets.push(PlannedTarget {
                                        delegation_id: node.id.clone(),
                                        outcome: CancelTargetOutcome::Unconfirmed,
                                        error_code: Some("generation_mismatch"),
                                        fenced: false,
                                    });
                                }
                                Some(_) => {
                                    match verify_child_consistency_tx(
                                        &tx,
                                        &node.id,
                                        params.account_id,
                                    ) {
                                        Ok(_) => {
                                            let Some(child_session_id) =
                                                node.child_session_id.clone()
                                            else {
                                                if is_root {
                                                    return Err(
                                                        DelegationDbError::BindingMismatch.into()
                                                    );
                                                }
                                                planned_targets.push(PlannedTarget {
                                                    delegation_id: node.id.clone(),
                                                    outcome: CancelTargetOutcome::Failed,
                                                    error_code: Some("binding_mismatch"),
                                                    fenced: false,
                                                });
                                                continue;
                                            };
                                            planned_targets.push(PlannedTarget {
                                                delegation_id: node.id.clone(),
                                                outcome: CancelTargetOutcome::Pending,
                                                error_code: None,
                                                fenced: false,
                                            });
                                            dispatch_plan.push(
                                                CancelDispatchItem::DelegationCancel {
                                                    delegation_id: node.id.clone(),
                                                    environment_id: node
                                                        .target_environment_id
                                                        .clone(),
                                                    connection_generation: node
                                                        .target_connection_generation,
                                                    expected_system_account: node
                                                        .target_system_account
                                                        .clone(),
                                                    child_request_id: node.child_request_id.clone(),
                                                    child_session_id,
                                                    scope: DelegationCancelScope::Tree,
                                                },
                                            );
                                        }
                                        Err(err) => {
                                            if is_root {
                                                return Err(err.into());
                                            }
                                            planned_targets.push(PlannedTarget {
                                                delegation_id: node.id.clone(),
                                                outcome: CancelTargetOutcome::Failed,
                                                error_code: Some(nb01_error_code(&err)),
                                                fenced: false,
                                            });
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        // Enforce non-empty, root-first, unique target set invariant.
        if planned_targets.is_empty() || planned_targets[0].delegation_id != root_target.id {
            return Err(DelegationDbError::InvalidRequest.into());
        }
        let mut unique_ids = HashSet::with_capacity(planned_targets.len());
        for target in &planned_targets {
            if !unique_ids.insert(target.delegation_id.as_str()) {
                return Err(DelegationDbError::InvalidRequest.into());
            }
            validate_cancel_target_error_code(target.error_code)?;
        }

        let outcomes: Vec<CancelTargetOutcome> =
            planned_targets.iter().map(|t| t.outcome).collect();
        let status = aggregate_cancel_status(&outcomes)?;

        tx.execute(
            "INSERT INTO cancel_operations (
                cancel_id, account_id, root_delegation_id, target_delegation_id,
                scope, requested_by_controller_kind, requested_by_controller_id,
                expected_controller_epoch, idempotency_key, status, created_at, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?11)",
            params![
                params.cancel_id,
                params.account_id,
                root_target.root_delegation_id,
                params.target_delegation_id,
                params.scope.as_str(),
                params.expectation.identity.kind.as_str(),
                params.expectation.identity.id,
                params.expected_controller_epoch,
                params.idempotency_key,
                status.as_str(),
                now
            ],
        )?;

        let cancel_requested_payload = serde_json::json!({
            "kind": "cancel_requested",
            "cancel_id": params.cancel_id,
            "scope": params.scope.as_str(),
            "controller_epoch": params.expected_controller_epoch,
        })
        .to_string();

        for target in &planned_targets {
            tx.execute(
                "INSERT INTO cancel_operation_targets
                    (cancel_id, delegation_id, outcome, error_code, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    params.cancel_id,
                    target.delegation_id,
                    target.outcome.as_str(),
                    target.error_code,
                    now
                ],
            )?;
            if !target.fenced {
                append_delegation_event_fifo_tx(
                    &tx,
                    &target.delegation_id,
                    None,
                    None,
                    "cancel_requested",
                    &cancel_requested_payload,
                    now,
                )?;
                if target.outcome != CancelTargetOutcome::Pending {
                    append_cancel_outcome_event_tx(
                        &tx,
                        &target.delegation_id,
                        params.cancel_id,
                        params.scope,
                        target.outcome,
                        target.error_code,
                        now,
                    )?;
                }
            }
        }

        let detail = read_cancel_operation_detail_tx(&tx, params.cancel_id)?.ok_or_else(|| {
            DelegationDbError::Internal("cancel operation missing after insert".into())
        })?;
        tx.commit()?;
        Ok(BeginCancelResult::Created {
            detail,
            turn_hint,
            cancelled_supplements_count,
            dispatch_plan,
            immediate_project_ids,
            stop_chat_event,
        })
    }

    pub(crate) fn read_cancel_operation_detail(
        &self,
        cancel_id: &str,
    ) -> Result<Option<CancelOperationDetail>, DelegationDbError> {
        let conn = self.conn.lock().expect("database mutex poisoned");
        read_cancel_operation_detail_tx(&conn, cancel_id)
    }

    /// Single-target atomic `IMMEDIATE` settlement for Stage 3 wire ACKs and
    /// transport failures. Any failure inside this transaction rolls back the
    /// entire target settlement cleanly.
    pub(crate) fn settle_cancel_operation_target(
        &self,
        cancel_id: &str,
        delegation_id: &str,
        input: CancelTargetSettlementInput,
        now: i64,
    ) -> Result<SettleCancelTargetResult, DelegationDbError> {
        let mut conn = self.conn.lock().expect("database mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let result =
            Self::settle_cancel_operation_target_tx(&tx, cancel_id, delegation_id, input, now)?;
        tx.commit()?;
        Ok(result)
    }

    fn settle_cancel_operation_target_tx(
        tx: &rusqlite::Transaction<'_>,
        cancel_id: &str,
        delegation_id: &str,
        input: CancelTargetSettlementInput,
        now: i64,
    ) -> Result<SettleCancelTargetResult, DelegationDbError> {
        let row: Option<(String, String, Option<String>)> = tx
            .query_row(
                "SELECT c.scope, t.outcome, t.error_code
                 FROM cancel_operation_targets t
                 JOIN cancel_operations c ON c.cancel_id = t.cancel_id
                 WHERE t.cancel_id = ?1 AND t.delegation_id = ?2",
                params![cancel_id, delegation_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        let Some((scope_raw, current_outcome_raw, current_error_code)) = row else {
            return Ok(SettleCancelTargetResult {
                updated: false,
                stop_failed_event: None,
            });
        };
        let scope = parse_cancel_scope_db(&scope_raw)?;
        let current_outcome =
            CancelTargetOutcome::from_db_str(&current_outcome_raw).ok_or_else(|| {
                DelegationDbError::Internal(format!(
                    "invalid cancel target outcome in db: {current_outcome_raw}"
                ))
            })?;
        if !is_target_unsettled(current_outcome, current_error_code.as_deref()) {
            return Ok(SettleCancelTargetResult {
                updated: false,
                stop_failed_event: None,
            });
        }
        let Some(delegation) = read_delegation_tx(tx, delegation_id)? else {
            return Ok(SettleCancelTargetResult {
                updated: false,
                stop_failed_event: None,
            });
        };

        let (new_outcome, new_error_owned, stop_failed_code): (
            CancelTargetOutcome,
            Option<String>,
            Option<&'static str>,
        ) = match input {
            CancelTargetSettlementInput::ChatStopAck(StopOutcome::Accepted) => {
                (CancelTargetOutcome::Cancelling, None, None)
            }
            CancelTargetSettlementInput::ChatStopAck(StopOutcome::NotActive) => {
                let binding = lookup_current_turn_binding_tx(tx, &delegation, cancel_id, false)?;
                match binding {
                    Some(b) if b.is_initial_delegation_turn => match delegation.state {
                        DelegationState::Cancelled => (CancelTargetOutcome::Cancelled, None, None),
                        DelegationState::Succeeded
                        | DelegationState::Failed
                        | DelegationState::Incomplete => {
                            (CancelTargetOutcome::AlreadyTerminal, None, None)
                        }
                        DelegationState::Uncertain => (
                            CancelTargetOutcome::Unconfirmed,
                            Some("delegation_uncertain".to_owned()),
                            Some("not_active"),
                        ),
                        _ => {
                            tracing::warn!(
                                cancel_id = %cancel_id,
                                delegation_id = %delegation_id,
                                "chat_stop_ack(not_active) while initial delegation turn still active"
                            );
                            (
                                CancelTargetOutcome::Failed,
                                Some("invalid_state_transition".to_owned()),
                                Some("not_active"),
                            )
                        }
                    },
                    Some(b) => {
                        let chat_terminal = match delegation.child_session_id.as_deref() {
                            Some(sid) => read_chat_terminal_status_tx(tx, sid, &b.request_id)?,
                            None => None,
                        };
                        match chat_terminal.as_deref() {
                            Some("interrupted") => (CancelTargetOutcome::Cancelled, None, None),
                            Some(_) => (CancelTargetOutcome::AlreadyTerminal, None, None),
                            None if delegation.state == DelegationState::Uncertain => (
                                CancelTargetOutcome::Unconfirmed,
                                Some("delegation_uncertain".to_owned()),
                                Some("not_active"),
                            ),
                            None if delegation.state.is_terminal() => (
                                CancelTargetOutcome::Unconfirmed,
                                Some("already_terminal".to_owned()),
                                Some("not_active"),
                            ),
                            None => {
                                tracing::warn!(
                                    cancel_id = %cancel_id,
                                    delegation_id = %delegation_id,
                                    "chat_stop_ack(not_active) while continuation turn still active"
                                );
                                (
                                    CancelTargetOutcome::Failed,
                                    Some("invalid_state_transition".to_owned()),
                                    Some("not_active"),
                                )
                            }
                        }
                    }
                    None => (
                        CancelTargetOutcome::Failed,
                        Some("invalid_state_transition".to_owned()),
                        None,
                    ),
                }
            }
            CancelTargetSettlementInput::ChatStopAck(StopOutcome::Unauthorized) => (
                CancelTargetOutcome::Failed,
                Some("binding_mismatch".to_owned()),
                Some("unauthorized"),
            ),
            CancelTargetSettlementInput::ChatStopAck(StopOutcome::Conflict) => (
                CancelTargetOutcome::Failed,
                Some("invalid_state_transition".to_owned()),
                Some("conflict"),
            ),
            CancelTargetSettlementInput::ChatStopAck(StopOutcome::Failed) => (
                CancelTargetOutcome::Failed,
                Some("query_failed".to_owned()),
                Some("stop_failed"),
            ),
            CancelTargetSettlementInput::LateChatStopAck(outcome) => match outcome {
                StopOutcome::Accepted => (CancelTargetOutcome::Cancelling, None, None),
                StopOutcome::Unauthorized => (
                    CancelTargetOutcome::Failed,
                    Some("binding_mismatch".to_owned()),
                    Some("unauthorized"),
                ),
                StopOutcome::Conflict => (
                    CancelTargetOutcome::Failed,
                    Some("invalid_state_transition".to_owned()),
                    Some("conflict"),
                ),
                StopOutcome::Failed => (
                    CancelTargetOutcome::Failed,
                    Some("query_failed".to_owned()),
                    Some("stop_failed"),
                ),
                StopOutcome::NotActive => (
                    CancelTargetOutcome::Failed,
                    Some("invalid_state_transition".to_owned()),
                    Some("not_active"),
                ),
            },
            CancelTargetSettlementInput::ChatStopTransportError(failure) => match failure {
                CancelTransportFailure::Timeout => (
                    CancelTargetOutcome::Unconfirmed,
                    Some("cancel_unconfirmed".to_owned()),
                    None,
                ),
                CancelTransportFailure::GenerationMismatch => (
                    CancelTargetOutcome::Unconfirmed,
                    Some("generation_mismatch".to_owned()),
                    Some("target_generation_mismatch"),
                ),
                CancelTransportFailure::Unavailable | CancelTransportFailure::ConcurrencyLimit => (
                    CancelTargetOutcome::Unconfirmed,
                    Some("environment_offline".to_owned()),
                    Some("target_unavailable"),
                ),
                CancelTransportFailure::Mismatch | CancelTransportFailure::InvalidResponse => (
                    CancelTargetOutcome::Unconfirmed,
                    Some("target_unavailable".to_owned()),
                    Some("target_mismatch"),
                ),
            },
            CancelTargetSettlementInput::DelegationCancelAck { outcome, error } => match outcome {
                DelegationCancelAckOutcome::Cancelling => {
                    (CancelTargetOutcome::Cancelling, None, None)
                }
                DelegationCancelAckOutcome::Cancelled => match delegation.state {
                    DelegationState::Cancelled => (CancelTargetOutcome::Cancelled, None, None),
                    DelegationState::Succeeded
                    | DelegationState::Failed
                    | DelegationState::Incomplete => {
                        (CancelTargetOutcome::AlreadyTerminal, None, None)
                    }
                    // NEVER forge terminal from ACK!
                    _ => (CancelTargetOutcome::Cancelling, None, None),
                },
                DelegationCancelAckOutcome::AlreadyTerminal => match delegation.state {
                    DelegationState::Cancelled => (CancelTargetOutcome::Cancelled, None, None),
                    DelegationState::Succeeded
                    | DelegationState::Failed
                    | DelegationState::Incomplete => {
                        (CancelTargetOutcome::AlreadyTerminal, None, None)
                    }
                    // Wait for authoritative terminal event!
                    _ => (CancelTargetOutcome::Cancelling, None, None),
                },
                DelegationCancelAckOutcome::NotFound => match delegation.state {
                    DelegationState::Cancelled => (CancelTargetOutcome::Cancelled, None, None),
                    DelegationState::Succeeded
                    | DelegationState::Failed
                    | DelegationState::Incomplete => {
                        (CancelTargetOutcome::AlreadyTerminal, None, None)
                    }
                    _ => (
                        CancelTargetOutcome::Failed,
                        Some("not_found".to_owned()),
                        None,
                    ),
                },
                DelegationCancelAckOutcome::Rejected => {
                    let err_code = error
                        .filter(|code| is_valid_delegation_error_code(code))
                        .unwrap_or_else(|| "query_failed".to_owned());
                    (CancelTargetOutcome::Failed, Some(err_code), None)
                }
            },
            CancelTargetSettlementInput::DelegationCancelTransportError(failure) => match failure {
                CancelTransportFailure::Timeout => (
                    CancelTargetOutcome::Unconfirmed,
                    Some("cancel_unconfirmed".to_owned()),
                    None,
                ),
                CancelTransportFailure::GenerationMismatch => (
                    CancelTargetOutcome::Unconfirmed,
                    Some("generation_mismatch".to_owned()),
                    None,
                ),
                CancelTransportFailure::Unavailable | CancelTransportFailure::ConcurrencyLimit => (
                    CancelTargetOutcome::Unconfirmed,
                    Some("environment_offline".to_owned()),
                    None,
                ),
                CancelTransportFailure::Mismatch | CancelTransportFailure::InvalidResponse => (
                    CancelTargetOutcome::Failed,
                    Some("query_failed".to_owned()),
                    None,
                ),
            },
        };

        validate_cancel_target_error_code(new_error_owned.as_deref())?;

        // Monotonic guard: do not downgrade `cancelling` back to `unconfirmed(cancel_unconfirmed)`
        // or write duplicate identical transitions.
        if current_outcome == CancelTargetOutcome::Cancelling
            && new_outcome == CancelTargetOutcome::Unconfirmed
            && new_error_owned.as_deref() == Some("cancel_unconfirmed")
        {
            return Ok(SettleCancelTargetResult {
                updated: false,
                stop_failed_event: None,
            });
        }
        if new_outcome == current_outcome && new_error_owned == current_error_code {
            return Ok(SettleCancelTargetResult {
                updated: false,
                stop_failed_event: None,
            });
        }

        tx.execute(
            "UPDATE cancel_operation_targets
             SET outcome = ?1, error_code = ?2, updated_at = ?3
             WHERE cancel_id = ?4 AND delegation_id = ?5",
            params![
                new_outcome.as_str(),
                new_error_owned.as_deref(),
                now,
                cancel_id,
                delegation_id
            ],
        )?;
        recompute_and_update_cancel_operation_status_tx(tx, cancel_id, now)?;
        append_cancel_outcome_event_tx(
            tx,
            delegation_id,
            cancel_id,
            scope,
            new_outcome,
            new_error_owned.as_deref(),
            now,
        )?;
        let stop_failed_event = if scope == DelegationCancelScope::CurrentTurn
            && let Some(code) = stop_failed_code
        {
            write_cancel_stop_failed_if_active_tx(tx, &delegation, cancel_id, code, now)?
        } else {
            None
        };
        Ok(SettleCancelTargetResult {
            updated: true,
            stop_failed_event,
        })
    }

    /// Monotonic late-ACK convergence after a same-generation transport timeout.
    /// ONLY upgrades targets currently in `unconfirmed(cancel_unconfirmed)` whose
    /// delegation matches `(environment_id, connection_generation)` exactly.
    pub(crate) fn apply_late_delegation_cancel_ack(
        &self,
        ack: &DelegationCancelAck,
        now: i64,
    ) -> Result<bool, DelegationDbError> {
        if !validate_delegation_cancel_ack(ack) {
            return Ok(false);
        }
        let mut conn = self.conn.lock().expect("database mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let Some(delegation) = read_delegation_tx(&tx, &ack.delegation_id)? else {
            return Ok(false);
        };
        if delegation.target_environment_id != ack.environment_id
            || delegation.target_connection_generation != ack.connection_generation
        {
            return Ok(false);
        }
        let current: Option<(String, Option<String>)> = tx
            .query_row(
                "SELECT outcome, error_code
                 FROM cancel_operation_targets
                 WHERE cancel_id = ?1 AND delegation_id = ?2",
                params![ack.cancel_id, ack.delegation_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        if !matches!(
            current,
            Some((ref outcome, Some(ref code)))
                if outcome == "unconfirmed" && code == "cancel_unconfirmed"
        ) {
            return Ok(false);
        }
        let settled = Self::settle_cancel_operation_target_tx(
            &tx,
            &ack.cancel_id,
            &ack.delegation_id,
            CancelTargetSettlementInput::DelegationCancelAck {
                outcome: ack.outcome,
                error: ack.error.clone(),
            },
            now,
        )?;
        tx.commit()?;
        Ok(settled.updated)
    }

    /// Monotonic late `chat_stop_ack` convergence for `#114` `current_turn`
    /// cancellations after a same-generation transport timeout. ONLY touches a
    /// single matching `scope = 'current_turn'` target in
    /// `unconfirmed(cancel_unconfirmed)` whose delegation, request, account and
    /// exclusive `cancel:{cancel_id}:stop_requested` marker are still current and
    /// active. Ordinary ADR-0018 `event_id IS NULL` stop markers are never
    /// written or converged.
    pub(crate) fn apply_late_chat_stop_ack(
        &self,
        ack: &ChatStopAck,
        owner: Option<(&str, &str)>,
        now: i64,
    ) -> Result<Option<LateChatStopAckConvergence>, DelegationDbError> {
        if !validate_chat_stop_ack(ack) {
            return Ok(None);
        }
        let mut conn = self.conn.lock().expect("database mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let delegation_id: Option<String> = tx
            .query_row(
                "SELECT id FROM delegations WHERE child_session_id = ?1",
                params![ack.session_id],
                |row| row.get(0),
            )
            .optional()?;
        let Some(delegation_id) = delegation_id else {
            return Ok(None);
        };
        let Some(delegation) = read_delegation_tx(&tx, &delegation_id)? else {
            return Ok(None);
        };
        if delegation.child_session_id.as_deref() != Some(ack.session_id.as_str())
            || delegation.target_environment_id != ack.environment_id
            || delegation.target_connection_generation != ack.connection_generation
            || delegation.target_system_account != ack.expected_system_account
        {
            return Ok(None);
        }
        let cancel_ids: Vec<String> = {
            let mut stmt = tx.prepare(
                "SELECT t.cancel_id
                 FROM cancel_operation_targets t
                 JOIN cancel_operations c ON c.cancel_id = t.cancel_id
                 WHERE t.delegation_id = ?1
                   AND c.scope = 'current_turn'
                   AND t.outcome = 'unconfirmed'
                   AND t.error_code = 'cancel_unconfirmed'
                 ORDER BY c.created_at ASC, t.cancel_id ASC",
            )?;
            stmt.query_map(params![delegation.id], |row| row.get(0))?
                .collect::<Result<Vec<_>, _>>()?
        };
        if cancel_ids.len() != 1 {
            return Ok(None);
        }
        let cancel_id = &cancel_ids[0];
        // A handoff is bound to its original operation, even if a later
        // retry now owns the only timed-out target for this same turn.
        if let Some((expected_cancel, expected_target)) = owner
            && (cancel_id != expected_cancel || delegation.id != expected_target)
        {
            return Ok(None);
        }
        let Some(binding) = lookup_current_turn_binding_tx(&tx, &delegation, cancel_id, false)?
        else {
            return Ok(None);
        };
        if binding.request_id != ack.request_id || !binding.is_marker_still_active {
            return Ok(None);
        }
        let settled = Self::settle_cancel_operation_target_tx(
            &tx,
            cancel_id,
            &delegation.id,
            CancelTargetSettlementInput::LateChatStopAck(ack.outcome),
            now,
        )?;
        if !settled.updated {
            return Ok(None);
        }
        tx.commit()?;
        Ok(Some((delegation.id, settled.stop_failed_event)))
    }

    /// Converge an unsettled continuation-turn `current_turn` cancel operation
    /// when a Daemon `chat_event(Terminal { status })` is newly inserted.
    /// Enforces all 4 B1 1-to-1 ownership invariants; strict no-op otherwise.
    pub(crate) fn converge_current_turn_cancels_on_chat_terminal(
        &self,
        session_id: &str,
        request_id: &str,
        terminal_status: &str,
        now: i64,
    ) -> Result<bool, DelegationDbError> {
        let mut conn = self.conn.lock().expect("database mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let delegation_id: Option<String> = tx
            .query_row(
                "SELECT id FROM delegations WHERE child_session_id = ?1",
                params![session_id],
                |row| row.get(0),
            )
            .optional()?;
        let Some(delegation_id) = delegation_id else {
            return Ok(false);
        };
        let Some(delegation) = read_delegation_tx(&tx, &delegation_id)? else {
            return Ok(false);
        };
        let cancel_id: Option<String> = tx
            .query_row(
                "SELECT t.cancel_id
                 FROM cancel_operation_targets t
                 JOIN cancel_operations c ON c.cancel_id = t.cancel_id
                 WHERE t.delegation_id = ?1
                   AND c.scope = 'current_turn'
                   AND (t.outcome IN ('pending', 'cancelling')
                        OR (t.outcome = 'unconfirmed' AND t.error_code = 'cancel_unconfirmed'))
                 ORDER BY c.created_at ASC, t.cancel_id ASC
                 LIMIT 1",
                params![delegation.id],
                |row| row.get(0),
            )
            .optional()?;
        let Some(cancel_id) = cancel_id else {
            return Ok(false);
        };
        // Condition (i)-(iv): ignore `terminal` rows when checking marker activity
        // because the `terminal` row itself was just inserted right before this call.
        let Some(binding) = lookup_current_turn_binding_tx(&tx, &delegation, &cancel_id, true)?
        else {
            return Ok(false);
        };
        if binding.request_id != request_id
            || binding.is_initial_delegation_turn
            || !binding.is_marker_still_active
        {
            return Ok(false);
        }

        let new_outcome = if terminal_status == "interrupted" {
            CancelTargetOutcome::Cancelled
        } else {
            CancelTargetOutcome::AlreadyTerminal
        };
        tx.execute(
            "UPDATE cancel_operation_targets
             SET outcome = ?1, error_code = NULL, updated_at = ?2
             WHERE cancel_id = ?3 AND delegation_id = ?4",
            params![new_outcome.as_str(), now, cancel_id, delegation.id],
        )?;
        recompute_and_update_cancel_operation_status_tx(&tx, &cancel_id, now)?;
        append_cancel_outcome_event_tx(
            &tx,
            &delegation.id,
            &cancel_id,
            DelegationCancelScope::CurrentTurn,
            new_outcome,
            None,
            now,
        )?;
        tx.commit()?;
        Ok(true)
    }

    /// Minimal persistent next-turn supplement enqueue enforcing NB-01 child
    /// consistency, controller epoch CAS, cross-table child_session binding and
    /// `< 16` active queue limit (#100 base for #116).
    #[allow(clippy::too_many_arguments)]
    pub fn enqueue_delegation_supplement(
        &self,
        queue_id: &str,
        account_id: i64,
        delegation_id: &str,
        child_session_id: &str,
        controller_kind: DelegationPrincipalKind,
        controller_id: &str,
        expected_controller_epoch: i64,
        idempotency_key: &str,
        text: &str,
        now: i64,
    ) -> Result<i64, DelegationDbError> {
        if !is_valid_delegation_id(queue_id)
            || !is_valid_delegation_id(delegation_id)
            || !is_valid_delegation_id(child_session_id)
            || !is_valid_request_key(idempotency_key)
            || !is_valid_delegation_task_text(text)
        {
            return Err(DelegationDbError::InvalidRequest);
        }
        let mut conn = self.conn.lock().expect("database mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let delegation = ensure_delegation_controller_tx(
            &tx,
            delegation_id,
            account_id,
            ControllerExpectation {
                identity: ControllerIdentity {
                    kind: controller_kind,
                    id: controller_id,
                },
                expected_epoch: Some(expected_controller_epoch),
                bearer_token_id: None,
            },
            ControllerGuardOptions {
                reject_terminal: true,
                verify_child_consistency: true,
            },
            now,
        )?;
        if delegation.child_session_id.as_deref() != Some(child_session_id) {
            return Err(DelegationDbError::BindingMismatch);
        }
        let active_queue: i64 = tx.query_row(
            "SELECT COUNT(*) FROM queued_supplements
             WHERE delegation_id = ?1 AND state IN ('queued', 'dispatching', 'uncertain')",
            params![delegation_id],
            |row| row.get(0),
        )?;
        if active_queue >= MAX_QUEUED_SUPPLEMENTS_PER_DELEGATION as i64 {
            return Err(DelegationDbError::QuotaLimitExceeded);
        }
        let next_seq: i64 = tx.query_row(
            "SELECT COALESCE(MAX(seq), 0) + 1 FROM queued_supplements WHERE delegation_id = ?1",
            params![delegation_id],
            |row| row.get(0),
        )?;
        tx.execute(
            "INSERT INTO queued_supplements (
                queue_id, account_id, delegation_id, child_session_id, seq,
                controller_kind, controller_id, controller_epoch, idempotency_key,
                text, state, materialized_request_id, error_code, created_at, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 'queued', NULL, NULL, ?11, ?11)",
            params![
                queue_id,
                account_id,
                delegation_id,
                child_session_id,
                next_seq,
                controller_kind.as_str(),
                controller_id,
                expected_controller_epoch,
                idempotency_key,
                text,
                now
            ],
        )?;
        tx.commit()?;
        Ok(next_seq)
    }

    /// Full #116 transactional supplement enqueue with owner capability, Bearer
    /// dual-scope check, #112 controller epoch CAS (before idempotency & state),
    /// 4-column idempotency replay, terminal/uncertain/submitting/pending-cancel
    /// guards, NB-01 consistency, `< 16` active quota and atomic `supplement_queued`.
    pub(crate) fn enqueue_delegation_supplement_with_controller(
        &self,
        params: EnqueueSupplementParams<'_>,
        now: i64,
    ) -> Result<EnqueueSupplementOutcome, EnqueueSupplementError> {
        if !is_valid_delegation_id(params.queue_id)
            || !is_valid_delegation_id(params.delegation_id)
            || !is_valid_request_key(params.idempotency_key)
            || params.expected_controller_epoch < 1
            || params.text.len() > MAX_QUEUED_SUPPLEMENT_TEXT_BYTES
            || !is_valid_delegation_task_text(params.text)
        {
            return Err(DelegationDbError::InvalidRequest.into());
        }
        #[cfg(test)]
        self.run_control_authorization_hook();
        let mut conn = self.conn.lock().expect("database mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;

        // 1. Live owner & Bearer dual-scope capability check (403 strictly before 404).
        check_owner_has_capability_tx(&tx, params.account_id, Capability::Delegation)?;
        if let Some(token_id) = params.expectation.bearer_token_id {
            Self::authorize_bearer_control_tx(
                &tx,
                params.account_id,
                Some(BearerControlAuth {
                    token_id,
                    capabilities: vec![Capability::Delegation, Capability::WriteSessions],
                }),
                now,
            )?;
        }

        // 2. Owner isolation (404) & #112 controller epoch CAS (409) strictly BEFORE
        // idempotency lookup or terminal/state checks.
        let delegation = ensure_delegation_controller_tx(
            &tx,
            params.delegation_id,
            params.account_id,
            params.expectation,
            ControllerGuardOptions {
                reject_terminal: false,
                verify_child_consistency: false,
            },
            now,
        )?;

        // 3. Idempotency lookup using unique index (account_id, delegation_id, idempotency_key)
        // with 4-column fingerprint (text, controller_kind, controller_id, controller_epoch).
        struct ExistingQueuedRow {
            queue_id: String,
            child_session_id: String,
            seq: i64,
            controller_kind: String,
            controller_id: String,
            controller_epoch: i64,
            text: String,
            state: String,
            error_code: Option<String>,
            materialized_request_id: Option<String>,
            created_at: i64,
            updated_at: i64,
        }
        let existing: Option<ExistingQueuedRow> = tx
            .query_row(
                "SELECT queue_id, child_session_id, seq, controller_kind, controller_id,
                        controller_epoch, text, state, error_code, materialized_request_id,
                        created_at, updated_at
                 FROM queued_supplements
                 WHERE account_id = ?1 AND delegation_id = ?2 AND idempotency_key = ?3",
                params![
                    params.account_id,
                    params.delegation_id,
                    params.idempotency_key
                ],
                |row| {
                    Ok(ExistingQueuedRow {
                        queue_id: row.get(0)?,
                        child_session_id: row.get(1)?,
                        seq: row.get(2)?,
                        controller_kind: row.get(3)?,
                        controller_id: row.get(4)?,
                        controller_epoch: row.get(5)?,
                        text: row.get(6)?,
                        state: row.get(7)?,
                        error_code: row.get(8)?,
                        materialized_request_id: row.get(9)?,
                        created_at: row.get(10)?,
                        updated_at: row.get(11)?,
                    })
                },
            )
            .optional()?;
        if let Some(existing) = existing {
            if existing.text != params.text
                || existing.controller_kind != params.expectation.identity.kind.as_str()
                || existing.controller_id != params.expectation.identity.id
                || existing.controller_epoch != params.expected_controller_epoch
            {
                return Err(DelegationDbError::IdempotencyConflict.into());
            }
            tx.commit()?;
            return Ok(EnqueueSupplementOutcome {
                delegation_id: delegation.id,
                child_session_id: existing.child_session_id,
                record: DelegationQueuedSupplementRecord {
                    queue_id: existing.queue_id,
                    seq: existing.seq,
                    state: existing.state,
                    text: existing.text,
                    controller_epoch: existing.controller_epoch,
                    error_code: existing.error_code,
                    materialized_request_id: existing.materialized_request_id,
                    created_at: existing.created_at,
                    updated_at: existing.updated_at,
                },
                idempotent_replay: true,
            });
        }

        // 4. New key state checks (D1 Option A: terminal -> 409 already_terminal).
        if delegation.state.is_terminal() {
            return Err(DelegationDbError::AlreadyTerminal.into());
        }
        if delegation.state == DelegationState::Uncertain || delegation.needs_verification {
            return Err(EnqueueSupplementError::DelegationUncertain);
        }
        if delegation.state == DelegationState::Submitting || delegation.child_session_id.is_none()
        {
            return Err(DelegationDbError::BindingMismatch.into());
        }
        if !matches!(
            delegation.state,
            DelegationState::Running | DelegationState::Waiting
        ) {
            return Err(DelegationDbError::InvalidStateTransition.into());
        }
        if has_unsettled_child_or_tree_cancel_tx(&tx, params.account_id, &delegation.id)? {
            return Err(DelegationDbError::InvalidStateTransition.into());
        }

        // 5. NB-01 4-table consistency check.
        let verified = verify_child_consistency_tx(&tx, &delegation.id, params.account_id)?;
        let Some(child_session_id) = verified.child_session_id else {
            return Err(DelegationDbError::BindingMismatch.into());
        };

        // 6. Active queue limit (< 16 across queued/dispatching/uncertain).
        let active_queue: i64 = tx.query_row(
            "SELECT COUNT(*) FROM queued_supplements
             WHERE delegation_id = ?1 AND state IN ('queued', 'dispatching', 'uncertain')",
            params![delegation.id],
            |row| row.get(0),
        )?;
        if active_queue >= MAX_QUEUED_SUPPLEMENTS_PER_DELEGATION as i64 {
            return Err(DelegationDbError::QuotaLimitExceeded.into());
        }

        // 7. Monotonic sequence allocation + atomic INSERT + supplement_queued event.
        let next_seq: i64 = tx.query_row(
            "SELECT COALESCE(MAX(seq), 0) + 1 FROM queued_supplements WHERE delegation_id = ?1",
            params![delegation.id],
            |row| row.get(0),
        )?;
        tx.execute(
            "INSERT INTO queued_supplements (
                queue_id, account_id, delegation_id, child_session_id, seq,
                controller_kind, controller_id, controller_epoch, idempotency_key,
                text, state, materialized_request_id, error_code, created_at, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 'queued', NULL, NULL, ?11, ?11)",
            params![
                params.queue_id,
                params.account_id,
                delegation.id,
                child_session_id,
                next_seq,
                params.expectation.identity.kind.as_str(),
                params.expectation.identity.id,
                params.expected_controller_epoch,
                params.idempotency_key,
                params.text,
                now
            ],
        )?;
        let payload = serde_json::json!({
            "kind": "supplement_queued",
            "queue_id": params.queue_id,
            "seq": next_seq,
            "controller_epoch": params.expected_controller_epoch,
        })
        .to_string();
        append_delegation_event_fifo_tx(
            &tx,
            &delegation.id,
            None,
            None,
            "supplement_queued",
            &payload,
            now,
        )?;
        tx.commit()?;
        Ok(EnqueueSupplementOutcome {
            delegation_id: delegation.id,
            child_session_id,
            record: DelegationQueuedSupplementRecord {
                queue_id: params.queue_id.to_owned(),
                seq: next_seq,
                state: "queued".to_owned(),
                text: params.text.to_owned(),
                controller_epoch: params.expected_controller_epoch,
                error_code: None,
                materialized_request_id: None,
                created_at: now,
                updated_at: now,
            },
            idempotent_replay: false,
        })
    }

    pub(crate) fn find_delegation_by_id_internal(
        &self,
        delegation_id: &str,
    ) -> Result<Option<DelegationRecord>, DelegationDbError> {
        let conn = self.conn.lock().expect("database mutex poisoned");
        Ok(read_delegation_tx(&conn, delegation_id)?)
    }

    pub(crate) fn delegation_has_claimable_queued_supplement(
        &self,
        delegation_id: &str,
    ) -> Result<bool, DelegationDbError> {
        let conn = self.conn.lock().expect("database mutex poisoned");
        let Some(delegation) = read_delegation_tx(&conn, delegation_id)? else {
            return Ok(false);
        };
        if delegation.state != DelegationState::Succeeded
            || delegation.needs_verification
            || delegation.result_delivery_state != DelegationResultDeliveryState::Delivered
        {
            return Ok(false);
        }
        Ok(has_claimable_queued_supplement_tx(&conn, &delegation)?)
    }

    /// Atomic FIFO head claim enforcing G1–G7 inside a single IMMEDIATE transaction.
    /// Must be invoked inside `TargetBroker::with_generation_gate` so `live_generation`
    /// is synchronized with Presence/Broker (lock order: generation_gate -> SQLite tx).
    pub(crate) fn claim_next_queued_supplement(
        &self,
        delegation_id: &str,
        live_generation: u64,
        attempt_id: &str,
        now: i64,
    ) -> Result<Option<ClaimedSupplementDispatch>, DelegationDbError> {
        let mut conn = self.conn.lock().expect("database mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;

        let Some(delegation) = read_delegation_tx(&tx, delegation_id)? else {
            tx.commit()?;
            return Ok(None);
        };

        // G1: Defensive stale-epoch invalidation (never dispatches old-epoch items).
        tx.execute(
            "UPDATE queued_supplements
             SET state = 'epoch_invalidated', error_code = NULL, updated_at = ?1
             WHERE account_id = ?2 AND delegation_id = ?3
               AND state = 'queued' AND controller_epoch != ?4",
            params![
                now,
                delegation.account_id,
                delegation_id,
                delegation.controller_epoch
            ],
        )?;

        // G2: FIFO head blocker (`dispatching` or `uncertain` strictly blocks subsequent items).
        let head_blocked: i64 = tx.query_row(
            "SELECT EXISTS(
                 SELECT 1 FROM queued_supplements
                 WHERE delegation_id = ?1 AND state IN ('dispatching', 'uncertain')
             )",
            params![delegation_id],
            |row| row.get(0),
        )?;
        if head_blocked != 0 {
            tx.commit()?;
            return Ok(None);
        }

        // G3: Initial delegation turn must be authoritatively Succeeded with parent Delivered.
        if delegation.state != DelegationState::Succeeded
            || delegation.needs_verification
            || delegation.result_delivery_state != DelegationResultDeliveryState::Delivered
        {
            tx.commit()?;
            return Ok(None);
        }

        // G4: Strict target_connection_generation fencing + NB-01 4-table consistency.
        if delegation.target_connection_generation != live_generation {
            tx.commit()?;
            return Ok(None);
        }
        let delegation =
            match verify_child_consistency_tx(&tx, delegation_id, delegation.account_id) {
                Ok(d) => d,
                Err(_) => {
                    tx.commit()?;
                    return Ok(None);
                }
            };
        let Some(child_session_id) = delegation.child_session_id.clone() else {
            tx.commit()?;
            return Ok(None);
        };

        // G5: Child session recovery health check (`needs_verification` / `continuation_unavailable`).
        if child_session_recovery_blocked_tx(&tx, &child_session_id)? {
            tx.commit()?;
            return Ok(None);
        }

        // G6: No active/uncertain chat_requests; latest request (`ORDER BY rowid DESC LIMIT 1`,
        // relying on append-only monotonic SQLite rowid on `chat_requests`) must be `accepted`
        // with authoritative `chat_events(kind='terminal', status='succeeded')`.
        let active_or_uncertain_req: i64 = tx.query_row(
            "SELECT EXISTS(
                 SELECT 1 FROM chat_requests r
                 WHERE r.session_id = ?1
                   AND (
                       r.state IN ('submitting', 'uncertain')
                       OR (
                           r.state = 'accepted'
                           AND NOT EXISTS (
                               SELECT 1 FROM chat_events e
                               WHERE e.session_id = r.session_id
                                 AND e.request_id = r.request_id
                                 AND e.kind = 'terminal'
                           )
                       )
                   )
             )",
            params![child_session_id],
            |row| row.get(0),
        )?;
        if active_or_uncertain_req != 0 {
            tx.commit()?;
            return Ok(None);
        }
        let latest_req: Option<(String, String)> = tx
            .query_row(
                "SELECT request_id, state FROM chat_requests
                 WHERE session_id = ?1 ORDER BY rowid DESC LIMIT 1",
                params![child_session_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        if let Some((latest_req_id, latest_state)) = latest_req
            && (latest_state != "accepted"
                || !request_has_succeeded_terminal_tx(&tx, &child_session_id, &latest_req_id)?)
        {
            tx.commit()?;
            return Ok(None);
        }

        // G7: Select FIFO head (`seq ASC LIMIT 1`) and verify exact binding.
        let head: Option<(String, i64, String, String, i64, String)> = tx
            .query_row(
                "SELECT queue_id, seq, delegation_id, child_session_id, controller_epoch, text
                 FROM queued_supplements
                 WHERE account_id = ?1 AND delegation_id = ?2 AND state = 'queued'
                 ORDER BY seq ASC LIMIT 1",
                params![delegation.account_id, delegation_id],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                    ))
                },
            )
            .optional()?;
        let Some((queue_id, seq, row_delegation_id, row_child_sid, row_epoch, text)) = head else {
            tx.commit()?;
            return Ok(None);
        };
        if row_delegation_id != delegation.id
            || row_child_sid != child_session_id
            || row_epoch != delegation.controller_epoch
        {
            tx.commit()?;
            return Ok(None);
        }

        let materialized_request_id = format!("req_{queue_id}");
        if !is_valid_chat_request_id(&materialized_request_id) {
            return Err(DelegationDbError::InvalidRequest);
        }
        let already_exists: i64 = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM chat_requests WHERE request_id = ?1)",
            params![materialized_request_id],
            |row| row.get(0),
        )?;
        if already_exists != 0 {
            return Err(DelegationDbError::RequestKeyConflict);
        }

        // Atomic two-table transition: INSERT chat_requests('submitting') + UPDATE queued_supplements('dispatching').
        tx.execute(
            "INSERT INTO chat_requests
                (request_id, session_id, account_id, environment_id, instance_id,
                 directory, canonical_directory, provider_id, model_id, variant,
                 text, references_json, state, error, attempt_id, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, '[]', 'submitting', NULL, ?12, ?13, ?13)",
            params![
                materialized_request_id,
                child_session_id,
                delegation.account_id,
                delegation.target_environment_id,
                delegation.target_instance_id,
                delegation.target_directory,
                delegation.target_canonical_directory,
                delegation.target_provider_id,
                delegation.target_model_id,
                delegation.target_variant,
                text,
                attempt_id,
                now,
            ],
        )?;
        let changed = tx.execute(
            "UPDATE queued_supplements
             SET state = 'dispatching',
                 materialized_request_id = ?1,
                 error_code = NULL,
                 updated_at = ?2
             WHERE queue_id = ?3 AND delegation_id = ?4 AND state = 'queued'",
            params![materialized_request_id, now, queue_id, delegation_id],
        )?;
        if changed != 1 {
            return Err(DelegationDbError::InvalidStateTransition);
        }
        tx.commit()?;
        Ok(Some(ClaimedSupplementDispatch {
            delegation,
            child_session_id,
            queue_id,
            seq,
            text,
            materialized_request_id,
            attempt_id: attempt_id.to_owned(),
            live_generation,
        }))
    }

    /// Settle a `dispatching` (or `uncertain`) supplement as `materialized` on
    /// `ChatAck(ok=true)`, writing `supplement_materialized` strictly once.
    pub(crate) fn settle_dispatching_supplement_materialized(
        &self,
        queue_id: &str,
        request_id: &str,
        delegation_id: &str,
        account_id: i64,
        attempt_id: &str,
        now: i64,
    ) -> Result<bool, DelegationDbError> {
        let mut conn = self.conn.lock().expect("database mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "UPDATE chat_requests
             SET state = 'accepted', error = NULL, updated_at = ?1
             WHERE request_id = ?2 AND account_id = ?3 AND attempt_id = ?4
               AND state IN ('submitting', 'uncertain')",
            params![now, request_id, account_id, attempt_id],
        )?;
        let seq: Option<i64> = tx
            .query_row(
                "SELECT seq FROM queued_supplements
                 WHERE queue_id = ?1 AND delegation_id = ?2 AND account_id = ?3
                   AND materialized_request_id = ?4
                   AND state IN ('dispatching', 'uncertain')",
                params![queue_id, delegation_id, account_id, request_id],
                |row| row.get(0),
            )
            .optional()?;
        let changed = tx.execute(
            "UPDATE queued_supplements
             SET state = 'materialized', error_code = NULL, updated_at = ?1
             WHERE queue_id = ?2 AND delegation_id = ?3 AND account_id = ?4
               AND materialized_request_id = ?5
               AND state IN ('dispatching', 'uncertain')",
            params![now, queue_id, delegation_id, account_id, request_id],
        )?;
        if changed == 1
            && let Some(seq) = seq
        {
            let payload = serde_json::json!({
                "kind": "supplement_materialized",
                "queue_id": queue_id,
                "seq": seq,
                "materialized_request_id": request_id,
            })
            .to_string();
            append_delegation_event_fifo_tx(
                &tx,
                delegation_id,
                None,
                None,
                "supplement_materialized",
                &payload,
                now,
            )?;
        }
        tx.commit()?;
        Ok(changed == 1)
    }

    /// Settle a `dispatching` supplement to `failed` on explicit non-ambiguous
    /// `ChatAck(ok=false)`. Never overwrites an already-materialized row.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn settle_dispatching_supplement_failed(
        &self,
        queue_id: &str,
        request_id: &str,
        account_id: i64,
        attempt_id: &str,
        chat_error: &str,
        delegation_error: &str,
        now: i64,
    ) -> Result<bool, DelegationDbError> {
        if !is_valid_delegation_error_code(delegation_error) {
            return Err(DelegationDbError::InvalidRequest);
        }
        let mut conn = self.conn.lock().expect("database mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        // Only the live attempt can reject the session bound to this queue item.
        let Some(session_id) = tx
            .query_row(
                "UPDATE chat_requests
                 SET state = 'failed', error = ?1, updated_at = ?2
                 WHERE request_id = ?3 AND account_id = ?4 AND attempt_id = ?5
                   AND state = 'submitting'
                 RETURNING session_id",
                params![chat_error, now, request_id, account_id, attempt_id],
                |row| row.get::<_, String>(0),
            )
            .optional()?
        else {
            return Ok(false);
        };
        let changed = tx.execute(
            "UPDATE queued_supplements
             SET state = 'failed', error_code = ?1, updated_at = ?2
             WHERE queue_id = ?3 AND account_id = ?4
               AND materialized_request_id = ?5 AND child_session_id = ?6
               AND state = 'dispatching'",
            params![
                delegation_error,
                now,
                queue_id,
                account_id,
                request_id,
                session_id
            ],
        )?;
        if changed != 1 {
            tx.rollback()?;
            return Ok(false);
        }
        if matches!(
            chat_error,
            "session_mapping_missing" | "session_binding_changed"
        ) {
            Self::mark_session_continuation_unavailable_tx(&tx, &session_id, chat_error, now)?;
        }
        tx.commit()?;
        Ok(true)
    }

    /// Settle a `dispatching` supplement to `uncertain` on timeout, disconnect,
    /// generation mismatch, `request_in_progress`/`request_unverified`, or Guard Drop.
    /// Never overwrites an already-materialized row.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn settle_dispatching_supplement_uncertain(
        &self,
        queue_id: &str,
        request_id: &str,
        account_id: i64,
        attempt_id: &str,
        chat_error: &str,
        delegation_error: &str,
        now: i64,
    ) -> Result<bool, DelegationDbError> {
        if !is_valid_delegation_error_code(delegation_error) {
            return Err(DelegationDbError::InvalidRequest);
        }
        let mut conn = self.conn.lock().expect("database mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "UPDATE chat_requests
             SET state = 'uncertain', error = ?1, updated_at = ?2
             WHERE request_id = ?3 AND account_id = ?4 AND attempt_id = ?5
               AND state = 'submitting'",
            params![chat_error, now, request_id, account_id, attempt_id],
        )?;
        let changed = tx.execute(
            "UPDATE queued_supplements
             SET state = 'uncertain', error_code = ?1, updated_at = ?2
             WHERE queue_id = ?3 AND account_id = ?4
               AND materialized_request_id = ?5
               AND state = 'dispatching'",
            params![delegation_error, now, queue_id, account_id, request_id],
        )?;
        tx.commit()?;
        Ok(changed == 1)
    }

    /// Strictly-bound convergence helper invoked after `append_chat_event` returns
    /// `Inserted` (any event) or `Duplicate` (terminal succeeded).
    ///
    /// - Verifies strict bindings across `chat_requests`, `delegations`,
    ///   `queued_supplements`, `child_session_id`, `account_id`, `environment_id`,
    ///   `controller_epoch`, and NB-01 consistency.
    /// - On `Duplicate`, only reads persisted authoritative `chat_events` (never
    ///   rewrites or appends `chat_events`, never resends `q1`).
    /// - Only the first conditional `dispatching|uncertain -> materialized` update
    ///   writes the unique `supplement_materialized` event in the same IMMEDIATE tx.
    /// - Computes whether a follow-up materialization signal should be emitted after
    ///   the caller commits and releases `generation_gate`.
    pub(crate) fn converge_uncertain_supplement_on_chat_event(
        &self,
        connection_environment_id: &str,
        session_id: &str,
        request_id: &str,
        is_duplicate: bool,
        is_succeeded_terminal: bool,
        now: i64,
    ) -> Result<Option<SupplementConvergenceOutcome>, DelegationDbError> {
        if is_duplicate && !is_succeeded_terminal {
            return Ok(None);
        }
        let mut conn = self.conn.lock().expect("database mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;

        // 1. Verify persisted chat_requests binding.
        let req_row: Option<(i64, String, String)> = tx
            .query_row(
                "SELECT account_id, environment_id, state
                 FROM chat_requests
                 WHERE request_id = ?1 AND session_id = ?2",
                params![request_id, session_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        let Some((req_account_id, req_env_id, req_state)) = req_row else {
            tx.commit()?;
            return Ok(None);
        };
        if req_env_id != connection_environment_id || req_state == "failed" {
            tx.commit()?;
            return Ok(None);
        }

        // 2. Verify delegation binding for this child_session_id.
        let delegation_id: Option<String> = tx
            .query_row(
                "SELECT id FROM delegations WHERE child_session_id = ?1",
                params![session_id],
                |row| row.get(0),
            )
            .optional()?;
        let Some(delegation_id) = delegation_id else {
            tx.commit()?;
            return Ok(None);
        };
        let Some(delegation) = read_delegation_tx(&tx, &delegation_id)? else {
            tx.commit()?;
            return Ok(None);
        };
        if delegation.account_id != req_account_id
            || delegation.target_environment_id != connection_environment_id
            || delegation.child_session_id.as_deref() != Some(session_id)
        {
            tx.commit()?;
            return Ok(None);
        }

        // 3. Verify queued_supplements strict 1-to-1 materialized_request_id binding.
        let q_row: Option<(String, i64, i64, String, String, i64, String)> = tx
            .query_row(
                "SELECT queue_id, seq, account_id, delegation_id, child_session_id,
                        controller_epoch, state
                 FROM queued_supplements
                 WHERE materialized_request_id = ?1",
                params![request_id],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                        row.get(6)?,
                    ))
                },
            )
            .optional()?;
        let Some((
            queue_id,
            seq,
            q_account_id,
            q_delegation_id,
            q_child_session_id,
            q_epoch,
            q_state,
        )) = q_row
        else {
            tx.commit()?;
            return Ok(None);
        };
        if q_account_id != delegation.account_id
            || q_account_id != req_account_id
            || q_delegation_id != delegation.id
            || q_child_session_id != session_id
            || q_epoch != delegation.controller_epoch
        {
            tx.commit()?;
            return Ok(None);
        }
        if verify_child_consistency_tx(&tx, &delegation.id, delegation.account_id).is_err() {
            tx.commit()?;
            return Ok(None);
        }

        // 4. Verify persisted authoritative chat_events fact (strictly required on Duplicate).
        let has_succeeded_terminal =
            request_has_succeeded_terminal_tx(&tx, session_id, request_id)?;
        if is_duplicate && !has_succeeded_terminal {
            tx.commit()?;
            return Ok(None);
        }
        if !is_duplicate {
            let has_any_event: i64 = tx.query_row(
                "SELECT EXISTS(
                     SELECT 1 FROM chat_events
                     WHERE session_id = ?1 AND request_id = ?2
                 )",
                params![session_id, request_id],
                |row| row.get(0),
            )?;
            if has_any_event == 0 {
                tx.commit()?;
                return Ok(None);
            }
        }

        // 5. Conditional first convergence: `dispatching|uncertain -> materialized`
        // + `chat_requests(submitting|uncertain -> accepted)` + unique event.
        let mut converged_to_materialized = false;
        if matches!(q_state.as_str(), "dispatching" | "uncertain") {
            tx.execute(
                "UPDATE chat_requests
                 SET state = 'accepted', error = NULL, updated_at = ?1
                 WHERE request_id = ?2 AND session_id = ?3 AND account_id = ?4
                   AND state IN ('submitting', 'uncertain')",
                params![now, request_id, session_id, delegation.account_id],
            )?;
            let changed = tx.execute(
                "UPDATE queued_supplements
                 SET state = 'materialized', error_code = NULL, updated_at = ?1
                 WHERE queue_id = ?2 AND delegation_id = ?3 AND account_id = ?4
                   AND materialized_request_id = ?5
                   AND state IN ('dispatching', 'uncertain')",
                params![
                    now,
                    queue_id,
                    delegation.id,
                    delegation.account_id,
                    request_id
                ],
            )?;
            if changed == 1 {
                converged_to_materialized = true;
                let payload = serde_json::json!({
                    "kind": "supplement_materialized",
                    "queue_id": queue_id,
                    "seq": seq,
                    "materialized_request_id": request_id,
                })
                .to_string();
                append_delegation_event_fifo_tx(
                    &tx,
                    &delegation.id,
                    None,
                    None,
                    "supplement_materialized",
                    &payload,
                    now,
                )?;
            }
        } else if q_state != "materialized" {
            // Failed / cancelled / epoch_invalidated / queued rows are never converged here.
            tx.commit()?;
            return Ok(None);
        }

        // 6. Determine whether to emit a post-commit follow-up materialization signal.
        // Strictly-bound succeeded terminal Duplicate still schedules follow-up when
        // the head is already `materialized` (or just converged), parent delivery is
        // complete, child session is not recovery-blocked, and a same-epoch claimable
        // queued item exists (closes the post-commit / pre-spawn crash window).
        // Deduplication is enforced by unique `supplement_materialized` writes,
        // `MATERIALIZE_IN_FLIGHT` singleflight, and claim tx G2/G6.
        let latest_req_id: Option<String> = tx
            .query_row(
                "SELECT request_id FROM chat_requests
                 WHERE session_id = ?1 ORDER BY rowid DESC LIMIT 1",
                params![session_id],
                |row| row.get(0),
            )
            .optional()?;
        let recovery_blocked = child_session_recovery_blocked_tx(&tx, session_id)?;
        let should_schedule_followup = is_succeeded_terminal
            && has_succeeded_terminal
            && !recovery_blocked
            && latest_req_id.as_deref() == Some(request_id)
            && delegation.state == DelegationState::Succeeded
            && !delegation.needs_verification
            && delegation.result_delivery_state == DelegationResultDeliveryState::Delivered
            && has_claimable_queued_supplement_tx(&tx, &delegation)?;

        tx.commit()?;
        Ok(Some(SupplementConvergenceOutcome {
            delegation_id: delegation.id,
            target_connection_generation: delegation.target_connection_generation,
            converged_to_materialized,
            recovery_blocked,
            should_schedule_followup,
        }))
    }

    /// Reconcile `target_connection_generation` for a terminal `succeeded`
    /// delegation whose child session completed a valid `chat_sync_done(Synced)`.
    /// Strictly NEVER touches non-terminal delegations (owned exclusively by #108
    /// `apply_delegation_sync_done`).
    pub(crate) fn reconcile_succeeded_delegation_generation_on_chat_sync(
        &self,
        connection_environment_id: &str,
        connection_system_account: &str,
        generation: u64,
        child_session_id: &str,
        now: i64,
    ) -> Result<Option<String>, DelegationDbError> {
        let gen_i64 = i64::try_from(generation).map_err(|_| DelegationDbError::InvalidRequest)?;
        let mut conn = self.conn.lock().expect("database mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;

        let delegation_id: Option<String> = tx
            .query_row(
                "SELECT id FROM delegations
                 WHERE child_session_id = ?1
                   AND target_environment_id = ?2
                   AND target_system_account = ?3",
                params![
                    child_session_id,
                    connection_environment_id,
                    connection_system_account
                ],
                |row| row.get(0),
            )
            .optional()?;
        let Some(delegation_id) = delegation_id else {
            tx.commit()?;
            return Ok(None);
        };
        let Some(delegation) = read_delegation_tx(&tx, &delegation_id)? else {
            tx.commit()?;
            return Ok(None);
        };
        if delegation.state != DelegationState::Succeeded
            || delegation.needs_verification
            || delegation.result_delivery_state != DelegationResultDeliveryState::Delivered
            || generation < delegation.target_connection_generation
        {
            tx.commit()?;
            return Ok(None);
        }
        if child_session_recovery_blocked_tx(&tx, child_session_id)? {
            tx.commit()?;
            return Ok(None);
        }
        if verify_child_consistency_tx(&tx, &delegation.id, delegation.account_id).is_err() {
            tx.commit()?;
            return Ok(None);
        }
        if generation > delegation.target_connection_generation {
            tx.execute(
                "UPDATE delegations
                 SET target_connection_generation = ?1, updated_at = ?2
                 WHERE id = ?3
                   AND state = 'succeeded'
                   AND needs_verification = 0
                   AND result_delivery_state = 'delivered'
                   AND target_connection_generation < ?1",
                params![gen_i64, now, delegation.id],
            )?;
        }
        tx.commit()?;
        Ok(Some(delegation.id))
    }

    /// Read-only projection page of root delegations anchored to a chat session,
    /// keyset-paginated by immutable `(created_at, id)` and owner-scoped.
    /// Returns `None` when the session does not exist for this owner.
    pub(crate) fn delegation_roots_for_session_page(
        &self,
        session_id: &str,
        account_id: i64,
        after: Option<(i64, String)>,
        limit: usize,
    ) -> Result<Option<DelegationRootsPage>, DelegationDbError> {
        let limit_i64 = i64::try_from(limit)
            .ok()
            .filter(|value| (1..=100).contains(value))
            .ok_or(DelegationDbError::InvalidRequest)?;
        let mut conn = self.conn.lock().expect("database mutex poisoned");
        let tx = conn.transaction()?;
        let session_exists: i64 = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM chat_sessions WHERE id = ?1 AND account_id = ?2)",
            params![session_id, account_id],
            |row| row.get(0),
        )?;
        if session_exists == 0 {
            tx.commit()?;
            return Ok(None);
        }
        let fetch_limit = limit_i64.saturating_add(1);
        let roots = if let Some((created_at, id)) = after {
            let sql = format!(
                "{DELEGATION_SELECT}
                 WHERE account_id = ?1
                   AND parent_session_id = ?2
                   AND parent_delegation_id IS NULL
                   AND (created_at > ?3 OR (created_at = ?3 AND id > ?4))
                 ORDER BY created_at ASC, id ASC
                 LIMIT ?5"
            );
            let mut stmt = tx.prepare(&sql)?;
            stmt.query_map(
                params![account_id, session_id, created_at, id, fetch_limit],
                read_delegation_row,
            )?
            .collect::<Result<Vec<_>, _>>()?
        } else {
            let sql = format!(
                "{DELEGATION_SELECT}
                 WHERE account_id = ?1
                   AND parent_session_id = ?2
                   AND parent_delegation_id IS NULL
                 ORDER BY created_at ASC, id ASC
                 LIMIT ?3"
            );
            let mut stmt = tx.prepare(&sql)?;
            stmt.query_map(
                params![account_id, session_id, fetch_limit],
                read_delegation_row,
            )?
            .collect::<Result<Vec<_>, _>>()?
        };
        let has_more = roots.len() > limit;
        let mut page_root_records = roots;
        page_root_records.truncate(limit);
        let root_ids: Vec<String> = page_root_records
            .iter()
            .map(|record| record.id.clone())
            .collect();
        let tree_rows = read_delegation_rows_by_roots_tx(&tx, account_id, &root_ids)?;
        let queued_by_delegation =
            read_queued_supplements_for_roots_tx(&tx, account_id, &root_ids)?;
        let cancels_by_delegation =
            read_cancel_operations_for_roots_tx(&tx, account_id, &root_ids)?;
        let page_roots = build_delegation_read_roots(
            &root_ids,
            &tree_rows,
            &queued_by_delegation,
            &cancels_by_delegation,
        );
        tx.commit()?;
        Ok(Some(DelegationRootsPage {
            roots: page_roots,
            has_more,
        }))
    }

    /// Read-only whole-tree projection for any delegation node, owner-scoped by
    /// the queried delegation id (returns the complete tree of its root node).
    pub(crate) fn delegation_tree_for_account_node(
        &self,
        delegation_id: &str,
        account_id: i64,
    ) -> Result<Option<DelegationReadNode>, DelegationDbError> {
        let mut conn = self.conn.lock().expect("database mutex poisoned");
        let tx = conn.transaction()?;
        let root_id: Option<String> = tx
            .query_row(
                "SELECT root_delegation_id FROM delegations WHERE id = ?1 AND account_id = ?2",
                params![delegation_id, account_id],
                |row| row.get(0),
            )
            .optional()?;
        let Some(root_id) = root_id else {
            tx.commit()?;
            return Ok(None);
        };
        let root_ids = vec![root_id.clone()];
        let tree_rows = read_delegation_rows_by_roots_tx(&tx, account_id, &root_ids)?;
        let queued_by_delegation =
            read_queued_supplements_for_roots_tx(&tx, account_id, &root_ids)?;
        let cancels_by_delegation =
            read_cancel_operations_for_roots_tx(&tx, account_id, &root_ids)?;
        let roots = build_delegation_read_roots(
            &root_ids,
            &tree_rows,
            &queued_by_delegation,
            &cancels_by_delegation,
        );
        tx.commit()?;
        match roots.into_iter().next() {
            Some(node) if node.delegation.id == root_id => Ok(Some(node)),
            _ => Err(DelegationDbError::Internal(
                "delegation root missing during tree projection".into(),
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::thread;

    use clowder_protocol::{
        DelegationEventData, DelegationEventFrame, DelegationPrincipalKind, DelegationTerminalState,
    };
    use rusqlite::params;

    use super::{
        ControllerExpectation, ControllerIdentity, DelegationDbError, EnqueueSupplementError,
        EnqueueSupplementParams, NewDelegation, StartDelegationResult,
        map_chat_ack_error_to_delegation_code,
    };
    use crate::db::{
        ChatInteractionRecord, ChatRequestRecord, ChatSessionRecord, ControlWriteError, Store,
        test_control_sync::{
            ControlHookResetGuard, HOOK_ENTER_TIMEOUT, HOOK_RELEASE_TIMEOUT, HookWaitOutcome,
        },
    };
    use crate::presence::Presence;

    fn seed_env(store: &Store, account_id: i64, env_id: &str, sys_acc: &str) {
        let conn = store.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO environments (id, name, created_at) VALUES (?1, ?1, 1)",
            params![env_id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO environment_identities (
                environment_id, device_name, system_account, status, created_at
             ) VALUES (?1, ?1, ?2, 'active', 1)",
            params![env_id, sys_acc],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO pairing_invitations (
                id, token_hash, created_by_account_id, status, expires_at, created_at, environment_id
             ) VALUES (?1, ?2, ?3, 'consumed', 9999999999, 1, ?4)",
            params![format!("pair_{env_id}"), env_id.as_bytes(), account_id, env_id],
        )
        .unwrap();
    }

    fn seed_session(store: &Store, session_id: &str, account_id: i64, env_id: &str) {
        let conn = store.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO chat_sessions (
                id, account_id, environment_id, instance_id, directory,
                canonical_directory, provider_id, model_id, variant, created_at, updated_at
             ) VALUES (
                ?1, ?2, ?3, 'opencode-work', '/work', '/work',
                'anthropic', 'claude-sonnet', '', 1, 1
             )",
            params![session_id, account_id, env_id],
        )
        .unwrap();
    }

    // Mirrors the 21-field `NewDelegation` shape for focused race tests.
    #[allow(clippy::too_many_arguments)]
    fn make_new_delegation<'a>(
        id: &'a str,
        parent_session_id: &'a str,
        caller_kind: DelegationPrincipalKind,
        caller_id: &'a str,
        parent_environment_id: Option<&'a str>,
        request_key: &'a str,
        fingerprint: &'a str,
        target_env: &'a str,
        child_request_id: &'a str,
        reserved_child_session_id: &'a str,
    ) -> NewDelegation<'a> {
        NewDelegation {
            id,
            account_id: 1,
            parent_session_id,
            caller_kind,
            caller_id,
            parent_environment_id,
            request_key,
            fingerprint,
            target_environment_id: target_env,
            target_instance_id: "opencode-work",
            target_system_account: "alice_os",
            target_directory: "/work",
            target_canonical_directory: "/work",
            target_provider_id: "anthropic",
            target_model_id: "claude-sonnet",
            target_variant: "",
            task_text: "nested task",
            references_json: "[]",
            child_request_id,
            reserved_child_session_id,
            target_connection_generation: 1,
        }
    }

    fn session_record(store: &Store, session_id: &str) -> ChatSessionRecord {
        store
            .find_chat_session_for_account(session_id, 1)
            .unwrap()
            .unwrap()
    }

    fn request_record(
        request_id: &str,
        session_id: &str,
        env_id: &str,
        attempt_id: &str,
    ) -> ChatRequestRecord {
        ChatRequestRecord {
            request_id: request_id.to_owned(),
            session_id: session_id.to_owned(),
            account_id: 1,
            environment_id: env_id.to_owned(),
            instance_id: "opencode-work".to_owned(),
            directory: "/work".to_owned(),
            canonical_directory: "/work".to_owned(),
            provider_id: "anthropic".to_owned(),
            model_id: "claude-sonnet".to_owned(),
            variant: String::new(),
            text: "hello".to_owned(),
            references_json: "[]".to_owned(),
            state: "submitting".to_owned(),
            error: None,
            attempt_id: attempt_id.to_owned(),
            created_at: 10,
            updated_at: 10,
        }
    }

    fn count_rows(store: &Store, sql: &str) -> i64 {
        let conn = store.conn.lock().unwrap();
        conn.query_row(sql, [], |r| r.get(0)).unwrap()
    }

    #[test]
    fn db_takeover_before_commit_all_control_writes_and_create_delegation() {
        let dir = tempfile::tempdir().unwrap();
        let (store, _) = Store::open_for_init(&dir.path().join("race.sqlite")).unwrap();
        let store = Arc::new(store);
        store.create_initial_account("alice", "hash", 1).unwrap();
        seed_env(&store, 1, "env_root", "alice_os");
        seed_env(&store, 1, "env_c1", "alice_os");
        seed_env(&store, 1, "env_c2", "alice_os");
        seed_session(&store, "ses_root_0123456789abcdef01", 1, "env_root");

        // Create and confirm depth-1 delegation P1 -> child session S1 on env_c1.
        let p1_id = "dlg_p1_race_0123456789abcdef";
        let s1_id = "ses_s1_race_0123456789abcdef";
        assert!(matches!(
            store
                .create_delegation_with_controller(
                    make_new_delegation(
                        p1_id,
                        "ses_root_0123456789abcdef01",
                        DelegationPrincipalKind::HttpBrowser,
                        "account:1",
                        None,
                        "rk-p1",
                        &"a".repeat(64),
                        "env_c1",
                        "creq_p1_0123456789abcdef01",
                        s1_id,
                    ),
                    None,
                    None,
                    10,
                )
                .unwrap(),
            StartDelegationResult::Created(_)
        ));
        store
            .confirm_delegation_child_session(p1_id, "creq_p1_0123456789abcdef01", s1_id, 1, 11)
            .unwrap();

        // Takeover P1 to HttpBrowser (epoch 1 -> 2).
        let t1 = store
            .takeover_delegation(
                p1_id,
                1,
                ControllerIdentity {
                    kind: DelegationPrincipalKind::HttpBrowser,
                    id: "account:1",
                },
                1,
                None,
                12,
            )
            .unwrap();
        assert_eq!(t1.controller_epoch, 2);

        let browser_exp = |epoch: i64| {
            Some(ControllerExpectation {
                identity: ControllerIdentity {
                    kind: DelegationPrincipalKind::HttpBrowser,
                    id: "account:1",
                },
                expected_epoch: Some(epoch),
                bearer_token_id: None,
            })
        };

        // 1. start_chat_request_with_controller (epoch 2 vs takeover 2 -> 3)
        {
            let before_reqs = count_rows(&store, "SELECT COUNT(*) FROM chat_requests");
            let before_idem = count_rows(&store, "SELECT COUNT(*) FROM chat_idempotency");
            let mut guard = ControlHookResetGuard::install(&store, HOOK_RELEASE_TIMEOUT);
            let gate = guard.gate();
            let (_sig, mark) = guard.attach_worker();
            let ws = Arc::clone(&store);
            let join = thread::spawn(move || {
                let _mark = mark;
                let sess = session_record(&ws, s1_id);
                let req = request_record("req_race_start_0123456789ab", s1_id, "env_c1", "att_r1");
                ws.start_chat_request_with_controller(
                    &sess,
                    &req,
                    false,
                    None,
                    Some(("idem-race-1", "fp-race-1")),
                    browser_exp(2),
                )
            });
            assert!(guard.wait_entered(HOOK_ENTER_TIMEOUT).is_ok());
            let tk = store
                .takeover_delegation(
                    p1_id,
                    1,
                    ControllerIdentity {
                        kind: DelegationPrincipalKind::HttpBrowser,
                        id: "account:1",
                    },
                    2,
                    None,
                    13,
                )
                .unwrap();
            assert_eq!(tk.controller_epoch, 3);
            guard.release();
            let res = join.join().unwrap();
            assert!(matches!(
                res,
                Err(ControlWriteError::Delegation(
                    DelegationDbError::StaleControllerEpoch
                ))
            ));
            assert_eq!(gate.enter_count(), 1);
            assert_eq!(gate.last_outcome(), Some(HookWaitOutcome::Released));
            assert_eq!(guard.finish(), (true, true));
            assert_eq!(
                count_rows(&store, "SELECT COUNT(*) FROM chat_requests"),
                before_reqs
            );
            assert_eq!(
                count_rows(&store, "SELECT COUNT(*) FROM chat_idempotency"),
                before_idem
            );

            // Follow-up with new epoch 3 succeeds and seeds req_base for subsequent cases.
            let sess = session_record(&store, s1_id);
            let req = request_record("req_race_base_0123456789abc", s1_id, "env_c1", "att_base");
            assert!(
                store
                    .start_chat_request_with_controller(
                        &sess,
                        &req,
                        false,
                        None,
                        None,
                        browser_exp(3)
                    )
                    .is_ok()
            );
        }

        // 2. bind_chat_idempotency_with_controller (epoch 3 vs takeover 3 -> 4)
        {
            let before_idem = count_rows(&store, "SELECT COUNT(*) FROM chat_idempotency");
            let mut guard = ControlHookResetGuard::install(&store, HOOK_RELEASE_TIMEOUT);
            let gate = guard.gate();
            let (_sig, mark) = guard.attach_worker();
            let ws = Arc::clone(&store);
            let join = thread::spawn(move || {
                let _mark = mark;
                ws.bind_chat_idempotency_with_controller(
                    s1_id,
                    1,
                    "idem-bind-race",
                    "fp-bind-race",
                    "req_race_base_0123456789abc",
                    14,
                    None,
                    browser_exp(3),
                )
            });
            assert!(guard.wait_entered(HOOK_ENTER_TIMEOUT).is_ok());
            assert_eq!(
                store
                    .takeover_delegation(
                        p1_id,
                        1,
                        ControllerIdentity {
                            kind: DelegationPrincipalKind::HttpBrowser,
                            id: "account:1",
                        },
                        3,
                        None,
                        15,
                    )
                    .unwrap()
                    .controller_epoch,
                4
            );
            guard.release();
            assert!(matches!(
                join.join().unwrap(),
                Err(ControlWriteError::Delegation(
                    DelegationDbError::StaleControllerEpoch
                ))
            ));
            assert_eq!(gate.enter_count(), 1);
            assert_eq!(gate.last_outcome(), Some(HookWaitOutcome::Released));
            assert_eq!(guard.finish(), (true, true));
            assert_eq!(
                count_rows(&store, "SELECT COUNT(*) FROM chat_idempotency"),
                before_idem
            );
        }

        // 3. recover_stale_chat_request_with_controller (epoch 4 vs takeover 4 -> 5)
        {
            let mut guard = ControlHookResetGuard::install(&store, HOOK_RELEASE_TIMEOUT);
            let gate = guard.gate();
            let (_sig, mark) = guard.attach_worker();
            let ws = Arc::clone(&store);
            let join = thread::spawn(move || {
                let _mark = mark;
                ws.recover_stale_chat_request_with_controller(
                    s1_id,
                    "req_race_base_0123456789abc",
                    1,
                    "att_base",
                    None,
                    16,
                    browser_exp(4),
                )
            });
            assert!(guard.wait_entered(HOOK_ENTER_TIMEOUT).is_ok());
            assert_eq!(
                store
                    .takeover_delegation(
                        p1_id,
                        1,
                        ControllerIdentity {
                            kind: DelegationPrincipalKind::HttpBrowser,
                            id: "account:1",
                        },
                        4,
                        None,
                        17,
                    )
                    .unwrap()
                    .controller_epoch,
                5
            );
            guard.release();
            assert!(matches!(
                join.join().unwrap(),
                Err(ControlWriteError::Delegation(
                    DelegationDbError::StaleControllerEpoch
                ))
            ));
            assert_eq!(gate.enter_count(), 1);
            assert_eq!(gate.last_outcome(), Some(HookWaitOutcome::Released));
            assert_eq!(guard.finish(), (true, true));
            let state = store
                .find_chat_request_for_account("req_race_base_0123456789abc", 1)
                .unwrap()
                .unwrap()
                .state;
            assert_eq!(state, "submitting");
            // Recover with current epoch 5 so it moves to uncertain for case 4.
            assert!(
                store
                    .recover_stale_chat_request_with_controller(
                        s1_id,
                        "req_race_base_0123456789abc",
                        1,
                        "att_base",
                        None,
                        18,
                        browser_exp(5),
                    )
                    .unwrap()
            );
        }

        // 4. claim_chat_retry_with_controller (epoch 5 vs takeover 5 -> 6)
        {
            let mut guard = ControlHookResetGuard::install(&store, HOOK_RELEASE_TIMEOUT);
            let gate = guard.gate();
            let (_sig, mark) = guard.attach_worker();
            let ws = Arc::clone(&store);
            let join = thread::spawn(move || {
                let _mark = mark;
                ws.claim_chat_retry_with_controller(
                    &ws.find_chat_session_for_account(s1_id, 1).unwrap().unwrap(),
                    &ws.find_chat_request_for_account("req_race_base_0123456789abc", 1)
                        .unwrap()
                        .unwrap(),
                    1,
                    Some("att_retry_stale"),
                    None,
                    19,
                    browser_exp(5),
                )
            });
            assert!(guard.wait_entered(HOOK_ENTER_TIMEOUT).is_ok());
            assert_eq!(
                store
                    .takeover_delegation(
                        p1_id,
                        1,
                        ControllerIdentity {
                            kind: DelegationPrincipalKind::HttpBrowser,
                            id: "account:1",
                        },
                        5,
                        None,
                        20,
                    )
                    .unwrap()
                    .controller_epoch,
                6
            );
            guard.release();
            assert!(matches!(
                join.join().unwrap(),
                Err(ControlWriteError::Delegation(
                    DelegationDbError::StaleControllerEpoch
                ))
            ));
            assert_eq!(gate.enter_count(), 1);
            assert_eq!(gate.last_outcome(), Some(HookWaitOutcome::Released));
            assert_eq!(guard.finish(), (true, true));
            let row = store
                .find_chat_request_for_account("req_race_base_0123456789abc", 1)
                .unwrap()
                .unwrap();
            assert_eq!(row.state, "uncertain");
            assert_eq!(row.attempt_id, "att_base");
            // Accept request so stop/interaction cases have an active accepted request.
            assert!(
                store
                    .accept_chat_request("req_race_base_0123456789abc", 1, "att_base", 21)
                    .unwrap()
            );
        }

        // 5. begin_chat_stop_with_controller (epoch 6 vs takeover 6 -> 7)
        {
            let before_stops = count_rows(
                &store,
                "SELECT COUNT(*) FROM chat_events WHERE kind = 'stop_requested'",
            );
            let mut guard = ControlHookResetGuard::install(&store, HOOK_RELEASE_TIMEOUT);
            let gate = guard.gate();
            let (_sig, mark) = guard.attach_worker();
            let ws = Arc::clone(&store);
            let join = thread::spawn(move || {
                let _mark = mark;
                ws.begin_chat_stop_with_controller(
                    s1_id,
                    "req_race_base_0123456789abc",
                    1,
                    None,
                    22,
                    browser_exp(6),
                )
            });
            assert!(guard.wait_entered(HOOK_ENTER_TIMEOUT).is_ok());
            assert_eq!(
                store
                    .takeover_delegation(
                        p1_id,
                        1,
                        ControllerIdentity {
                            kind: DelegationPrincipalKind::HttpBrowser,
                            id: "account:1",
                        },
                        6,
                        None,
                        23,
                    )
                    .unwrap()
                    .controller_epoch,
                7
            );
            guard.release();
            assert!(matches!(
                join.join().unwrap(),
                Err(ControlWriteError::Delegation(
                    DelegationDbError::StaleControllerEpoch
                ))
            ));
            assert_eq!(gate.enter_count(), 1);
            assert_eq!(gate.last_outcome(), Some(HookWaitOutcome::Released));
            assert_eq!(guard.finish(), (true, true));
            assert_eq!(
                count_rows(
                    &store,
                    "SELECT COUNT(*) FROM chat_events WHERE kind = 'stop_requested'",
                ),
                before_stops
            );
        }

        // 6. claim_chat_interaction_with_controller (epoch 7 vs takeover 7 -> 8)
        {
            {
                let conn = store.conn.lock().unwrap();
                conn.execute(
                    "INSERT INTO chat_interactions (
                        session_id, interaction_id, request_id, environment_id,
                        connection_generation, kind, item_id, state, spec_json,
                        created_at, updated_at
                     ) VALUES (
                        ?1, 'permission:per_race_1', 'req_race_base_0123456789abc', 'env_c1',
                        1, 'permission', 'per_race_1', 'pending', '{}', 24, 24
                     )",
                    params![s1_id],
                )
                .unwrap();
            }
            let expected_interaction = ChatInteractionRecord {
                session_id: s1_id.to_owned(),
                interaction_id: "permission:per_race_1".to_owned(),
                request_id: "req_race_base_0123456789abc".to_owned(),
                environment_id: "env_c1".to_owned(),
                connection_generation: 1,
                kind: "permission".to_owned(),
                item_id: "per_race_1".to_owned(),
                state: "pending".to_owned(),
                decision: None,
                outcome: None,
                answer_summary: None,
                spec_json: "{}".to_owned(),
                created_at: 24,
                updated_at: 24,
            };
            let before_claimed = count_rows(
                &store,
                "SELECT COUNT(*) FROM chat_events WHERE kind = 'interaction_claimed'",
            );
            let mut guard = ControlHookResetGuard::install(&store, HOOK_RELEASE_TIMEOUT);
            let gate = guard.gate();
            let (_sig, mark) = guard.attach_worker();
            let ws = Arc::clone(&store);
            let interaction_for_worker = expected_interaction.clone();
            let join = thread::spawn(move || {
                let _mark = mark;
                ws.claim_chat_interaction_with_controller(
                    &interaction_for_worker,
                    1,
                    "once",
                    None,
                    None,
                    25,
                    browser_exp(7),
                )
            });
            assert!(guard.wait_entered(HOOK_ENTER_TIMEOUT).is_ok());
            assert_eq!(
                store
                    .takeover_delegation(
                        p1_id,
                        1,
                        ControllerIdentity {
                            kind: DelegationPrincipalKind::HttpBrowser,
                            id: "account:1",
                        },
                        7,
                        None,
                        26,
                    )
                    .unwrap()
                    .controller_epoch,
                8
            );
            guard.release();
            assert!(matches!(
                join.join().unwrap(),
                Err(ControlWriteError::Delegation(
                    DelegationDbError::StaleControllerEpoch
                ))
            ));
            assert_eq!(gate.enter_count(), 1);
            assert_eq!(gate.last_outcome(), Some(HookWaitOutcome::Released));
            assert_eq!(guard.finish(), (true, true));
            let after_interaction = store
                .find_chat_interaction_for_account(s1_id, "permission:per_race_1", 1)
                .unwrap()
                .unwrap();
            assert_eq!(after_interaction.state, "pending");
            assert_eq!(after_interaction.decision, None);
            assert_eq!(
                count_rows(
                    &store,
                    "SELECT COUNT(*) FROM chat_events WHERE kind = 'interaction_claimed'",
                ),
                before_claimed
            );
        }

        // 7a. create_delegation_with_controller HTTP nested depth-2 (epoch 8 vs takeover 8 -> 9)
        {
            let before_dlgs = count_rows(&store, "SELECT COUNT(*) FROM delegations");
            let before_events = count_rows(&store, "SELECT COUNT(*) FROM delegation_events");
            let mut guard = ControlHookResetGuard::install(&store, HOOK_RELEASE_TIMEOUT);
            let gate = guard.gate();
            let (_sig, mark) = guard.attach_worker();
            let ws = Arc::clone(&store);
            let join = thread::spawn(move || {
                let _mark = mark;
                let fp = "b".repeat(64);
                ws.create_delegation_with_controller(
                    make_new_delegation(
                        "dlg_p2_http_race_0123456789",
                        s1_id,
                        DelegationPrincipalKind::HttpBrowser,
                        "account:1",
                        None,
                        "rk-p2-http-race",
                        &fp,
                        "env_c2",
                        "creq_p2_http_0123456789abc",
                        "ses_s2_http_0123456789abcd",
                    ),
                    Some(8),
                    None,
                    27,
                )
            });
            assert!(guard.wait_entered(HOOK_ENTER_TIMEOUT).is_ok());
            assert_eq!(
                store
                    .takeover_delegation(
                        p1_id,
                        1,
                        ControllerIdentity {
                            kind: DelegationPrincipalKind::HttpBrowser,
                            id: "account:1",
                        },
                        8,
                        None,
                        28,
                    )
                    .unwrap()
                    .controller_epoch,
                9
            );
            guard.release();
            assert!(matches!(
                join.join().unwrap(),
                Err(DelegationDbError::StaleControllerEpoch)
            ));
            assert_eq!(gate.enter_count(), 1);
            assert_eq!(gate.last_outcome(), Some(HookWaitOutcome::Released));
            assert_eq!(guard.finish(), (true, true));
            assert_eq!(
                count_rows(&store, "SELECT COUNT(*) FROM delegations"),
                before_dlgs
            );
            // Only the 1 controller_changed event from takeover was added.
            assert_eq!(
                count_rows(&store, "SELECT COUNT(*) FROM delegation_events"),
                before_events + 1
            );
        }

        // 7b. create_delegation_with_controller WSS nested depth-2 & depth-3
        {
            // Fresh untaken-over depth-1 P1_wss -> S1_wss (epoch 1, parent_session)
            let p1_wss = "dlg_p1_wss_race_0123456789ab";
            let s1_wss = "ses_s1_wss_race_0123456789ab";
            assert!(matches!(
                store
                    .create_delegation_with_controller(
                        make_new_delegation(
                            p1_wss,
                            "ses_root_0123456789abcdef01",
                            DelegationPrincipalKind::ParentSession,
                            "ses_root_0123456789abcdef01",
                            Some("env_root"),
                            "rk-p1-wss",
                            &"c".repeat(64),
                            "env_c1",
                            "creq_p1_wss_0123456789abcd",
                            s1_wss,
                        ),
                        None,
                        None,
                        30,
                    )
                    .unwrap(),
                StartDelegationResult::Created(_)
            ));
            store
                .confirm_delegation_child_session(
                    p1_wss,
                    "creq_p1_wss_0123456789abcd",
                    s1_wss,
                    1,
                    31,
                )
                .unwrap();

            // Create untaken-over depth-2 P2_wss -> S2_wss BEFORE taking over P1_wss,
            // so we can race WSS depth-3 against takeover(P2_wss) and then WSS depth-2 against takeover(P1_wss).
            let p2_wss = "dlg_p2_wss_race_0123456789ab";
            let s2_wss = "ses_s2_wss_race_0123456789ab";
            assert!(matches!(
                store
                    .create_delegation_with_controller(
                        make_new_delegation(
                            p2_wss,
                            s1_wss,
                            DelegationPrincipalKind::ParentSession,
                            s1_wss,
                            Some("env_c1"),
                            "rk-p2-wss",
                            &"d".repeat(64),
                            "env_c2",
                            "creq_p2_wss_0123456789abcd",
                            s2_wss,
                        ),
                        None,
                        None,
                        32,
                    )
                    .unwrap(),
                StartDelegationResult::Created(_)
            ));
            store
                .confirm_delegation_child_session(
                    p2_wss,
                    "creq_p2_wss_0123456789abcd",
                    s2_wss,
                    1,
                    33,
                )
                .unwrap();

            // Race WSS depth-3 create against takeover(P2_wss, 1 -> 2).
            let before_dlgs = count_rows(&store, "SELECT COUNT(*) FROM delegations");
            let before_events = count_rows(&store, "SELECT COUNT(*) FROM delegation_events");
            let mut guard = ControlHookResetGuard::install(&store, HOOK_RELEASE_TIMEOUT);
            let gate = guard.gate();
            let (_sig, mark) = guard.attach_worker();
            let ws = Arc::clone(&store);
            let join = thread::spawn(move || {
                let _mark = mark;
                let fp = "e".repeat(64);
                ws.create_delegation_with_controller(
                    make_new_delegation(
                        "dlg_p3_wss_race_0123456789ab",
                        s2_wss,
                        DelegationPrincipalKind::ParentSession,
                        s2_wss,
                        Some("env_c2"),
                        "rk-p3-wss-race",
                        &fp,
                        "env_root",
                        "creq_p3_wss_0123456789abcd",
                        "ses_s3_wss_0123456789abcde",
                    ),
                    None,
                    None,
                    34,
                )
            });
            assert!(guard.wait_entered(HOOK_ENTER_TIMEOUT).is_ok());
            assert_eq!(
                store
                    .takeover_delegation(
                        p2_wss,
                        1,
                        ControllerIdentity {
                            kind: DelegationPrincipalKind::HttpBrowser,
                            id: "account:1",
                        },
                        1,
                        None,
                        35,
                    )
                    .unwrap()
                    .controller_epoch,
                2
            );
            guard.release();
            assert!(matches!(
                join.join().unwrap(),
                Err(DelegationDbError::StaleControllerEpoch)
            ));
            assert_eq!(gate.enter_count(), 1);
            assert_eq!(gate.last_outcome(), Some(HookWaitOutcome::Released));
            assert_eq!(guard.finish(), (true, true));
            assert_eq!(
                count_rows(&store, "SELECT COUNT(*) FROM delegations"),
                before_dlgs
            );
            assert_eq!(
                count_rows(&store, "SELECT COUNT(*) FROM delegation_events"),
                before_events + 1
            );

            // Race WSS depth-2 create from S1_wss against takeover(P1_wss, 1 -> 2).
            let before_dlgs = count_rows(&store, "SELECT COUNT(*) FROM delegations");
            let before_events = count_rows(&store, "SELECT COUNT(*) FROM delegation_events");
            let mut guard = ControlHookResetGuard::install(&store, HOOK_RELEASE_TIMEOUT);
            let gate = guard.gate();
            let (_sig, mark) = guard.attach_worker();
            let ws = Arc::clone(&store);
            let join = thread::spawn(move || {
                let _mark = mark;
                let fp = "f".repeat(64);
                ws.create_delegation_with_controller(
                    make_new_delegation(
                        "dlg_p2b_wss_race_0123456789a",
                        s1_wss,
                        DelegationPrincipalKind::ParentSession,
                        s1_wss,
                        Some("env_c1"),
                        "rk-p2b-wss-race",
                        &fp,
                        "env_c2",
                        "creq_p2b_wss_0123456789abc",
                        "ses_s2b_wss_0123456789abcd",
                    ),
                    None,
                    None,
                    36,
                )
            });
            assert!(guard.wait_entered(HOOK_ENTER_TIMEOUT).is_ok());
            assert_eq!(
                store
                    .takeover_delegation(
                        p1_wss,
                        1,
                        ControllerIdentity {
                            kind: DelegationPrincipalKind::HttpBrowser,
                            id: "account:1",
                        },
                        1,
                        None,
                        37,
                    )
                    .unwrap()
                    .controller_epoch,
                2
            );
            guard.release();
            assert!(matches!(
                join.join().unwrap(),
                Err(DelegationDbError::StaleControllerEpoch)
            ));
            assert_eq!(gate.enter_count(), 1);
            assert_eq!(gate.last_outcome(), Some(HookWaitOutcome::Released));
            assert_eq!(guard.finish(), (true, true));
            assert_eq!(
                count_rows(&store, "SELECT COUNT(*) FROM delegations"),
                before_dlgs
            );
            assert_eq!(
                count_rows(&store, "SELECT COUNT(*) FROM delegation_events"),
                before_events + 1
            );
        }
    }

    #[test]
    fn db_cancel_aggregation_truth_table_and_empty_set_guard() {
        use super::{
            CancelOperationStatus, CancelTargetOutcome, aggregate_cancel_status,
            validate_cancel_target_error_code, validate_chat_stop_failed_error_code,
        };

        // 0. Empty set guard: MUST fail closed with InvalidRequest (never Failed).
        assert_eq!(
            aggregate_cancel_status(&[]),
            Err(DelegationDbError::InvalidRequest)
        );

        // Exhaustively verify all 2^5 = 32 subsets over {C, I, U, F, E}.
        let c_variants = [
            CancelTargetOutcome::Cancelled,
            CancelTargetOutcome::AlreadyTerminal,
        ];
        let i_variants = [
            CancelTargetOutcome::Pending,
            CancelTargetOutcome::Cancelling,
        ];

        for mask in 0u8..32 {
            let has_c = (mask & 0b00001) != 0;
            let has_i = (mask & 0b00010) != 0;
            let has_u = (mask & 0b00100) != 0;
            let has_f = (mask & 0b01000) != 0;
            let has_e = (mask & 0b10000) != 0;

            let expected = if mask == 0 {
                Err(DelegationDbError::InvalidRequest)
            } else if has_c && !(has_i || has_u || has_f || has_e) {
                Ok(CancelOperationStatus::Confirmed)
            } else if has_c {
                Ok(CancelOperationStatus::PartiallyConfirmed)
            } else if has_i {
                Ok(CancelOperationStatus::Accepted)
            } else if has_u {
                Ok(CancelOperationStatus::Unconfirmed)
            } else {
                Ok(CancelOperationStatus::Failed)
            };

            let c_choices: &[Option<CancelTargetOutcome>] = if has_c {
                &[Some(c_variants[0]), Some(c_variants[1])]
            } else {
                &[None]
            };
            let i_choices: &[Option<CancelTargetOutcome>] = if has_i {
                &[Some(i_variants[0]), Some(i_variants[1])]
            } else {
                &[None]
            };

            for &c_opt in c_choices {
                for &i_opt in i_choices {
                    let mut set = Vec::new();
                    if let Some(c) = c_opt {
                        set.push(c);
                    }
                    if let Some(i) = i_opt {
                        set.push(i);
                    }
                    if has_u {
                        set.push(CancelTargetOutcome::Unconfirmed);
                    }
                    if has_f {
                        set.push(CancelTargetOutcome::Failed);
                    }
                    if has_e {
                        set.push(CancelTargetOutcome::EpochFenced);
                    }
                    assert_eq!(
                        aggregate_cancel_status(&set),
                        expected,
                        "truth table mismatch for mask={mask:05b} set={set:?}"
                    );
                }
            }
        }

        // Key explicit combinations from v0.3 §2.4.
        assert_eq!(
            aggregate_cancel_status(&[CancelTargetOutcome::EpochFenced]),
            Ok(CancelOperationStatus::Failed)
        );
        assert_eq!(
            aggregate_cancel_status(&[
                CancelTargetOutcome::Cancelled,
                CancelTargetOutcome::EpochFenced
            ]),
            Ok(CancelOperationStatus::PartiallyConfirmed)
        );
        assert_eq!(
            aggregate_cancel_status(&[
                CancelTargetOutcome::Cancelled,
                CancelTargetOutcome::AlreadyTerminal
            ]),
            Ok(CancelOperationStatus::Confirmed)
        );

        // Dual error code whitelist strict separation (v0.3 §3.1).
        assert_eq!(validate_cancel_target_error_code(None), Ok(()));
        for valid_delegation_code in [
            "epoch_fenced",
            "cancel_unconfirmed",
            "delegation_uncertain",
            "already_terminal",
            "environment_offline",
            "environment_revoked",
            "generation_mismatch",
            "target_unavailable",
            "invalid_state_transition",
            "binding_mismatch",
            "query_failed",
            "not_found",
            "limit_exceeded",
        ] {
            assert_eq!(
                validate_cancel_target_error_code(Some(valid_delegation_code)),
                Ok(()),
                "delegation target whitelist should accept {valid_delegation_code}"
            );
        }
        // ADR-0018 stop_failed-only codes MUST be rejected by delegation target whitelist.
        for stop_only_code in [
            "not_active",
            "unauthorized",
            "conflict",
            "stop_failed",
            "target_generation_mismatch",
            "target_mismatch",
            "bogus_code",
            "",
        ] {
            assert_eq!(
                validate_cancel_target_error_code(Some(stop_only_code)),
                Err(DelegationDbError::InvalidRequest),
                "delegation target whitelist must reject {stop_only_code}"
            );
        }

        // ADR-0018 stop_failed whitelist accepts ONLY the exact 7 codes.
        for valid_stop_code in [
            "not_active",
            "unauthorized",
            "conflict",
            "stop_failed",
            "target_generation_mismatch",
            "target_unavailable",
            "target_mismatch",
        ] {
            assert_eq!(
                validate_chat_stop_failed_error_code(valid_stop_code),
                Ok(()),
                "stop_failed whitelist should accept {valid_stop_code}"
            );
        }
        // Delegation-only codes MUST be rejected by ADR-0018 stop_failed whitelist.
        for delegation_only_code in [
            "epoch_fenced",
            "cancel_unconfirmed",
            "delegation_uncertain",
            "already_terminal",
            "environment_offline",
            "environment_revoked",
            "generation_mismatch",
            "invalid_state_transition",
            "query_failed",
            "binding_mismatch",
            "",
        ] {
            assert_eq!(
                validate_chat_stop_failed_error_code(delegation_only_code),
                Err(DelegationDbError::InvalidRequest),
                "stop_failed whitelist must reject {delegation_only_code}"
            );
        }
    }

    #[test]
    fn db_cancel_aggregation_and_takeover_before_commit_race() {
        use std::collections::HashMap;

        use clowder_protocol::DelegationCancelScope;

        use super::{
            BeginCancelError, BeginCancelParams, BeginCancelResult, CancelLiveSnapshot,
            CancelOperationStatus, CancelTargetOutcome,
        };

        let dir = tempfile::tempdir().unwrap();
        let (store, _) = Store::open_for_init(&dir.path().join("db16.sqlite")).unwrap();
        let store = Arc::new(store);
        store.create_initial_account("owner", "hash", 1).unwrap();
        seed_env(&store, 1, "env_root", "alice_os");
        seed_env(&store, 1, "env_c1", "alice_os");

        let parent_sid = "ses_db16_parent_0123456789ab";
        let child_sid = "ses_db16_child_0123456789abc";
        let dlg_id = "dlg_db16_root_0123456789abcd";
        let creq_id = "creq_db16_child_0123456789ab";
        seed_session(&store, parent_sid, 1, "env_root");
        let fp = "a".repeat(64);
        let created = store
            .create_delegation_with_controller(
                make_new_delegation(
                    dlg_id,
                    parent_sid,
                    DelegationPrincipalKind::HttpBrowser,
                    "account:1",
                    None,
                    "rk-db16-root",
                    &fp,
                    "env_c1",
                    creq_id,
                    child_sid,
                ),
                None,
                None,
                10,
            )
            .unwrap();
        assert!(matches!(created, StartDelegationResult::Created(_)));
        store
            .confirm_delegation_child_session(dlg_id, creq_id, child_sid, 1, 11)
            .unwrap();

        // Enqueue a supplement under initial ParentSession controller (epoch 1),
        // then takeover to HttpBrowser (epoch 2) before racing cancel at epoch 2 vs takeover 2 -> 3.
        store
            .enqueue_delegation_supplement(
                "que_db16_supp_0123456789abcd",
                1,
                dlg_id,
                child_sid,
                DelegationPrincipalKind::ParentSession,
                parent_sid,
                1,
                "idem-que-db16",
                "follow-up work",
                12,
            )
            .unwrap();
        assert_eq!(
            store
                .takeover_delegation(
                    dlg_id,
                    1,
                    ControllerIdentity {
                        kind: DelegationPrincipalKind::HttpBrowser,
                        id: "account:1",
                    },
                    1,
                    None,
                    13,
                )
                .unwrap()
                .controller_epoch,
            2
        );

        // 1. takeover-before-commit race on begin_cancel_operation(Child) at epoch 2 vs takeover 2 -> 3
        let idem_race_key = format!("{}{}", "idem-cancel-db16-", "race");
        let idem_ok_key = format!("{}{}", "idem-cancel-db16-", "ok");
        let before_ops = count_rows(&store, "SELECT COUNT(*) FROM cancel_operations");
        let before_targets = count_rows(&store, "SELECT COUNT(*) FROM cancel_operation_targets");
        let before_cancel_events = count_rows(
            &store,
            "SELECT COUNT(*) FROM delegation_events WHERE kind IN ('cancel_requested', 'cancel_outcome')",
        );
        let mut live = CancelLiveSnapshot {
            env_generations: HashMap::from([("env_c1".to_owned(), 1)]),
            root_supports_interrupt: true,
        };
        {
            let mut guard = ControlHookResetGuard::install(&store, HOOK_RELEASE_TIMEOUT);
            let gate = guard.gate();
            let (_sig, mark) = guard.attach_worker();
            let ws = Arc::clone(&store);
            let live_clone = live.clone();
            let join = thread::spawn(move || {
                let _mark = mark;
                ws.begin_cancel_operation(
                    BeginCancelParams {
                        cancel_id: "can_db16_race_0123456789abcd",
                        account_id: 1,
                        target_delegation_id: dlg_id,
                        scope: DelegationCancelScope::Child,
                        expectation: ControllerExpectation {
                            identity: ControllerIdentity {
                                kind: DelegationPrincipalKind::HttpBrowser,
                                id: "account:1",
                            },
                            expected_epoch: Some(2),
                            bearer_token_id: None,
                        },
                        expected_controller_epoch: 2,
                        idempotency_key: &idem_race_key,
                    },
                    &live_clone,
                    15,
                )
            });
            assert!(guard.wait_entered(HOOK_ENTER_TIMEOUT).is_ok());
            assert_eq!(
                store
                    .takeover_delegation(
                        dlg_id,
                        1,
                        ControllerIdentity {
                            kind: DelegationPrincipalKind::HttpBrowser,
                            id: "account:1",
                        },
                        2,
                        None,
                        16,
                    )
                    .unwrap()
                    .controller_epoch,
                3
            );
            guard.release();
            assert!(matches!(
                join.join().unwrap(),
                Err(BeginCancelError::Db(
                    DelegationDbError::StaleControllerEpoch
                ))
            ));
            assert_eq!(gate.enter_count(), 1);
            assert_eq!(gate.last_outcome(), Some(HookWaitOutcome::Released));
            assert_eq!(guard.finish(), (true, true));
        }

        // Assert zero side effects from the fenced cancel attempt.
        assert_eq!(
            count_rows(&store, "SELECT COUNT(*) FROM cancel_operations"),
            before_ops
        );
        assert_eq!(
            count_rows(&store, "SELECT COUNT(*) FROM cancel_operation_targets"),
            before_targets
        );
        assert_eq!(
            count_rows(
                &store,
                "SELECT COUNT(*) FROM delegation_events WHERE kind IN ('cancel_requested', 'cancel_outcome')"
            ),
            before_cancel_events
        );
        // Under #116, winning takeover proactively marks stale-epoch queued items
        // `epoch_invalidated` (never `cancelled` by the fenced cancel attempt).
        let q_state: String = store
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT state FROM queued_supplements WHERE queue_id = 'que_db16_supp_0123456789abcd'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(q_state, "epoch_invalidated");

        // Enqueue a fresh epoch-3 supplement so Part 2 still proves winning Child cancel
        // at epoch 3 transitions active `queued` items to `cancelled`.
        store
            .enqueue_delegation_supplement(
                "que_db16_e3_0123456789abcdef",
                1,
                dlg_id,
                child_sid,
                DelegationPrincipalKind::HttpBrowser,
                "account:1",
                3,
                "idem-que-db16-e3",
                "epoch 3 follow-up work",
                19,
            )
            .unwrap();

        // 2. Commit a cancel at epoch 3, then verify startup recovery seals it atomically
        //    and fails closed (rolling back Phase A) if a DB write fails inside Phase A.
        live.env_generations.insert("env_c1".to_owned(), 1);
        let cancel_id = "can_db16_ok_0123456789abcdef";
        let created = store
            .begin_cancel_operation(
                BeginCancelParams {
                    cancel_id,
                    account_id: 1,
                    target_delegation_id: dlg_id,
                    scope: DelegationCancelScope::Child,
                    expectation: ControllerExpectation {
                        identity: ControllerIdentity {
                            kind: DelegationPrincipalKind::HttpBrowser,
                            id: "account:1",
                        },
                        expected_epoch: Some(3),
                        bearer_token_id: None,
                    },
                    expected_controller_epoch: 3,
                    idempotency_key: &idem_ok_key,
                },
                &live,
                20,
            )
            .unwrap();
        assert!(matches!(created, BeginCancelResult::Created { .. }));
        let q_state_after: String = store
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT state FROM queued_supplements WHERE queue_id = 'que_db16_e3_0123456789abcdef'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(q_state_after, "cancelled");
        let q_old_state_after: String = store
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT state FROM queued_supplements WHERE queue_id = 'que_db16_supp_0123456789abcd'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(q_old_state_after, "epoch_invalidated");

        // Inject a trigger that fails cancel_outcome insertion during startup recovery -> whole Phase A rolls back.
        store
            .conn
            .lock()
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER fail_startup_cancel_outcome
                 BEFORE INSERT ON delegation_events
                 WHEN NEW.kind = 'cancel_outcome'
                 BEGIN
                     SELECT RAISE(ABORT, 'injected_startup_cancel_outcome_fail');
                 END;",
            )
            .unwrap();
        assert!(store.recover_delegations_on_startup(25).is_err());
        // Verify Phase A rolled back completely: delegation is still running and cancel target is still pending.
        assert_eq!(
            store
                .find_delegation_for_account(dlg_id, 1)
                .unwrap()
                .unwrap()
                .state,
            super::DelegationState::Running
        );
        let detail_after_rollback = store
            .read_cancel_operation_detail(cancel_id)
            .unwrap()
            .unwrap();
        assert_eq!(
            detail_after_rollback.status,
            CancelOperationStatus::Accepted
        );
        assert_eq!(
            detail_after_rollback.targets[0].outcome,
            CancelTargetOutcome::Pending
        );

        // Drop trigger -> startup recovery succeeds and seals target to unconfirmed(delegation_uncertain).
        store
            .conn
            .lock()
            .unwrap()
            .execute_batch("DROP TRIGGER fail_startup_cancel_outcome;")
            .unwrap();
        let report = store.recover_delegations_on_startup(26).unwrap();
        assert_eq!(report.converged_running_waiting, 1);
        assert_eq!(
            store
                .find_delegation_for_account(dlg_id, 1)
                .unwrap()
                .unwrap()
                .state,
            super::DelegationState::Uncertain
        );
        let sealed = store
            .read_cancel_operation_detail(cancel_id)
            .unwrap()
            .unwrap();
        assert_eq!(sealed.status, CancelOperationStatus::Unconfirmed);
        assert_eq!(sealed.targets[0].outcome, CancelTargetOutcome::Unconfirmed);
        assert_eq!(
            sealed.targets[0].error_code.as_deref(),
            Some("delegation_uncertain")
        );
    }

    // =========================================================================
    // #116 Unit Tests (#13 DB, #14 DB, #20 DB, #21, #22, #23 DB)
    // =========================================================================

    fn open_test_store(path: &std::path::Path) -> Store {
        let (store, _) = Store::open_for_init(path).unwrap();
        store.create_initial_account("alice", "hash", 1).unwrap();
        store
    }

    #[test]
    fn browser_first_turn_waits_and_fences_manual_permission() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = open_test_store(&dir.path().join("db"));
        let (id, parent, child, request, env) = (
            "dlg_prompt_0123456789",
            "ses_parent_0123456789",
            "ses_child_0123456789",
            "creq_prompt_0123456789",
            "env_prompt",
        );
        seed_env(&store, 1, env, "alice_os");
        seed_session(&store, parent, 1, env);
        let browser = ControllerIdentity {
            kind: DelegationPrincipalKind::HttpBrowser,
            id: "account:1",
        };
        store
            .create_delegation_with_controller(
                make_new_delegation(
                    id,
                    parent,
                    browser.kind,
                    browser.id,
                    None,
                    "rk_prompt",
                    &"b".repeat(64),
                    env,
                    request,
                    child,
                ),
                None,
                None,
                10,
            )
            .unwrap();
        store
            .confirm_delegation_child_session(id, request, child, 1, 11)
            .unwrap();
        let mut frame = DelegationEventFrame {
            message_type: clowder_protocol::DELEGATION_EVENT_TYPE.into(),
            delegation_id: id.into(),
            child_request_id: request.into(),
            child_session_id: child.into(),
            environment_id: env.into(),
            connection_generation: 1,
            daemon_seq: 1,
            event_id: format!("{request}:1"),
            event: DelegationEventData::Interaction {
                interaction: Box::new(clowder_protocol::ChatEventData::Permission {
                    permission_id: "p".into(),
                    action: "write".into(),
                    resources: vec![],
                    message: Some("private".into()),
                    source_tool: None,
                    working_directory: "/work".into(),
                    options: vec!["once".into(), "reject".into()],
                }),
            },
        };
        let first = store.append_daemon_delegation_event(&frame, 12).unwrap();
        let super::AppendDelegationEventResult::Inserted {
            delegation, event, ..
        } = first
        else {
            panic!()
        };
        assert_eq!(delegation.state, clowder_protocol::DelegationState::Waiting);
        assert!(!event.payload_json.contains("private"));
        assert!(matches!(
            store.append_daemon_delegation_event(&frame, 12).unwrap(),
            super::AppendDelegationEventResult::Duplicate { .. }
        ));
        let detail = store.chat_session_detail(child, 1).unwrap().unwrap();
        assert_eq!(detail.active_request_id.as_deref(), Some(request));
        assert_eq!(detail.pending_interaction_count, 1);
        let claim = |decision, epoch, generation| {
            let mut expected = detail.interactions[0].clone();
            expected.connection_generation = generation;
            store.claim_chat_interaction_with_controller(
                &expected,
                1,
                decision,
                None,
                None,
                14,
                Some(ControllerExpectation {
                    identity: browser,
                    expected_epoch: Some(epoch),
                    bearer_token_id: None,
                }),
            )
        };
        assert!(matches!(
            claim("reject", 1, 1),
            Err(ControlWriteError::Delegation(
                DelegationDbError::StaleControllerEpoch
            ))
        ));
        store
            .takeover_delegation(id, 1, browser, 1, None, 13)
            .unwrap();
        assert_eq!(
            store
                .chat_session_detail(child, 1)
                .unwrap()
                .unwrap()
                .initial_delegation
                .unwrap()["can_reply"],
            true
        );
        for (decision, generation) in [("once", 1), ("reject", 2)] {
            assert!(matches!(
                claim(decision, 2, generation),
                Err(ControlWriteError::Delegation(
                    DelegationDbError::InvalidStateTransition
                ))
            ));
        }
        store
            .takeover_delegation(id, 1, browser, 2, None, 15)
            .unwrap();
        for epoch in [1, 2] {
            assert!(matches!(
                claim("reject", epoch, 1),
                Err(ControlWriteError::Delegation(
                    DelegationDbError::StaleControllerEpoch
                ))
            ));
        }
        assert!(matches!(
            claim("reject", 3, 1),
            Err(ControlWriteError::Delegation(
                DelegationDbError::InvalidStateTransition
            ))
        ));
        frame.daemon_seq = 2;
        frame.event_id = format!("{request}:2");
        store.append_daemon_delegation_event(&frame, 16).unwrap();
        assert_eq!(
            store
                .chat_session_detail(child, 1)
                .unwrap()
                .unwrap()
                .interactions
                .len(),
            1
        );
        frame.daemon_seq = 3;
        frame.event_id = format!("{request}:3");
        frame.event = DelegationEventData::Terminal {
            state: DelegationTerminalState::Cancelled,
            error_code: None,
            summary: None,
        };
        store.append_daemon_delegation_event(&frame, 16).unwrap();
        let after = store.chat_session_detail(child, 1).unwrap().unwrap();
        assert_eq!(after.active_request_id, None);
        assert_eq!(after.interactions[0].state, "expired");
    }

    #[test]
    fn reconnect_only_settles_the_original_first_turn_once() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = open_test_store(&dir.path().join("db"));
        let (id, parent, child, request, env) = (
            "dlg_sync_0123456789",
            "ses_parent_0123456789",
            "ses_child_0123456789",
            "creq_sync_0123456789",
            "env_sync",
        );
        seed_running_delegation_for_queue(&store, id, parent, child, request, env);
        store
            .converge_delegations_on_connection_teardown(env, 1, 13)
            .unwrap();
        let row = || store.find_delegation_by_id_internal(id).unwrap().unwrap();
        let apply = |req: &str, generation: u64, state: &str| {
            let done = serde_json::from_value(serde_json::json!({
                "type":"delegation_sync_done","environment_id":env,
                "connection_generation":generation,"expected_system_account":"alice_os",
                "delegations":[{"delegation_id":id, "child_confirmed":true, "sync_state":"synced",
                    "receipt":{"child_request_id":req,"child_session_id":child,"parent_session_id":parent,
                    "instance_id":"opencode-work","state":state}}]
            })).unwrap();
            store.apply_delegation_sync_done(env, generation, &done, 14)
        };
        assert!(apply("other_child_request", 2, "succeeded").is_err());
        assert!(apply(request, 1, "succeeded").is_err());
        assert!(row().needs_verification);
        apply(request, 2, "cancelled").unwrap();
        let after = row();
        assert_eq!(after.state, clowder_protocol::DelegationState::Cancelled);
        assert_eq!(after.last_daemon_seq, 0);
        assert!(!after.needs_verification);
        apply(request, 3, "succeeded").unwrap();
        assert_eq!(row().last_event_seq, after.last_event_seq);
        assert_eq!(row().state, after.state);
    }

    fn seed_running_delegation_for_queue(
        store: &Store,
        dlg_id: &str,
        parent_sid: &str,
        child_sid: &str,
        creq_id: &str,
        env_id: &str,
    ) {
        seed_env(store, 1, env_id, "alice_os");
        seed_session(store, parent_sid, 1, env_id);
        let fp = "a".repeat(64);
        let created = store
            .create_delegation_with_controller(
                make_new_delegation(
                    dlg_id,
                    parent_sid,
                    DelegationPrincipalKind::ParentSession,
                    parent_sid,
                    Some(env_id),
                    &format!("rk-{dlg_id}"),
                    &fp,
                    env_id,
                    creq_id,
                    child_sid,
                ),
                None,
                None,
                10,
            )
            .unwrap();
        assert!(matches!(created, StartDelegationResult::Created(_)));
        store
            .confirm_delegation_child_session(dlg_id, creq_id, child_sid, 1, 11)
            .unwrap();
    }

    fn complete_initial_turn_succeeded_delivered(
        store: &Store,
        dlg_id: &str,
        creq_id: &str,
        child_sid: &str,
        env_id: &str,
    ) {
        let frame = DelegationEventFrame {
            message_type: clowder_protocol::DELEGATION_EVENT_TYPE.into(),
            delegation_id: dlg_id.into(),
            child_request_id: creq_id.into(),
            child_session_id: child_sid.into(),
            environment_id: env_id.into(),
            connection_generation: 1,
            daemon_seq: 1,
            event_id: format!("{creq_id}:1"),
            event: DelegationEventData::Terminal {
                state: DelegationTerminalState::Succeeded,
                error_code: None,
                summary: None,
            },
        };
        let _ = store
            .append_daemon_delegation_event_with_chat_events(&frame, 20)
            .unwrap();
        let projected = store
            .project_delegation_result_to_parent_with_transition(dlg_id, 21)
            .unwrap()
            .unwrap();
        assert!(projected.transitioned_to_delivered);
    }

    /// #116 Group #13 (DB): takeover-before-commit deterministic race on
    /// `enqueue_delegation_supplement_with_controller` -> 409 stale_controller_epoch,
    /// zero new rows, zero supplement_queued events, existing old-epoch queued
    /// invalidated atomically by takeover.
    #[test]
    fn queue_takeover_before_commit_deterministic_race() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = Arc::new(open_test_store(&dir.path().join("t.db")));
        let dlg_id = "dlg_q13_db_0123456789abcdef0";
        let parent_sid = "ses_q13_par_0123456789abcdef";
        let child_sid = "ses_q13_chd_0123456789abcdef";
        let creq_id = "creq_q13_0123456789abcdef012";
        seed_running_delegation_for_queue(
            &store, dlg_id, parent_sid, child_sid, creq_id, "env_q13",
        );

        // Takeover 1 -> 2 to HttpBrowser, enqueue q1 at epoch 2.
        assert_eq!(
            store
                .takeover_delegation(
                    dlg_id,
                    1,
                    ControllerIdentity {
                        kind: DelegationPrincipalKind::HttpBrowser,
                        id: "account:1",
                    },
                    1,
                    None,
                    12,
                )
                .unwrap()
                .controller_epoch,
            2
        );
        let q1 = store
            .enqueue_delegation_supplement_with_controller(
                EnqueueSupplementParams {
                    queue_id: "qsup_q13_1_0123456789abcdef0",
                    account_id: 1,
                    delegation_id: dlg_id,
                    expectation: ControllerExpectation {
                        identity: ControllerIdentity {
                            kind: DelegationPrincipalKind::HttpBrowser,
                            id: "account:1",
                        },
                        expected_epoch: Some(2),
                        bearer_token_id: None,
                    },
                    expected_controller_epoch: 2,
                    idempotency_key: "idem-q13-1",
                    text: "first queued item",
                },
                13,
            )
            .unwrap();
        assert_eq!(q1.record.seq, 1);

        let before_events = count_rows(
            &store,
            "SELECT COUNT(*) FROM delegation_events WHERE kind = 'supplement_queued'",
        );
        assert_eq!(before_events, 1);

        // Pause epoch-2 enqueue before acquiring SQLite lock; takeover 2 -> 3 wins first!
        {
            let mut guard = ControlHookResetGuard::install(&store, HOOK_RELEASE_TIMEOUT);
            let gate = guard.gate();
            let (_sig, mark) = guard.attach_worker();
            let ws = Arc::clone(&store);
            let join = thread::spawn(move || {
                let _mark = mark;
                ws.enqueue_delegation_supplement_with_controller(
                    EnqueueSupplementParams {
                        queue_id: "qsup_q13_2_0123456789abcdef0",
                        account_id: 1,
                        delegation_id: dlg_id,
                        expectation: ControllerExpectation {
                            identity: ControllerIdentity {
                                kind: DelegationPrincipalKind::HttpBrowser,
                                id: "account:1",
                            },
                            expected_epoch: Some(2),
                            bearer_token_id: None,
                        },
                        expected_controller_epoch: 2,
                        idempotency_key: "idem-q13-2",
                        text: "raced queued item",
                    },
                    15,
                )
            });
            assert!(guard.wait_entered(HOOK_ENTER_TIMEOUT).is_ok());
            assert_eq!(
                store
                    .takeover_delegation(
                        dlg_id,
                        1,
                        ControllerIdentity {
                            kind: DelegationPrincipalKind::HttpBrowser,
                            id: "account:1",
                        },
                        2,
                        None,
                        14,
                    )
                    .unwrap()
                    .controller_epoch,
                3
            );
            guard.release();
            assert!(matches!(
                join.join().unwrap(),
                Err(EnqueueSupplementError::Db(
                    DelegationDbError::StaleControllerEpoch
                ))
            ));
            assert_eq!(gate.enter_count(), 1);
            assert_eq!(gate.last_outcome(), Some(HookWaitOutcome::Released));
            assert_eq!(guard.finish(), (true, true));
        }

        // Assert q1 was invalidated by takeover 2->3 and q2 produced 0 rows & 0 events.
        assert_eq!(
            count_rows(&store, "SELECT COUNT(*) FROM queued_supplements"),
            1
        );
        assert_eq!(
            count_rows(
                &store,
                "SELECT COUNT(*) FROM delegation_events WHERE kind = 'supplement_queued'"
            ),
            1
        );
        let q1_state: String = store
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT state FROM queued_supplements WHERE queue_id = 'qsup_q13_1_0123456789abcdef0'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(q1_state, "epoch_invalidated");
    }

    /// #116 Group #14 (DB): 3-way ACK / chat_event / chat_sync_batch convergence
    /// writes `supplement_materialized` strictly once, and explicit ACK failure
    /// settles to `failed` and blocks subsequent `queued` items.
    #[test]
    fn queue_three_way_ack_event_sync_race_and_failed_blocking() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = open_test_store(&dir.path().join("t.db"));
        let dlg_id = "dlg_q14_db_0123456789abcdef0";
        let parent_sid = "ses_q14_par_0123456789abcdef";
        let child_sid = "ses_q14_chd_0123456789abcdef";
        let creq_id = "creq_q14_0123456789abcdef012";
        seed_running_delegation_for_queue(
            &store, dlg_id, parent_sid, child_sid, creq_id, "env_q14",
        );

        let q1 = store
            .enqueue_delegation_supplement_with_controller(
                EnqueueSupplementParams {
                    queue_id: "qsup_q14_1_0123456789abcdef0",
                    account_id: 1,
                    delegation_id: dlg_id,
                    expectation: ControllerExpectation {
                        identity: ControllerIdentity {
                            kind: DelegationPrincipalKind::ParentSession,
                            id: parent_sid,
                        },
                        expected_epoch: Some(1),
                        bearer_token_id: None,
                    },
                    expected_controller_epoch: 1,
                    idempotency_key: "idem-q14-1",
                    text: "first",
                },
                12,
            )
            .unwrap();
        let _q2 = store
            .enqueue_delegation_supplement_with_controller(
                EnqueueSupplementParams {
                    queue_id: "qsup_q14_2_0123456789abcdef0",
                    account_id: 1,
                    delegation_id: dlg_id,
                    expectation: ControllerExpectation {
                        identity: ControllerIdentity {
                            kind: DelegationPrincipalKind::ParentSession,
                            id: parent_sid,
                        },
                        expected_epoch: Some(1),
                        bearer_token_id: None,
                    },
                    expected_controller_epoch: 1,
                    idempotency_key: "idem-q14-2",
                    text: "second",
                },
                13,
            )
            .unwrap();
        complete_initial_turn_succeeded_delivered(&store, dlg_id, creq_id, child_sid, "env_q14");

        // Claim q1 -> dispatching.
        let claimed = store
            .claim_next_queued_supplement(dlg_id, 1, "att_q14_1_0123456789abcdef", 22)
            .unwrap()
            .expect("q1 claimed");
        assert_eq!(claimed.queue_id, q1.record.queue_id);
        assert_eq!(
            claimed.materialized_request_id,
            format!("req_{}", q1.record.queue_id)
        );

        // Append authoritative Delta event before ACK arrives -> chat_event converges q1 -> materialized (1 event).
        store
            .append_chat_event(crate::db::NewChatEvent {
                session_id: child_sid.into(),
                request_id: claimed.materialized_request_id.clone(),
                daemon_seq: Some(1),
                event_id: Some(format!("{}:1", claimed.materialized_request_id)),
                kind: "delta".into(),
                payload: serde_json::json!({"kind":"delta","text":"hi"}).to_string(),
                interaction: None,
                expire_interactions: false,
                now: 23,
            })
            .unwrap();
        let conv1 = store
            .converge_uncertain_supplement_on_chat_event(
                "env_q14",
                child_sid,
                &claimed.materialized_request_id,
                false,
                false,
                23,
            )
            .unwrap()
            .expect("delta converged dispatching -> materialized");
        assert!(conv1.converged_to_materialized);
        assert!(!conv1.should_schedule_followup);

        // Late ChatAck(ok=true) & second sync convergence MUST be idempotent (0 duplicate events).
        let ack_changed = store
            .settle_dispatching_supplement_materialized(
                &claimed.queue_id,
                &claimed.materialized_request_id,
                dlg_id,
                1,
                &claimed.attempt_id,
                24,
            )
            .unwrap();
        assert!(!ack_changed, "already converged by chat_event");
        assert_eq!(
            count_rows(
                &store,
                "SELECT COUNT(*) FROM delegation_events WHERE kind = 'supplement_materialized'"
            ),
            1
        );

        // Terminal(succeeded) for q1 enables claiming q2!
        store
            .append_chat_event(crate::db::NewChatEvent {
                session_id: child_sid.into(),
                request_id: claimed.materialized_request_id.clone(),
                daemon_seq: Some(2),
                event_id: Some(format!("{}:2", claimed.materialized_request_id)),
                kind: "terminal".into(),
                payload: serde_json::json!({"kind":"terminal","status":"succeeded"}).to_string(),
                interaction: None,
                expire_interactions: true,
                now: 25,
            })
            .unwrap();
        let conv_term = store
            .converge_uncertain_supplement_on_chat_event(
                "env_q14",
                child_sid,
                &claimed.materialized_request_id,
                false,
                true,
                25,
            )
            .unwrap()
            .unwrap();
        assert!(!conv_term.converged_to_materialized);
        assert!(conv_term.should_schedule_followup);

        // Claim q2 -> explicit ChatAck(ok=false, session_mapping_missing) -> failed("binding_mismatch") blocks q3!
        let _q3 = store.enqueue_delegation_supplement_with_controller(
            EnqueueSupplementParams {
                queue_id: "qsup_q14_3_0123456789abcdef0",
                account_id: 1,
                delegation_id: dlg_id,
                expectation: ControllerExpectation {
                    identity: ControllerIdentity {
                        kind: DelegationPrincipalKind::ParentSession,
                        id: parent_sid,
                    },
                    expected_epoch: Some(1),
                    bearer_token_id: None,
                },
                expected_controller_epoch: 1,
                idempotency_key: "idem-q14-3",
                text: "third",
            },
            26,
        );
        // D is already succeeded -> new key returns AlreadyTerminal (D1 Option A)!
        assert!(matches!(
            _q3,
            Err(EnqueueSupplementError::Db(
                DelegationDbError::AlreadyTerminal
            ))
        ));

        let claimed2 = store
            .claim_next_queued_supplement(dlg_id, 1, "att_q14_2_0123456789abcdef", 27)
            .unwrap()
            .expect("q2 claimed");
        let reject = |queue_id: &str, attempt_id: &str, error: &str| {
            store.settle_dispatching_supplement_failed(
                queue_id,
                &claimed2.materialized_request_id,
                1,
                attempt_id,
                error,
                map_chat_ack_error_to_delegation_code(error),
                28,
            )
        };
        let binding_changed = "session_binding_changed";
        assert!(!reject(&claimed2.queue_id, &claimed.attempt_id, binding_changed).unwrap());
        assert!(!reject(&claimed.queue_id, &claimed2.attempt_id, binding_changed).unwrap());
        assert!(
            store
                .chat_session_detail(child_sid, 1)
                .unwrap()
                .unwrap()
                .continuation_available
        );

        // A failed recovery write must leave both sides of the claim open.
        store
            .conn
            .lock()
            .unwrap()
            .execute_batch(
                "CREATE TEMP TRIGGER reject_recovery BEFORE INSERT ON chat_session_recovery
                 WHEN NEW.continuation_unavailable_reason = 'session_binding_changed'
                 BEGIN SELECT RAISE(ABORT, 'recovery unavailable'); END;",
            )
            .unwrap();
        assert!(reject(&claimed2.queue_id, &claimed2.attempt_id, binding_changed).is_err());
        store
            .conn
            .lock()
            .unwrap()
            .execute_batch("DROP TRIGGER reject_recovery")
            .unwrap();
        assert!(
            reject(
                &claimed2.queue_id,
                &claimed2.attempt_id,
                "session_mapping_missing"
            )
            .unwrap()
        );
        let detail = store.chat_session_detail(child_sid, 1).unwrap().unwrap();
        assert_eq!(
            detail.continuation_unavailable_reason.as_deref(),
            Some("session_mapping_missing")
        );
        // Seed a q3 row directly to verify failed predecessor blocks G6.
        store
            .conn
            .lock()
            .unwrap()
            .execute(
                "INSERT INTO queued_supplements (
                    queue_id, account_id, delegation_id, child_session_id, seq,
                    controller_kind, controller_id, controller_epoch, idempotency_key,
                    text, state, materialized_request_id, error_code, created_at, updated_at
                 ) VALUES (
                    'qsup_q14_3_0123456789abcdef0', 1, ?1, ?2, 3,
                    'parent_session', ?3, 1, 'idem-q14-3',
                    'third', 'queued', NULL, NULL, 28, 28
                 )",
                params![dlg_id, child_sid, parent_sid],
            )
            .unwrap();
        assert!(
            store
                .claim_next_queued_supplement(dlg_id, 1, "att_q14_3_blocked_0123456789", 28)
                .unwrap()
                .is_none(),
            "an unavailable child session must block q3"
        );

        // Clear only the G5 recovery blocker so G6 must still reject q3 after q2 failed.
        store
            .conn
            .lock()
            .unwrap()
            .execute(
                "UPDATE chat_session_recovery SET continuation_unavailable_reason = NULL
                 WHERE session_id = ?1",
                params![child_sid],
            )
            .unwrap();
        let recovered = store.chat_session_detail(child_sid, 1).unwrap().unwrap();
        assert!(recovered.continuation_available);
        assert!(!recovered.needs_verification);
        assert!(
            store
                .claim_next_queued_supplement(dlg_id, 1, "att_q14_3_0123456789abcdef", 29)
                .unwrap()
                .is_none(),
            "failed predecessor chat_request must block subsequent queued items"
        );
    }

    /// #116 Group #20 (DB): G4 strictly blocks claim when `target_connection_generation != live_generation`
    /// and reconciles generation ONLY on valid `chat_sync_done(Synced)` for terminal `succeeded`.
    #[test]
    fn queue_stale_target_connection_generation_blocks_materialization() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = open_test_store(&dir.path().join("t.db"));
        let dlg_id = "dlg_q20_db_0123456789abcdef0";
        let parent_sid = "ses_q20_par_0123456789abcdef";
        let child_sid = "ses_q20_chd_0123456789abcdef";
        let creq_id = "creq_q20_0123456789abcdef012";
        seed_running_delegation_for_queue(
            &store, dlg_id, parent_sid, child_sid, creq_id, "env_q20",
        );
        store
            .enqueue_delegation_supplement_with_controller(
                EnqueueSupplementParams {
                    queue_id: "qsup_q20_1_0123456789abcdef0",
                    account_id: 1,
                    delegation_id: dlg_id,
                    expectation: ControllerExpectation {
                        identity: ControllerIdentity {
                            kind: DelegationPrincipalKind::ParentSession,
                            id: parent_sid,
                        },
                        expected_epoch: Some(1),
                        bearer_token_id: None,
                    },
                    expected_controller_epoch: 1,
                    idempotency_key: "idem-q20-1",
                    text: "wait for generation reconciliation",
                },
                12,
            )
            .unwrap();
        complete_initial_turn_succeeded_delivered(&store, dlg_id, creq_id, child_sid, "env_q20");

        // Delegation is on generation 1 while live connection is generation 2 -> G4 MUST block!
        assert!(
            store
                .claim_next_queued_supplement(dlg_id, 2, "att_q20_1_0123456789abcdef", 25)
                .unwrap()
                .is_none()
        );
        assert_eq!(count_rows(&store, "SELECT COUNT(*) FROM chat_requests"), 0);
        let q_state: String = store
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT state FROM queued_supplements WHERE queue_id = 'qsup_q20_1_0123456789abcdef0'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(q_state, "queued");
        assert_eq!(
            store
                .find_delegation_by_id_internal(dlg_id)
                .unwrap()
                .unwrap()
                .target_connection_generation,
            1
        );

        // Valid `chat_sync_done(Synced)` reconciles generation 1 -> 2, unlocking G4!
        let reconciled = store
            .reconcile_succeeded_delegation_generation_on_chat_sync(
                "env_q20", "alice_os", 2, child_sid, 26,
            )
            .unwrap();
        assert_eq!(reconciled.as_deref(), Some(dlg_id));
        assert_eq!(
            store
                .find_delegation_by_id_internal(dlg_id)
                .unwrap()
                .unwrap()
                .target_connection_generation,
            2
        );
        let claimed = store
            .claim_next_queued_supplement(dlg_id, 2, "att_q20_2_0123456789abcdef", 27)
            .unwrap()
            .expect("claim succeeds once target_connection_generation == live_generation");
        assert_eq!(claimed.live_generation, 2);
    }

    /// #202 (DB restart regression): a persisted target generation 2 must make
    /// the restarted Server's first connection generation 3. Valid
    /// `chat_sync_done(Synced)` reconciles the succeeded delegation exactly once
    /// and unlocks exactly one claim/materialization of q2, while stale
    /// generations remain strictly fenced and startup never rewrites unrelated
    /// succeeded delegations.
    #[test]
    fn startup_generation_floor_unblocks_succeeded_queued_supplement_after_restart() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("t.db");
        let store = open_test_store(&path);
        let dlg_id = "dlg_q202_db_0123456789abcdef0";
        let parent_sid = "ses_q202_par_0123456789abcdef";
        let child_sid = "ses_q202_chd_0123456789abcdef";
        let creq_id = "creq_q202_0123456789abcdef012";
        let env_id = "env_q202";
        seed_running_delegation_for_queue(&store, dlg_id, parent_sid, child_sid, creq_id, env_id);

        for (queue_id, key, text, now) in [
            (
                "qsup_q202_1_0123456789abcdef0",
                "idem-q202-1",
                "first supplement",
                12,
            ),
            (
                "qsup_q202_2_0123456789abcdef0",
                "idem-q202-2",
                "second supplement",
                13,
            ),
        ] {
            store
                .enqueue_delegation_supplement_with_controller(
                    EnqueueSupplementParams {
                        queue_id,
                        account_id: 1,
                        delegation_id: dlg_id,
                        expectation: ControllerExpectation {
                            identity: ControllerIdentity {
                                kind: DelegationPrincipalKind::ParentSession,
                                id: parent_sid,
                            },
                            expected_epoch: Some(1),
                            bearer_token_id: None,
                        },
                        expected_controller_epoch: 1,
                        idempotency_key: key,
                        text,
                    },
                    now,
                )
                .unwrap();
        }

        // Seed an unrelated succeeded/delivered delegation with no queued
        // supplements; startup floor discovery must not rewrite or touch it.
        let noqueue_dlg_id = "dlg_q202_noq_0123456789abcdef";
        let noqueue_child_sid = "ses_q202_noq_0123456789abcdef";
        let noqueue_creq_id = "creq_q202_noq_0123456789abcdef";
        let noqueue_fp = "b".repeat(64);
        assert!(matches!(
            store
                .create_delegation_with_controller(
                    make_new_delegation(
                        noqueue_dlg_id,
                        parent_sid,
                        DelegationPrincipalKind::ParentSession,
                        parent_sid,
                        Some(env_id),
                        "rk-q202-noqueue",
                        &noqueue_fp,
                        env_id,
                        noqueue_creq_id,
                        noqueue_child_sid,
                    ),
                    None,
                    None,
                    14,
                )
                .unwrap(),
            StartDelegationResult::Created(_)
        ));
        store
            .confirm_delegation_child_session(
                noqueue_dlg_id,
                noqueue_creq_id,
                noqueue_child_sid,
                1,
                15,
            )
            .unwrap();

        complete_initial_turn_succeeded_delivered(&store, dlg_id, creq_id, child_sid, env_id);
        complete_initial_turn_succeeded_delivered(
            &store,
            noqueue_dlg_id,
            noqueue_creq_id,
            noqueue_child_sid,
            env_id,
        );

        // Drive both delegations to persisted target generation 2 (daemon had
        // reconnected before restart).
        assert_eq!(
            store
                .reconcile_succeeded_delegation_generation_on_chat_sync(
                    env_id, "alice_os", 2, child_sid, 20,
                )
                .unwrap()
                .as_deref(),
            Some(dlg_id)
        );
        assert_eq!(
            store
                .reconcile_succeeded_delegation_generation_on_chat_sync(
                    env_id,
                    "alice_os",
                    2,
                    noqueue_child_sid,
                    20,
                )
                .unwrap()
                .as_deref(),
            Some(noqueue_dlg_id)
        );

        // q1 was already materialized before the server restart.
        let q1 = store
            .claim_next_queued_supplement(dlg_id, 2, "att_q202_1_0123456789abcdef", 21)
            .unwrap()
            .expect("q1 claim at target generation 2");
        assert_eq!(q1.queue_id, "qsup_q202_1_0123456789abcdef0");
        assert!(
            store
                .settle_dispatching_supplement_materialized(
                    &q1.queue_id,
                    &q1.materialized_request_id,
                    dlg_id,
                    1,
                    &q1.attempt_id,
                    22,
                )
                .unwrap()
        );
        store
            .append_chat_event(crate::db::NewChatEvent {
                session_id: child_sid.into(),
                request_id: q1.materialized_request_id.clone(),
                daemon_seq: Some(1),
                event_id: Some(format!("{}:1", q1.materialized_request_id)),
                kind: "terminal".into(),
                payload: serde_json::json!({"kind":"terminal","status":"succeeded"}).to_string(),
                interaction: None,
                expire_interactions: true,
                now: 23,
            })
            .unwrap();

        let noqueue_events_before = count_rows(
            &store,
            "SELECT COUNT(*) FROM delegation_events WHERE delegation_id = 'dlg_q202_noq_0123456789abcdef'",
        );
        let noqueue_requests_before = count_rows(
            &store,
            "SELECT COUNT(*) FROM chat_requests WHERE session_id = 'ses_q202_noq_0123456789abcdef'",
        );

        // Restart: read the persisted floor and initialize Presence above it.
        let floor = store.max_target_connection_generation().unwrap();
        assert_eq!(floor, 2);
        let presence = Presence::with_initial_floor(floor).unwrap();
        assert_eq!(presence.register(env_id), 3);
        assert_eq!(
            store
                .find_delegation_by_id_internal(noqueue_dlg_id)
                .unwrap()
                .unwrap()
                .target_connection_generation,
            2,
            "startup floor must not rewrite a succeeded delegation without queued items"
        );
        assert_eq!(
            count_rows(
                &store,
                "SELECT COUNT(*) FROM delegation_events WHERE delegation_id = 'dlg_q202_noq_0123456789abcdef'",
            ),
            noqueue_events_before
        );
        assert_eq!(
            count_rows(
                &store,
                "SELECT COUNT(*) FROM chat_requests WHERE session_id = 'ses_q202_noq_0123456789abcdef'",
            ),
            noqueue_requests_before
        );
        assert_eq!(
            store
                .find_delegation_by_id_internal(dlg_id)
                .unwrap()
                .unwrap()
                .target_connection_generation,
            2
        );

        // A generation below the persisted target cannot claim under strict G4
        // equality, and a lower generation sync cannot reconcile target 2.
        assert!(
            store
                .claim_next_queued_supplement(dlg_id, 1, "att_q202_old1_0123456789abcd", 24)
                .unwrap()
                .is_none()
        );
        assert!(
            store
                .reconcile_succeeded_delegation_generation_on_chat_sync(
                    env_id, "alice_os", 1, child_sid, 25,
                )
                .unwrap()
                .is_none()
        );
        assert_eq!(
            store
                .find_delegation_by_id_internal(dlg_id)
                .unwrap()
                .unwrap()
                .target_connection_generation,
            2
        );
        assert_eq!(
            count_rows(
                &store,
                "SELECT COUNT(*) FROM chat_requests WHERE request_id = 'req_qsup_q202_2_0123456789abcdef0'",
            ),
            0,
            "stale generation claims must not materialize q2"
        );

        // Valid restart generation 3 reconciles target 2 -> 3 exactly once.
        let reconciled = store
            .reconcile_succeeded_delegation_generation_on_chat_sync(
                env_id, "alice_os", 3, child_sid, 26,
            )
            .unwrap();
        assert_eq!(reconciled.as_deref(), Some(dlg_id));
        assert_eq!(
            store
                .find_delegation_by_id_internal(dlg_id)
                .unwrap()
                .unwrap()
                .target_connection_generation,
            3
        );
        assert!(
            store
                .reconcile_succeeded_delegation_generation_on_chat_sync(
                    env_id, "alice_os", 1, child_sid, 27,
                )
                .unwrap()
                .is_none()
        );
        assert_eq!(
            store
                .find_delegation_by_id_internal(dlg_id)
                .unwrap()
                .unwrap()
                .target_connection_generation,
            3
        );

        // Strict G4 equality still rejects old generations after reconciliation.
        for (attempt, generation) in [
            ("att_q202_post1_0123456789abc", 1),
            ("att_q202_post2_0123456789abc", 2),
        ] {
            assert!(
                store
                    .claim_next_queued_supplement(dlg_id, generation, attempt, 28)
                    .unwrap()
                    .is_none()
            );
        }

        // Generation 3 unlocks q2 exactly once.
        let q2 = store
            .claim_next_queued_supplement(dlg_id, 3, "att_q202_2_0123456789abcdef", 29)
            .unwrap()
            .expect("q2 claim once target generation equals live generation 3");
        assert_eq!(q2.queue_id, "qsup_q202_2_0123456789abcdef0");
        assert_eq!(
            q2.materialized_request_id,
            "req_qsup_q202_2_0123456789abcdef0"
        );
        assert!(
            store
                .settle_dispatching_supplement_materialized(
                    &q2.queue_id,
                    &q2.materialized_request_id,
                    dlg_id,
                    1,
                    &q2.attempt_id,
                    30,
                )
                .unwrap()
        );
        assert!(
            !store
                .settle_dispatching_supplement_materialized(
                    &q2.queue_id,
                    &q2.materialized_request_id,
                    dlg_id,
                    1,
                    &q2.attempt_id,
                    31,
                )
                .unwrap()
        );
        assert!(
            store
                .claim_next_queued_supplement(dlg_id, 3, "att_q202_3_0123456789abcdef", 32)
                .unwrap()
                .is_none()
        );

        assert_eq!(
            count_rows(
                &store,
                "SELECT COUNT(*) FROM delegation_events WHERE delegation_id = 'dlg_q202_db_0123456789abcdef0' AND kind = 'supplement_materialized'",
            ),
            2,
            "q1 and q2 each materialize strictly once"
        );
        assert_eq!(
            count_rows(
                &store,
                "SELECT COUNT(*) FROM chat_requests WHERE session_id = 'ses_q202_chd_0123456789abcdef'",
            ),
            2,
            "only q1 and q2 requests exist; no duplicate materialization"
        );
        assert_eq!(
            count_rows(
                &store,
                "SELECT COUNT(*) FROM queued_supplements WHERE delegation_id = 'dlg_q202_db_0123456789abcdef0' AND state = 'materialized'",
            ),
            2
        );
    }

    /// #116 Group #21: Startup recovery call order & idempotency align with #108.
    #[test]
    fn startup_recovery_call_order_and_idempotency_align_with_108() {
        // Sequence 1: recover_on_startup -> recover_delegations_on_startup_with_followup
        {
            let dir = tempfile::TempDir::new().unwrap();
            let store = open_test_store(&dir.path().join("s1.db"));
            let dlg_id = "dlg_q21_s1_0123456789abcdef0";
            let parent_sid = "ses_q21_p1_0123456789abcdef0";
            let child_sid = "ses_q21_c1_0123456789abcdef0";
            let creq_id = "creq_q21_1_0123456789abcdef0";
            seed_running_delegation_for_queue(
                &store,
                dlg_id,
                parent_sid,
                child_sid,
                creq_id,
                "env_q21_1",
            );
            store
                .enqueue_delegation_supplement_with_controller(
                    EnqueueSupplementParams {
                        queue_id: "qsup_q21_1_0123456789abcdef0",
                        account_id: 1,
                        delegation_id: dlg_id,
                        expectation: ControllerExpectation {
                            identity: ControllerIdentity {
                                kind: DelegationPrincipalKind::ParentSession,
                                id: parent_sid,
                            },
                            expected_epoch: Some(1),
                            bearer_token_id: None,
                        },
                        expected_controller_epoch: 1,
                        idempotency_key: "idem-q21-1",
                        text: "item 1",
                    },
                    12,
                )
                .unwrap();
            complete_initial_turn_succeeded_delivered(
                &store,
                dlg_id,
                creq_id,
                child_sid,
                "env_q21_1",
            );
            let claimed = store
                .claim_next_queued_supplement(dlg_id, 1, "att_q21_1_0123456789abcdef", 22)
                .unwrap()
                .unwrap();

            let r1 = store.recover_on_startup(30).unwrap();
            assert_eq!(r1.converged_requests, 1);
            let r2 = store
                .recover_delegations_on_startup_with_followup(30)
                .unwrap();
            assert_eq!(r2.report.converged_dispatching_supplements, 1);
            assert!(r2.delivered_with_queued_supplements.is_empty());

            let (q_state, q_err): (String, Option<String>) = store
                .conn
                .lock()
                .unwrap()
                .query_row(
                    "SELECT state, error_code FROM queued_supplements WHERE queue_id = ?1",
                    params![claimed.queue_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert_eq!(q_state, "uncertain");
            assert_eq!(q_err.as_deref(), Some("delegation_uncertain"));
            let req_state: String = store
                .conn
                .lock()
                .unwrap()
                .query_row(
                    "SELECT state FROM chat_requests WHERE request_id = ?1",
                    params![claimed.materialized_request_id],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(req_state, "uncertain");
        }

        // Sequence 2: standalone recover_delegations_on_startup (both Some and legacy NULL materialized_request_id)
        // + Sequence 3: double call idempotency for newly delivered parent result with queued supplement.
        {
            let dir = tempfile::TempDir::new().unwrap();
            let store = open_test_store(&dir.path().join("s2.db"));
            let dlg_id = "dlg_q21_s2_0123456789abcdef0";
            let parent_sid = "ses_q21_p2_0123456789abcdef0";
            let child_sid = "ses_q21_c2_0123456789abcdef0";
            let creq_id = "creq_q21_2_0123456789abcdef0";
            seed_running_delegation_for_queue(
                &store,
                dlg_id,
                parent_sid,
                child_sid,
                creq_id,
                "env_q21_2",
            );
            store
                .enqueue_delegation_supplement_with_controller(
                    EnqueueSupplementParams {
                        queue_id: "qsup_q21_2_0123456789abcdef0",
                        account_id: 1,
                        delegation_id: dlg_id,
                        expectation: ControllerExpectation {
                            identity: ControllerIdentity {
                                kind: DelegationPrincipalKind::ParentSession,
                                id: parent_sid,
                            },
                            expected_epoch: Some(1),
                            bearer_token_id: None,
                        },
                        expected_controller_epoch: 1,
                        idempotency_key: "idem-q21-2",
                        text: "queued awaiting delivery",
                    },
                    12,
                )
                .unwrap();
            // Terminal(Succeeded) persisted, parent delivery NOT yet run (pending).
            let frame = DelegationEventFrame {
                message_type: clowder_protocol::DELEGATION_EVENT_TYPE.into(),
                delegation_id: dlg_id.into(),
                child_request_id: creq_id.into(),
                child_session_id: child_sid.into(),
                environment_id: "env_q21_2".into(),
                connection_generation: 1,
                daemon_seq: 1,
                event_id: format!("{creq_id}:1"),
                event: DelegationEventData::Terminal {
                    state: DelegationTerminalState::Succeeded,
                    error_code: None,
                    summary: None,
                },
            };
            let _ = store
                .append_daemon_delegation_event_with_chat_events(&frame, 20)
                .unwrap();

            // Also seed a legacy #108 dispatching row with NULL materialized_request_id on a separate delegation.
            let dlg_null = "dlg_q21_nl_0123456789abcdef0";
            let csid_null = "ses_q21_cn_0123456789abcdef0";
            let creq_null = "creq_q21_n_0123456789abcdef0";
            let fp_null = "b".repeat(64);
            let created = store
                .create_delegation_with_controller(
                    make_new_delegation(
                        dlg_null,
                        parent_sid,
                        DelegationPrincipalKind::ParentSession,
                        parent_sid,
                        Some("env_q21_2"),
                        "rk-q21-null",
                        &fp_null,
                        "env_q21_2",
                        creq_null,
                        csid_null,
                    ),
                    None,
                    None,
                    15,
                )
                .unwrap();
            assert!(matches!(created, StartDelegationResult::Created(_)));
            store
                .confirm_delegation_child_session(dlg_null, creq_null, csid_null, 1, 16)
                .unwrap();
            store
                .conn
                .lock()
                .unwrap()
                .execute(
                    "INSERT INTO queued_supplements (
                        queue_id, account_id, delegation_id, child_session_id, seq,
                        controller_kind, controller_id, controller_epoch, idempotency_key,
                        text, state, materialized_request_id, error_code, created_at, updated_at
                     ) VALUES (
                        'qsup_q21_nl_0123456789abcdef', 1, ?1, ?2, 1,
                        'parent_session', ?3, 1, 'idem-q21-nl',
                        'legacy null dispatching', 'dispatching', NULL, NULL, 17, 17
                     )",
                    params![dlg_null, csid_null, parent_sid],
                )
                .unwrap();

            // First recovery converges pending delivery -> delivered AND reports dlg_id for T4 followup.
            let first = store
                .recover_delegations_on_startup_with_followup(30)
                .unwrap();
            assert_eq!(first.report.converged_delivering_to_delivered, 1);
            assert_eq!(first.report.converged_dispatching_supplements, 1);
            assert_eq!(
                first.delivered_with_queued_supplements,
                vec![dlg_id.to_owned()]
            );

            // Second recovery is strictly idempotent: 0 newly delivered, empty followup!
            let second = store
                .recover_delegations_on_startup_with_followup(31)
                .unwrap();
            assert_eq!(second.report.converged_delivering_to_delivered, 0);
            assert_eq!(second.report.converged_dispatching_supplements, 0);
            assert!(second.delivered_with_queued_supplements.is_empty());
        }
    }

    /// #116 Group #22: When `SupplementDispatchGuard::drop` fails to settle a
    /// `dispatching` row, G2 keeps subsequent `queued` items strictly blocked in-process,
    /// an authoritative `chat_event` can still converge it, and restart recovery
    /// deterministically settles both tables to `uncertain`.
    #[test]
    fn supplement_dispatch_guard_failure_leaves_head_safely_blocked_until_recovery() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = Arc::new(open_test_store(&dir.path().join("g.db")));
        let dlg_id = "dlg_q22_db_0123456789abcdef0";
        let parent_sid = "ses_q22_par_0123456789abcdef";
        let child_sid = "ses_q22_chd_0123456789abcdef";
        let creq_id = "creq_q22_0123456789abcdef012";
        seed_running_delegation_for_queue(
            &store, dlg_id, parent_sid, child_sid, creq_id, "env_q22",
        );
        for (idx, qid) in [
            (1, "qsup_q22_1_0123456789abcdef0"),
            (2, "qsup_q22_2_0123456789abcdef0"),
        ] {
            store
                .enqueue_delegation_supplement_with_controller(
                    EnqueueSupplementParams {
                        queue_id: qid,
                        account_id: 1,
                        delegation_id: dlg_id,
                        expectation: ControllerExpectation {
                            identity: ControllerIdentity {
                                kind: DelegationPrincipalKind::ParentSession,
                                id: parent_sid,
                            },
                            expected_epoch: Some(1),
                            bearer_token_id: None,
                        },
                        expected_controller_epoch: 1,
                        idempotency_key: &format!("idem-q22-{idx}"),
                        text: &format!("item {idx}"),
                    },
                    12 + idx,
                )
                .unwrap();
        }
        complete_initial_turn_succeeded_delivered(&store, dlg_id, creq_id, child_sid, "env_q22");
        let claimed = store
            .claim_next_queued_supplement(dlg_id, 1, "att_q22_1_0123456789abcdef", 22)
            .unwrap()
            .unwrap();

        // Inject DB trigger failing `dispatching -> uncertain` so Guard Drop fails both attempts!
        store
            .conn
            .lock()
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER fail_q22_guard_uncertain
                 BEFORE UPDATE OF state ON queued_supplements
                 WHEN OLD.state = 'dispatching' AND NEW.state = 'uncertain'
                 BEGIN
                     SELECT RAISE(ABORT, 'injected_guard_drop_failure');
                 END;",
            )
            .unwrap();

        let attempts = Arc::new(crate::server::ChatAttemptTracker::default());
        attempts.register(&claimed.attempt_id);
        {
            let _guard = crate::delegation::SupplementDispatchGuard {
                store: Arc::clone(&store),
                attempts: Arc::clone(&attempts),
                queue_id: claimed.queue_id.clone(),
                request_id: claimed.materialized_request_id.clone(),
                account_id: 1,
                attempt_id: claimed.attempt_id.clone(),
                armed: true,
            };
            // Drop without disarming -> fails both retries cleanly without panicking.
        }
        assert!(!attempts.is_active(&claimed.attempt_id));

        // 1. Residual `dispatching` row strictly blocks q2 via G2!
        assert!(
            store
                .claim_next_queued_supplement(dlg_id, 1, "att_q22_2_0123456789abcdef", 23)
                .unwrap()
                .is_none()
        );

        // 2. Removing trigger & running startup recovery deterministically converges both tables to `uncertain`.
        store
            .conn
            .lock()
            .unwrap()
            .execute_batch("DROP TRIGGER fail_q22_guard_uncertain;")
            .unwrap();
        let report = store.recover_delegations_on_startup(25).unwrap();
        assert_eq!(report.converged_dispatching_supplements, 1);
        let q1_state: String = store
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT state FROM queued_supplements WHERE queue_id = ?1",
                params![claimed.queue_id],
                |r| r.get(0),
            )
            .unwrap();
        let req1_state: String = store
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT state FROM chat_requests WHERE request_id = ?1",
                params![claimed.materialized_request_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(q1_state, "uncertain");
        assert_eq!(req1_state, "uncertain");
        // Still blocks q2!
        assert!(
            store
                .claim_next_queued_supplement(dlg_id, 1, "att_q22_3_0123456789abcdef", 26)
                .unwrap()
                .is_none()
        );
    }

    /// #116 Group #23 (DB): Crash window where `chat_events` committed `Terminal(succeeded)`
    /// BEFORE `queued_supplements` converged, restart puts q1/req1 into `uncertain`,
    /// and a strictly-bound `Duplicate` replay converges q1 -> `materialized` once
    /// (writing 1 `supplement_materialized` event) and enables q2; repeat Duplicate is 0-write/0-signal.
    #[test]
    fn queue_sync_duplicate_terminal_after_crash_converges_head_and_materializes_next_once() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = open_test_store(&dir.path().join("c.db"));
        let dlg_id = "dlg_q23_db_0123456789abcdef0";
        let parent_sid = "ses_q23_par_0123456789abcdef";
        let child_sid = "ses_q23_chd_0123456789abcdef";
        let creq_id = "creq_q23_0123456789abcdef012";
        seed_running_delegation_for_queue(
            &store, dlg_id, parent_sid, child_sid, creq_id, "env_q23",
        );
        for (idx, qid) in [
            (1, "qsup_q23_1_0123456789abcdef0"),
            (2, "qsup_q23_2_0123456789abcdef0"),
            (3, "qsup_q23_3_0123456789abcdef0"),
        ] {
            store
                .enqueue_delegation_supplement_with_controller(
                    EnqueueSupplementParams {
                        queue_id: qid,
                        account_id: 1,
                        delegation_id: dlg_id,
                        expectation: ControllerExpectation {
                            identity: ControllerIdentity {
                                kind: DelegationPrincipalKind::ParentSession,
                                id: parent_sid,
                            },
                            expected_epoch: Some(1),
                            bearer_token_id: None,
                        },
                        expected_controller_epoch: 1,
                        idempotency_key: &format!("idem-q23-{idx}"),
                        text: &format!("crash window item {idx}"),
                    },
                    12 + idx,
                )
                .unwrap();
        }
        complete_initial_turn_succeeded_delivered(&store, dlg_id, creq_id, child_sid, "env_q23");

        // 1. Claim q1 -> dispatching; Daemon commits canonical Terminal(succeeded) into `chat_events`.
        let claimed1 = store
            .claim_next_queued_supplement(dlg_id, 1, "att_q23_1_0123456789abcdef", 22)
            .unwrap()
            .unwrap();
        let make_terminal_event = || crate::db::NewChatEvent {
            session_id: child_sid.into(),
            request_id: claimed1.materialized_request_id.clone(),
            daemon_seq: Some(1),
            event_id: Some(format!("{}:1", claimed1.materialized_request_id)),
            kind: "terminal".into(),
            payload: serde_json::json!({"kind":"terminal","status":"succeeded"}).to_string(),
            interaction: None,
            expire_interactions: true,
            now: 23,
        };
        assert!(matches!(
            store.append_chat_event(make_terminal_event()).unwrap(),
            crate::db::AppendChatEventResult::Inserted { .. }
        ));

        // 2. Crash BEFORE `converge_uncertain_supplement_on_chat_event` ran -> restart converges q1 to uncertain.
        //    Also simulate `chat_requests` still `uncertain` to test full atomic convergence.
        let report = store.recover_delegations_on_startup(24).unwrap();
        assert_eq!(report.converged_dispatching_supplements, 1);
        store
            .conn
            .lock()
            .unwrap()
            .execute(
                "UPDATE chat_requests SET state = 'uncertain' WHERE request_id = ?1",
                params![claimed1.materialized_request_id],
            )
            .unwrap();

        // 3. Reconnect replays the SAME canonical terminal -> `append_chat_event` returns Duplicate!
        assert!(matches!(
            store.append_chat_event(make_terminal_event()).unwrap(),
            crate::db::AppendChatEventResult::Duplicate { .. }
        ));
        let event_count_before = count_rows(&store, "SELECT COUNT(*) FROM chat_events");

        // Wrong environment binding MUST be rejected with 0 writes.
        assert!(
            store
                .converge_uncertain_supplement_on_chat_event(
                    "env_wrong",
                    child_sid,
                    &claimed1.materialized_request_id,
                    true,
                    true,
                    25,
                )
                .unwrap()
                .is_none()
        );

        // Strictly-bound Duplicate converges q1 -> materialized (1 supplement_materialized event) & signals q2!
        let conv = store
            .converge_uncertain_supplement_on_chat_event(
                "env_q23",
                child_sid,
                &claimed1.materialized_request_id,
                true,
                true,
                25,
            )
            .unwrap()
            .expect("strict-binding Duplicate must converge q1");
        assert!(conv.converged_to_materialized);
        assert!(conv.should_schedule_followup);
        assert_eq!(
            count_rows(&store, "SELECT COUNT(*) FROM chat_events"),
            event_count_before,
            "Duplicate convergence must never rewrite or append chat_events"
        );
        assert_eq!(
            count_rows(
                &store,
                "SELECT COUNT(*) FROM delegation_events WHERE kind = 'supplement_materialized'"
            ),
            1
        );

        // 4. Crash after commit / before spawn (q1 is now materialized, q2 still queued):
        //    Repeat Duplicate replay does 0 writes & 0 extra events, AND still signals
        //    `should_schedule_followup == true` so restart recovers q2!
        let conv_repeat_pre_claim = store
            .converge_uncertain_supplement_on_chat_event(
                "env_q23",
                child_sid,
                &claimed1.materialized_request_id,
                true,
                true,
                26,
            )
            .unwrap()
            .unwrap();
        assert!(!conv_repeat_pre_claim.converged_to_materialized);
        assert!(
            conv_repeat_pre_claim.should_schedule_followup,
            "already-materialized head Duplicate with claimable q2 must emit followup signal (BLOCKER 2)"
        );
        assert_eq!(
            count_rows(&store, "SELECT COUNT(*) FROM chat_events"),
            event_count_before
        );
        assert_eq!(
            count_rows(
                &store,
                "SELECT COUNT(*) FROM delegation_events WHERE kind = 'supplement_materialized'"
            ),
            1
        );

        // 4b. When child session is recovery-blocked (needs_verification / continuation_unavailable),
        //     `should_schedule_followup` MUST be false.
        store
            .mark_session_continuation_unavailable(child_sid, "session_mapping_missing", 26)
            .unwrap();
        let conv_blocked = store
            .converge_uncertain_supplement_on_chat_event(
                "env_q23",
                child_sid,
                &claimed1.materialized_request_id,
                true,
                true,
                26,
            )
            .unwrap()
            .unwrap();
        assert!(conv_blocked.recovery_blocked);
        assert!(!conv_blocked.should_schedule_followup);
        store
            .conn
            .lock()
            .unwrap()
            .execute(
                "DELETE FROM chat_session_recovery WHERE session_id = ?1",
                params![child_sid],
            )
            .unwrap();

        // 5. Claiming next FIFO item picks q2 (q1 never resent, q3 remains queued).
        let claimed2 = store
            .claim_next_queued_supplement(dlg_id, 1, "att_q23_2_0123456789abcdef", 27)
            .unwrap()
            .expect("q2 must now be claimable");
        assert_eq!(claimed2.queue_id, "qsup_q23_2_0123456789abcdef0");
        assert_eq!(claimed2.seq, 2);

        // 6. Once q2 is claimed (latest_req_id != q1 and q2 is dispatching),
        //    repeat Duplicate of q1 is strictly 0-write / 0-event / 0-signal.
        let conv_after_q2_claimed = store
            .converge_uncertain_supplement_on_chat_event(
                "env_q23",
                child_sid,
                &claimed1.materialized_request_id,
                true,
                true,
                28,
            )
            .unwrap()
            .unwrap();
        assert!(!conv_after_q2_claimed.converged_to_materialized);
        assert!(!conv_after_q2_claimed.should_schedule_followup);
        assert_eq!(
            count_rows(
                &store,
                "SELECT COUNT(*) FROM delegation_events WHERE kind = 'supplement_materialized'"
            ),
            1
        );

        let q3_state: String = store
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT state FROM queued_supplements WHERE queue_id = 'qsup_q23_3_0123456789abcdef0'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(q3_state, "queued");
    }

    /// BLOCKER 2 (DB): q1 settled to `materialized` via normal `ChatAck(ok=true)`,
    /// canonical `Terminal(succeeded)` committed to `chat_events`, crash BEFORE
    /// post-commit spawn -> Duplicate replay emits `should_schedule_followup=true`
    /// with 0 writes and 0 duplicate `supplement_materialized` events.
    #[test]
    fn queue_duplicate_terminal_on_chat_ack_materialized_head_schedules_followup_until_next_claimed()
     {
        let dir = tempfile::TempDir::new().unwrap();
        let store = open_test_store(&dir.path().join("c.db"));
        let dlg_id = "dlg_q23b_db_0123456789abcdef";
        let parent_sid = "ses_q23b_par_0123456789abcde";
        let child_sid = "ses_q23b_chd_0123456789abcde";
        let creq_id = "creq_q23b_0123456789abcdef01";
        seed_running_delegation_for_queue(
            &store, dlg_id, parent_sid, child_sid, creq_id, "env_q23b",
        );
        for (idx, qid) in [
            (1, "qsup_q23b_1_0123456789abcdef"),
            (2, "qsup_q23b_2_0123456789abcdef"),
        ] {
            store
                .enqueue_delegation_supplement_with_controller(
                    EnqueueSupplementParams {
                        queue_id: qid,
                        account_id: 1,
                        delegation_id: dlg_id,
                        expectation: ControllerExpectation {
                            identity: ControllerIdentity {
                                kind: DelegationPrincipalKind::ParentSession,
                                id: parent_sid,
                            },
                            expected_epoch: Some(1),
                            bearer_token_id: None,
                        },
                        expected_controller_epoch: 1,
                        idempotency_key: &format!("idem-q23b-{idx}"),
                        text: &format!("ack-materialized item {idx}"),
                    },
                    12 + idx,
                )
                .unwrap();
        }
        complete_initial_turn_succeeded_delivered(&store, dlg_id, creq_id, child_sid, "env_q23b");

        // 1. q1 claimed and settled via normal ChatAck -> `materialized` (1 event).
        let claimed1 = store
            .claim_next_queued_supplement(dlg_id, 1, "att_q23b_1_0123456789abcde", 22)
            .unwrap()
            .unwrap();
        assert!(
            store
                .settle_dispatching_supplement_materialized(
                    &claimed1.queue_id,
                    &claimed1.materialized_request_id,
                    dlg_id,
                    1,
                    &claimed1.attempt_id,
                    23,
                )
                .unwrap()
        );
        // 2. Canonical Terminal(succeeded) commits to chat_events; crash before spawn.
        let make_terminal = || crate::db::NewChatEvent {
            session_id: child_sid.into(),
            request_id: claimed1.materialized_request_id.clone(),
            daemon_seq: Some(1),
            event_id: Some(format!("{}:1", claimed1.materialized_request_id)),
            kind: "terminal".into(),
            payload: serde_json::json!({"kind":"terminal","status":"succeeded"}).to_string(),
            interaction: None,
            expire_interactions: true,
            now: 24,
        };
        assert!(matches!(
            store.append_chat_event(make_terminal()).unwrap(),
            crate::db::AppendChatEventResult::Inserted { .. }
        ));
        // 3. After restart, Daemon replays Terminal(succeeded) -> Duplicate!
        assert!(matches!(
            store.append_chat_event(make_terminal()).unwrap(),
            crate::db::AppendChatEventResult::Duplicate { .. }
        ));
        let conv = store
            .converge_uncertain_supplement_on_chat_event(
                "env_q23b",
                child_sid,
                &claimed1.materialized_request_id,
                true,
                true,
                25,
            )
            .unwrap()
            .expect("already-materialized head Duplicate must succeed");
        assert!(!conv.converged_to_materialized);
        assert!(conv.should_schedule_followup);
        assert_eq!(
            count_rows(
                &store,
                "SELECT COUNT(*) FROM delegation_events WHERE kind = 'supplement_materialized'"
            ),
            1
        );

        // 4. After q2 is claimed & materialized, Duplicate of q1 emits should_schedule_followup=false.
        let claimed2 = store
            .claim_next_queued_supplement(dlg_id, 1, "att_q23b_2_0123456789abcde", 26)
            .unwrap()
            .expect("q2 must be claimable");
        assert_eq!(claimed2.queue_id, "qsup_q23b_2_0123456789abcdef");
        assert!(
            store
                .settle_dispatching_supplement_materialized(
                    &claimed2.queue_id,
                    &claimed2.materialized_request_id,
                    dlg_id,
                    1,
                    &claimed2.attempt_id,
                    27,
                )
                .unwrap()
        );
        let conv_after = store
            .converge_uncertain_supplement_on_chat_event(
                "env_q23b",
                child_sid,
                &claimed1.materialized_request_id,
                true,
                true,
                28,
            )
            .unwrap()
            .unwrap();
        assert!(!conv_after.converged_to_materialized);
        assert!(!conv_after.should_schedule_followup);
    }

    #[test]
    fn find_delegation_for_resolve_hits_unique_index_enforces_scope_null_env_and_readonly() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("resolve_helper.db");
        let (store, _) = Store::open_for_init(&db_path).unwrap();
        store
            .create_initial_account("alice", "hash_alice", 1)
            .unwrap();
        // Add second account for cross-account isolation check.
        let bob_id: i64 = {
            let conn = store.conn.lock().unwrap();
            conn.execute(
                "INSERT INTO accounts (username, password_hash, capabilities, created_at)
                 VALUES ('bob', 'hash_bob', '[\"delegation\"]', 1)",
                [],
            )
            .unwrap();
            conn.last_insert_rowid()
        };

        seed_env(&store, 1, "env_parent_a", "alice_os");
        seed_env(&store, 1, "env_parent_b", "alice_os");
        seed_env(&store, 1, "env_target_1", "alice_os");
        seed_env(&store, bob_id, "env_bob_1", "bob_os");

        let ses_a = "ses_resolve_parent_a0123456";
        let ses_b = "ses_resolve_parent_b0123456";
        let ses_bob = "ses_resolve_parent_bob12345";
        seed_session(&store, ses_a, 1, "env_parent_a");
        seed_session(&store, ses_b, 1, "env_parent_b");
        seed_session(&store, ses_bob, bob_id, "env_bob_1");

        let fp_ok = "a".repeat(64);
        let fp_other = "b".repeat(64);
        let fp_http = "c".repeat(64);

        // 1. Insert parent_session delegation on env_parent_a.
        let dlg_wss = "dlg_resolve_wss_0123456789ab";
        let new_wss = make_new_delegation(
            dlg_wss,
            ses_a,
            DelegationPrincipalKind::ParentSession,
            ses_a,
            Some("env_parent_a"),
            "rk-resolve-1",
            &fp_ok,
            "env_target_1",
            "creq_resolve_wss_0123456789a",
            "ses_child_res_0123456789abcd",
        );
        assert!(matches!(
            store.create_delegation(new_wss, None, 10).unwrap(),
            StartDelegationResult::Created(_)
        ));

        // 2. Insert HTTP-originated delegation (caller_kind='http_browser', parent_environment_id=NULL)
        //    on the same parent_session_id and request_key.
        let dlg_http = "dlg_resolve_http_0123456789a";
        let new_http = make_new_delegation(
            dlg_http,
            ses_a,
            DelegationPrincipalKind::HttpBrowser,
            "account:1",
            None,
            "rk-http-only",
            &fp_http,
            "env_target_1",
            "creq_resolve_http_0123456789",
            "ses_child_http_0123456789abc",
        );
        assert!(matches!(
            store.create_delegation(new_http, None, 11).unwrap(),
            StartDelegationResult::Created(_)
        ));

        // 3. Verify EXPLAIN QUERY PLAN hits existing `idx_delegations_idempotency` without new indexes.
        {
            let conn = store.conn.lock().unwrap();
            let explain_sql = format!(
                "EXPLAIN QUERY PLAN {}
                 WHERE account_id = ?1
                   AND caller_kind = 'parent_session'
                   AND caller_id = ?2
                   AND parent_session_id = ?2
                   AND request_key = ?3
                   AND parent_environment_id IS NOT NULL
                   AND parent_environment_id = ?4
                   AND EXISTS (
                       SELECT 1 FROM chat_sessions cs
                       WHERE cs.id = delegations.parent_session_id
                         AND cs.account_id = ?1
                         AND cs.environment_id = ?4
                   )",
                super::DELEGATION_SELECT
            );
            let mut stmt = conn.prepare(&explain_sql).unwrap();
            let plan_lines: Vec<String> = stmt
                .query_map(
                    params![1i64, ses_a, "rk-resolve-1", "env_parent_a"],
                    |row| row.get::<_, String>(3),
                )
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
            assert!(
                plan_lines
                    .iter()
                    .any(|line| line.contains("idx_delegations_idempotency")),
                "expected query plan to use idx_delegations_idempotency, got: {plan_lines:?}"
            );
        }

        // Snapshot table counts and SQLite total_changes before read-only resolve calls.
        let before_dlgs = count_rows(&store, "SELECT COUNT(*) FROM delegations");
        let before_events = count_rows(&store, "SELECT COUNT(*) FROM delegation_events");
        let before_chat_events = count_rows(&store, "SELECT COUNT(*) FROM chat_events");
        let before_sessions = count_rows(&store, "SELECT COUNT(*) FROM chat_sessions");
        let before_changes: i64 = {
            let conn = store.conn.lock().unwrap();
            conn.total_changes() as i64
        };

        // 4. Exact match -> Match(record)
        let matched = store
            .authorize_and_find_delegation_for_resolve(
                "env_parent_a",
                ses_a,
                "rk-resolve-1",
                &fp_ok,
            )
            .unwrap();
        match matched {
            super::DelegationResolveLookup::Match(record) => {
                assert_eq!(record.id, dlg_wss);
                assert_eq!(record.fingerprint, fp_ok);
                assert_eq!(
                    record.parent_environment_id.as_deref(),
                    Some("env_parent_a")
                );
            }
            other => panic!("expected Match, got {other:?}"),
        }

        // 5. Same scope + wrong fingerprint -> Conflict (no record leaked)
        assert!(matches!(
            store
                .authorize_and_find_delegation_for_resolve(
                    "env_parent_a",
                    ses_a,
                    "rk-resolve-1",
                    &fp_other
                )
                .unwrap(),
            super::DelegationResolveLookup::Conflict
        ));

        // 6. Unknown request_key / unknown environment -> NoRow
        assert!(matches!(
            store
                .authorize_and_find_delegation_for_resolve(
                    "env_parent_a",
                    ses_a,
                    "rk-missing",
                    &fp_ok
                )
                .unwrap(),
            super::DelegationResolveLookup::NoRow
        ));
        assert!(matches!(
            store
                .authorize_and_find_delegation_for_resolve(
                    "env_unknown",
                    ses_a,
                    "rk-resolve-1",
                    &fp_ok
                )
                .unwrap(),
            super::DelegationResolveLookup::NoRow
        ));

        // 7. Cross-account -> NoRow (never Conflict)
        assert!(matches!(
            store
                .authorize_and_find_delegation_for_resolve(
                    "env_bob_1",
                    ses_a,
                    "rk-resolve-1",
                    &fp_ok
                )
                .unwrap(),
            super::DelegationResolveLookup::NoRow
        ));
        assert!(matches!(
            store
                .authorize_and_find_delegation_for_resolve(
                    "env_bob_1",
                    ses_a,
                    "rk-resolve-1",
                    &fp_other
                )
                .unwrap(),
            super::DelegationResolveLookup::NoRow
        ));

        // 8. Same account, wrong environment -> NoRow (never Conflict)
        assert!(matches!(
            store
                .authorize_and_find_delegation_for_resolve(
                    "env_parent_b",
                    ses_a,
                    "rk-resolve-1",
                    &fp_ok
                )
                .unwrap(),
            super::DelegationResolveLookup::NoRow
        ));
        assert!(matches!(
            store
                .authorize_and_find_delegation_for_resolve(
                    "env_parent_b",
                    ses_b,
                    "rk-resolve-1",
                    &fp_ok
                )
                .unwrap(),
            super::DelegationResolveLookup::NoRow
        ));

        // 9. HTTP-originated row (caller_kind != parent_session, parent_environment_id IS NULL) -> NoRow
        assert!(matches!(
            store
                .authorize_and_find_delegation_for_resolve(
                    "env_parent_a",
                    ses_a,
                    "rk-http-only",
                    &fp_http
                )
                .unwrap(),
            super::DelegationResolveLookup::NoRow
        ));

        // 10. Pure read: zero writes across all calls (total_changes and row counts unchanged).
        assert_eq!(
            count_rows(&store, "SELECT COUNT(*) FROM delegations"),
            before_dlgs
        );
        assert_eq!(
            count_rows(&store, "SELECT COUNT(*) FROM delegation_events"),
            before_events
        );
        assert_eq!(
            count_rows(&store, "SELECT COUNT(*) FROM chat_events"),
            before_chat_events
        );
        assert_eq!(
            count_rows(&store, "SELECT COUNT(*) FROM chat_sessions"),
            before_sessions
        );
        let after_changes: i64 = {
            let conn = store.conn.lock().unwrap();
            conn.total_changes() as i64
        };
        assert_eq!(after_changes, before_changes);

        // 11. Atomic capability revocation inside the same read tx -> Forbidden (no leak).
        {
            let conn = store.conn.lock().unwrap();
            conn.execute(
                "UPDATE accounts SET capabilities = '[\"read_targets\"]' WHERE id = 1",
                [],
            )
            .unwrap();
        }
        assert!(matches!(
            store
                .authorize_and_find_delegation_for_resolve(
                    "env_parent_a",
                    ses_a,
                    "rk-resolve-1",
                    &fp_ok
                )
                .unwrap(),
            super::DelegationResolveLookup::Forbidden
        ));
        // Restore capability.
        {
            let conn = store.conn.lock().unwrap();
            conn.execute(
                "UPDATE accounts SET capabilities = '[\"read_targets\",\"write_sessions\",\"delegation\"]' WHERE id = 1",
                [],
            )
            .unwrap();
        }

        // 12. Atomic environment revocation inside the same read tx -> EnvironmentRevoked.
        {
            let conn = store.conn.lock().unwrap();
            conn.execute(
                "UPDATE environment_identities SET status = 'revoked' WHERE environment_id = 'env_parent_a'",
                [],
            )
            .unwrap();
        }
        assert!(matches!(
            store
                .authorize_and_find_delegation_for_resolve(
                    "env_parent_a",
                    ses_a,
                    "rk-resolve-1",
                    &fp_ok
                )
                .unwrap(),
            super::DelegationResolveLookup::EnvironmentRevoked
        ));
        // Restore active status.
        {
            let conn = store.conn.lock().unwrap();
            conn.execute(
                "UPDATE environment_identities SET status = 'active' WHERE environment_id = 'env_parent_a'",
                [],
            )
            .unwrap();
        }

        // 13. Verify chat_sessions environment drift rejects -> NoRow.
        {
            let conn = store.conn.lock().unwrap();
            conn.execute(
                "UPDATE chat_sessions SET environment_id = 'env_parent_b' WHERE id = ?1",
                params![ses_a],
            )
            .unwrap();
        }
        assert!(matches!(
            store
                .authorize_and_find_delegation_for_resolve(
                    "env_parent_a",
                    ses_a,
                    "rk-resolve-1",
                    &fp_ok
                )
                .unwrap(),
            super::DelegationResolveLookup::NoRow
        ));
        assert!(matches!(
            store
                .authorize_and_find_delegation_for_resolve(
                    "env_parent_b",
                    ses_a,
                    "rk-resolve-1",
                    &fp_ok
                )
                .unwrap(),
            super::DelegationResolveLookup::NoRow
        ));

        // 14. Deleting parent session while delegation row stays present -> NoRow.
        {
            let conn = store.conn.lock().unwrap();
            conn.execute("DELETE FROM chat_sessions WHERE id = ?1", params![ses_a])
                .unwrap();
        }
        assert!(matches!(
            store
                .authorize_and_find_delegation_for_resolve(
                    "env_parent_a",
                    ses_a,
                    "rk-resolve-1",
                    &fp_ok
                )
                .unwrap(),
            super::DelegationResolveLookup::NoRow
        ));
    }
}
