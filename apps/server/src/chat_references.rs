//! Server-side chat reference binding checks and bounded sequential online
//! verification. Only sanitized failure classes leave this module; file
//! contents, paths and raw Daemon diagnostics are never returned or logged.

use std::time::Duration;

use clowder_protocol::{
    ChatReference, FILE_ACTION_READ, FILE_READ_MAX_BYTES, FileContentKind, FileRequest,
    GIT_ACTION_DIFF, GitContentKind, GitDiffScope, GitRequest, ReferenceKind,
};
use sha2::{Digest, Sha256};

use crate::db::{ChatSessionRecord, DirectoryRecord};
use crate::server::{AppState, AuthContext, valid_canonical_directory};
use crate::targets::TargetError;

const CHAT_REFERENCE_VERIFY_BUDGET: Duration = Duration::from_secs(20);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReferenceVerifyError {
    InvalidRequest,
    RequestConflict,
    QueryFailed,
}

impl ReferenceVerifyError {
    pub(crate) fn code(self) -> &'static str {
        match self {
            Self::InvalidRequest => "invalid_request",
            Self::RequestConflict => "request_conflict",
            Self::QueryFailed => "query_failed",
        }
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    const HEX: &[u8; 16] = b"0123456789abcdef";
    for byte in digest {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

fn binding_matches(
    reference: &ChatReference,
    context: &AuthContext,
    session: &ChatSessionRecord,
    record: &DirectoryRecord,
    generation: u64,
) -> bool {
    let binding = &reference.binding;
    binding.account == context.username
        && binding.session_id == session.id
        && binding.environment_id == session.environment_id
        && binding.instance_id == session.instance_id
        && binding.system_account == record.system_account
        && binding.connection_generation > 0
        && binding.connection_generation == generation
        && binding.root == session.canonical_directory
        && valid_canonical_directory(&session.canonical_directory)
}

fn file_daemon_error(error: &str) -> ReferenceVerifyError {
    match error {
        "invalid_request"
        | "invalid_path"
        | "git_path_forbidden"
        | "non_regular_file"
        | "not_a_directory"
        | "permission_denied"
        | "symlink_not_allowed"
        | "unsupported_platform" => ReferenceVerifyError::InvalidRequest,
        "file_not_found"
        | "invalid_directory"
        | "environment_mismatch"
        | "session_binding_mismatch"
        | "generation_mismatch"
        | "account_mismatch"
        | "execution_account_mismatch" => ReferenceVerifyError::RequestConflict,
        _ => ReferenceVerifyError::QueryFailed,
    }
}

fn git_daemon_error(error: &str) -> ReferenceVerifyError {
    match error {
        "not_a_git_repository"
        | "invalid_git_metadata"
        | "git_config_forbidden"
        | "git_metadata_outside_root"
        | "invalid_path"
        | "git_path_forbidden"
        | "non_regular_file"
        | "not_a_directory"
        | "permission_denied"
        | "symlink_not_allowed"
        | "invalid_request" => ReferenceVerifyError::InvalidRequest,
        "file_not_found"
        | "invalid_directory"
        | "environment_mismatch"
        | "session_binding_mismatch"
        | "generation_mismatch"
        | "account_mismatch"
        | "execution_account_mismatch" => ReferenceVerifyError::RequestConflict,
        _ => ReferenceVerifyError::QueryFailed,
    }
}

fn target_error(error: TargetError) -> ReferenceVerifyError {
    match error {
        TargetError::GenerationMismatch => ReferenceVerifyError::RequestConflict,
        TargetError::InvalidResponse | TargetError::Mismatch => ReferenceVerifyError::QueryFailed,
        TargetError::Timeout | TargetError::Unavailable | TargetError::ConcurrencyLimit => {
            ReferenceVerifyError::QueryFailed
        }
    }
}

async fn verify_file_reference(
    state: &AppState,
    reference: &ChatReference,
    session: &ChatSessionRecord,
    record: &DirectoryRecord,
    generation: u64,
) -> Result<(), ReferenceVerifyError> {
    if reference.kind != ReferenceKind::File {
        return Err(ReferenceVerifyError::InvalidRequest);
    }
    let request = FileRequest {
        message_type: clowder_protocol::FILE_REQUEST_TYPE.to_owned(),
        request_id: format!("fil_{}", &crate::auth::generate_token()[..24]),
        session_id: session.id.clone(),
        environment_id: session.environment_id.clone(),
        instance_id: session.instance_id.clone(),
        expected_system_account: record.system_account.clone(),
        expected_generation: generation,
        root: session.canonical_directory.clone(),
        action: FILE_ACTION_READ.to_owned(),
        path: reference.path.clone(),
        max_depth: None,
    };
    let (response_generation, response) = state
        .targets
        .request_file(request)
        .await
        .map_err(target_error)?;
    if response_generation != generation {
        return Err(ReferenceVerifyError::RequestConflict);
    }
    if !response.ok {
        return Err(file_daemon_error(
            response.error.as_deref().unwrap_or("query_failed"),
        ));
    }
    if !response.complete
        || response.truncated
        || response.action != FILE_ACTION_READ
        || response.path != reference.path
        || response.content_kind != Some(FileContentKind::Text)
    {
        return Err(ReferenceVerifyError::InvalidRequest);
    }
    let Some(content) = response.content.as_deref() else {
        return Err(ReferenceVerifyError::InvalidRequest);
    };
    if content.len() > FILE_READ_MAX_BYTES {
        return Err(ReferenceVerifyError::InvalidRequest);
    }
    let computed = sha256_hex(content.as_bytes());
    if computed != reference.digest || response.digest.as_deref() != Some(computed.as_str()) {
        return Err(ReferenceVerifyError::RequestConflict);
    }
    Ok(())
}

async fn verify_diff_reference(
    state: &AppState,
    reference: &ChatReference,
    session: &ChatSessionRecord,
    record: &DirectoryRecord,
    generation: u64,
) -> Result<(), ReferenceVerifyError> {
    if reference.kind != ReferenceKind::Diff {
        return Err(ReferenceVerifyError::InvalidRequest);
    }
    let Some(scope) = reference.diff_scope else {
        return Err(ReferenceVerifyError::InvalidRequest);
    };
    if reference.baseline.as_deref() != Some(scope.baseline_str()) {
        return Err(ReferenceVerifyError::InvalidRequest);
    }
    let request = GitRequest {
        message_type: clowder_protocol::GIT_REQUEST_TYPE.to_owned(),
        request_id: format!("git_{}", &crate::auth::generate_token()[..24]),
        session_id: session.id.clone(),
        environment_id: session.environment_id.clone(),
        instance_id: session.instance_id.clone(),
        expected_system_account: record.system_account.clone(),
        expected_generation: generation,
        root: session.canonical_directory.clone(),
        action: GIT_ACTION_DIFF.to_owned(),
        path: reference.path.clone(),
        scope: Some(scope),
    };
    let (response_generation, response) = state
        .targets
        .request_git(request)
        .await
        .map_err(target_error)?;
    if response_generation != generation {
        return Err(ReferenceVerifyError::RequestConflict);
    }
    if !response.ok {
        return Err(git_daemon_error(
            response.error.as_deref().unwrap_or("query_failed"),
        ));
    }
    if !response.complete
        || response.truncated
        || response.action != GIT_ACTION_DIFF
        || response.path != reference.path
        || response.scope != Some(scope)
        || response.baseline.as_deref() != Some(scope.baseline_str())
        || response.content_kind != Some(GitContentKind::Diff)
        || response.binary
        || response.error.is_some()
    {
        return Err(ReferenceVerifyError::InvalidRequest);
    }
    let Some(content) = response.content.as_deref() else {
        return Err(ReferenceVerifyError::InvalidRequest);
    };
    let computed = sha256_hex(content.as_bytes());
    if computed != reference.digest || response.digest.as_deref() != Some(computed.as_str()) {
        return Err(ReferenceVerifyError::RequestConflict);
    }
    Ok(())
}

/// Verify all references for a new chat request: first the seven binding
/// dimensions against persisted Server state, then strictly serial online
/// complete-content checks within one bounded total budget. The first failure
/// aborts immediately so later references are never accessed.
pub(crate) async fn verify_new_references(
    state: &AppState,
    context: &AuthContext,
    session: &ChatSessionRecord,
    record: &DirectoryRecord,
    generation: u64,
    references: &[ChatReference],
) -> Result<(), ReferenceVerifyError> {
    if references.is_empty() {
        return Ok(());
    }
    for reference in references {
        if !binding_matches(reference, context, session, record, generation) {
            return Err(ReferenceVerifyError::RequestConflict);
        }
        if let Some(scope) = reference.diff_scope
            && (scope == GitDiffScope::Staged || scope == GitDiffScope::Unstaged)
            && reference.baseline.as_deref() != Some(scope.baseline_str())
        {
            return Err(ReferenceVerifyError::InvalidRequest);
        }
    }
    let verify = async {
        for reference in references {
            match reference.kind {
                ReferenceKind::File => {
                    verify_file_reference(state, reference, session, record, generation).await?
                }
                ReferenceKind::Diff => {
                    verify_diff_reference(state, reference, session, record, generation).await?
                }
            }
        }
        Ok(())
    };
    match tokio::time::timeout(CHAT_REFERENCE_VERIFY_BUDGET, verify).await {
        Ok(result) => result,
        Err(_) => Err(ReferenceVerifyError::QueryFailed),
    }
}
