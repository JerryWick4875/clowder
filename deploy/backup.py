"""Create local cold copies only after the operator has stopped all writers."""
import errno
import json
import os
from pathlib import Path
import re
import shutil
import socket
import stat
import subprocess
import sys
import tempfile

from doctor import Problem, certificate, directory_path, inventory, metadata, mount_id, unique

USAGE = """用法：python3 -B deploy/backup.py --role server --prefix DIR --data DIR --output DIR --confirm-stopped
      python3 -B deploy/backup.py --role daemon --prefix DIR --data DIR --instance ID --workspace DIR --output DIR --confirm-stopped
仅在无在途任务、两侧已停写且不会自动重启后确认。使用绝对路径和全新的本地输出目录。"""
FILES = ("clowder.db", "server.pem", "server.key")


def local_directory(path, label):
    directory_path(path, label)
    info = path.stat()
    if info.st_uid != os.geteuid() or info.st_mode & 0o022:
        raise Problem(f"{label}请使用本人所有、其他账号不可写的目录")
    mount = mount_id(path).split()[1].encode()
    for line in Path("/proc/self/mountinfo").read_bytes().splitlines():
        if line.split()[0] == mount:
            filesystem = line.split(b" - ", 1)[1].split()[0]
            if filesystem in {b"ext2", b"ext3", b"ext4", b"xfs", b"btrfs", b"zfs", b"tmpfs"}:
                return
    raise Problem(f"{label}无法确认是本地文件系统")


def destination(prefix, data, output):
    local_directory(data, "数据目录")
    local_directory(output.parent, "输出父目录")
    directory_path(prefix, "安装目录")
    if os.path.lexists(output):
        raise Problem("输出路径已存在，请另选新目录")
    if (any(base.samefile(p) for base in (prefix, data) for p in output.parents)
            or any(data.samefile(p) for p in (prefix, *prefix.parents))
            or any(prefix.samefile(p) for p in data.parents)):
        raise Problem("目录重叠，请分开存放安装产物、源数据和冷备")


def server_state(data):
    mount = mount_id(data)
    entries = set(os.listdir(data))
    if any("clowder.db" + suffix in entries for suffix in ("-journal", "-wal", "-shm")):
        raise Problem("发现数据库旁文件，请保留原件并重新确认停写")
    state = [data.stat().st_ctime_ns]
    for name in FILES:
        path = data / name
        info = metadata(path, name)
        if mount_id(path) != mount or info.st_uid != os.geteuid():
            raise Problem("请核对源文件的挂载和所属账号")
        if name != "server.pem" and stat.S_IMODE(info.st_mode) not in (0o400, 0o600):
            raise Problem("源文件权限不符，请限制为仅本人读写")
        state.append((info.st_dev, info.st_ino, info.st_size, info.st_ctime_ns))
    return state


def server_tls(data):
    certificate(data / "server.pem")
    cert = (data / "server.pem").read_bytes()
    key = (data / "server.key").read_bytes()
    # OpenSSL loads the first key even if another signing key follows it.
    if not re.fullmatch(rb"\s*-----BEGIN ((?:RSA |EC )?PRIVATE KEY)-----\s+"
                        rb"[a-zA-Z0-9+/=\s]+-----END \1-----\s*", key):
        raise Problem("请只提供一把与服务证书匹配的 PEM 私钥")
    leaf = subprocess.run(["openssl", "x509", "-noout", "-pubkey", "-ext", "basicConstraints,keyUsage"],
                          input=cert, capture_output=True, timeout=10, check=True)
    if b"CA:TRUE" in leaf.stdout or b"Certificate Sign" in leaf.stdout:
        raise Problem("不能备份签发用的 CA 私钥，请核对服务证书")
    public = subprocess.run(["openssl", "pkey", "-pubout", "-passin", "pass:"],
                            input=key, capture_output=True, timeout=10, check=True)
    if not public.stdout or not leaf.stdout.startswith(public.stdout):
        raise Problem("证书与服务私钥不匹配")
    return {"server.pem": cert, "server.key": key}


def diagnose(prefix, cold, role, options):
    command = ["bwrap", "--unshare-net", "--ro-bind", "/", "/", "--ro-bind", cold, cold,
               Path(__file__).with_name("doctor.sh"), "--role", role, "--prefix", prefix,
               "--offline-snapshot", cold, *options]
    result = subprocess.run(command, capture_output=True, timeout=120)
    if (result.returncode or result.stderr
            or not result.stdout.endswith("数据库结构通过\n".encode())):
        raise Problem("副本未通过只读诊断，请核对 bubblewrap、安装版本和源数据")


