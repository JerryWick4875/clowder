//! Server SQLite v8 delegation schema, strict schema validation and
//! transactional invariants (S5 #100).

use clowder_protocol::{
    DELEGATION_EVENT_ACK_TYPE, DelegationCancelScope, DelegationEventAck, DelegationEventData,
    DelegationEventFrame, DelegationPrincipalKind, DelegationResultDeliveryState, DelegationState,
    DelegationSyncBatch, DelegationSyncCursor, DelegationSyncDone, DelegationSyncState,
    MAX_ACTIVE_CHILDREN_PER_PARENT, MAX_DELEGATION_DEPTH, MAX_DELEGATION_EVENTS_PER_DELEGATION,
    MAX_DELEGATION_SYNC_CURSORS, MAX_PRINCIPAL_ID_CHARS, MAX_QUEUED_SUPPLEMENTS_PER_DELEGATION,
    MAX_TOTAL_DELEGATIONS_PER_PARENT, is_valid_chat_request_id, is_valid_delegation_directory,
    is_valid_delegation_error_code, is_valid_delegation_event_identity, is_valid_delegation_id,
    is_valid_delegation_label, is_valid_delegation_task_text, is_valid_delegation_variant,
    is_valid_environment_id, is_valid_instance_id, is_valid_request_key, is_valid_sha256_hex,
    is_valid_system_account, parse_chat_references_json, validate_delegation_event_data,
    validate_delegation_result_summary, validate_delegation_sync_batch,
    validate_delegation_sync_done,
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

fn check_owner_has_capability_tx(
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

impl Store {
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

    pub fn find_delegation_by_child_session(
        &self,
        child_session_id: &str,
    ) -> Result<Option<DelegationRecord>, StoreError> {
        let conn = self.conn.lock().expect("database mutex poisoned");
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

    /// Persist a validated Daemon `delegation_event` with 512-row FIFO retention,
    /// a strict 512-row exact-duplicate window, strict `last_daemon_seq + 1`
    /// continuity, terminal monotonicity and a lifecycle `uncertain` guard.
    pub fn append_daemon_delegation_event(
        &self,
        frame: &DelegationEventFrame,
        now: i64,
    ) -> Result<AppendDelegationEventResult, DelegationDbError> {
        let mut conn = self.conn.lock().expect("database mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let result = Self::append_daemon_delegation_event_tx(&tx, frame, now)?;
        tx.commit()?;
        Ok(result)
    }

    fn append_daemon_delegation_event_tx(
        tx: &rusqlite::Transaction<'_>,
        frame: &DelegationEventFrame,
        now: i64,
    ) -> Result<AppendDelegationEventResult, DelegationDbError> {
        if !is_valid_delegation_event_identity(
            &frame.child_request_id,
            &frame.event_id,
            frame.daemon_seq,
        ) {
            return Err(DelegationDbError::InvalidRequest);
        }
        validate_delegation_event_data(&frame.event)
            .map_err(|_| DelegationDbError::InvalidRequest)?;
        let payload_json =
            serde_json::to_string(&frame.event).map_err(|_| DelegationDbError::InvalidRequest)?;
        let kind = match &frame.event {
            DelegationEventData::Status { state } => match state {
                clowder_protocol::DelegationDaemonStatus::Running => "status",
                clowder_protocol::DelegationDaemonStatus::Waiting => "waiting",
            },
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
                return Ok(AppendDelegationEventResult::Duplicate { delegation });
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
            return Ok(AppendDelegationEventResult::IgnoredStaleOrTerminal { delegation });
        }

        // Terminal rows only accept exact in-window duplicates (handled above).
        if delegation.state.is_terminal() {
            return Ok(AppendDelegationEventResult::IgnoredStaleOrTerminal { delegation });
        }

        // Lifecycle `uncertain` is authoritative for recovery: no new ordinary
        // status/progress/result_summary/terminal event may clear it, write an
        // event, advance the high-water mark, or produce an ACK.
        if delegation.state == DelegationState::Uncertain {
            return Ok(AppendDelegationEventResult::IgnoredStaleOrTerminal { delegation });
        }

        // Non-terminal events cannot transition `submitting` without child confirmation.
        if delegation.state == DelegationState::Submitting {
            return Err(DelegationDbError::InvalidStateTransition);
        }

        let mut became_terminal = false;
        match &frame.event {
            DelegationEventData::Status { state } => {
                let target_state = match state {
                    clowder_protocol::DelegationDaemonStatus::Running => "running",
                    clowder_protocol::DelegationDaemonStatus::Waiting => "waiting",
                };
                tx.execute(
                    "UPDATE delegations
                     SET state = ?1, uncertain_reason = NULL, needs_verification = 0, updated_at = ?2
                     WHERE id = ?3 AND state IN ('running', 'waiting')",
                    params![target_state, now, frame.delegation_id],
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
                    params![summary_json, now, frame.delegation_id],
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
                let result_event_id = format!("{}:result", frame.delegation_id);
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
                        frame.delegation_id
                    ],
                )?;
                became_terminal = true;
            }
        }

        let event = append_delegation_event_fifo_tx(
            tx,
            &frame.delegation_id,
            Some(daemon_seq),
            Some(&frame.event_id),
            kind,
            &payload_json,
            now,
        )?;
        let updated = read_delegation_tx(tx, &frame.delegation_id)?
            .ok_or_else(|| DelegationDbError::Internal("delegation missing after event".into()))?;
        Ok(AppendDelegationEventResult::Inserted {
            delegation: updated,
            event,
            became_terminal,
        })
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
                AppendDelegationEventResult::Inserted { .. }
                | AppendDelegationEventResult::Duplicate { .. } => {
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
                AppendDelegationEventResult::IgnoredStaleOrTerminal { .. } => {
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
        tx.commit()?;
        Ok(Some((updated, chat_event)))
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
                converged += 1;
            }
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
        let mut report = DelegationStartupRecoveryReport::default();
        let mut candidates: Vec<(String, bool)> = Vec::new();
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

            report.converged_dispatching_supplements = tx.execute(
                "UPDATE queued_supplements
                 SET state = 'uncertain', updated_at = ?1
                 WHERE state = 'dispatching'",
                params![now],
            )?;

            tx.commit()?;
        }

        for (id, was_uncertain) in candidates {
            if was_uncertain {
                report.retried_uncertain_deliveries += 1;
            }
            let projection_failed = match self.project_delegation_result_to_parent(&id, now) {
                Ok(Some(_)) => false,
                Ok(None) | Err(_) => true,
            };
            if !projection_failed {
                report.converged_delivering_to_delivered += 1;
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
        Ok(report)
    }

    /// Apply a validated `delegation_sync_done` from the current target connection generation.
    /// Conservative profile only accepts `needs_verification` (wire six reasons
    /// only), never writes parent results, and advances generation atomically in
    /// the same transaction as lifecycle convergence. A new generation is only
    /// accepted for a current-round `done(needs_verification)` validated by the
    /// Server round coordinator before this transaction.
    pub fn apply_delegation_sync_done(
        &self,
        environment_id: &str,
        generation: u64,
        done: &DelegationSyncDone,
        now: i64,
    ) -> Result<Vec<(String, bool)>, DelegationDbError> {
        if !validate_delegation_sync_done(done) {
            return Err(DelegationDbError::InvalidRequest);
        }
        for status in &done.delegations {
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
        let mut capability_updates = Vec::new();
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
            capability_updates.push((
                delegation.target_instance_id.clone(),
                status.supports_delegation,
            ));
            if delegation.state.is_terminal() {
                // Terminal lifecycle is strictly irreversible; never regress or
                // rewrite delivery here.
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
        Ok(capability_updates)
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

    use clowder_protocol::DelegationPrincipalKind;
    use rusqlite::params;

    use super::{
        ControllerExpectation, ControllerIdentity, DelegationDbError, NewDelegation,
        StartDelegationResult,
    };
    use crate::db::{
        ChatInteractionRecord, ChatRequestRecord, ChatSessionRecord, ControlWriteError, Store,
        test_control_sync::{
            ControlHookResetGuard, HOOK_ENTER_TIMEOUT, HOOK_RELEASE_TIMEOUT, HookWaitOutcome,
        },
    };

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
                    s1_id,
                    "req_race_base_0123456789abc",
                    1,
                    "att_retry_stale",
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
}
