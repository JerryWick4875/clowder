"""Offline Linux deployment checks. All diagnostics use fixed, public labels."""
import hashlib
import json
import os
from pathlib import Path
import re
import ssl
import stat
import subprocess
import sys

PROGRAMS = ("clowder-server", "clowder-daemon", "clowder-cli")
ROLES = {"server": {"--cert", "--key"}, "daemon": {"--ca-cert", "--instances", "--state-dir"}}
FIRST = "--before-first-connect"
SNAPSHOT = "--offline-snapshot"
USAGE = """用法：doctor.sh --role server|daemon --prefix DIR [--offline-snapshot DIR 加角色参数]
server  --cert FILE --key FILE
daemon  --ca-cert FILE --instances FILE --state-dir DIR [--before-first-connect]"""


class Problem(Exception):
    """Safe to display. Never include input or OS exception text."""


def parse(argv):
    options = {}
    args = iter(argv)
    for flag in args:
        value = True if flag == FIRST else next(args, "")
        if flag in options or not value or (flag != FIRST and value.startswith("--")):
            return None
        options[flag] = value
    role = options.get("--role")
    required = {"--role", "--prefix"}
    if role not in ROLES:
        return None
    if options.keys() != required:
        required |= ROLES[role] | {SNAPSHOT}
        if role == "daemon" and FIRST in options:
            required.add(FIRST)
        if options.keys() != required:
            return None
        for name in ROLES[role] | {SNAPSHOT}:
            path = Path(options[name])
            if not path.is_absolute() or ".." in path.parts:
                return None
            options[name] = path
    options["--prefix"] = Path(options["--prefix"]).absolute()
    return options


def metadata(path, item, *, directory=False, executable=False):
    item = item + " " if item.isascii() else item
    try:
        info = path.lstat()
        if stat.S_ISLNK(info.st_mode) or (not directory and info.st_nlink != 1):
            raise Problem(f"{item} 未检查，请排除链接")
        valid = stat.S_ISDIR if directory else stat.S_ISREG
        if not valid(info.st_mode):
            raise Problem(f"{item}类型错误，请核对路径")
        if not os.access(path, os.R_OK | (os.X_OK if directory or executable else 0)):
            raise PermissionError
        return info
    except FileNotFoundError:
        raise Problem(f"{item}缺失，请补齐文件或核对路径")
    except PermissionError:
        raise Problem(f"{item}不可读或不可执行，请核对账号和权限")


def directory_path(path, item):
    if ".." in path.parts:
        raise Problem(f"{item} 未检查，请提供无点段的路径")
    try:
        for parent in reversed(path.parents):
            mode = parent.lstat().st_mode
            if stat.S_ISLNK(mode):
                raise Problem(f"{item}未检查，请排除链接")
            if not stat.S_ISDIR(mode):
                raise NotADirectoryError
            # Searching a known path only requires execute permission on ancestors.
            if not os.access(parent, os.X_OK):
                raise PermissionError
        metadata(path, item, directory=True)
    except FileNotFoundError:
        raise Problem(f"{item}的上级目录缺失，请核对路径")
    except PermissionError:
        raise Problem(f"{item}的上级目录不可遍历，请核对账号和目录执行权限")
    except NotADirectoryError:
        raise Problem(f"{item}的上级路径类型错误，请确认每一级都是目录")
    except OSError:
        raise Problem(f"{item}未检查，请核对目录路径和挂载状态")


def unique(pairs):
    obj = dict(pairs)
    if len(obj) != len(pairs):
        raise ValueError
    return obj


def web_files(root):
    for path in root.iterdir():
        if stat.S_ISDIR(path.lstat().st_mode):
            metadata(path, "Web", directory=True)
            yield from web_files(path)
        else:
            metadata(path, "Web")
            yield path


def run_program(command, timeout, stdin=subprocess.PIPE):
    # Only the fixed program and subcommand names can appear in diagnostics.
    item = f"{command[0].name} {command[1]}"
    try:
        return subprocess.run(command, stdin=stdin, capture_output=True, timeout=timeout)
    except subprocess.TimeoutExpired:
        raise Problem(f"{item} 超时，未检查，请确认程序可正常运行后重试")
    except PermissionError:
        raise Problem(f"{item} 不可执行，请核对账号、执行权限和挂载选项")
    except OSError:
        raise Problem(f"{item} 启动失败，请确认程序格式与本机匹配并重新安装")