def backup(prefix, data, output):
    destination(prefix, data, output)
    before = server_state(data)
    tls = server_tls(data)
    version, _, _ = inventory(prefix)
    with tempfile.TemporaryDirectory(dir=output.parent, prefix=".clowder-") as tmp:
        cold = Path(tmp) / "server"
        cold.mkdir(mode=0o700)
        for name in FILES:
            fd = os.open(cold / name, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
            with os.fdopen(fd, "wb") as dest:
                if name in tls:
                    dest.write(tls[name])
                else:
                    with (data / name).open("rb") as source:
                        shutil.copyfileobj(source, dest)
                dest.flush()
                os.fsync(dest.fileno())
        diagnose(prefix, cold, "server", ["--cert", cold / "server.pem", "--key", cold / "server.key"])
        if server_state(data) != before:
            raise Problem("源数据有变化，请重新确认停写")
        output.mkdir(mode=0o700)
        cold.rename(output / "server")
    print(f"Server 冷备完成，数据库结构通过。版本 {version['commit']}，"
          f"协议 {version['protocol_version']}，Server 库 {version['server_schema']}。")
    print("恢复时先停用旧身份并隔离网络，核对同版程序和只读副本。将 server/ 内容复制到全新的独立目录，"
          "按原账号和 HTTPS 地址启动。不要直接启动备份，续聊还需对应的 Daemon 备份。")


def contains(root, path):
    # A bind mount can hide the ancestors of either directory. Do not descend
    # into an unselected tree to establish that two views are disjoint.
    if root.stat().st_dev == path.stat().st_dev and mount_id(root) != mount_id(path):
        raise Problem("同一文件系统有不同挂载，无法排除目录重叠")
    return any(root.samefile(parent) for parent in (path, *path.parents))


def daemon_paths(prefix, data, output, instance, workspace):
    catalog = data / "instances.json"
    info = metadata(catalog, "实例配置")
    if info.st_uid != os.geteuid() or mount_id(catalog) != mount_id(data):
        raise Problem("请核对实例配置的挂载和所属账号")
    # Only select paths from the exact bytes accepted by this installation.
    raw = catalog.read_bytes()
    command = [prefix / "bin/clowder-daemon", "check-instances"]
    result = subprocess.run(command, input=raw, capture_output=True, timeout=30)
    if result.returncode or result.stderr or result.stdout != "实例配置通过\n".encode():
        raise Problem("实例配置未通过，请核对唯一标识、账号和路径")
    document = json.loads(raw, object_pairs_hook=unique)
    definitions = document.get("instances") if isinstance(document, dict) else None
    if not isinstance(definitions, list) or not all(isinstance(d, dict) for d in definitions):
        raise Problem("实例配置请使用 instances 数组和带字段名的实例声明")
    selected = next((d for d in definitions if d["id"] == instance), None)
    if not selected:
        raise Problem("请显式选择已声明的实例")
    roots = [Path(p) for p in selected.get("allowed_directories", []) if workspace.is_relative_to(p)]
    if not roots:
        raise Problem("请显式选择实例授权范围内的工作区")
    native = Path(selected["root"])
    local_directory(native, "实例根")
    local_directory(workspace, "工作区")
    if all(mount_id(root) != mount_id(workspace) for root in roots):
        raise Problem("工作区跨越授权目录的挂载边界")
    state = data / "daemon-state"
    directory_path(state, "状态目录")
    sources = (state, native, workspace)
    for i, root in enumerate(sources):
        if (contains(root, data) or contains(root, output.parent)
                or any(contains(root, p) or contains(p, root) for p in (prefix, *sources[:i]))):
            raise Problem("目录重叠，请分开存放安装产物、状态、实例、工作区和冷备")
    for definition in definitions:
        if definition is not selected:
            other = Path(definition["root"])
            if (contains(other, output.parent)
                    or any(contains(root, other) or contains(other, root) for root in sources)):
                raise Problem("目录重叠，请分开存放其他实例根")
        for allowed in definition.get("allowed_directories", []):
            directory = Path(allowed)
            if (contains(native, directory) or contains(state, directory) or contains(directory, output.parent)
                    or (contains(workspace, directory) and not directory.samefile(workspace))):
                raise Problem("目录重叠，请勿包含未选择的工作区")
    paths = {"daemon/daemon-state": state, "daemon/instances.json": catalog,
             "daemon/ca.pem": data / "ca.pem", "native": native, "work": workspace}
    return paths, raw, selected


def fingerprint(info):
    return info.st_dev, info.st_ino, info.st_size, info.st_ctime_ns


def check_hermes_runtime(path, info, installs):
    if not installs or info.st_nlink != 1:
        raise Problem("请核对 Hermes 安装来源和运行项类型，排除硬链接")
    if path.name == "installs":
        if not stat.S_ISLNK(info.st_mode) or os.readlink(path) != installs:
            raise Problem("请核对 Hermes 安装链接的类型和目标")
        return
    if not stat.S_ISSOCK(info.st_mode):
        raise Problem("Hermes 网关套接字类型错误")
    # Pin the inode even for paths longer than sockaddr_un. On Linux a datagram
    # probe queues no stream connection and sends no bytes. Only a stale socket
    # returns ECONNREFUSED; a live stream returns EPROTOTYPE.
    fd = os.open(path, os.O_PATH | os.O_NOFOLLOW)
    try:
        if fingerprint(os.fstat(fd)) != fingerprint(info):
            raise Problem("源数据有变化，请重新确认停写")
        with socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM) as probe:
            if probe.connect_ex(f"/proc/self/fd/{fd}") != errno.ECONNREFUSED:
                raise Problem("无法确认 Hermes 网关已停用，请核对停写和权限")
    finally:
        os.close(fd)


