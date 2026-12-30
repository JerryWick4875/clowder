use std::ffi::OsString;
use std::path::PathBuf;

use clowder_daemon::mcp_bridge::{FIXED_BRIDGE_BOOTSTRAP_FD, FIXED_BRIDGE_IPC_FD};

use crate::NAME;

#[derive(Debug, PartialEq, Eq)]
pub enum Command {
    Help(HelpTopic),
    Version,
    CheckDb(PathBuf),
    MigrateDb { snapshot: PathBuf, output: PathBuf },
    CheckInstances { explain: bool },
    Pair(PairArgs),
    Connect(ConnectArgs),
    McpBridge(McpBridgeArgs),
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum HelpTopic {
    Main,
    CheckDb,
    MigrateDb,
    CheckInstances,
    Pair,
    Connect,
    McpBridge,
}

#[derive(Debug, PartialEq, Eq, Clone)]
pub struct PairArgs {
    pub server: String,
    pub ca_cert: PathBuf,
    pub device_name: String,
    pub system_account: String,
    pub state_dir: Option<PathBuf>,
}

#[derive(Debug, PartialEq, Eq, Clone)]
pub struct ConnectArgs {
    pub server: String,
    pub ca_cert: PathBuf,
    pub state_dir: Option<PathBuf>,
    pub instances: Option<PathBuf>,
    pub binding_trial: bool,
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub struct McpBridgeArgs {
    pub ipc_fd: u32,
    pub bootstrap_fd: u32,
}

impl Command {
    pub fn help_text(topic: HelpTopic) -> String {
        match topic {
            HelpTopic::Main => main_help(),
            HelpTopic::MigrateDb => format!(
                "用法：{NAME} migrate-db --snapshot <绝对路径> --output <新目录绝对路径>\n仅在 Linux 升级停写后隔离且只读挂载的 v4 chat.sqlite，在新目录生成 v5 副本。成功退出 0，失败退出 1，参数错误退出 2。"
            ),
            HelpTopic::CheckDb => format!(
                "用法：{NAME} check-db --snapshot <绝对路径>\n仅核对停写后独立复制并只读挂载的 chat.sqlite。通过退出 0，未检查或不兼容退出 1，参数错误退出 2。"
            ),
            HelpTopic::CheckInstances => format!(
                "用法：{NAME} check-instances [--explain] < instances.json\n只从标准输入读取公开实例配置，不启动工具。--explain 逐项说明连接前的本地检查结果和下一步。通过退出 0，不通过退出 1，参数错误退出 2。"
            ),
            HelpTopic::Pair => pair_help(),
            HelpTopic::Connect => connect_help(),
            HelpTopic::McpBridge => mcp_bridge_help(),
        }
    }
}

fn main_help() -> String {
    format!(
        "Clowder 守护进程，负责在当前系统账号下管理 Agent 工具。\n\
用法：{NAME} [--help | --version | pair [选项] | connect [选项]]\n\
\n\
子命令：\n\
  check-instances [--explain]  离线检查实例配置及路径权限，加 --explain 查看连接前的逐项说明\n\
  migrate-db  从只读挂载的 v4 冷备创建独立 v5 副本（Linux）\n\
  check-db --snapshot <绝对路径>  仅检查停写后独立复制并只读挂载的数据库\n\
  pair     从标准输入读取一次性配对邀请，等待已登录用户核对确认后保存运行环境身份\n\
  connect  使用已保存的运行环境身份主动通过 WSS 连接中心服务\n\
  mcp-bridge  由守护进程拥有的内部 MCP bridge（固定 FD 3/4）\n\
\n\
pair/connect 选项：--server <https://主机:端口>、--ca-cert <PEM 路径>、--state-dir <目录>。\n\
配对邀请只从标准输入读取，不出现在命令行参数、URL 或日志中。\n\
运行 {NAME} pair --help 或 {NAME} connect --help 查看子命令选项。"
    )
}

fn pair_help() -> String {
    format!(
        "为当前系统账号登记新的运行环境身份（需要已登录用户在 Web 核对设备与系统账号后批准）。\n\
用法：{NAME} pair --server <https://主机:端口> --ca-cert <PEM 路径> \\\n\
    --device <设备名> --account <系统账号> [--state-dir <目录>]\n\
\n\
选项：\n\
  --server <URL>     中心服务 HTTPS 地址，必须为 https:// 且证书主机名匹配\n\
  --ca-cert <路径>   信任的 PEM CA 证书（默认取 CLOWDER_DAEMON_CA_CERT）\n\
  --device <设备名>  展示给用户核对的设备名称\n\
  --account <账号>   展示给用户核对的系统账号\n\
  --state-dir <目录> 独立受限的身份存储目录（默认取 CLOWDER_DAEMON_STATE_DIR，\
否则 $XDG_STATE_HOME/clowder/daemon 或 ~/.local/state/clowder/daemon）\n\
  --help             显示本帮助\n\
\n\
配对邀请从标准输入读取一行；临时邀请与长期凭据不会写入日志、URL 或命令行参数。\n\
批准后身份凭据保存为状态目录中的 identity.json（目录 0700、文件 0600）。"
    )
}

fn connect_help() -> String {
    format!(
        "使用已保存的运行环境身份主动连接中心服务，并在断线后重连。\n\
用法：{NAME} connect --server <https://主机:端口> --ca-cert <PEM 路径> [--state-dir <目录>]\n\
\n\
选项：\n\
  --server <URL>     与身份文件绑定的一致 HTTPS 地址\n\
  --ca-cert <路径>   信任的 PEM CA 证书（默认取 CLOWDER_DAEMON_CA_CERT）\n\
  --state-dir <目录> 身份存储目录（默认取 CLOWDER_DAEMON_STATE_DIR，\
否则 $XDG_STATE_HOME/clowder/daemon 或 ~/.local/state/clowder/daemon）\n\
  --binding-trial    从本机管道登记专用 Linux 工作树，核对已有会话或新开发会话的申请范围，不能与 --instances 同用\n\
  --instances <路径> 可选的 Agent 实例目录配置（JSON，默认取 CLOWDER_DAEMON_INSTANCES）\n\
  --help             显示本帮助\n\
\n\
凭据只通过 WSS 的 Authorization 请求头发送，不出现在 URL 或日志中。\n\
撤销后服务端会关闭连接，本命令停止并返回非零退出码。"
    )
}

fn mcp_bridge_help() -> String {
    format!(
        "Clowder 守护进程内部 MCP bridge（Mode A，仅限 Linux >= 5.3）。\n\
用法：{NAME} mcp-bridge --ipc-fd 3 --bootstrap-fd 4\n\
\n\
选项：\n\
  --ipc-fd 3        固定匿名 SOCK_SEQPACKET IPC 文件描述符（仅允许 3）\n\
  --bootstrap-fd 4  固定一次性匿名 bootstrap 管道文件描述符（仅允许 4）\n\
  --help            显示本帮助"
    )
}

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
        "check-instances" => match args.next() {
            None => Ok(Command::CheckInstances { explain: false }),
            Some(arg) if arg == "--explain" && args.next().is_none() => {
                Ok(Command::CheckInstances { explain: true })
            }
            Some(arg) if arg == "--help" && args.next().is_none() => {
                Ok(Command::Help(HelpTopic::CheckInstances))
            }
            _ => Err(ParseError),
        },
        "migrate-db" => match args.collect::<Vec<_>>().as_slice() {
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
        },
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
        "pair" => parse_pair(args),
        "connect" => parse_connect(args),
        "mcp-bridge" => parse_mcp_bridge(args),
        _ => Err(ParseError),
    }
}

