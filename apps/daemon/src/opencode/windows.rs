//! The foreground supervisor owns the only Job. Both registry and chat
//! borrow it; releasing a probe cannot terminate an active conversation.
use super::*;
use crate::adapter::{
    AdapterFactory, AdapterLaunchRequest, AdapterRegistry, AgentAdapter, ProcessLifecyclePolicy,
    SessionAdoptRequest, SessionCreateOutcome, SessionCreateRequest, TurnRequest,
};
use crate::targets::{InstanceDef, WindowsOpenCode};
use http_body_util::{BodyExt, Limited};
use hyper::{Request, body::Bytes};
use serde_json::json;
use tokio::time::{sleep, timeout};

const DEADLINE: Duration = Duration::from_secs(10);
fn failed() -> AdapterError {
    AdapterError::Protocol("unverified local response".into())
}
fn unsupported<T: Send + 'static>() -> AdapterFuture<'static, Result<T, AdapterError>> {
    Box::pin(async { Err(AdapterError::Unsupported("text only".into())) })
}

struct Trial {
    instance: Arc<WindowsOpenCode>,
    owned: Mutex<BTreeMap<String, ModelSelection>>,
    active: Arc<Mutex<HashSet<String>>>,
}

struct Factory(Arc<Trial>);

impl WindowsOpenCode {
    pub async fn registry(self: &Arc<Self>) -> Result<Arc<AdapterRegistry>, &'static str> {
        let mut registry = AdapterRegistry::new();
        let trial = Arc::new(Trial {
            instance: self.clone(),
            owned: Mutex::default(),
            active: Arc::default(),
        });
        trial
            .models(self.work()?)
            .await
            .map_err(|error| match error {
                AdapterError::RateLimited => "OpenCode 查询模型时被限流。",
                AdapterError::LoginUnavailable(_) => {
                    "未找到可用的 LiteLLM 模型，请核对受控回环地址、密钥与模型服务。"
                }
                _ => "无法核对 OpenCode 的模型目录或回环连接。",
            })?;
        registry.register(Arc::new(Factory(trial)));
        Ok(Arc::new(registry))
    }
}

impl AdapterFactory for Factory {
    fn tool_id(&self) -> &str {
        TOOL_OPENCODE
    }
    fn tool_label(&self) -> &str {
        TOOL_LABEL_OPENCODE
    }
    fn process_policy(&self) -> ProcessLifecyclePolicy {
        ProcessLifecyclePolicy::LongLivedShared
    }
    fn is_available(&self, def: &InstanceDef) -> bool {
        let instance = &self.0.instance;
        instance.definition().id == def.id
            && instance.has_model_settings()
            && instance.running()
            && instance.work().is_ok()
    }
    fn validate_directory(
        &self,
        def: &InstanceDef,
        directory: &Path,
    ) -> Result<PathBuf, AdapterError> {
        if def.id != self.0.instance.definition().id {
            return Err(AdapterError::NotInstalled);
        }
        self.0.directory(directory)?;
        Ok(directory.to_owned())
    }
    fn launch<'a>(
        &'a self,
        request: AdapterLaunchRequest<'a>,
    ) -> AdapterFuture<'a, Result<Arc<dyn AgentAdapter>, AdapterError>> {
        Box::pin(async move {
            if !self.is_available(request.def) {
                return Err(AdapterError::NotInstalled);
            }
            let options = request.launch_options;
            if options.bot_memory.is_some()
                || options.mcp_injection.is_some()
                || !options.config_options.is_empty()
            {
                return unsupported().await;
            }
            Ok(self.0.clone() as Arc<dyn AgentAdapter>)
        })
    }
}

impl Trial {
    fn directory(&self, path: &Path) -> Result<&str, AdapterError> {
        self.instance
            .work()
            .ok()
            .filter(|work| Some(*work) == path.to_str())
            .ok_or_else(|| AdapterError::InvalidDirectory("trial".into()))
    }

