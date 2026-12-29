"""Run the installed Server with an explicit LAN HTTP and HTTPS entry point."""
from ipaddress import IPv4Address, IPv4Network
import os
from pathlib import Path
import stat
import subprocess
import sys
import tempfile

from backup import contains, local_directory, server_tls
from doctor import Problem, inventory, metadata, mount_id

USAGE = """用法：python3 -B deploy/serve-lan.py --prefix DIR --database FILE --tls-dir DIR
       --bind IPv4 [--port 8080] [--https-port 8443]
仅限回环或 RFC1918 私有 IPv4 直连。HTTP 会明文传输密码、邀请、会话和工作数据。"""


def openssl(directory, *args, data=b""):
    return subprocess.run(["openssl", *args], cwd=directory, input=data, timeout=15,
                          capture_output=True, check=True).stdout


def private_file(path, label):
    info = metadata(path, label)
    if info.st_uid != os.geteuid():
        raise Problem(f"{label}所属账号不符")
    if stat.S_IMODE(info.st_mode) != 0o600 or mount_id(path) != mount_id(path.parent):
        raise Problem(f"{label}权限或挂载异常，请用同一目录内的 0600 文件")


def check_state(prefix, database, tls):
    for parent in {database.parent, tls.parent}:
        local_directory(parent, "私有目录")
        if stat.S_IMODE(parent.stat().st_mode) != 0o700 or contains(prefix, parent):
            raise Problem("请在安装根外使用本人所有的 0700 私有目录")
    private_file(database, "数据库")
    for suffix in ("-wal", "-shm", "-journal"):
        sidecar = database.with_name(database.name + suffix)
        if sidecar == tls or os.path.lexists(sidecar):
            raise Problem("请保留原件，核对数据库旁文件和 TLS 目录路径")


def check_tls(directory, address):
    local_directory(directory, "TLS 目录")
    if stat.S_IMODE(directory.stat().st_mode) != 0o700 or mount_id(directory) != mount_id(directory.parent):
        raise Problem("TLS 目录权限或挂载异常，请使用本地 0700 目录")
    files = ("ca.pem", "server.pem", "server.key")
    if set(os.listdir(directory)) != set(files):
        raise Problem("TLS 材料不完整或有额外文件，请核对原件")
    for name in files:
        private_file(directory / name, name)
    # Both the Daemon and Server must see exactly one certificate in each file.
    for name in ("ca.pem", "server.pem"):
        if openssl(directory, "x509", "-in", name) != (directory / name).read_bytes():
            raise Problem("请核对单张 PEM 证书")
    server_tls(directory)
    ca = openssl(directory, "x509", "-in", "ca.pem", "-noout", "-ext", "basicConstraints", "-pubkey")
    if b"CA:TRUE" not in ca or ca.startswith(openssl(directory, "x509", "-in", "server.pem", "-noout", "-pubkey")):
        raise Problem("请核对独立的 CA 证书和服务证书")
    identity = openssl(directory, "x509", "-in", "server.pem", "-noout", "-nameopt", "RFC2253",
                       "-subject", "-ext", "subjectAltName")
    expected = [f"subject=CN={address}".encode(), b"X509v3 Subject Alternative Name:", f"IP Address:{address}".encode()]
    if [line.strip() for line in identity.splitlines()] != expected:
        raise Problem("服务证书与唯一监听地址不符")
    openssl(directory, "verify", "-trusted", "ca.pem", "-check_ss_sig", "-purpose", "sslserver",
            "-verify_ip", address, "server.pem")


def generate(directory, address):
    with tempfile.TemporaryDirectory(dir=directory.parent, prefix=".clowder-") as tmp:
        stage = Path(tmp) / "tls"
        stage.mkdir(mode=0o700)
        # Keep the signing key in pipes and memory only.
        req = ("req", "-newkey", "rsa:2048", "-noenc")
        signing_key = openssl(stage, *req, "-x509", "-days", "365", "-subj", "/CN=clowder-local-ca",
                              "-addext", "basicConstraints=critical,CA:TRUE",
                              "-addext", "keyUsage=critical,keyCertSign,cRLSign",
                              "-keyout", "/dev/stdout", "-out", "ca.pem")
        openssl(stage, *req, "-new", "-subj", f"/CN={address}",
                "-addext", f"subjectAltName=IP:{address}", "-keyout", "server.key",
                "-out", "../server.csr")
        openssl(stage, "x509", "-req", "-in", "../server.csr", "-CA", "ca.pem",
                "-CAkey", "/dev/stdin", "-days", "365", "-sha256", "-copy_extensions", "copy",
                "-out", "server.pem", data=signing_key)
        check_tls(stage, address)
        subprocess.run(["mv", "-nT", "--", stage, directory], capture_output=True, check=True)
        if stage.exists():
            raise Problem("TLS 目录已存在，请核对后重试")


def parse(args):
    required = {"--prefix", "--database", "--tls-dir", "--bind"}
    options = dict(zip(args[::2], args[1::2]))
    if len(options) * 2 != len(args) or not required <= options.keys() <= required | {"--port", "--https-port"}:
        raise ValueError
    paths = [Path(options[name]) for name in ("--prefix", "--database", "--tls-dir")]
    if any(p.anchor != "/" or ".." in p.parts or not str(p).isprintable() for p in paths):
        raise ValueError
    address = IPv4Address(options["--bind"])
    allowed = ("127.0.0.0/8", "10.0.0.0/8", "172.16.0.0/12", "192.168.0.0/16")
    if not any(address in IPv4Network(network) for network in allowed):
        raise ValueError
    port = options.get("--port", "8080")
    https = options.get("--https-port", "8443")
    for value in (port, https):
        if not value.isascii() or not value.isdecimal() or not 1 <= int(value) <= 65535:
            raise ValueError
    if int(port) == int(https):
        raise ValueError
    return *paths, str(address), port, https


def main(args):
    if args == ["--help"]:
        print(USAGE)
        return
    try:
        prefix, database, tls, address, port, https = parse(args)
    except ValueError:
        print(USAGE, file=sys.stderr)
        sys.exit(2)
    # Keep Server TTL overrides but never forward invalid values to diagnostics.
    for name in ("CLOWDER_SESSION_TTL_SECS", "CLOWDER_PAIRING_TTL_SECS"):
        value = os.environ.get(name, "1")
        if not value.isascii() or not value.isdecimal() or not 0 < int(value) < 2**64:
            sys.exit(f"请核对 {name} 的有效期秒数")
    local_directory(prefix, "安装目录")
    check_state(prefix, database, tls)
    inventory(prefix)
    if os.path.lexists(tls):
        check_tls(tls, address)
    else:
        generate(tls, address)
    server = prefix / "bin/clowder-server"
    os.execv(server, [server, "serve", "--http", "--bind", address, "--port", port,
                      "--https-port", https, "--cert", tls / "server.pem", "--key", tls / "server.key",
                      "--database", database, "--web-dir", prefix / "web"])


if __name__ == "__main__":
    os.umask(0o077)
    try:
        main(sys.argv[1:])
    except Problem as error:
        sys.exit(str(error))
    except subprocess.SubprocessError:
        sys.exit("启动失败，请核对 OpenSSL 3、证书链、有效期与私钥")
    except (OSError, ValueError, RecursionError):
        sys.exit("启动失败，请核对路径、权限、本机工具与 TLS 材料")