fn parse_mcp_bridge<I>(args: I) -> Result<Command, ParseError>
where
    I: IntoIterator<Item = OsString>,
{
    let mut iter = args.into_iter();
    let mut ipc = None;
    let mut bootstrap = None;
    while let Some(raw) = iter.next() {
        let arg = to_str(raw)?;
        if arg == "--help" {
            if ipc.is_some() || bootstrap.is_some() || iter.next().is_some() {
                return Err(ParseError);
            }
            return Ok(Command::Help(HelpTopic::McpBridge));
        }
        let (name, inline) = split_option(&arg);
        if name != "--ipc-fd" && name != "--bootstrap-fd" {
            return Err(ParseError);
        }
        let value = match inline {
            Some(v) => v.to_owned(),
            None => to_str(iter.next().ok_or(ParseError)?)?,
        };
        if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
            return Err(ParseError);
        }
        let parsed = value.parse::<u32>().map_err(|_| ParseError)?;
        match name {
            "--ipc-fd" if ipc.is_none() => ipc = Some(parsed),
            "--bootstrap-fd" if bootstrap.is_none() => bootstrap = Some(parsed),
            _ => return Err(ParseError),
        }
    }
    let (Some(ipc_fd), Some(bootstrap_fd)) = (ipc, bootstrap) else {
        return Err(ParseError);
    };
    if ipc_fd != FIXED_BRIDGE_IPC_FD || bootstrap_fd != FIXED_BRIDGE_BOOTSTRAP_FD {
        return Err(ParseError);
    }
    Ok(Command::McpBridge(McpBridgeArgs {
        ipc_fd,
        bootstrap_fd,
    }))
}

