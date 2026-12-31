//! A trusted local binary, kept separate from all ordinary adapter registries.
use super::*;
use clowder_daemon::codex::patch::Session;
use clowder_daemon::delegation::ReceiptCache;
use clowder_protocol::{
    DevelopmentProbe, DevelopmentScope, PatchProgress, PatchRequest, ReviewResult, WorktreeVersion,
};
use std::fs::File;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, FileExt, MetadataExt};
use std::process::Stdio;
use tokio::io::AsyncReadExt;

pub(super) type Active = tokio::sync::Mutex<Option<Session>>;

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Registration {
    pub binding: WorktreePermit,
    development_v1: Option<DevelopmentScope>,
    #[serde(default)]
    review_v1: bool,
    codex_binary: PathBuf,
    offline_model_port: Option<u16>,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct DeliveryRegistration {
    origin: clowder_protocol::ThreadOrigin,
    codex_binary: PathBuf,
    offline_model_port: u16,
}

pub(super) struct Delivery {
    instance: Instance,
    origin: clowder_protocol::ThreadOrigin,
}

impl Delivery {
    pub(super) fn register(
        entry: DeliveryRegistration,
        permit: &WorktreePermit,
        state: &Path,
    ) -> Option<Self> {
        if !entry.origin.valid()
            || permit.session_id == "new"
            || state.canonicalize().ok()? != state
        {
            return None;
        }
        let instance = Instance::pin(
            &entry.codex_binary,
            permit,
            state,
            Some(entry.offline_model_port),
            None,
        )?;
        Some(Self {
            instance,
            origin: entry.origin,
        })
    }

    pub(super) async fn handle(
        &self,
        git: &GitService,
        permit: &WorktreePermit,
        request: &clowder_protocol::DeliveryRequest,
        generation: Option<u64>,
    ) -> Option<()> {
        let i = &self.instance;
        if request.delivery.origin != self.origin {
            return None;
        }
        let _slot = i.slot.try_acquire().ok()?;
        if request.action != clowder_protocol::DeliveryAction::Lookup {
            i.check_binary().await?;
        }
        clowder_daemon::codex::patch::deliver(
            git,
            permit,
            request,
            generation,
            &i.binary,
            &i.state,
            i.offline_model_port?,
        )
        .await
    }
}

struct Receipt {
    request_digest: [u8; 32],
    result: ReviewResult,
}

pub(super) struct Instance {
    receipt: Arc<ReceiptCache<Receipt, 1>>,
    scope: Option<DevelopmentScope>,
    path: PathBuf,
    binary: File,
    stamp: (u64, u64, i64, i64),
    pub(super) offline_model_port: Option<u16>,
    state: PathBuf,
    slot: tokio::sync::Semaphore,
}

// Inspection and dispatch can overlap. Contention is not evidence that
// the active grant is invalid. Keep the per-instance order across reconnects.
async fn enter<'a>(
    slot: &'a tokio::sync::Semaphore,
    active: &'a Active,
) -> Option<(
    tokio::sync::SemaphorePermit<'a>,
    tokio::sync::MutexGuard<'a, Option<Session>>,
)> {
    Some((slot.acquire().await.ok()?, active.lock().await))
}

fn stamp(meta: std::fs::Metadata) -> (u64, u64, i64, i64) {
    (meta.dev(), meta.ino(), meta.ctime(), meta.ctime_nsec())
}

impl Instance {
    pub(super) fn register(entry: &Registration, state: &Path) -> Option<Self> {
        let path = &entry.codex_binary;
        let permit = &entry.binding;
        if permit.session_id != "new"
            || match &entry.development_v1 {
                Some(scope) => entry.review_v1 || !scope.valid(),
                None => !entry.review_v1 || entry.offline_model_port.is_none(),
            }
        {
            return None;
        }
        Self::pin(
            path,
            permit,
            state,
            entry.offline_model_port,
            entry.development_v1.clone(),
        )
    }

    fn pin(
        path: &Path,
        permit: &WorktreePermit,
        state: &Path,
        offline_model_port: Option<u16>,
        scope: Option<DevelopmentScope>,
    ) -> Option<Self> {
        if offline_model_port.is_some_and(|port| {
            port < 1024
                || !state.is_absolute()
                || !Path::new("/usr/bin/bwrap").is_file()
                || state.starts_with(&permit.project)
        }) || permit.uid == 0
            || path.canonicalize().ok()? != *path
            || path.starts_with(&permit.project)
            || path.file_name()? != "codex"
        {
            return None;
        }
        let meta = path.metadata().ok()?;
        if !meta.is_file()
            || meta.mode() & 0o6022 != 0
            || meta.mode() & 0o111 == 0
            || !(meta.uid() == 0 || meta.uid() == permit.uid)
        {
            return None;
        }
        let binary = File::open(path).ok()?;
        let mut magic = [0; 4];
        binary.read_exact_at(&mut magic, 0).ok()?;
        let registered = stamp(meta);
        if magic != *b"\x7fELF" || stamp(binary.metadata().ok()?) != registered {
            return None;
        }
        Some(Self {
            receipt: Default::default(),
            path: path.to_path_buf(),
            binary,
            stamp: registered,
            offline_model_port,
            state: state.into(),
            scope,
            slot: tokio::sync::Semaphore::new(1),
        })
    }

