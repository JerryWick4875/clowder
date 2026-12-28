use std::path::Path;
use std::process::ExitCode;

#[cfg(not(target_os = "linux"))]
pub fn migrate_snapshot(_: &Path, _: &Path) -> ExitCode {
    eprintln!("升级仅支持 Linux 上只读挂载的独立冷备。");
    ExitCode::FAILURE
}

#[cfg(target_os = "linux")]
pub fn migrate_snapshot(snapshot: &Path, output: &Path) -> ExitCode {
    let result = clowder_offline::snapshot_file(snapshot, "clowder.db").and_then(|source| {
        publish(source, output).map_err(|e| match e {
            super::StoreError::UnsupportedSchema(_) => "仅支持从 v8 或 v9 升级",
            super::StoreError::InvalidSchema => "v8 或 v9 结构或数据不兼容，请核对完整冷备",
            _ => "请核对输出目录、权限、空间和冷备完整性",
        })
    });
    match result {
        Ok(()) => {
            println!("已生成独立的 v10 副本，请先只读核对再恢复。");
            ExitCode::SUCCESS
        }
        Err(reason) => {
            eprintln!("升级失败：{reason}。保留原冷备，隔离本次输出，另选新目录重试。");
            ExitCode::FAILURE
        }
    }
}

#[cfg(target_os = "linux")]
fn publish(mut source: std::fs::File, output: &Path) -> Result<(), super::StoreError> {
    use super::StoreError;
    use rustix::fs::{self, Mode, OFlags, RenameFlags, ResolveFlags};
    use std::fs::{File, OpenOptions};
    use std::io;
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

    let invalid = || StoreError::UnsafePath("无效的输出路径".into());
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
        .map_err(io::Error::from)?,
    );
    let meta = parent.metadata()?;
    if meta.uid() != rustix::process::geteuid().as_raw() || meta.mode() & 0o022 != 0 {
        return Err(invalid());
    }
    let pinned = format!("/proc/self/fd/{}", parent.as_raw_fd());
    let staging = tempfile::Builder::new()
        .prefix(".clowder-migrate-")
        .permissions(std::os::unix::fs::PermissionsExt::from_mode(0o700))
        .tempdir_in(pinned)?;
    let db = staging.path().join("clowder.db");
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&db)?;
    let before = source.metadata()?;
    let copied = io::copy(&mut source, &mut file)?;
    let after = source.metadata()?;
    if copied != before.len()
        || (before.ctime(), before.ctime_nsec()) != (after.ctime(), after.ctime_nsec())
    {
        return Err(StoreError::InvalidSchema);
    }
    file.sync_all()?;
    drop(file);
    upgrade_copy(&db)?;
    File::open(staging.path())?.sync_all()?;
    fs::renameat_with(
        fs::CWD,
        staging.path(),
        &parent,
        name,
        RenameFlags::NOREPLACE,
    )
    .map_err(io::Error::from)?;
    let _ = staging.keep();
    parent.sync_all()?;
    Ok(())
}

#[cfg(target_os = "linux")]
fn upgrade_copy(path: &Path) -> Result<(), super::StoreError> {
    use super::{Connection, Store, StoreError, TransactionBehavior};

    // Compare the complete source catalog before running any DDL on the copy.
    fn catalog(conn: &Connection) -> rusqlite::Result<Vec<String>> {
        conn.prepare(
            "SELECT sql FROM sqlite_schema WHERE name NOT GLOB 'sqlite_*' ORDER BY type, name",
        )?
        .query_map([], |row| row.get(0))?
        .collect()
    }

    let mut conn = Store::connect(path, false)?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let version = Store::schema_version(&tx)?;
    if !matches!(version, 8 | 9) {
        return Err(StoreError::UnsupportedSchema(version));
    }
    let reference = Connection::open_in_memory()?;
    Store::create_v8_tables(&reference)?;
    if version == 9 {
        reference.execute_batch(super::SESSION_ORGANIZATION_SQL)?;
    }
    if catalog(&tx)? != catalog(&reference)?
        || tx.query_row("PRAGMA integrity_check", [], |r| r.get::<_, String>(0))? != "ok"
        || tx.prepare("PRAGMA foreign_key_check")?.exists([])?
    {
        return Err(StoreError::InvalidSchema);
    }
    if version == 8 {
        tx.execute_batch(super::SESSION_ORGANIZATION_SQL)?;
    }
    Store::install_bot_reminders(&tx)?;
    tx.commit()?;
    drop(conn);
    Store::inspect_for_serve(path)
}
