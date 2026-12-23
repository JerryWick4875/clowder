//! ACP v1 core and Hermes adapter (#97).
//!
//! `jsonrpc` holds wire parsing/frame limits, `transport` owns the bounded
//! stdio connection, and `hermes` implements the D3 isolated-Hermes layout,
//! loopback credential broker, session lifecycle, capability projection and
//! bounded cleanup. The factory keeps the historical `HermesStubFactory`
//! registration name so #92's shared `AdapterRegistry` wiring stays untouched.

use std::sync::Arc;

use crate::adapter::{AdapterFactory, AdapterFuture, AdapterLaunchRequest, ProcessLifecyclePolicy};
use crate::opencode::AdapterError;
use crate::targets::InstanceDef;

pub mod hermes;
pub mod jsonrpc;
pub mod transport;

pub use hermes::{
    BrokerRecord, HERMES_DISABLE_LAZY_INSTALLS_ENV, HERMES_DUMMY_API_KEY, HERMES_PROVIDER_ID,
    HERMES_SESSIONS_DIR, HermesBroker, HermesCleanupReport, cleanup_hermes_home_processes,
    find_hermes_home_processes, launch_hermes,
};
pub use jsonrpc::{
    ACP_MAX_FRAME_BYTES, ACP_MAX_FRAME_PAYLOAD_BYTES, ACP_PROTOCOL_VERSION, AcpError,
    AcpIncompleteReason, RpcErrorDetail, RpcMessage, parse_frame,
};
pub use transport::{
    ACP_FRAME_CHANNEL_CAPACITY, AcpClient, AcpInitialize, AcpReply, AcpTurnFrame, AcpTurnHandle,
};

pub const TOOL_LABEL_HERMES: &str = "Hermes";

/// Factory for the Hermes adapter: `PerSession` policy per D4.
pub struct HermesStubFactory;

/// Descriptive alias for new code; the registry still constructs
/// `HermesStubFactory`.
pub type HermesAdapterFactory = HermesStubFactory;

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

    fn is_available(&self, def: &InstanceDef) -> bool {
        crate::adapter::executable_present(&def.binary)
            && !crate::adapter::rejected_entry_path(&def.binary)
    }

    fn launch<'a>(
        &'a self,
        request: AdapterLaunchRequest<'a>,
    ) -> AdapterFuture<'a, Result<Arc<dyn crate::adapter::AgentAdapter>, AdapterError>> {
        Box::pin(launch_hermes(request))
    }
}