    async fn json(&self, path: &str, body: Option<Value>) -> Result<Value, AdapterError> {
        let get = body.is_none();
        let (request, bytes) = match body {
            None => (Request::get(path), Bytes::new()),
            Some(body) => (
                Request::post(path).header("content-type", "application/json"),
                Bytes::from(body.to_string()),
            ),
        };
        timeout(
            DEADLINE,
            self.instance.request(request, bytes, async |response| {
                let status = response.status().as_u16();
                if !(200..300).contains(&status) {
                    return Ok(Err(trial::http_error(status, path, get)));
                }
                let bytes = Limited::new(response.into_body(), 4 * 1024 * 1024)
                    .collect()
                    .await
                    .map_err(|_| "body")?
                    .to_bytes();
                Ok(serde_json::from_slice(&bytes).map_err(|_| failed()))
            }),
        )
        .await
        .map_err(|_| failed())?
        .map_err(|_| failed())?
    }

    async fn models(&self, dir: &str) -> Result<Vec<ModelOption>, AdapterError> {
        let url = format!("/api/model?location%5Bdirectory%5D={}", url_encode(dir));
        // Cold activation can return a successful but empty model list.
        timeout(DEADLINE, async {
            loop {
                let models = trial::catalog(&self.json(&url, None).await?)?;
                if !models.is_empty() {
                    return Ok(models);
                }
                sleep(Duration::from_millis(200)).await;
            }
        })
        .await
        .map_err(|_| AdapterError::LoginUnavailable("no controlled model".into()))?
    }

    async fn verify(
        &self,
        id: &str,
        model: &ModelSelection,
        dir: &str,
    ) -> Result<(), AdapterError> {
        if self.owned.lock().map_err(|_| failed())?.get(id) != Some(model) {
            return Err(AdapterError::SessionNotOwned("trial".into()));
        }
        let response = self
            .json(&format!("/api/session/{}", url_encode_segment(id)), None)
            .await?;
        trial::binding(&response, dir, model, Some(id))?;
        Ok(())
    }

    async fn open(
        &self,
        id: &str,
        request: TurnRequest,
    ) -> Result<Box<dyn AdapterTurn>, AdapterError> {
        if request.bot_prompt.is_some() || !request.config_options.is_empty() {
            return unsupported().await;
        }
        if !self
            .active
            .lock()
            .map_err(|_| failed())?
            .insert(id.to_owned())
        {
            return Err(failed());
        }
        let guard = ActiveSessionGuard {
            active: self.active.clone(),
            session_id: id.to_owned(),
        };
        let stream = timeout(DEADLINE, StreamBody::open(self.instance.clone()))
            .await
            .map_err(|_| failed())??;
        self.verify(
            id,
            &request.model,
            self.instance.work().map_err(|_| failed())?,
        )
        .await?;
        let result = self
            .json(
                &format!("/api/session/{}/prompt", url_encode_segment(id)),
                Some(json!({"text":request.text})),
            )
            .await?;
        let data = &result["data"];
        if data.get("sessionID").is_some_and(|v| v != id) {
            return Err(failed());
        }
        let inbox = data["id"]
            .as_str()
            .filter(|v| !v.is_empty() && v.len() <= 256)
            .ok_or_else(failed)?;
        Ok(Box::new(ActiveTurn {
            session_id: id.to_owned(),
            turn_handle: NativeTurnHandle::new(inbox),
            stream,
            accumulator: TurnAccumulator::default(),
            _session_guard: guard,
        }))
    }
}

pub(super) struct StreamBody {
    task: tokio::task::JoinHandle<()>,
    receiver: tokio::sync::mpsc::Receiver<Bytes>,
}

impl Drop for StreamBody {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl StreamBody {
    async fn open(instance: Arc<WindowsOpenCode>) -> Result<EventStream, AdapterError> {
        let (sender, receiver) = tokio::sync::mpsc::channel(4);
        let task = tokio::spawn(async move {
            let _ = instance
                .request(
                    Request::get("/api/event"),
                    Bytes::new(),
                    async move |response| {
                        if response.status() != 200 {
                            return Err("status");
                        }
                        let mut body = response.into_body();
                        while let Some(frame) = body.frame().await {
                            if let Ok(bytes) = frame.map_err(|_| "body")?.into_data() {
                                sender.send(bytes).await.map_err(|_| "closed")?;
                            }
                        }
                        Ok(())
                    },
                )
                .await;
        });
        let mut stream = EventStream {
            response: Self { task, receiver },
            buffer: Vec::new(),
            eof: false,
            pending: None,
        };
        while let Some(wire) = stream.next_wire().await? {
            if wire.event_type == "server.connected" {
                return Ok(stream);
            }
        }
        Err(failed())
    }

