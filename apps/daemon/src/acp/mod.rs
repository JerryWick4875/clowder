//! Fail-closed ACP / Hermes placeholder (#92).
//!
//! #97 replaces this file with the ACP v1 NDJSON/JSON-RPC core and the Hermes
//! adapter (`acp/{transport,jsonrpc,hermes}.rs`). Until then the factory is
//! registered so instance catalogs resolve the `(hermes, Hermes)` pair, but it
//! reports `is_available() == false` and every adapter method returns
//! `AdapterError::Unsupported`; nothing is launched. The shared stdio/JSON-RPC
//! helper these adapters will use lives in `crate::adapter`.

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

pub const TOOL_LABEL_HERMES: &str = "Hermes";

/// Factory for the Hermes stub: `PerSession` policy per D4, never available.
pub struct HermesStubFactory;

impl AdapterFactory for HermesStubFactory {
    fn tool_id(&self) -> &str {
        clowder_protocol::TOOL_HERMES
    }

    fn tool_label(&self) -> &str {
        TOOL_LABEL_HERMES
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
                "hermes adapter is not available in this build".into(),
            ))
        })
    }
}

/// Adapter type behind the stub. Unreachable through `launch`, but kept
/// fail-closed so no code path can inherit a permissive default.
pub struct HermesStubAdapter;

fn unsupported<T>() -> AdapterFuture<'static, Result<T, AdapterError>> {
    Box::pin(async move {
        Err(AdapterError::Unsupported(
            "hermes adapter is not available in this build".into(),
        ))
    })
}

impl AgentAdapter for HermesStubAdapter {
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
