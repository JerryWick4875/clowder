//! The proof binds an ACP handshake to the controlled Linux launcher.
//! Only effective, non-secret settings participate. Probe processes never see
//! a Bot directory, even when testing the bind mount.

use super::{config_declares_clarify_toolset, ensure_private_dir, resolve_config_default_model};
use crate::acp::transport::AcpInitialize;
use crate::opencode::AdapterError;
use crate::targets::{ConfigSourceKind, InstanceDef, validate_instance_def};
use sha2::{Digest, Sha256};
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

const AGENT: &str = "hermes-agent";
const VERSION: &str = "1.0.0";
const BWRAP: &str = "/usr/bin/bwrap";

pub(super) fn supported(init: &AcpInitialize) -> bool {
    init.agent_name.as_deref() == Some(AGENT) && init.agent_version.as_deref() == Some(VERSION)
}

pub(super) async fn identity(def: &InstanceDef) -> Option<String> {
    if !cfg!(target_os = "linux")
        || def.tool != clowder_protocol::TOOL_HERMES
        || !(def.args.is_empty() || def.args == ["acp"])
    {
        return None;
    }
    let def = def.clone();
    tokio::task::spawn_blocking(move || {
        validate_instance_def(&def).ok()?;
        let mut digest = Sha256::new();
        let sources = def
            .config_sources
            .iter()
            .map(|s| {
                let path = s.path.as_deref();
                let model = path
                    .filter(|_| s.kind == ConfigSourceKind::HermesConfigReadOnly)
                    .and_then(resolve_config_default_model);
                let clarify = s.kind == ConfigSourceKind::HermesConfigReadOnly
                    && path.is_some_and(config_declares_clarify_toolset);
                (s.kind.as_str(), path, &s.endpoint, model, clarify)
            })
            .collect::<Vec<_>>();
        let upstream = if sources.iter().any(|s| s.2.is_some()) {
            None
        } else {
            std::env::var("LITELLM_BASE_URL").ok()
        };
        digest.update(
            serde_json::to_vec(&(
                "clowder/hermes-memory/v1",
                AGENT,
                VERSION,
                &def.id,
                &def.binary,
                &def.args,
                &def.root,
                &def.system_account,
                sources,
                upstream,
            ))
            .ok()?,
        );
        let mut binary = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&def.binary)
            .ok()?;
        let meta = binary.metadata().ok()?;
        if !meta.is_file() || meta.len() > 64 * 1024 * 1024 {
            return None;
        }
        if std::io::copy(&mut binary, &mut digest).ok()? != meta.len() {
            return None;
        }
        Some(format!("{:x}", digest.finalize()))
    })
    .await
    .ok()
    .flatten()
}

fn launcher() -> Command {
    let mut cmd = Command::new(BWRAP);
    // Detached gateways inherit the mount and die with this PID namespace.
    // Keep the existing workspace and loopback broker accessible.
    cmd.env_clear().args([
        "--die-with-parent",
        "--unshare-pid",
        "--bind",
        "/",
        "/",
        "--dev",
        "/dev",
        "--proc",
        "/proc",
    ]);
    cmd
}

pub(super) async fn can_mount(home: &Path) -> bool {
    let source = home.join("mount-check-source");
    let dest = home.join("mount-check-target");
    if ensure_private_dir(&source).is_err() || ensure_private_dir(&dest).is_err() {
        return false;
    }
    let mut cmd = launcher();
    cmd.arg("--bind")
        .arg(&source)
        .arg(&dest)
        .args(["--", "/usr/bin/test"])
        .arg(&source)
        .arg("-ef")
        .arg(&dest)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut cmd = tokio::process::Command::from(cmd);
    matches!(
        tokio::time::timeout(Duration::from_secs(2), cmd.kill_on_drop(true).status()).await,
        Ok(Ok(status)) if status.success()
    )
}

// The native store follows links when loading notes. Reject aliases left
// behind by a partial restore, including aliases to another Bot's notes.
fn check_file(path: &Path) -> Result<(), AdapterError> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() && meta.nlink() == 1 => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        _ => Err(AdapterError::StartFailed(
            "Hermes memory file is not private".into(),
        )),
    }
}

// Hermes treats unreadable or invalid UTF-8 notes as empty at startup.
// Check the existing files without creating or repairing anything.
fn check_store_entry(path: &Path, lock: bool) -> Result<(), AdapterError> {
    use std::io::Read;

    const MAX_NOTE_BYTES: u64 = 2 * 1024 * 1024;
    let invalid = || AdapterError::StartFailed("Hermes memory unavailable".into());
    check_file(path)?;
    let file = match std::fs::OpenOptions::new()
        .read(true)
        .write(lock)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(_) => return Err(invalid()),
    };
    let meta = file.metadata().map_err(|_| invalid())?;
    let required = if lock { 0o600 } else { 0o400 };
    if !meta.is_file() || meta.nlink() != 1 || meta.mode() & required != required {
        return Err(invalid());
    }
    if !lock {
        let len = file
            .take(MAX_NOTE_BYTES + 1)
            .read_to_string(&mut String::new())
            .map_err(|_| invalid())?;
        if len as u64 > MAX_NOTE_BYTES {
            return Err(invalid());
        }
    }
    Ok(())
}

pub(super) fn command(
    def: &InstanceDef,
    home: &Path,
    binding: &clowder_protocol::BotMemory,
) -> Result<Command, AdapterError> {
    use clowder_protocol::BotMemoryMode;

    let mut cmd = launcher();
    let config = home.join("config.yaml");
    check_file(&config)?;
    cmd.arg("--ro-bind").arg(&config).arg(&config);
    if binding.mode == BotMemoryMode::Native {
        let base = def.root.join("hermes-memories");
        let source = base.join(&binding.scope);
        let destination = home.join("memories");
        for dir in [&base, &source, &destination] {
            ensure_private_dir(dir)?;
        }
        for file in ["MEMORY.md", "USER.md"] {
            check_store_entry(&source.join(file), false)?;
            check_store_entry(&source.join(format!("{file}.lock")), true)?;
        }
        cmd.arg("--bind").arg(source).arg(destination);
    }
    cmd.arg("--").arg(&def.binary);
    Ok(cmd)
}
