//! ACP v1 core and Hermes adapter (#97 foundation, #102 interactions/recovery).
//!
//! `jsonrpc` holds wire parsing/frame limits, `transport` owns the bounded
//! stdio connection, and `hermes` implements the D3 isolated-Hermes layout,
//! loopback credential broker, session lifecycle, capability projection and
//! bounded cleanup. The #102 private submodules are wired through `hermes`:
//! `interaction` (permission/question projection and the bounded `-32601`
//! wait), `recovery` (cancel state machine, persisted replay ledger,
//! compaction/duplicate-load detection, fork quarantine) and `gateway`
//! (ownership by isolated `HERMES_HOME`, residual tracking, bounded cleanup).
//! The factory keeps the historical `HermesStubFactory` registration name so
//! #92's shared `AdapterRegistry` wiring stays untouched.

use std::sync::Arc;

use crate::adapter::{AdapterFactory, AdapterFuture, AdapterLaunchRequest, ProcessLifecyclePolicy};
use crate::opencode::AdapterError;
use crate::targets::InstanceDef;

pub mod gateway;
pub mod hermes;
pub mod interaction;
pub mod jsonrpc;
pub mod recovery;
pub mod transport;

pub use hermes::{
    BrokerRecord, HERMES_DISABLE_LAZY_INSTALLS_ENV, HERMES_DUMMY_API_KEY, HERMES_PROVIDER_ID,
    HERMES_SESSIONS_DIR, HermesBroker, HermesCleanupReport, HermesForkRequest, HermesLaunchOptions,
    active_hermes_cleanup_records_for_home, cleanup_hermes_home_processes,
    find_hermes_home_processes, launch_hermes, launch_hermes_with,
};
pub use jsonrpc::{
    ACP_MAX_FRAME_BYTES, ACP_MAX_FRAME_PAYLOAD_BYTES, ACP_PROTOCOL_VERSION, AcpError,
    AcpIncompleteReason, RpcErrorDetail, RpcMessage, parse_frame,
};
pub use transport::{
    ACP_FRAME_CHANNEL_CAPACITY, ACP_MAX_REPLAY_BYTES, ACP_MAX_REPLAY_FRAMES, AcpClient,
    AcpInitialize, AcpReply, AcpTurnFrame, AcpTurnHandle,
};

pub const TOOL_LABEL_HERMES: &str = "Hermes";

/// Factory for the Hermes adapter: `PerSession` policy per D4.
pub struct HermesStubFactory;

/// Descriptive alias for new code; the registry still constructs
/// `HermesStubFactory`.
pub type HermesAdapterFactory = HermesStubFactory;

impl AdapterFactory for HermesStubFactory {
    fn supports_bot_memory(&self, def: &InstanceDef) -> bool {
        cfg!(target_os = "linux") && def.tool == self.tool_id()
    }

    fn supports_bot_prompt(&self, def: &InstanceDef) -> bool {
        def.tool == self.tool_id()
    }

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

    fn flush_pending_cleanups(&self) -> AdapterFuture<'_, ()> {
        Box::pin(async {
            let outcomes = hermes::wait_pending_hermes_cleanups().await;
            for (context, residual, failed) in outcomes {
                if residual > 0 || failed {
                    eprintln!(
                        "Hermes 清理汇总未收敛：{} 残留进程 {} 个，失败={}。",
                        context, residual, failed
                    );
                }
            }
        })
    }
}