def inventory(prefix, private=None):
    directory_path(prefix, "安装目录")
    bins = prefix / "bin"
    web = prefix / "web"
    manifest = prefix / "manifest.json"
    checksums = prefix / "SHA256SUMS"
    metadata(bins, "程序目录", directory=True)
    metadata(web, "Web", directory=True)
    programs = [bins / name for name in PROGRAMS]
    for program in programs:
        metadata(program, program.name, executable=True)
    metadata(web / "index.html", "Web")
    metadata(manifest, "版本清单")
    metadata(checksums, "摘要清单")
    if set(prefix.iterdir()) != {bins, web, manifest, checksums} or set(bins.iterdir()) != set(programs):
        raise Problem("安装目录有额外产物，请使用独立安装目录")
    files = [manifest, *programs, *web_files(web)]
    if private and any(os.path.samestat(private, p.lstat()) for p in [checksums, *files]):
        raise Problem("安装文件与凭据路径重叠，请单独存放")
    expected = bytearray()
    hashes = {}
    for path in sorted(files, key=bytes):
        rel = str(path.relative_to(prefix))
        if re.search(r"[\\\x00-\x1f\x7f-\x9f]", rel):
            raise Problem("安装路径无效，请核对文件名")
        with path.open("rb") as file:
            digest = hashlib.file_digest(file, "sha256").hexdigest()
        hashes[rel] = digest
        expected.extend(f"{digest}  {rel}\n".encode())
    if checksums.read_bytes() != expected:
        raise Problem("安装摘要不匹配，请重新安装同一版本的全部产物")
    versions = {"protocol_version": (1, "协议"), "server_schema": (12, "Server 库"),
                "daemon_chat_schema": (5, "Daemon 库")}
    try:
        data = json.loads(manifest.read_text("utf-8"), object_pairs_hook=unique)
        if (not isinstance(data, dict) or data.keys() != versions.keys() | {"commit"}
                or not re.fullmatch("[a-f0-9]{40}", data["commit"])):
            raise ValueError
        for field, (supported, label) in versions.items():
            if type(data[field]) is not int or data[field] != supported:
                raise Problem(f"版本清单的{label}版本不兼容，请重新安装匹配的版本")
    except (ValueError, TypeError):
        raise Problem("版本清单无效或不兼容，请重新安装匹配的版本")
    hashes["SHA256SUMS"] = hashlib.sha256(expected).hexdigest()
    return data, programs, hashes


def program_version(programs):
    # CLI has no --version. Never execute anything before verifying the full inventory.
    builds = set()
    for program in programs[:2]:
        result = run_program([program, "--version"], timeout=10)
        match = re.fullmatch(program.name.encode() + rb" (\S+) \(protocol 1\)\n", result.stdout)
        if result.returncode or not match:
            raise Problem(f"{program.name} 协议不匹配，请重新安装")
        builds.add(match[1])
    if len(builds) != 1:
        raise Problem("程序版本混装，请重新安装同一版本")
    return builds.pop()


def installation(prefix, private=None):
    manifest, programs, _ = inventory(prefix, private)
    program_version(programs)
    print("安装产物通过", flush=True)
    return manifest


def mount_id(path):
    fd = os.open(path, os.O_PATH | os.O_NOFOLLOW)
    try:
        for line in Path(f"/proc/self/fdinfo/{fd}").read_text().splitlines():
            if line.startswith("mnt_id:"):
                return line
        raise Problem("未检查，请确认快照挂载信息可读")
    finally:
        os.close(fd)


class Snapshot:
    def __init__(self, root):
        directory_path(root, "冷备目录")
        if not os.statvfs(root).f_flag & os.ST_RDONLY:
            raise Problem("数据库未检查，请停写后复制并只读挂载冷备")
        self.root = root
        self.mount = mount_id(root)

    def check(self, path, item, *, mode=None, directory=False):
        if not path.is_relative_to(self.root):
            raise Problem(f"{item} 未检查，请使用冷备内的路径")
        for parent in reversed(path.parents):
            if parent.is_relative_to(self.root):
                metadata(parent, item, directory=True)
                self.same_mount(parent, item)
        info = metadata(path, item, directory=directory)
        self.same_mount(path, item)
        if mode and (info.st_uid != os.geteuid() or stat.S_IMODE(info.st_mode) not in mode):
            raise Problem(f"{item}权限不符，请核对账号并限制为仅本人访问")
        return info

    def same_mount(self, path, item):
        if self.mount != mount_id(path):
            raise Problem(f"{item} 未检查，请使用同一冷备挂载")


def certificate(path):
    try:
        data = path.read_text("ascii")
        if not re.fullmatch(r"(?:\s*-----BEGIN CERTIFICATE-----[A-Za-z0-9+/=\s]+-----END CERTIFICATE-----\s*)+", data):
            raise ValueError
        context = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
        for block in re.findall(r"-----BEGIN CERTIFICATE-----.*?-----END CERTIFICATE-----", data, re.S):
            context.load_verify_locations(cadata=block)
    except (ValueError, ssl.SSLError):
        raise Problem("证书格式错误，请提供有效的 PEM 公开证书")