fn parse_pair<I>(args: I) -> Result<Command, ParseError>
where
    I: IntoIterator<Item = OsString>,
{
    let mut args = args.into_iter().peekable();
    if args.peek().is_none() {
        return Err(ParseError);
    }
    let mut server = None;
    let mut ca_cert = None;
    let mut device = None;
    let mut account = None;
    let mut state_dir = None;
    while let Some(arg) = args.next() {
        let arg = to_str(arg)?;
        if arg == "--help" {
            if args.next().is_some() {
                return Err(ParseError);
            }
            return Ok(Command::Help(HelpTopic::Pair));
        }
        let (name, inline) = split_option(&arg);
        let value = match inline {
            Some(value) => value.to_owned(),
            None => to_str(args.next().ok_or(ParseError)?)?.to_owned(),
        };
        match name {
            "--server" => server = Some(value),
            "--ca-cert" => ca_cert = Some(PathBuf::from(value)),
            "--device" => device = Some(value),
            "--account" => account = Some(value),
            "--state-dir" => state_dir = Some(PathBuf::from(value)),
            _ => return Err(ParseError),
        }
    }
    let ca_cert = ca_cert
        .or_else(|| env_path("CLOWDER_DAEMON_CA_CERT"))
        .ok_or(ParseError)?;
    let state_dir = state_dir.or_else(|| env_path("CLOWDER_DAEMON_STATE_DIR"));
    Ok(Command::Pair(PairArgs {
        server: server.ok_or(ParseError)?,
        ca_cert,
        device_name: device.ok_or(ParseError)?,
        system_account: account.ok_or(ParseError)?,
        state_dir,
    }))
}

fn parse_connect<I>(args: I) -> Result<Command, ParseError>
where
    I: IntoIterator<Item = OsString>,
{
    let mut args = args.into_iter().peekable();
    if args.peek().is_none() {
        return Err(ParseError);
    }
    let mut server = None;
    let mut ca_cert = None;
    let mut state_dir = None;
    let mut instances = None;
    let mut binding_trial = false;
    while let Some(arg) = args.next() {
        let arg = to_str(arg)?;
        if arg == "--help" {
            if args.next().is_some() {
                return Err(ParseError);
            }
            return Ok(Command::Help(HelpTopic::Connect));
        }
        if arg == "--binding-trial" && !binding_trial && cfg!(target_os = "linux") {
            binding_trial = true;
            continue;
        }
        let (name, inline) = split_option(&arg);
        let value = match inline {
            Some(value) => value.to_owned(),
            None => to_str(args.next().ok_or(ParseError)?)?.to_owned(),
        };
        match name {
            "--server" => server = Some(value),
            "--ca-cert" => ca_cert = Some(PathBuf::from(value)),
            "--state-dir" => state_dir = Some(PathBuf::from(value)),
            "--instances" => instances = Some(PathBuf::from(value)),
            _ => return Err(ParseError),
        }
    }
    let ca_cert = ca_cert
        .or_else(|| env_path("CLOWDER_DAEMON_CA_CERT"))
        .ok_or(ParseError)?;
    let state_dir = state_dir.or_else(|| env_path("CLOWDER_DAEMON_STATE_DIR"));
    let instances = instances.or_else(|| env_path("CLOWDER_DAEMON_INSTANCES"));
    if binding_trial && instances.is_some() {
        return Err(ParseError);
    }
    Ok(Command::Connect(ConnectArgs {
        binding_trial,
        server: server.ok_or(ParseError)?,
        ca_cert,
        state_dir,
        instances,
    }))
}

fn split_option(arg: &str) -> (&str, Option<&str>) {
    match arg.split_once('=') {
        Some((name, value)) if name.starts_with("--") => (name, Some(value)),
        _ => (arg, None),
    }
}

fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

fn to_str(arg: OsString) -> Result<String, ParseError> {
    arg.into_string().map_err(|_| ParseError)
}

#[derive(Debug)]
pub struct ParseError;
