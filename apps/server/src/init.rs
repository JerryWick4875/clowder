use std::io::{BufRead, IsTerminal};
use std::path::Path;

use crate::auth::{
    MAX_PASSWORD_BYTES, MAX_USERNAME_CHARS, MIN_PASSWORD_CHARS, MIN_USERNAME_CHARS, hash_password,
    is_valid_username, now_unix_secs,
};
use crate::config::InitArgs;
use crate::db::{Store, StoreError};
use crate::error::CliError;

/// Run local first-run account initialization without any network listener.
pub fn run_init(args: InitArgs) -> Result<(), CliError> {
    let username = validate_username(&args.username)?;
    let password = read_password()?;
    validate_password(&password)?;
    let hash = hash_password(&password).map_err(CliError::runtime)?;
    drop(password);

    let (store, freshly_initialized) = Store::open_for_init(&args.database)
        .map_err(|err| map_store_error(&args.database, "open_for_init", err))?;
    #[cfg(unix)]
    if freshly_initialized {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&args.database, std::fs::Permissions::from_mode(0o600))
            .map_err(|err| CliError::runtime(format!("无法设置数据库文件权限：{err}")))?;
    }
    store
        .create_initial_account(&username, &hash, now_unix_secs())
        .map_err(|err| match err {
            StoreError::AlreadyInitialized => CliError::runtime(
                "数据库已初始化账号，不会覆盖已有账号。如需重置，请备份后删除数据库文件并重新运行 clowder-server init。",
            ),
            other => map_store_error(&args.database, "create_initial_account", other),
        })?;
    println!("已初始化本机账号 {username}。");
    Ok(())
}

fn map_store_error(path: &Path, stage: &'static str, err: StoreError) -> CliError {
    match err {
        StoreError::AlreadyInitialized => CliError::runtime(
            "数据库已初始化账号，不会覆盖已有账号。如需重置，请备份后删除数据库文件并重新运行 clowder-server init。",
        ),
        StoreError::Uninitialized => CliError::runtime(format!(
            "数据库尚未初始化：{}。请先在本机运行 clowder-server init。",
            path.display()
        )),
        StoreError::UnsupportedSchema(found) => {
            CliError::runtime(crate::db::unsupported_schema_message(path, found))
        }
        StoreError::WalMode => CliError::runtime(crate::db::wal_unsupported_message(path)),
        StoreError::ForeignObjects => CliError::runtime(crate::db::foreign_objects_message(path)),
        StoreError::ExistingEmptyFile => CliError::runtime(crate::db::existing_empty_message(path)),
        StoreError::InvalidSchema => CliError::runtime(crate::db::invalid_schema_message(path)),
        StoreError::UnsafePath(reason) => {
            CliError::runtime(crate::db::unsafe_path_message(path, &reason))
        }
        StoreError::Sqlite(rusqlite::Error::SqliteFailure(ref failure, _)) => {
            CliError::runtime(format!(
                "无法读写数据库 {}：{err} (stage={stage} sqlite_extended_code={})",
                path.display(),
                failure.extended_code
            ))
        }
        other => CliError::runtime(format!(
            "无法读写数据库 {}：{other} (stage={stage})",
            path.display()
        )),
    }
}

fn validate_username(raw: &str) -> Result<String, CliError> {
    if !is_valid_username(raw) {
        return Err(CliError::usage(format!(
            "账号名无效：需要 {MIN_USERNAME_CHARS} 到 {MAX_USERNAME_CHARS} 个字符，且不能包含空白或控制字符。"
        )));
    }
    Ok(raw.to_owned())
}

fn validate_password(password: &str) -> Result<(), CliError> {
    if password.chars().count() < MIN_PASSWORD_CHARS {
        return Err(CliError::usage(format!(
            "密码至少需要 {MIN_PASSWORD_CHARS} 个字符，且不能为空。"
        )));
    }
    if password.len() > MAX_PASSWORD_BYTES {
        return Err(CliError::usage(format!(
            "密码过长：最多 {MAX_PASSWORD_BYTES} 字节。"
        )));
    }
    Ok(())
}

fn read_password() -> Result<String, CliError> {
    let stdin = std::io::stdin();
    if stdin.is_terminal() {
        let first = rpassword::prompt_password("设置登录密码（输入时不会显示）：")
            .map_err(|err| CliError::runtime(format!("无法从终端读取密码：{err}")))?;
        let second = rpassword::prompt_password("再次输入密码：")
            .map_err(|err| CliError::runtime(format!("无法从终端读取密码：{err}")))?;
        if first != second {
            return Err(CliError::usage("两次输入的密码不一致。"));
        }
        Ok(first)
    } else {
        let mut line = String::new();
        stdin
            .lock()
            .read_line(&mut line)
            .map_err(|err| CliError::runtime(format!("无法从标准输入读取密码：{err}")))?;
        while matches!(line.chars().last(), Some('\n' | '\r')) {
            line.pop();
        }
        Ok(line)
    }
}