# An older executable may understand --version but lack offline checks. Require
# affirmative results and never forward arbitrary child output to the operator.
def inspect(command, expected, stdin=subprocess.PIPE):
    result = run_program(command, timeout=30, stdin=stdin)
    if result.returncode == 0 and result.stdout == (expected + "\n").encode() and not result.stderr:
        print(expected, flush=True)
        return
    if result.returncode == 1:
        label = result.stderr.decode(errors="replace").partition("，")[0]
        if label in {"数据库：版本不兼容", "数据库：结构不兼容", "数据库：尚未初始化", "数据库：缺失"}:
            raise Problem(f"{label}，请核对同版本的完整备份")
        if label == "数据库：未检查":
            raise Problem("数据库未检查，请重新确认停写、只读挂载和旁文件")
        if label in {"数据库：不可读或权限不符", "实例配置未检查", "实例配置无效",
                     "实例配置账号不符", "实例程序缺失或不可执行", "实例配置目录缺失或不可用"}:
            raise Problem(f"{label}，请核对配置格式、路径和当前账号权限")
    raise Problem(f"{command[0].name} {command[1]} 未检查，请安装支持离线诊断的同版本程序")


def role_checks(options, prefix):
    role = options["--role"]
    snapshot = Snapshot(options[SNAPSHOT])
    root_entries = set(os.listdir(snapshot.root))
    if role == "server":
        if "chat.sqlite" in root_entries:
            raise Problem("未检查，请使用独立的 Server 冷备")
        db = snapshot.root / "clowder.db"
        cert = options["--cert"]
        key = options["--key"]
        private = snapshot.check(key, "私钥", mode=(0o400, 0o600))
        paths = [key, cert, db]
    else:
        state = options["--state-dir"]
        if "clowder.db" in root_entries or (
            state != snapshot.root and any(name in root_entries for name in
                ("chat.sqlite", "chat.sqlite-shm", "chat.sqlite-wal", "chat.sqlite-journal"))
        ):
            raise Problem("未检查，请核对 Daemon 冷备和状态目录")
        snapshot.check(state, "状态目录", mode=(0o700,), directory=True)
        entries = set(os.listdir(state))
        if "clowder.db" in entries:
            raise Problem("未检查，请使用独立的 Daemon 状态目录")
        identity = state / "identity.json"
        private = snapshot.check(identity, "身份文件", mode=(0o600,))
        cert = options["--ca-cert"]
        db = state / "chat.sqlite"
        paths = [identity, cert, db, options["--instances"]]
    if len(set(paths)) != len(paths):
        raise Problem("路径重叠，请分开存放凭据、配置和数据库")
    manifest = installation(prefix, private)
    snapshot.check(cert, "证书")
    certificate(cert)
    if role == "daemon":
        snapshot.check(options["--instances"], "实例配置")
        with options["--instances"].open("rb") as catalog:
            inspect([prefix / "bin/clowder-daemon", "check-instances"], "实例配置通过", catalog)
    print(f"{role} 配置和凭据元数据通过", flush=True)
    if FIRST in options:
        if db.name not in entries:
            if any(db.name + suffix in entries for suffix in ("-wal", "-shm", "-journal")):
                raise Problem("数据库未检查，请核对旁文件和冷备完整性")
            print("聊天库未初始化，按首次连接声明跳过结构检查")
            return manifest
    binary = prefix / "bin" / f"clowder-{role}"
    inspect([binary, "check-db", "--snapshot", db], "数据库结构通过")
    return manifest


def main():
    if sys.argv[1:] == ["--help"]:
        print(USAGE)
        return 0
    options = parse(sys.argv[1:])
    if not options:
        print(USAGE, file=sys.stderr)
        return 2
    prefix = options["--prefix"]
    root = options.get(SNAPSHOT)
    if root and (root.is_relative_to(prefix) or prefix.is_relative_to(root)):
        raise Problem("目录重叠，请将冷备与安装产物分开")
    if SNAPSHOT not in options:
        installation(prefix)
        raise Problem("数据库未检查，请提供只读冷备和角色参数")
    role_checks(options, prefix)
    return 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except Problem as error:
        print(error, file=sys.stderr)
    except (OSError, subprocess.SubprocessError, ValueError, RecursionError):
        print("未检查，请核对路径、文件格式和读取权限", file=sys.stderr)
    sys.exit(1)
