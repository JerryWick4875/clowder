"""Create local cold copies only after the operator has stopped all writers."""
import errno
import os
from pathlib import Path
import re
import shutil
import stat
import subprocess
import sys
import tempfile

from doctor import Problem, certificate, directory_path, inventory, metadata, mount_id

USAGE = """用法：python3 -B deploy/backup.py --role server --prefix DIR --data DIR --output DIR --confirm-stopped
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


def main(args):
    if args == ["--help"]:
        print(USAGE)
        return
    fields = ("--prefix", "--data", "--output")
    if len(args) == 9 and args.count("--confirm-stopped") == 1:
        args.remove("--confirm-stopped")
        options = dict(zip(args[::2], args[1::2]))
        if options.keys() == {*fields, "--role"} and options["--role"] == "server":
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