def daemon_state(paths, output, *, instance=None):
    # Only the selected source tree may contain adapter-managed entries.
    # The published copy (also checked by upgrade.py) must never contain them.
    hermes = instance and instance.get("tool") == "hermes"
    state = paths["daemon/daemon-state"]
    if hermes:
        installs = next((source["path"] for source in instance.get("config_sources", [])
                         if isinstance(source, dict) and source.get("kind") == "hermes_installs_read_only_link"), None)
        if installs:
            # check-instances accepts equivalent absolute components. Hermes
            # writes their canonical Linux spelling. Never normalize readlink().
            dependency = Path(installs).resolve(strict=True)
            installs = str(dependency)
            if (contains(dependency, output.parent)
                    or any(contains(root, dependency) or contains(dependency, root)
                           for root in (state, paths["native"], paths["work"]))):
                raise Problem("目录重叠，请将 Hermes 安装依赖与备份源和冷备分开")
    directory_path(state, "状态目录")
    entries = set(os.listdir(state))
    if any("chat.sqlite" + suffix in entries for suffix in ("-journal", "-wal", "-shm")):
        raise Problem("发现数据库旁文件，请保留原件并重新确认停写")
    for name in ("identity.json", "chat.sqlite"):
        info = metadata(state / name, name)
        if stat.S_IMODE(info.st_mode) != 0o600 or not info.st_size:
            raise Problem("请检查身份和数据库的权限及完整性")
    if stat.S_IMODE(state.stat().st_mode) != 0o700:
        raise Problem("请核对状态目录权限")
    files = {}
    # A bind mount may hide a shared subtree from the ancestor checks.
    parent = output.parent.stat()
    directories = {(parent.st_dev, parent.st_ino)}

    def visit(path, rel, mount, directory):
        if path != state / "identity.json" and (
                path.name == "identity.json" or (path.is_relative_to(state) and "identity" in path.name)):
            raise Problem("发现其他身份文件，请核对唯一的 Daemon 身份")
        runtime = hermes and re.fullmatch(
            r"native/hermes-sessions/s-[0-9a-f]{32}/home/\.hermes/(installs|gateway\.sock)", rel.as_posix())
        info = path.lstat() if runtime else metadata(path, "备份源", directory=directory)
        if info.st_uid != os.geteuid() or mount_id(path) != mount:
            raise Problem("请核对源文件的挂载和所属账号")
        if runtime:
            check_hermes_runtime(path, info, installs)
        files[rel] = path, info.st_mode, fingerprint(info)
        if stat.S_ISDIR(info.st_mode):
            identity = info.st_dev, info.st_ino
            if identity in directories:
                raise Problem("目录重叠，请排除目录别名")
            directories.add(identity)
            with os.scandir(path) as children:
                for child in children:
                    visit(path / child.name, rel / child.name, mount, child.is_dir(follow_symlinks=False))

    for name, path in paths.items():
        mount = mount_id(state.parent if name.startswith("daemon/") else path)
        visit(path, Path(name), mount, name in ("daemon/daemon-state", "native", "work"))
    return files


