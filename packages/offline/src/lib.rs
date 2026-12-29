//! Cold-copy inspection and migration. The operator must stop writers before copying.
use rusqlite::Connection;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

pub fn snapshot_arg(mut args: impl Iterator<Item = std::ffi::OsString>) -> Option<PathBuf> {
    if args.next()? != "--snapshot" {
        return None;
    }
    let path = PathBuf::from(args.next()?);
    (args.next().is_none() && path.is_absolute()).then_some(path)
}

pub fn check(
    path: &Path,
    name: &str,
    validate: impl FnOnce(&Connection) -> Result<(), &'static str>,
) -> ExitCode {
    match open(path, name).and_then(|db| validate(&db)) {
        Ok(()) => {
            println!("数据库结构通过");
            ExitCode::SUCCESS
        }
        Err(message) => {
            eprintln!("数据库：{message}");
            ExitCode::FAILURE
        }
    }
}

pub const VERSION: &str = "版本不兼容，请使用匹配版本的备份";
pub const STRUCTURE: &str = "结构不兼容，请核对完整备份";
const UNSAFE: &str = "未检查，请提供停写后隔离的只读挂载副本，排除链接和旁文件";

#[cfg(not(target_os = "linux"))]
fn open(_: &Path, _: &str) -> Result<Connection, &'static str> {
    Err(UNSAFE)
}

#[cfg(target_os = "linux")]
fn open(path: &Path, name: &str) -> Result<Connection, &'static str> {
    use std::os::fd::AsRawFd;
    let source = snapshot_file(path, name)?;
    Connection::open_with_flags(
        format!(
            "file:/proc/self/fd/{}?mode=ro&immutable=1",
            source.as_raw_fd()
        ),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_URI,
    )
    .map_err(|_| STRUCTURE)
}

/// Pin a stopped, separately copied snapshot for read-only inspection or copying.
#[cfg(target_os = "linux")]
pub fn snapshot_file(path: &Path, name: &str) -> Result<std::fs::File, &'static str> {
    use rustix::fs::{self, Mode, OFlags, ResolveFlags, StatVfsMountFlags};
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::{FileExt, MetadataExt};

    if !path.is_absolute()
        || path.file_name() != Some(name.as_ref())
        || path
            .components()
            .any(|c| c == std::path::Component::ParentDir)
    {
        return Err(UNSAFE);
    }
    let dir = fs::openat2(
        fs::CWD,
        path.parent().ok_or(UNSAFE)?,
        OFlags::DIRECTORY | OFlags::PATH | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::NO_SYMLINKS,
    )
    .map_err(|_| UNSAFE)?;
    let flags = fs::fstatvfs(&dir).map_err(|_| UNSAFE)?.f_flag;
    if !flags.contains(StatVfsMountFlags::RDONLY) {
        return Err(UNSAFE);
    }
    for suffix in ["-wal", "-shm", "-journal"] {
        match fs::statat(
            &dir,
            format!("{name}{suffix}"),
            fs::AtFlags::SYMLINK_NOFOLLOW,
        ) {
            Err(rustix::io::Errno::NOENT) => {}
            _ => return Err(UNSAFE),
        }
    }
    let denied = "不可读或权限不符，请核对当前账号和数据库权限";
    let file = fs::openat2(
        &dir,
        name,
        OFlags::PATH | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_XDEV,
    )
    .map(std::fs::File::from)
    .map_err(|e| match e {
        rustix::io::Errno::NOENT => "缺失，请核对完整备份",
        rustix::io::Errno::ACCESS => denied,
        _ => UNSAFE,
    })?;
    let meta = file.metadata().map_err(|_| UNSAFE)?;
    if !meta.is_file() || meta.nlink() != 1 {
        return Err(UNSAFE);
    }
    if meta.uid() != rustix::process::geteuid().as_raw()
        || meta.mode() & 0o400 == 0
        || (name == "chat.sqlite" && meta.mode() & 0o7777 != 0o600)
    {
        return Err(denied);
    }
    let fd = format!("/proc/self/fd/{}", file.as_raw_fd());
    let source = std::fs::File::open(&fd).map_err(|_| denied)?;
    let mut header = [0; 20];
    source
        .read_exact_at(&mut header, 0)
        .map_err(|_| STRUCTURE)?;
    if header[18..].contains(&2) {
        return Err(UNSAFE);
    }
    Ok(source)
}

