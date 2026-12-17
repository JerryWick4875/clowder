use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Local daemon identity for one paired environment. Contains a long-term
/// credential, so the file and its directory are restricted to the owner.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Identity {
    /// Normalized HTTPS origin of the Server this identity is bound to.
    pub server: String,
    pub environment_id: String,
    pub device_name: String,
    pub system_account: String,
    pub credential: String,
}

/// Resolve the independent local state directory, preferring an explicit flag
/// and then XDG state storage. Never falls back to the working directory.
pub fn resolve_state_dir(explicit: Option<PathBuf>) -> Result<PathBuf, String> {
    if let Some(path) = explicit {
        return Ok(path);
    }
    if let Some(xdg) = std::env::var_os("XDG_STATE_HOME").filter(|value| !value.is_empty()) {
        return Ok(PathBuf::from(xdg).join("clowder").join("daemon"));
    }
    if let Some(home) = std::env::var_os("HOME").filter(|value| !value.is_empty()) {
        return Ok(PathBuf::from(home)
            .join(".local")
            .join("state")
            .join("clowder")
            .join("daemon"));
    }
    Err(
        "无法确定本地状态目录。请用 --state-dir 或 CLOWDER_DAEMON_STATE_DIR 指定独立受限目录。"
            .to_owned(),
    )
}

pub fn identity_path(state_dir: &Path) -> PathBuf {
    state_dir.join("identity.json")
}

#[cfg(unix)]
fn current_uid() -> u32 {
    unsafe extern "C" {
        fn geteuid() -> u32;
    }
    unsafe { geteuid() }
}

fn validate_existing_dir(dir: &Path, metadata: &std::fs::Metadata) -> Result<(), String> {
    if metadata.file_type().is_symlink() {
        return Err(format!(
            "状态目录 {} 是符号链接，拒绝使用或修改其权限。请改用独立的 --state-dir。",
            dir.display()
        ));
    }
    if !metadata.is_dir() {
        return Err(format!(
            "状态路径 {} 不是目录，拒绝覆盖已有文件。请改用独立的 --state-dir。",
            dir.display()
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let mode = metadata.permissions().mode() & 0o777;
        if metadata.uid() != current_uid() {
            return Err(format!(
                "状态目录 {} 不属于当前用户，拒绝使用或修改其权限。请改用独立的 --state-dir。",
                dir.display()
            ));
        }
        if mode & 0o077 != 0 {
            return Err(format!(
                "状态目录 {} 权限过宽（{:04o}，其他用户可访问）。不会擅自修改已有目录权限；请手动设为 0700 或改用新的 --state-dir。",
                dir.display(),
                mode
            ));
        }
    }
    Ok(())
}

/// Validate an existing restricted state directory or create a missing one
/// with owner-only permissions. Existing directories and their permissions are
/// never modified.
fn ensure_restricted_dir(dir: &Path) -> Result<(), String> {
    match std::fs::symlink_metadata(dir) {
        Ok(metadata) => validate_existing_dir(dir, &metadata),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            if let Some(parent) = dir.parent()
                && !parent.as_os_str().is_empty()
            {
                let mut parent_builder = std::fs::DirBuilder::new();
                parent_builder.recursive(true);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::DirBuilderExt;
                    parent_builder.mode(0o700);
                }
                parent_builder
                    .create(parent)
                    .map_err(|err| format!("无法创建身份存储目录 {}：{err}", dir.display()))?;
            }
            let mut builder = std::fs::DirBuilder::new();
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            let created = match builder.create(dir) {
                Ok(()) => true,
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => false,
                Err(err) => {
                    return Err(format!("无法创建身份存储目录 {}：{err}", dir.display()));
                }
            };
            let metadata = std::fs::symlink_metadata(dir)
                .map_err(|err| format!("无法检查身份存储目录 {}：{err}", dir.display()))?;
            validate_existing_dir(dir, &metadata)?;
            #[cfg(unix)]
            if created {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
                    .map_err(|err| format!("无法设置身份存储目录权限：{err}"))?;
            }
            let _ = created;
            Ok(())
        }
        Err(err) => Err(format!("无法检查身份存储目录 {}：{err}", dir.display())),
    }
}

