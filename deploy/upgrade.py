"""Read-only compatibility check for two trusted installations and a local cold copy."""
import json
import os
from pathlib import Path
import subprocess
import sys

from backup import FILES, daemon_state, server_state
from doctor import Problem, SNAPSHOT, Snapshot, role_checks, unique

USAGE = """用法：python3 -B deploy/upgrade.py --role server|daemon --current DIR --candidate DIR --backup DIR
使用绝对路径。只在停写后检查独立、只读挂载的本机冷备，不会切换服务。"""


def check_daemon_copy(snapshot, current, version):
    root = snapshot.root
    record = root / "restore.json"
    snapshot.check(record, "恢复记录", mode=(0o600,))
    for name in ("native", "work"):
        snapshot.check(root / name, "实例根或工作区", directory=True, mode=(0o700,))
    paths = {key: root / key for key in ("daemon/daemon-state", "daemon/ca.pem", "daemon/instances.json",
                                         "native", "work")}
    files = daemon_state(paths, root)
    if any(mode & 0o077 for _, mode, _ in files.values()):
        raise Problem("冷备权限过宽，请仅限本人访问")
    try:
        restore = json.loads(record.read_bytes(), object_pairs_hook=unique)
        catalog = json.loads(paths["daemon/instances.json"].read_bytes(), object_pairs_hook=unique)
        instance = next(d for d in catalog["instances"] if d["id"] == restore["instance"])
        data = Path(restore["daemon/daemon-state"]).parent
        workspace = Path(restore["work"])
        expected = {name: str(data / Path(name).name) for name in paths if name.startswith("daemon/")}
        expected.update(prefix=str(current), version=version, uid=os.geteuid(), native=str(Path(instance["root"])),
                        work=str(workspace), instance=instance["id"], binary=instance["binary"])
        if (restore != expected or type(restore["uid"]) is not int
                or any(type(restore["version"][k]) is not type(v) for k, v in version.items())
                or not data.is_absolute() or ".." in data.parts or ".." in workspace.parts
                or not any(workspace.is_relative_to(d) for d in instance["allowed_directories"])):
            raise ValueError
    except (KeyError, TypeError, ValueError, StopIteration):
        raise Problem("恢复记录与原安装、账号或实例配置不符")
    print("Daemon 恢复记录、实例根和工作区元数据通过")


def check(role, current, candidate, backup):
    snapshot = Snapshot(backup)
    if current == candidate:
        raise Problem("请使用两个不同的安装目录")
    if any(p.is_relative_to(q) or q.is_relative_to(p)
           for p, q in ((current, candidate), (current, backup), (candidate, backup))):
        raise Problem("目录重叠，请将两套安装与冷备分开")
    cold = backup / role
    snapshot.check(backup, "冷备目录", directory=True, mode=(0o700,))
    snapshot.check(cold, "角色冷备", directory=True, mode=(0o700,))
    options = {"--role": role, SNAPSHOT: cold}
    if role == "server":
        server_state(cold)
        if not (cold / "server.key").stat().st_size:
            raise Problem("服务私钥为空，请重新核对冷备")
        if set(os.listdir(backup)) != {role} or set(os.listdir(cold)) != set(FILES):
            raise Problem("Server 冷备中有额外文件")
        options.update({"--cert": cold / "server.pem", "--key": cold / "server.key"})
    else:
        if (set(os.listdir(backup)) != {role, "native", "work", "restore.json"}
                or set(os.listdir(cold)) != {"daemon-state", "ca.pem", "instances.json"}):
            raise Problem("Daemon 冷备缺失或包含额外文件，请核对恢复记录和目录")
        options.update({"--ca-cert": cold / "ca.pem", "--instances": cold / "instances.json",
                        "--state-dir": cold / "daemon-state"})
    manifests = []
    for label, prefix in (("原安装", current), ("候选安装", candidate)):
        print(f"检查{label}与 {role} 冷备", flush=True)
        version = role_checks(options, prefix)
        manifests.append(version)
        print(f"{label} {version['commit']}，协议 {version['protocol_version']}，"
              f"Server 库 {version['server_schema']}，Daemon 库 {version['daemon_chat_schema']}", flush=True)
    original, target = manifests
    if original["commit"] == target["commit"]:
        raise Problem("请使用两个不同提交的安装")
    if any(original[key] != target[key] for key in ("protocol_version", "server_schema", "daemon_chat_schema")):
        raise Problem("协议或数据库版本不一致，保留原安装和数据")
    if role == "daemon":
        check_daemon_copy(snapshot, current, original)
    print("本机预检通过。两侧都通过且版本和停写时点配套后，确认旧身份停机，手动在隔离副本先启 Server 再启 Daemon。")
    print("回退前再次停机，用原版本和同批冷备在新目录恢复。切换后的新数据不在回退点内。")


def main(args):
    if args == ["--help"]:
        print(USAGE)
        return
    options = dict(zip(args[::2], args[1::2]))
    fields = ("--current", "--candidate", "--backup")
    if len(args) == 8 and options.keys() == {"--role", *fields} and options["--role"] in ("server", "daemon"):
        paths = [Path(options[name]) for name in fields]
        if all(p.is_absolute() and ".." not in p.parts for p in paths):
            check(options["--role"], *paths)
            return
    print(USAGE, file=sys.stderr)
    sys.exit(2)


if __name__ == "__main__":
    try:
        main(sys.argv[1:])
    except Problem as error:
        sys.exit(f"停止预检：{error}")
    except (OSError, ValueError, RecursionError, subprocess.SubprocessError):
        sys.exit("停止预检，请核对安装、冷备、权限和挂载")
