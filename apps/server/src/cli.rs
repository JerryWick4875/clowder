use std::ffi::OsString;
use std::path::PathBuf;

use clowder_protocol::PROTOCOL_VERSION;

use crate::config::{InitArgs, ServeArgs};

pub const NAME: &str = env!("CARGO_PKG_NAME");
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Commands accepted by the `clowder-server` executable.
#[derive(Debug, PartialEq, Eq)]
pub enum Command {
    Help(HelpTopic),
    Version,
    CheckDb(PathBuf),
    MigrateDb { snapshot: PathBuf, output: PathBuf },
    Init(InitArgs),
    Serve(ServeArgs),
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum HelpTopic {
    Main,
    CheckDb,
    MigrateDb,
    Init,
    Serve,
}

impl Command {
    pub fn version_line() -> String {
        format!("{NAME} {VERSION} (protocol {PROTOCOL_VERSION})")
    }

    pub fn help_text(topic: HelpTopic) -> String {
        match topic {
            HelpTopic::Main => main_help(),
            HelpTopic::CheckDb => format!(
                "用法：{NAME} check-db --snapshot <绝对路径>\n仅核对停写后独立复制并只读挂载的 clowder.db。通过退出 0，未检查或不兼容退出 1，参数错误退出 2。"
            ),
            HelpTopic::MigrateDb => format!(
                "用法：{NAME} migrate-db --snapshot <绝对路径> --output <新目录绝对路径>\n仅在 Linux 升级停写后隔离且只读挂载的 v8、v9、v10 或 v11 clowder.db，在新目录生成 v12 副本。成功退出 0，失败退出 1，参数错误退出 2。"
            ),
            HelpTopic::Init => init_help(),
            HelpTopic::Serve => serve_help(),
        }
    }
}

fn main_help() -> String {
    format!(
        "Clowder 中心服务，负责管理运行环境和会话。\n\
用法：{NAME} [--help | --version | init [选项] | serve [选项] | check-db [选项] | migrate-db [选项]]\n\
\n\
子命令：\n\
  migrate-db  从只读挂载的 v8、v9、v10 或 v11 冷备创建独立 v12 副本（Linux）\n\
  check-db --snapshot <绝对路径>  仅检查停写后独立复制并只读挂载的数据库\n\
  init   在本机初始化登录账号和 SQLite 数据库（只接受本机操作）\n\
  serve  默认启动 HTTPS 服务，同源提供 Web 与 API\n\
\n\
运行 {NAME} <子命令> --help 查看选项。"
    )
}

fn init_help() -> String {
    format!(
        "在本机首次初始化 Clowder 登录账号。\n\
用法：{NAME} init [--database <路径>] [--username <账号名>]\n\
\n\
选项：\n\
  --database <路径>   SQLite 数据库文件（默认取 CLOWDER_DATABASE，否则 clowder.db）\n\
  --username <账号名>  内置账号名（默认 admin）\n\
  --help              显示本帮助\n\
\n\
密码从标准输入读取：在终端中无回显输入两次；管道输入时读取第一行。\n\
密码不接受命令行参数，也不会写入日志。数据库已有账号时不会覆盖。\n\
环境变量：CLOWDER_DATABASE"
    )
}

fn serve_help() -> String {
    format!(
        "启动 Clowder 服务（需要已初始化的数据库，默认 HTTPS 需显式指定证书）。\n\
用法：{NAME} serve [选项]\n\
\n\
选项：\n\
  --database <路径>     SQLite 数据库文件（默认取 CLOWDER_DATABASE，否则 clowder.db）\n\
  --bind <地址>         监听地址（默认取 CLOWDER_BIND，否则 127.0.0.1）\n\
  --port <端口>         监听端口（默认取 CLOWDER_PORT，否则 HTTPS 8443、HTTP 8080）\n\
  --ticket-trial        仅限独立 HTTPS 试用库，由本机私有管道输入单仓只读登记\n\
  --http                仅限回环或私有 IPv4 直连，密码、会话与数据明文传输\n\
  --https-port <端口>   与 --http 同用，另开 HTTPS 供 Daemon 等接入，须配置证书\n\
  --cert <路径>         PEM 证书链文件（默认取 CLOWDER_TLS_CERT）\n\
  --key <路径>          PEM 私钥文件（默认取 CLOWDER_TLS_KEY）\n\
  --web-dir <路径>      Web 构建目录（默认取 CLOWDER_WEB_DIR，否则 apps/web/dist）\n\
  --session-ttl-secs <秒> 登录会话有效期秒数（默认取 CLOWDER_SESSION_TTL_SECS，否则 43200）\n\
  --pairing-ttl-secs <秒> 配对邀请有效期秒数（默认取 CLOWDER_PAIRING_TTL_SECS，否则 300）\n\
  --help                显示本帮助\n\
\n\
单个 --database SQLite 文件保存账号、owner 能力、外部 token、登录会话、配对邀请、运行环境身份与目录，以及直聊会话/请求/事件/交互/恢复状态、引用投影和开发任务（当前 schema v12）。\n\
本地配置与数据在同一文件中，不需要任何额外的数据库文件；旧版本库会原样拒绝，不自动迁移或改写。\n\
环境变量：CLOWDER_DATABASE、CLOWDER_BIND、CLOWDER_PORT、CLOWDER_TLS_CERT、\n\
CLOWDER_TLS_KEY、CLOWDER_WEB_DIR、CLOWDER_SESSION_TTL_SECS、\n\
CLOWDER_PAIRING_TTL_SECS"
    )
}

/// Parse process arguments (without argv[0]) into a command without echoing user input.
pub fn parse<I>(args: I) -> Result<Command, ParseError>
where
    I: IntoIterator<Item = OsString>,
{
    let mut args = args.into_iter();
    let Some(first) = args.next() else {
        return Ok(Command::Help(HelpTopic::Main));
    };
    let first = to_str(first)?;
    let mut args = args.peekable();
    match first.as_str() {
        "--help" => {
            if args.next().is_some() {
                return Err(ParseError);
            }
            Ok(Command::Help(HelpTopic::Main))
        }
        "migrate-db" => {
            let args = args.collect::<Vec<_>>();
            match args.as_slice() {
                [help] if help == "--help" => Ok(Command::Help(HelpTopic::MigrateDb)),
                [input, snapshot, dest, output]
                    if input == "--snapshot"
                        && dest == "--output"
                        && std::path::Path::new(snapshot).is_absolute()
                        && std::path::Path::new(output).is_absolute() =>
                {
                    Ok(Command::MigrateDb {
                        snapshot: snapshot.into(),
                        output: output.into(),
                    })
                }
                _ => Err(ParseError),
            }
        }
        "check-db" if args.peek().is_some_and(|arg| arg == "--help") => {
            if args.count() == 1 {
                Ok(Command::Help(HelpTopic::CheckDb))
            } else {
                Err(ParseError)
            }
        }
        "check-db" => clowder_offline::snapshot_arg(args)
            .map(Command::CheckDb)
            .ok_or(ParseError),
        "--version" => {
            if args.next().is_some() {
                return Err(ParseError);
            }
            Ok(Command::Version)
        }
        "init" => parse_init(args),
        "serve" => parse_serve(args),
        _ => Err(ParseError),
    }
}

fn parse_init<I>(args: I) -> Result<Command, ParseError>
where
    I: IntoIterator<Item = OsString>,
{
    let mut args = args.into_iter();
    let mut database = None;
    let mut username = None;
    while let Some(arg) = args.next() {
        let arg = to_str(arg)?;
        if arg == "--help" {
            if args.next().is_some() {
                return Err(ParseError);
            }
            return Ok(Command::Help(HelpTopic::Init));
        }
        let (name, inline) = split_option(&arg);
        let value = match inline {
            Some(value) => value.to_owned(),
            None => to_str(args.next().ok_or(ParseError)?)?.to_owned(),
        };
        match name {
            "--database" => database = Some(PathBuf::from(value)),
            "--username" => username = Some(value),
            _ => return Err(ParseError),
        }
    }
    let database = database
        .or_else(|| std::env::var_os("CLOWDER_DATABASE").map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from("clowder.db"));
    Ok(Command::Init(InitArgs {
        database,
        username: username.unwrap_or_else(|| "admin".to_owned()),
    }))
}

fn parse_serve<I>(args: I) -> Result<Command, ParseError>
where
    I: IntoIterator<Item = OsString>,
{
    let mut args = args.into_iter();
    let mut database = None;
    let mut bind = None;
    let mut ticket_trial = false;
    let mut http = false;
    let mut https_port = None;
    let mut port = None;
    let mut cert = None;
    let mut key = None;
    let mut web_dir = None;
    let mut session_ttl = None;
    let mut pairing_ttl = None;
    while let Some(arg) = args.next() {
        let arg = to_str(arg)?;
        if arg == "--help" {
            if args.next().is_some() {
                return Err(ParseError);
            }
            return Ok(Command::Help(HelpTopic::Serve));
        }
        if arg == "--ticket-trial" {
            ticket_trial = true;
            continue;
        }
        if arg == "--http" {
            http = true;
            continue;
        }
        let (name, inline) = split_option(&arg);
        let value = match inline {
            Some(value) => value.to_owned(),
            None => to_str(args.next().ok_or(ParseError)?)?.to_owned(),
        };
        match name {
            "--database" => database = Some(PathBuf::from(value)),
            "--bind" => bind = Some(value),
            "--port" => port = Some(value),
            "--https-port" => https_port = Some(value),
            "--cert" => cert = Some(PathBuf::from(value)),
            "--key" => key = Some(PathBuf::from(value)),
            "--web-dir" => web_dir = Some(PathBuf::from(value)),
            "--session-ttl-secs" => session_ttl = Some(value),
            "--pairing-ttl-secs" => pairing_ttl = Some(value),
            _ => return Err(ParseError),
        }
    }
    Ok(Command::Serve(ServeArgs {
        ticket_trial,
        database,
        bind,
        port,
        http,
        https_port,
        cert,
        key,
        web_dir,
        session_ttl_secs: session_ttl,
        pairing_ttl_secs: pairing_ttl,
    }))
}

fn split_option(arg: &str) -> (&str, Option<&str>) {
    match arg.split_once('=') {
        Some((name, value)) if name.starts_with("--") => (name, Some(value)),
        _ => (arg, None),
    }
}

fn to_str(arg: OsString) -> Result<String, ParseError> {
    arg.into_string().map_err(|_| ParseError)
}

#[derive(Debug)]
pub struct ParseError;