/// Atomically save the identity with owner-only permissions. Refuses to
/// overwrite an existing identity (including a symlink) and publishes the new
/// file with an atomic no-clobber link so concurrent writers cannot replace an
/// identity.
pub fn save_identity(state_dir: &Path, identity: &Identity) -> Result<PathBuf, String> {
    ensure_restricted_dir(state_dir)?;
    let path = identity_path(state_dir);
    match std::fs::symlink_metadata(&path) {
        Ok(_) => {
            return Err(
                "状态目录已存在运行环境身份文件，不会覆盖。请先确认旧身份或改用新的 --state-dir。"
                    .to_owned(),
            );
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(format!("无法检查身份文件：{err}")),
    }
    let bytes =
        serde_json::to_vec(identity).map_err(|_| "无法序列化运行环境身份文件。".to_owned())?;
    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let tmp_name = format!(".identity.tmp.{}.{unique}", std::process::id());
    let tmp_path = state_dir.join(tmp_name);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(&tmp_path)
        .map_err(|err| format!("无法创建身份文件：{err}"))?;
    let write_result = file
        .write_all(&bytes)
        .and_then(|_| file.sync_all())
        .map_err(|err| format!("无法写入身份文件：{err}"));
    drop(file);
    if let Err(error) = write_result {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(error);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Err(err) =
            std::fs::set_permissions(&tmp_path, std::fs::Permissions::from_mode(0o600))
        {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(format!("无法设置身份文件权限：{err}"));
        }
    }
    // Atomic no-clobber publish: `hard_link` fails if the destination exists,
    // unlike `rename` which would silently replace a concurrently created file.
    match std::fs::hard_link(&tmp_path, &path) {
        Ok(()) => {
            let _ = std::fs::remove_file(&tmp_path);
            Ok(path)
        }
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
            let _ = std::fs::remove_file(&tmp_path);
            Err(
                "状态目录已存在运行环境身份文件，不会覆盖。请先确认旧身份或改用新的 --state-dir。"
                    .to_owned(),
            )
        }
        Err(err) => {
            let _ = std::fs::remove_file(&tmp_path);
            Err(format!("无法保存身份文件：{err}"))
        }
    }
}

pub fn load_identity(state_dir: &Path) -> Result<Identity, String> {
    match std::fs::symlink_metadata(state_dir) {
        Ok(metadata) => validate_existing_dir(state_dir, &metadata)?,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(format!("无法检查状态目录：{err}")),
    }
    let path = identity_path(state_dir);
    let metadata = match std::fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Err(format!(
                "未找到运行环境身份文件 {}。请先运行 clowder-daemon pair 完成配对。",
                path.display()
            ));
        }
        Err(err) => return Err(format!("无法检查身份文件：{err}")),
    };
    if metadata.file_type().is_symlink() || !metadata.file_type().is_file() {
        return Err(
            "身份文件是符号链接或非常规文件，拒绝读取凭据。请改用新的 --state-dir。".to_owned(),
        );
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let mode = metadata.permissions().mode() & 0o777;
        if metadata.uid() != current_uid() {
            return Err("身份文件不属于当前用户，拒绝读取凭据。".to_owned());
        }
        if mode & 0o077 != 0 {
            return Err(
                "身份文件权限过宽（其他用户可以读取凭据）。请将状态目录设为 0700、identity.json 设为 0600 后重试。"
                    .to_owned(),
            );
        }
    }
    let bytes = std::fs::read(&path).map_err(|err| format!("无法读取身份文件：{err}"))?;
    let identity: Identity = serde_json::from_slice(&bytes)
        .map_err(|_| "身份文件格式无效，无法读取运行环境身份。".to_owned())?;
    if identity.server.is_empty()
        || identity.environment_id.is_empty()
        || identity.device_name.is_empty()
        || identity.system_account.is_empty()
        || identity.credential.len() < 32
    {
        return Err("身份文件缺少必要字段，无法连接中心服务。".to_owned());
    }
    Ok(identity)
}
