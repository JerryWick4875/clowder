//! A trusted local binary, kept separate from all ordinary adapter registries.
use super::*;
use clowder_protocol::{DevelopmentProbe, DevelopmentScope, WorktreeVersion};
use std::fs::File;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileExt, MetadataExt};
use std::process::Stdio;
use tokio::io::AsyncReadExt;

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Registration {
    pub binding: WorktreePermit,
    development_v1: DevelopmentScope,
    codex_binary: PathBuf,
}

pub(super) struct Instance {
    scope: DevelopmentScope,
    path: PathBuf,
    binary: File,
    stamp: (u64, u64, i64, i64),
    slot: tokio::sync::Semaphore,
}

fn stamp(meta: std::fs::Metadata) -> (u64, u64, i64, i64) {
    (meta.dev(), meta.ino(), meta.ctime(), meta.ctime_nsec())
}

impl Instance {
    pub(super) fn register(entry: &Registration) -> Option<Self> {
        let path = &entry.codex_binary;
        let permit = &entry.binding;
        if permit.session_id != "new"
            || !entry.development_v1.valid()
            || permit.uid == 0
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
            path: path.clone(),
            binary,
            stamp: registered,
            scope: entry.development_v1.clone(),
            slot: tokio::sync::Semaphore::new(1),
        })
    }

    pub(super) async fn inspect(
        &self,
        git: &GitService,
        local: &WorktreePermit,
        request: DevelopmentProbe,
        generation: Option<u64>,
    ) -> Option<WorktreeVersion> {
        let _slot = self.slot.try_acquire().ok()?;
        let version = git
            .inspect_development(local, &self.scope, request, generation)
            .await?;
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
            && output == format!("codex-cli {}\n", self.scope.codex_version).as_bytes()
            && stamp(self.path.metadata().ok()?) == self.stamp)
            .then_some(version)
    }
}
