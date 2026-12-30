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
        clowder_offline::publish_snapshot(source, output, "clowder.db", |db| {
            upgrade_copy(db).map_err(|e| match e {
                super::StoreError::UnsupportedSchema(_) => "仅支持从 v8、v9 或 v10 升级",
                super::StoreError::InvalidSchema => {
                    "v8、v9 或 v10 结构或数据不兼容，请核对完整冷备"
                }
                _ => "请核对输出目录、权限、空间和冷备完整性",
            })
        })
    });
    match result {
        Ok(()) => {
            println!("已生成独立的 v11 副本，请先只读核对再恢复。");
            ExitCode::SUCCESS
        }
        Err(reason) => {
            eprintln!("升级失败：{reason}。保留原冷备，隔离本次输出，另选新目录重试。");
            ExitCode::FAILURE
        }
    }
}

#[cfg(target_os = "linux")]
pub(super) fn verify_copy(
    tx: &super::Connection,
    reference: &super::Connection,
) -> Result<(), super::StoreError> {
    use super::{Connection, StoreError};

    // Compare the complete source catalog before running any DDL on the copy.
    fn catalog(conn: &Connection) -> rusqlite::Result<Vec<String>> {
        conn.prepare(
            "SELECT sql FROM sqlite_schema WHERE name NOT GLOB 'sqlite_*' ORDER BY type, name",
        )?
        .query_map([], |row| row.get(0))?
        .collect()
    }

    if catalog(tx)? != catalog(reference)?
        || tx.query_row("PRAGMA integrity_check", [], |r| r.get::<_, String>(0))? != "ok"
        || tx.prepare("PRAGMA foreign_key_check")?.exists([])?
    {
        return Err(StoreError::InvalidSchema);
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn upgrade_copy(path: &Path) -> Result<(), super::StoreError> {
    use super::{Connection, Store, StoreError, TransactionBehavior};

    let mut conn = Store::connect(path, false)?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let version = Store::schema_version(&tx)?;
    if !matches!(version, 8..=10) {
        return Err(StoreError::UnsupportedSchema(version));
    }
    let reference = Connection::open_in_memory()?;
    Store::create_v8_tables(&reference)?;
    if version >= 9 {
        reference.execute_batch(super::SESSION_ORGANIZATION_SQL)?;
    }
    if version == 10 {
        reference.execute_batch(super::BOT_REMINDERS_SQL)?;
    }
    verify_copy(&tx, &reference)?;
    if version == 8 {
        tx.execute_batch(super::SESSION_ORGANIZATION_SQL)?;
    }
    if version < 10 {
        tx.execute_batch(super::BOT_REMINDERS_SQL)?;
    }
    Store::install_bot_memory(&tx)?;
    tx.commit()?;
    drop(conn);
    Store::inspect_for_serve(path)
}
