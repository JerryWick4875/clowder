use clowder_daemon::adapter::{
    AdapterFactory, AdapterFuture, AdapterLaunchRequest, AdapterRegistry, AgentAdapter,
    ProcessLifecyclePolicy,
};
use clowder_daemon::opencode::AdapterError;
use clowder_daemon::targets::InstanceDef;
use std::sync::Arc;

pub fn registry(adapter: Arc<dyn AgentAdapter>) -> Arc<AdapterRegistry> {
    let mut registry = AdapterRegistry::new();
    assert!(registry.register(Arc::new(PrebuiltCodexFactory { adapter })));
    Arc::new(registry)
}

struct PrebuiltCodexFactory {
    adapter: Arc<dyn AgentAdapter>,
}

impl AdapterFactory for PrebuiltCodexFactory {
    fn tool_id(&self) -> &str {
        "codex"
    }

    fn tool_label(&self) -> &str {
        "Codex"
    }

    fn process_policy(&self) -> ProcessLifecyclePolicy {
        ProcessLifecyclePolicy::PerSession
    }

    fn is_available(&self, _def: &InstanceDef) -> bool {
        true
    }

    fn launch<'a>(
        &'a self,
        _request: AdapterLaunchRequest<'a>,
    ) -> AdapterFuture<'a, Result<Arc<dyn AgentAdapter>, AdapterError>> {
        let adapter = Arc::clone(&self.adapter);
        Box::pin(async move { Ok(adapter) })
    }
}