/// Inspect declared instance paths without opening a tool or credential for reading.
#[cfg(target_os = "linux")]
pub fn readable(path: &Path, directory: bool) -> bool {
    use rustix::fs::{self, Access, AtFlags, Mode, OFlags, ResolveFlags};
    if !path.is_absolute()
        || path
            .components()
            .any(|c| c == std::path::Component::ParentDir)
    {
        return false;
    }
    let Ok(file) = fs::openat2(
        fs::CWD,
        path,
        OFlags::PATH | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::NO_SYMLINKS,
    ) else {
        return false;
    };
    let access = if directory {
        Access::READ_OK | Access::EXEC_OK
    } else {
        Access::READ_OK
    };
    use std::os::fd::AsRawFd;
    let pinned = format!("/proc/self/fd/{}", file.as_raw_fd());
    fs::accessat(fs::CWD, pinned, access, AtFlags::EACCESS).is_ok()
}

#[cfg(not(target_os = "linux"))]
pub fn readable(_: &Path, _: bool) -> bool {
    false
}

/// Upgrade a pinned cold copy in private staging, then publish without replacement.
#[cfg(target_os = "linux")]
pub fn publish_snapshot(
    mut source: std::fs::File,
    output: &Path,
    name: &str,
    upgrade: impl FnOnce(&Path) -> Result<(), &'static str>,
) -> Result<(), &'static str> {
    if !matches!(name, "clowder.db" | "chat.sqlite") {
        return Err(UNSAFE);
    }
    let db_name = name;
    let failure = |_| "请核对输出目录、权限、空间和冷备完整性";
    use rustix::fs::{self, Mode, OFlags, RenameFlags, ResolveFlags};
    use std::fs::{File, OpenOptions};
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

    let invalid = || "无效的输出路径";
    if !output.is_absolute()
        || output
            .components()
            .any(|c| c == std::path::Component::ParentDir)
    {
        return Err(invalid());
    }
    let name = output.file_name().ok_or_else(invalid)?;
    let parent = File::from(
        fs::openat2(
            fs::CWD,
            output.parent().ok_or_else(invalid)?,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
            ResolveFlags::NO_SYMLINKS,
        )
        .map_err(|_| "请核对输出目录和权限")?,
    );
    let meta = parent.metadata().map_err(failure)?;
    if meta.uid() != rustix::process::geteuid().as_raw() || meta.mode() & 0o022 != 0 {
        return Err(invalid());
    }
    let pinned = format!("/proc/self/fd/{}", parent.as_raw_fd());
    let staging = tempfile::Builder::new()
        .prefix(".clowder-migrate-")
        .permissions(std::os::unix::fs::PermissionsExt::from_mode(0o700))
        .tempdir_in(pinned)
        .map_err(failure)?;
    let db = staging.path().join(db_name);
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&db)
        .map_err(failure)?;
    let before = source.metadata().map_err(failure)?;
    let copied = std::io::copy(&mut source, &mut file).map_err(failure)?;
    let after = source.metadata().map_err(failure)?;
    if copied != before.len()
        || (before.ctime(), before.ctime_nsec()) != (after.ctime(), after.ctime_nsec())
    {
        return Err(STRUCTURE);
    }
    file.sync_all().map_err(failure)?;
    drop(file);
    upgrade(&db)?;
    File::open(staging.path())
        .map_err(failure)?
        .sync_all()
        .map_err(failure)?;
    fs::renameat_with(
        fs::CWD,
        staging.path(),
        &parent,
        name,
        RenameFlags::NOREPLACE,
    )
    .map_err(|_| "请核对输出目录和权限")?;
    let _ = staging.keep();
    parent.sync_all().map_err(failure)?;
    Ok(())
}