def daemon_backup(prefix, data, output, workspace, instance):
    destination(prefix, data, output)
    version, _, _ = inventory(prefix)
    paths, catalog, selected = daemon_paths(prefix, data, output, instance, workspace)
    before = daemon_state(paths, output, instance=selected)
    with tempfile.TemporaryDirectory(dir=output.parent, prefix=".clowder-") as tmp:
        stage = Path(tmp)
        cold = stage / "daemon"
        cold.mkdir(mode=0o700)
        for rel, (path, mode, expected) in before.items():
            if stat.S_ISLNK(mode) or stat.S_ISSOCK(mode):
                continue
            if stat.S_ISDIR(mode):
                (stage / rel).mkdir(mode=0o700)
                continue
            fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
            with os.fdopen(fd, "rb") as source, (stage / rel).open("xb") as dest:
                if fingerprint(os.fstat(fd)) != expected:
                    raise Problem("源数据有变化，请重新确认停写")
                shutil.copyfileobj(source, dest)
                dest.flush()
                os.fchmod(dest.fileno(), mode & 0o700)
                os.fsync(dest.fileno())
        if (cold / "instances.json").read_bytes() != catalog:
            raise Problem("实例配置有变化，请重新确认停写")
        diagnose(prefix, cold, "daemon", ["--ca-cert", cold / "ca.pem", "--instances", cold / "instances.json",
                                          "--state-dir", cold / "daemon-state"])
        if daemon_state(paths, output, instance=selected) != before:
            raise Problem("源数据有变化，请重新确认停写")
        restore = {name: str(path) for name, path in paths.items()}
        restore.update(prefix=str(prefix), instance=instance, binary=selected["binary"], uid=os.geteuid(), version=version)
        with (stage / "restore.json").open("x") as record:
            os.fchmod(record.fileno(), 0o600)
            json.dump(restore, record, indent=2)
            record.flush()
            os.fsync(record.fileno())
        # Publish all three trees together. GNU mv -n also returns zero on a skipped move.
        subprocess.run(["mv", "-nT", "--", stage, output], capture_output=True, check=True)
        if stage.exists():
            raise Problem("输出路径已存在，请另选新目录")
    print(f"Daemon 冷备完成，数据库结构通过。版本 {version['commit']}，"
          f"协议 {version['protocol_version']}，Daemon 库 {version['daemon_chat_schema']}。")
    print("原路径见冷备中的 restore.json。私密资料请离线保管，勿上传。保持旧身份停机，隔离网络，"
          "仅在独立目录按原账号和原路径恢复，不要直接启动备份。")


def main(args):
    if args == ["--help"]:
        print(USAGE)
        return
    fields = ("--prefix", "--data", "--output")
    if len(args) in (9, 13) and args.count("--confirm-stopped") == 1:
        args.remove("--confirm-stopped")
        options = dict(zip(args[::2], args[1::2]))
        if (len(args) == 12 and options.keys() == {*fields, "--role", "--instance", "--workspace"}
                and options["--role"] == "daemon" and options["--instance"]):
            paths = [Path(options[name]) for name in (*fields, "--workspace")]
            if all(p.is_absolute() and ".." not in p.parts for p in paths):
                daemon_backup(*paths, options["--instance"])
                return
        if len(args) == 8 and options.keys() == {*fields, "--role"} and options["--role"] == "server":
            paths = [Path(options[name]) for name in fields]
            if all(p.is_absolute() and ".." not in p.parts for p in paths):
                backup(*paths)
                return
    print(USAGE, file=sys.stderr)
    sys.exit(2)


if __name__ == "__main__":
    os.umask(0o077)
    try:
        main(sys.argv[1:])
    except Problem as error:
        sys.exit(str(error))
    except OSError as error:
        if error.errno in (errno.ENOSPC, errno.EDQUOT):
            sys.exit("冷备失败，空间不足，请核对可用容量和配额")
        sys.exit("冷备失败，请核对路径、权限及本机工具")
    except (subprocess.SubprocessError, ValueError, RecursionError):
        sys.exit("冷备失败，请核对文件格式与本机工具")
