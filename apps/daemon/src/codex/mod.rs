//! Fail-closed Codex placeholder (#92).
//!
//! #96 replaces this file with the real Codex 0.179.0 app-server adapter
//! (`codex/{client,types,fake_transport}.rs`). Until then the factory is
//! registered so instance catalogs resolve the `(codex, Codex)` pair, but it
//! reports `is_available() == false` and every adapter method returns
//! `AdapterError::Unsupported`; nothing is launched.

use std::path::Path;
use std::sync::Arc;

use serde_json::{Map, Value};

use crate::adapter::{
    AdapterCapabilities, AdapterDirectoryProbe, AdapterFactory, AdapterFuture,
    AdapterLaunchRequest, AgentAdapter, NativeTurnHandle, ProcessLifecyclePolicy,
    SessionAdoptRequest, SessionCreateOutcome, SessionCreateRequest, TurnRequest,
};
use crate::opencode::{
    AdapterError, FormDetail, PermissionDecision, PermissionRequest, TurnResult,
};
use crate::targets::InstanceDef;

pub const TOOL_LABEL_CODEX: &str = "Codex";

/// Factory for the Codex stub: `PerSession` policy per D4, never available.
pub struct CodexStubFactory;

impl AdapterFactory for CodexStubFactory {
    fn tool_id(&self) -> &str {
        clowder_protocol::TOOL_CODEX
    }

    fn tool_label(&self) -> &str {
        TOOL_LABEL_CODEX
    }

    fn process_policy(&self) -> ProcessLifecyclePolicy {
        ProcessLifecyclePolicy::PerSession
    }

    fn is_available(&self, _def: &InstanceDef) -> bool {
        false
    }

    fn launch<'a>(
        &'a self,
        _request: AdapterLaunchRequest<'a>,
    ) -> AdapterFuture<'a, Result<Arc<dyn AgentAdapter>, AdapterError>> {
        Box::pin(async move {
            Err(AdapterError::Unsupported(
                "codex adapter is not available in this build".into(),
            ))
        })
    }
}

/// Adapter type behind the stub. Unreachable through `launch`, but kept
/// fail-closed so no code path can inherit a permissive default.
pub struct CodexStubAdapter;

fn unsupported<T>() -> AdapterFuture<'static, Result<T, AdapterError>> {
    Box::pin(async move {
        Err(AdapterError::Unsupported(
            "codex adapter is not available in this build".into(),
        ))
    })
}

impl AgentAdapter for CodexStubAdapter {
    fn process_exited(&self) -> bool {
        true
    }

    fn probe_directory<'a>(
        &'a self,
        _directory: &'a Path,
    ) -> AdapterFuture<'a, Result<AdapterDirectoryProbe, AdapterError>> {
        unsupported()
    }

    fn create_session<'a>(
        &'a self,
        _request: SessionCreateRequest,
    ) -> AdapterFuture<'a, Result<SessionCreateOutcome, AdapterError>> {
        unsupported()
    }

    fn adopt_session<'a>(
        &'a self,
        _request: SessionAdoptRequest,
    ) -> AdapterFuture<'a, Result<Option<AdapterCapabilities>, AdapterError>> {
        unsupported()
    }

    fn open_turn<'a>(
        &'a self,
        _native_session_id: &'a str,
        _request: TurnRequest,
    ) -> AdapterFuture<'a, Result<Box<dyn crate::adapter::AdapterTurn>, AdapterError>> {
        unsupported()
    }

    fn interrupt<'a>(
        &'a self,
        _native_session_id: &'a str,
        _turn_handle: &'a NativeTurnHandle,
    ) -> AdapterFuture<'a, Result<bool, AdapterError>> {
        unsupported()
    }

    fn get_permission<'a>(
        &'a self,
        _native_session_id: &'a str,
        _request_id: &'a str,
    ) -> AdapterFuture<'a, Result<PermissionRequest, AdapterError>> {
        unsupported()
    }

    fn reply_permission<'a>(
        &'a self,
        _native_session_id: &'a str,
        _request_id: &'a str,
        _decision: PermissionDecision,
        _message: Option<&'a str>,
    ) -> AdapterFuture<'a, Result<(), AdapterError>> {
        unsupported()
    }

    fn get_form<'a>(
        &'a self,
        _native_session_id: &'a str,
        _form_id: &'a str,
    ) -> AdapterFuture<'a, Result<FormDetail, AdapterError>> {
        unsupported()
    }

    fn reply_form<'a>(
        &'a self,
        _native_session_id: &'a str,
        _form_id: &'a str,
        _answer: Map<String, Value>,
    ) -> AdapterFuture<'a, Result<(), AdapterError>> {
        unsupported()
    }

    fn cancel_form<'a>(
        &'a self,
        _native_session_id: &'a str,
        _form_id: &'a str,
        _message: Option<&'a str>,
    ) -> AdapterFuture<'a, Result<(), AdapterError>> {
        unsupported()
    }

    fn recover_turn<'a>(
        &'a self,
        _native_session_id: &'a str,
        _turn_handle: &'a NativeTurnHandle,
    ) -> AdapterFuture<'a, Result<TurnResult, AdapterError>> {
        unsupported()
    }

    fn shutdown(&self) -> AdapterFuture<'_, ()> {
        Box::pin(async move {})
    }
}