    pub(super) fn reviewer(&self) -> bool {
        self.scope.is_none()
    }

    pub(super) async fn review(
        &self,
        git: &GitService,
        local: &WorktreePermit,
        request: &clowder_protocol::ReviewRequest,
        generation: Option<u64>,
        lookup: Option<(u64, bool)>,
    ) -> Option<ReviewResult> {
        if !self.reviewer() || !clowder_protocol::is_valid_chat_request_id(&request.request_id) {
            return None;
        }
        let _slot = self.slot.try_acquire().ok()?;
        self.check_binary().await?;
        let request_digest = clowder_protocol::sha256_bytes(&serde_json::to_vec(request).ok()?);
        if let Some((current, recover)) = lookup {
            let cached = self.receipt.find(|r| {
                (recover && r.request_digest == request_digest).then(|| r.result.clone())
            });
            return clowder_daemon::codex::patch::review_end(
                git,
                local,
                request,
                generation,
                current,
                &self.state,
                cached,
            );
        }
        let result = clowder_daemon::codex::patch::review(
            git,
            local,
            request,
            generation,
            &self.binary,
            &self.state,
            self.offline_model_port?,
        )
        .await?;
        if matches!(
            result,
            ReviewResult::Completed(_) | ReviewResult::Interrupted
        ) {
            self.receipt.insert(Receipt {
                request_digest,
                result: result.clone(),
            });
        }
        // Interrupted is only understood by the negotiated recovery exchange.
        (!matches!(result, ReviewResult::Interrupted)).then_some(result)
    }

    pub(super) async fn inspect(
        &self,
        git: &GitService,
        local: &WorktreePermit,
        request: DevelopmentProbe,
        generation: Option<u64>,
        active: &Active,
    ) -> Option<WorktreeVersion> {
        let (_slot, guard) = enter(&self.slot, active).await?;
        let version = if let Some(turn) = guard.as_ref() {
            if generation != Some(request.probe.generation) {
                return None;
            }
            turn.inspect(&request)?
        } else {
            git.inspect_development(local, self.scope.as_ref()?, request, generation)
                .await?
        };
        self.check_binary().await?;
        Some(version)
    }
    async fn check_binary(&self) -> Option<()> {
        if stamp(self.path.metadata().ok()?) != self.stamp {
            return None;
        }
        // Exec the pinned ELF, never a project wrapper. No inherited home, config or stdin.
        let mut child =
            tokio::process::Command::new(format!("/proc/self/fd/{}", self.binary.as_raw_fd()))
                .arg0("codex")
                .arg("--version")
                .current_dir("/")
                .env_clear()
                .env("HOME", "/nonexistent")
                .env("CODEX_HOME", "/nonexistent")
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .stdout(Stdio::piped())
                .kill_on_drop(true)
                .spawn()
                .ok()?;
        let mut output = Vec::new();
        child
            .stdout
            .take()?
            .take(128)
            .read_to_end(&mut output)
            .await
            .ok()?;
        (child.wait().await.ok()?.success()
            && output
                == format!(
                    "codex-cli {}\n",
                    self.scope.as_ref().map_or("0.179.0", |s| &s.codex_version)
                )
                .as_bytes()
            && stamp(self.path.metadata().ok()?) == self.stamp)
            .then_some(())
    }

    pub(super) async fn execute(
        &self,
        git: &GitService,
        local: &WorktreePermit,
        request: &PatchRequest,
        generation: Option<u64>,
        active: &Active,
        cancel: &watch::Receiver<bool>,
    ) -> Option<PatchProgress> {
        let port = self.offline_model_port?;
        let (_slot, mut guard) = enter(&self.slot, active).await?;
        let probe = &request.target.probe;
        if generation != Some(probe.generation)
            || !clowder_protocol::development_root(&probe.permit.session_id)
            || &request.target.scope != self.scope.as_ref()?
        {
            return None;
        }
        self.check_binary().await?;
        let root = self.state.join(&probe.permit.session_id);
        let mut turn = if request.answer.is_none() {
            if guard.is_some()
                || git
                    .inspect_development(
                        local,
                        self.scope.as_ref()?,
                        request.target.clone(),
                        generation,
                    )
                    .await?
                    != request.base
            {
                return None;
            }
            std::fs::DirBuilder::new().mode(0o700).create(&root).ok()?;
            File::open(&self.state).ok()?.sync_all().ok()?;
            Session::open(git, request, &self.binary, &root, port).await?
        } else {
            guard.take()?
        };
        let progress = turn.advance(request, &root, cancel).await?;
        if progress.pending.is_some() {
            *guard = Some(turn);
        }
        Some(progress)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::FutureExt;

    #[tokio::test]
    async fn patch_inspection_contention_waits_for_the_live_turn() {
        let slot = tokio::sync::Semaphore::new(1);
        let active = Active::default();
        let first = enter(&slot, &active).await.unwrap();
        let mut next = std::pin::pin!(enter(&slot, &active));
        assert!(next.as_mut().now_or_never().is_none());
        drop(first);
        assert!(next.await.is_some());
    }
}