    pub(super) async fn chunk(&mut self) -> Result<Option<Bytes>, ()> {
        self.receiver.recv().await.map(Some).ok_or(())
    }
}

impl AgentAdapter for Trial {
    fn process_exited(&self) -> bool {
        !self.instance.running()
    }
    fn probe_directory<'a>(
        &'a self,
        directory: &'a Path,
    ) -> AdapterFuture<'a, Result<AdapterDirectoryProbe, AdapterError>> {
        Box::pin(async move {
            let models = self.models(self.directory(directory)?).await?;
            self.directory(directory)?;
            Ok(AdapterDirectoryProbe {
                models,
                capabilities: Some(AdapterCapabilities::fail_closed()),
            })
        })
    }
    fn create_session<'a>(
        &'a self,
        request: SessionCreateRequest,
    ) -> AdapterFuture<'a, Result<SessionCreateOutcome, AdapterError>> {
        Box::pin(async move {
            if request.mcp_injection.is_some() || !request.config_options.is_empty() {
                return unsupported().await;
            }
            let dir = self.directory(&request.directory)?;
            let m = &request.model;
            if !trial::available(&self.models(dir).await?, m) {
                return unsupported().await;
            }
            let response = self
                .json(
                    "/api/session",
                    Some(json!({
                        "location":{"directory":dir}, "permissions":trial::denied(),
                        "model":{"providerID":m.provider_id,"id":m.id,"variant":m.variant}
                    })),
                )
                .await?;
            let info = trial::binding(&response, dir, m, None)?;
            let mut owned = self.owned.lock().map_err(|_| failed())?;
            if owned.contains_key(&info.id) {
                return Err(failed());
            }
            owned.insert(info.id.clone(), request.model);
            Ok(SessionCreateOutcome {
                info,
                capabilities: Some(AdapterCapabilities::fail_closed()),
            })
        })
    }
    fn adopt_session<'a>(
        &'a self,
        request: SessionAdoptRequest,
    ) -> AdapterFuture<'a, Result<Option<AdapterCapabilities>, AdapterError>> {
        Box::pin(async move {
            if request.mcp_injection.is_some() || !request.config_options.is_empty() {
                return unsupported().await;
            }
            let dir = self.directory(&request.directory)?;
            self.verify(&request.native_session_id, &request.model, dir)
                .await?;
            if !trial::available(&self.models(dir).await?, &request.model) {
                return unsupported().await;
            }
            Ok(Some(AdapterCapabilities::fail_closed()))
        })
    }
    fn open_turn<'a>(
        &'a self,
        id: &'a str,
        request: TurnRequest,
    ) -> AdapterFuture<'a, Result<Box<dyn AdapterTurn>, AdapterError>> {
        Box::pin(self.open(id, request))
    }
    fn shutdown(&self) -> AdapterFuture<'_, ()> {
        Box::pin(async {})
    }
    fn interrupt<'a>(
        &'a self,
        _: &'a str,
        _: &'a NativeTurnHandle,
    ) -> AdapterFuture<'a, Result<bool, AdapterError>> {
        unsupported()
    }
    fn get_permission<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
    ) -> AdapterFuture<'a, Result<PermissionRequest, AdapterError>> {
        unsupported()
    }
    fn reply_permission<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
        _: PermissionDecision,
        _: Option<&'a str>,
    ) -> AdapterFuture<'a, Result<(), AdapterError>> {
        unsupported()
    }
    fn get_form<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
    ) -> AdapterFuture<'a, Result<FormDetail, AdapterError>> {
        unsupported()
    }
    fn reply_form<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
        _: Map<String, Value>,
    ) -> AdapterFuture<'a, Result<(), AdapterError>> {
        unsupported()
    }
    fn cancel_form<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
        _: Option<&'a str>,
    ) -> AdapterFuture<'a, Result<(), AdapterError>> {
        unsupported()
    }
    fn recover_turn<'a>(
        &'a self,
        _: &'a str,
        _: &'a NativeTurnHandle,
    ) -> AdapterFuture<'a, Result<TurnResult, AdapterError>> {
        unsupported()
    }
}
