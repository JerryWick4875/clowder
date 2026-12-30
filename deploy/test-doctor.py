"""Run against a local build in a private Linux mount namespace."""
import hashlib
import json
import os
from pathlib import Path
import secrets
import select
import shutil
import signal
import socket
import sqlite3
import subprocess
import tempfile
import unittest


def digest(path):
    with path.open("rb") as source:
        return hashlib.file_digest(source, "sha256").hexdigest()


class Doctor(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        base = Path(tmp.name)
        self.prefix = base / "install"
        binaries = self.prefix / "bin"
        binaries.mkdir(parents=True)
        for name in ("server", "daemon", "cli"):
            shutil.copy(Path("target/debug") / f"clowder-{name}", binaries)
        (self.prefix / "web").mkdir()
        (self.prefix / "web/index.html").write_text("<html></html>")
        self.manifest = self.prefix / "manifest.json"
        self.manifest.write_text(json.dumps(dict(commit="a" * 40, protocol_version=1,
                                                server_schema=12, daemon_chat_schema=5)))
        self.write_sums()
        self.root = base / "cold ?#"
        self.root.mkdir(mode=0o700)
        self.db = self.root / "clowder.db"
        self.key = self.root / "key"
        self.key.touch(mode=0o600)
        self.cert = self.root / "cert"
        subprocess.run(["openssl", "req", "-x509", "-newkey", "ec", "-pkeyopt",
                        "ec_paramgen_curve:P-256", "-nodes", "-subj", "/CN=localhost",
                        "-keyout", "/dev/null", "-out", self.cert], check=True, capture_output=True)
        self.server = binaries / "clowder-server"
        self.args = ["deploy/doctor.sh", "--role", "server", "--prefix", self.prefix,
                     "--offline-snapshot", self.root, "--cert", self.cert, "--key", self.key]

    def write_sums(self, prefix=None):
        prefix = prefix or self.prefix
        sums = prefix / "SHA256SUMS"
        sums.write_text("".join(f"{digest(p)}  {p.relative_to(prefix)}\n"
                                for p in sorted(prefix.rglob("*"), key=str)
                                if p.is_file() and p != sums))

    def inventory(self):
        return [(p, p.lstat().st_mode, p.lstat().st_mtime_ns,
                 digest(p) if not p.is_symlink() and p.is_file() and p.stat().st_nlink == 1
                 and p.name not in ("key", "server.key", "ca.key", "identity.json") and p.stat().st_mode & 0o400 else None)
                for p in sorted(self.root.rglob("*"))]

    def check(self, code, message, args=None, cold=True, timeout=10):
        before = self.inventory()
        wrapper = ["bwrap", "--bind", "/", "/", "--ro-bind", self.root, self.root] if cold else []
        result = subprocess.run(wrapper + (args or self.args), capture_output=True, timeout=timeout)
        self.assertEqual(before, self.inventory())
        self.assertFalse((self.root.parent / "ran").exists())
        output = (result.stdout + result.stderr).decode()
        self.assertNotIn(str(self.root), output)
        self.assertEqual(result.returncode, code, output)
        if code:
            self.assertNotIn("冷备完成", output)
        self.assertIn(message, output)
        return output

    def lan_start(self):
        self.prefix.chmod(0o700)
        subprocess.run([self.server, "init", "--database", self.db], check=True,
                       input=secrets.token_hex().encode(), capture_output=True)
        # Stop the real Server at bind, after it has loaded the certificate and key.
        busy = socket.socket()
        self.addCleanup(busy.close)
        busy.bind(("127.0.0.1", 0))
        busy.listen()
        self.tls = self.root / "tls"
        return ["python3", "-B", "deploy/serve-lan.py", "--prefix", self.prefix,
                "--database", self.db, "--tls-dir", self.tls,
                "--https-port", str(busy.getsockname()[1]), "--bind", "127.0.0.1"]

    def test_lan_start_reuses_matching_cert(self):
        args = self.lan_start()
        result = subprocess.run(args, capture_output=True, timeout=15)
        self.assertEqual(result.returncode, 1)
        self.assertIn("无法监听 https://127.0.0.1:", result.stderr.decode())
        self.assertEqual(self.tls.stat().st_mode & 0o7777, 0o700)
        self.assertEqual({p.name: p.stat().st_mode & 0o7777 for p in self.tls.iterdir()},
                         {"ca.pem": 0o600, "server.pem": 0o600, "server.key": 0o600})
        subprocess.run(["openssl", "verify", "-CAfile", "ca.pem", "-verify_ip", "127.0.0.1",
                        "server.pem"], cwd=self.tls, check=True, capture_output=True)
        self.check(1, "无法监听 https://127.0.0.1:", args, cold=False)

        self.check(1, "地址", [*args[:-1], "127.0.0.2"], cold=False)
        ca = self.tls / "ca.pem"
        original = ca.read_bytes()
        shutil.copyfile(self.cert, ca)
        self.check(1, "证书", args, cold=False)
        shutil.copyfile(self.tls / "server.pem", ca)
        self.check(1, "证书", args, cold=False)
        ca.write_bytes(original)
        subprocess.run(["openssl", "genpkey", "-algorithm", "EC", "-pkeyopt", "ec_paramgen_curve:P-256",
                        "-out", self.tls / "server.key"], check=True, capture_output=True)
        self.check(1, "私钥不匹配", args, cold=False)

    def test_lan_start_rejects_invalid_options_before_writing(self):
        args = self.lan_start()
        marker = secrets.token_hex()
        for invalid in ([*args, "--port", marker], [*args, "--port", args[-3]],
                        [*args[:-1], "0.0.0.0"], [*args[:-1], "192.0.2.10"],
                        [*args, "--bind", marker], [*args, "--unknown", marker]):
            output = self.check(2, "用法", invalid, cold=False)
            self.assertFalse(marker in output)

    def test_lan_start_rejects_partial_or_wrong_owner(self):
        args = self.lan_start()
        self.tls.mkdir(mode=0o700)
        self.check(1, "不完整", args, cold=False)
        for name in ("server.pem", "ca.pem", "server.key"):
            (self.tls / name).touch(mode=0o600)
        key = self.tls / "server.key"
        # Present a root-owned regular file without changing any host ownership.
        foreign = ["bwrap", "--ro-bind", "/", "/", "--ro-bind", "/usr/bin/true", key]
        self.check(1, "所属账号", foreign + args, cold=False)
        key.chmod(0o640)
        self.check(1, "权限", args, cold=False)
        key.unlink()
        key.symlink_to(self.db)
        self.check(1, "链接", args, cold=False)
        self.db.chmod(0o644)
        self.check(1, "数据库权限", args, cold=False)

    def server_backup(self):
        subprocess.run([self.server, "init", "--database", self.db], check=True,
                       input=secrets.token_hex().encode(), capture_output=True)
        subprocess.run(["openssl", "req", "-x509", "-newkey", "ec", "-pkeyopt",
                        "ec_paramgen_curve:P-256", "-nodes", "-subj", "/CN=localhost",
                        "-addext", "basicConstraints=CA:FALSE", "-keyout", self.root / "server.key",
                        "-out", self.root / "server.pem"], check=True, capture_output=True)
        self.output = self.root.parent / "backup"
        return ["python3", "-B", "deploy/backup.py", "--role", "server", "--prefix", self.prefix,
                "--data", self.root, "--output", self.output, "--confirm-stopped"]

    def upgrade(self, role, args):
        self.check(0, "冷备完成", args, cold=False)
        self.candidate = self.root.parent / "candidate"
        shutil.copytree(self.prefix, self.candidate)
        self.new_manifest = self.candidate / "manifest.json"
        self.new_manifest.write_text(self.manifest.read_text().replace("a" * 40, "b" * 40))
        self.write_sums(self.candidate)
        self.root = self.output
        return ["python3", "-B", "deploy/upgrade.py", "--role", role, "--current", self.prefix,
                "--candidate", self.candidate, "--backup", self.output]

    def test_upgrade_checks_server_backup_with_both_installations(self):
        args = self.upgrade("server", self.server_backup())
        report = self.check(0, "本机预检通过", args)
        self.assertEqual(report.count("数据库结构通过"), 2)
        for label in ("a" * 40, "b" * 40, "协议 1", "Server 库 12", "Daemon 库 5",
                      "两侧", "停机", "原版本", "切换后"):
            self.assertIn(label, report)

    def test_upgrade_stops_on_each_incompatibility_or_unverified_input(self):
        args = self.upgrade("server", self.server_backup())
        self.check(1, "只读", args, cold=False)
        self.check(1, "缺失", [*args[:-1], self.root / "missing"])
        self.check(1, "不同", [*args[:8], self.prefix, *args[9:]])
        valid = json.loads(self.new_manifest.read_text())
        for field, label in (("protocol_version", "协议"), ("server_schema", "Server 库"),
                             ("daemon_chat_schema", "Daemon 库"), ("commit", "不同")):
            with self.subTest(field=field):
                broken = dict(valid)
                broken[field] = "a" * 40 if field == "commit" else 99
                self.new_manifest.write_text(json.dumps(broken))
                self.write_sums(self.candidate)
                report = self.check(1, "停止预检", args)
                self.assertIn(label, report.split("停止预检")[-1])
                self.assertNotIn("本机预检通过", report)
        self.new_manifest.write_text(json.dumps(valid))
        self.check(1, "摘要", args)
        self.write_sums(self.candidate)
        key = self.output / "server/server.key"
        key.write_bytes(b"")
        self.check(1, "私钥", args)
        (self.output / "server/clowder.db-wal").touch(mode=0o600)
        self.check(1, "旁文件", args)

    def test_server_backup_checks_private_copy_and_reports_recovery(self):
        args = self.server_backup()
        (self.root / "ca.key").touch()
        report = self.check(0, "数据库结构通过", args, cold=False)
        for label in ("a" * 40, "协议 1", "Server 库 12", "旧身份", "独立目录"):
            self.assertIn(label, report)
        cold = self.output / "server"
        self.assertEqual(set(self.output.iterdir()), {cold})
        for path in (self.output, cold):
            self.assertEqual(path.stat().st_mode & 0o777, 0o700)
        self.assertEqual(set(p.name for p in cold.iterdir()), {"clowder.db", "server.pem", "server.key"})
        for path in cold.iterdir():
            original = self.root / path.name
            self.assertFalse(path.samefile(original))
            self.assertEqual(path.stat().st_mode & 0o777, 0o600)
            self.assertTrue(path.read_bytes() == original.read_bytes())

    def test_server_backup_requires_stopped_writers_and_new_destination(self):
        args = self.server_backup()
        self.check(2, "停写", args[:-1], cold=False)
        for suffix in ("-journal", "-wal", "-shm"):
            sidecar = self.root / ("clowder.db" + suffix)
            sidecar.symlink_to("missing")
            self.check(1, "旁文件", args, cold=False)
            sidecar.unlink()
        self.assertFalse(self.output.exists())
        self.output.mkdir()
        self.check(1, "已存在", args, cold=False)
        self.assertEqual(list(self.output.iterdir()), [])
        self.check(1, "目录重叠", [*args[:-2], self.root / "copy", args[-1]], cold=False)
        limited = ["bwrap", "--ro-bind", "/", "/", "--size", "65536", "--tmpfs", self.output]
        command = [*limited, *args[:-2], self.output / "copy", args[-1]]
        self.check(1, "空间不足", command, cold=False)

    def test_server_backup_rejects_signing_or_unprotected_keys(self):
        args = self.server_backup()
        key = self.root / "server.key"
        key.chmod(0o644)
        self.check(1, "权限", args, cold=False)
        key.chmod(0o400)
        self.key.unlink()
        key.rename(self.key)
        key.symlink_to(self.key)
        self.check(1, "链接", args, cold=False)
        key.unlink()
        subprocess.run(["openssl", "req", "-x509", "-newkey", "ec", "-pkeyopt",
                        "ec_paramgen_curve:P-256", "-nodes", "-subj", "/CN=local-ca",
                        "-addext", "basicConstraints=critical,CA:TRUE", "-keyout", key,
                        "-out", self.cert], check=True, capture_output=True)
        self.check(1, "匹配", args, cold=False)
        signing = key.read_bytes()
        key.write_bytes(self.key.read_bytes() + signing)
        self.check(1, "只提供一把", args, cold=False)
        key.write_bytes(signing)
        self.cert.replace(self.root / "server.pem")
        self.check(1, "CA", args, cold=False)
        self.assertFalse(self.output.exists())

    def test_server_backup_does_not_publish_rejected_snapshot(self):
        args = self.server_backup()
        with sqlite3.connect(self.db) as db:
            db.execute("PRAGMA user_version=99")
        self.check(1, "只读诊断", args, cold=False)
        self.assertEqual(set(self.root.parent.iterdir()), {self.root, self.prefix})

    def test_doctor_valid_role(self):
        subprocess.run([self.server, "init", "--database", self.db], check=True,
                       input=secrets.token_hex().encode(), capture_output=True)
        self.check(0, "数据库结构通过")

    def database(self, version):
        with sqlite3.connect(self.db) as db:
            db.executescript(f"CREATE TABLE unrelated (id); PRAGMA user_version={version}")
        self.db.chmod(0o600)

    def test_migrate_server_cold_copy_preserves_history_and_leaves_v8_untouched(self):
        self.server_backup()
        with sqlite3.connect(self.db) as db:
            db.executescript("""
                DROP TABLE development_requests;
                DROP TABLE bot_memory;
                DROP TABLE bot_reminders;
                DROP TABLE session_organization;
                PRAGMA user_version=8;
                VACUUM;
                INSERT INTO chat_sessions VALUES
                    ('root',1,'env','instance','/work','/work','provider','model','',1,1,NULL,NULL);
                INSERT INTO chat_events VALUES ('root','request',1,NULL,NULL,'message','history',1);
            """)
            account = db.execute("SELECT * FROM accounts").fetchone()
        self.check(1, "版本不兼容")
        output = self.root.parent / "new"
        args = [self.server, "migrate-db", "--snapshot", self.db, "--output", output]
        self.check(1, "只读挂载", args, cold=False)
        sidecar = self.root / "clowder.db-journal"
        sidecar.touch()
        self.check(1, "旁文件", args)
        sidecar.unlink()
        # Permit copying the compact v8 file but fail the SQLite commit when it grows.
        limit = self.db.stat().st_size // 512
        self.check(1, "升级失败", ["/bin/sh", "-c", f"trap '' XFSZ && ulimit -f {limit} && exec \"$@\"", "sh", *args])
        self.assertFalse(output.exists())
        self.assertFalse(list(output.parent.glob(".clowder-migrate-*")))
        self.check(0, "v12", args)
        target = output / "clowder.db"
        self.assertEqual(set(output.iterdir()), {target})
        self.assertEqual(target.stat().st_mode & 0o777, 0o600)
        with sqlite3.connect(target) as db:
            self.assertEqual(db.execute("PRAGMA user_version").fetchone(), (12,))
            self.assertTrue(db.execute("SELECT * FROM accounts").fetchone() == account)
            self.assertEqual(db.execute("SELECT session_id, payload FROM chat_events").fetchall(),
                             [("root", "history")])
            self.assertEqual(db.execute("SELECT * FROM session_organization").fetchall(), [])
        before = digest(target)
        self.check(1, "输出", args)
        self.assertEqual(digest(target), before)
        self.root = output
        self.check(0, "数据库结构通过", [self.server, "check-db", "--snapshot", target])

    def test_migrate_v9_preserves_organization_and_starts_without_reminders(self):
        self.server_backup()
        with sqlite3.connect(self.db) as db:
            db.executescript("""
                DROP TABLE development_requests;
                DROP TABLE bot_memory;
                DROP TABLE bot_reminders;
                PRAGMA user_version=9;
                INSERT INTO chat_sessions VALUES
                    ('root',1,'env','instance','/work','/work','provider','model','',1,1,NULL,NULL);
                INSERT INTO session_organization VALUES ('root','history',1,0,7);
            """)
        self.check(1, "版本不兼容")
        output = self.root.parent / "new"
        self.check(0, "v12", [self.server, "migrate-db", "--snapshot", self.db, "--output", output])
        with sqlite3.connect(output / "clowder.db") as db:
            self.assertEqual(db.execute("SELECT * FROM session_organization").fetchall(),
                             [("root", "history", 1, 0, 7)])
            self.assertEqual(db.execute("SELECT * FROM bot_reminders").fetchall(), [])

    def test_migrate_v10_and_v11_keep_bot_settings_without_creating_tasks(self):
        self.server_backup()
        with sqlite3.connect(self.db) as db:
            db.executescript("""
                DROP TABLE development_requests;
                PRAGMA user_version=11;
                INSERT INTO bots (id,account_id,name,environment_id,instance_id,directory,
                    canonical_directory,connection_generation,provider_id,model_id,variant,created_at,updated_at)
                    VALUES ('bot',1,'test','env','demo','/work','/work',1,'p','m','default',1,1);
                INSERT INTO bot_reminders VALUES ('bot',45,1,1,1);
            """)
            memory = ("bot", 1, "a" * 64, "b" * 64)
            db.execute("INSERT INTO bot_memory VALUES (?,?,?,?)", memory)
            account = db.execute("SELECT * FROM accounts").fetchone()
        for version in (11, 10):
            if version == 10:
                with sqlite3.connect(self.db) as db:
                    db.executescript("DROP TABLE bot_memory; PRAGMA user_version=10;")
            output = self.root.parent / f"from-v{version}"
            self.check(0, "v12", [self.server, "migrate-db", "--snapshot", self.db, "--output", output])
            with sqlite3.connect(output / "clowder.db") as db:
                self.assertEqual(db.execute("PRAGMA integrity_check").fetchall(), [("ok",)])
                self.assertEqual(db.execute("PRAGMA foreign_key_check").fetchall(), [])
                self.assertTrue(db.execute("SELECT * FROM accounts").fetchall() == [account])
                self.assertEqual(db.execute("SELECT * FROM bot_reminders").fetchall(),
                                 [("bot", 45, 1, 1, 1)])
                self.assertEqual(db.execute("SELECT * FROM bot_memory").fetchall(),
                                 [memory] if version == 11 else [])
                self.assertEqual(db.execute("SELECT * FROM development_requests").fetchall(), [])

    def test_migrate_rejects_invalid_or_unsupported_copies_without_publishing(self):
        output = self.root.parent / "new"
        args = [self.server, "migrate-db", "--snapshot", self.db, "--output", output]
        self.check(2, "参数无效", args[:-2])
        for version in (-548, 7, 8, 9, 10, 11, 12, 13):
            self.database(version)
            self.check(1, "结构" if version in (8, 9, 10, 11) else "仅支持从 v8", args)
            self.assertFalse(output.exists())
            self.db.unlink()

    def test_doctor_rejects_old_schema(self):
        self.database(7)
        self.check(1, "版本不兼容")

    def test_doctor_preserves_unknown_db(self):
        self.database(90)
        self.check(1, "版本不兼容")
        self.db.write_bytes(b"unknown file" * 10)
        self.check(1, "结构不兼容")

    def test_same_version_invalid_structure(self):
        self.database(12)
        self.check(1, "结构不兼容")
        self.db.unlink()
        self.db = self.root / "chat.sqlite"
        self.database(5)
        self.check(1, "结构不兼容", [self.server.with_name("clowder-daemon"),
                                    "check-db", "--snapshot", self.db])

    def test_active_db_refused(self):
        self.database(12)
        self.check(1, "未检查", cold=False)

    def test_sidecars_untouched(self):
        self.database(12)
        for suffix in ("-journal", "-wal", "-shm"):
            sidecar = self.db.with_name(self.db.name + suffix)
            sidecar.symlink_to("missing")
            self.check(1, "未检查", [self.server, "check-db", "--snapshot", self.db])
            sidecar.unlink()
            sidecar.write_text("pending")
            self.check(1, "未检查")
            sidecar.unlink()

    def test_permissions_and_missing_db(self):
        self.check(1, "缺失")
        self.database(12)
        self.db.chmod(0)
        self.check(1, "不可读")

    def test_doctor_missing_tool(self):
        self.server.with_name("clowder-cli").unlink()
        self.check(1, "clowder-cli 缺失")

    def test_ancestor_errors_identify_installation_and_snapshot(self):
        parent = self.root.parent / "private-component"
        child = parent / "nested" / "leaf"

        def verify(category):
            for index, item in ((4, "安装目录"), (6, "冷备目录")):
                with self.subTest(item=item, category=category):
                    args = self.args.copy()
                    args[index] = child
                    output = self.check(1, item, args)
                    self.assertIn(category, output)
                    self.assertIn("请", output)
                    self.assertNotIn(parent.name, output)

        verify("缺失")
        parent.touch()
        verify("类型错误")
        parent.unlink()
        parent.symlink_to(self.prefix)
        verify("链接")
        parent.unlink()
        parent.mkdir(mode=0o600)
        try:
            verify("不可遍历")
        finally:
            parent.chmod(0o700)

    def test_artifacts_only_and_malformed_manifest(self):
        cmd = self.args[:5]
        self.assertIn("安装产物通过", self.check(1, "未检查", cmd))
        original = self.manifest.read_text()
        for invalid in ('{"server_schema": 12,' + original[1:],
                        original.replace(": 1,", ": true,"),
                        original.replace(": 12", ": 11"),
                        original.replace(": 5", ": 5.0"),
                        original.replace("a" * 40, "A" * 40)):
            self.manifest.write_text(invalid)
            self.write_sums()
            self.check(1, "版本清单", cmd)

    def test_mixed_and_extra_artifacts(self):
        cmd = self.args[:5]
        index = self.prefix / "web/index.html"
        index.write_text("modified")
        self.check(1, "摘要", cmd)
        self.write_sums()
        sums = self.prefix / "SHA256SUMS"
        clean = sums.read_bytes()
        for content in (clean + clean, b"".join(reversed(clean.splitlines(True))),
                        clean.replace(b"web/", b"../"), clean[:-1]):
            sums.write_bytes(content)
            self.check(1, "摘要", cmd)
        sums.write_bytes(clean)
        index.unlink()
        self.check(1, "Web 缺失", cmd)
        index.symlink_to(self.cert)
        self.check(1, "链接", cmd)
        index.unlink()
        index.write_text("modified")
        (self.prefix / "extra").touch()
        self.write_sums()
        self.check(1, "额外", cmd)

    def test_usage(self):
        for args in (["--role", "invalid"], self.args[1:] + ["--role", "server"],
                     self.args[1:-2], self.args[1:] + ["--before-first-connect"],
                     self.args[1:] + ["--state-dir", self.root]):
            self.check(2, "用法", ["deploy/doctor.sh", *args])

    def test_server_inputs(self):
        self.database(12)
        self.cert.write_text("bad")
        self.check(1, "证书格式")
        self.cert.unlink()
        self.check(1, "证书缺失")
        self.check(1, "路径", [*self.args[:8], self.key, *self.args[9:]])
        self.cert.symlink_to(self.key)
        self.check(1, "链接")
        self.key.chmod(0o644)
        self.check(1, "私钥权限")

    def daemon(self):
        self.state = self.root / "state"
        self.state.mkdir(mode=0o700)
        self.db = self.state / "chat.sqlite"
        self.identity = self.state / "identity.json"
        self.identity.touch(mode=0o600)
        self.instances = self.root / "instances.json"
        self.tool = self.root / "tool"
        self.tool.write_text(f"#!/bin/sh\ntouch {self.root.parent}/ran\nexit 10\n")
        self.tool.chmod(0o700)
        self.definition = dict(id="work", binary=str(self.tool), root=str(self.root))
        self.instances.write_text(json.dumps(dict(instances=[self.definition])))
        self.args = ["deploy/doctor.sh", "--role", "daemon", "--prefix", self.prefix,
                     "--offline-snapshot", self.root, "--ca-cert", self.cert,
                     "--instances", self.instances, "--state-dir", self.state]

    def daemon_backup(self):
        self.daemon()
        self.state = self.state.rename(self.root / "daemon-state")
        self.identity = self.state / "identity.json"
        self.db = self.state / "chat.sqlite"
        self.cert = self.cert.rename(self.root / "ca.pem")
        self.native = self.root / "native"
        self.workspace = self.root / "projects/one"
        self.other = self.root / "projects/two"
        for path in (self.native, self.workspace, self.other):
            path.mkdir(mode=0o700, parents=True)
        self.definition.update(root=str(self.native), allowed_directories=[str(self.workspace.parent)])
        self.instances.write_text(json.dumps(dict(instances=[self.definition])))
        self.output = self.root.parent / "backup"
        return ["python3", "-B", "deploy/backup.py", "--role", "daemon", "--prefix", self.prefix,
                "--data", self.root, "--instance", "work", "--workspace", self.workspace,
                "--output", self.output, "--confirm-stopped"]

    def initialized_daemon(self):
        args = self.daemon_backup()
        # Let the real daemon initialize its schema before the first isolated reconnect.
        origin = "https://127.0.0.1:8443"
        self.identity.write_text(json.dumps(dict(server=origin, environment_id="test", device_name="test",
                                                 system_account="test", credential=secrets.token_hex())))
        command = ["bwrap", "--unshare-net", "--die-with-parent", "--ro-bind", "/", "/",
                   "--bind", self.state, self.state, "--unsetenv", "XDG_RUNTIME_DIR",
                   self.server.with_name("clowder-daemon"), "connect", "--server", origin,
                   "--ca-cert", self.cert, "--state-dir", self.state]
        with subprocess.Popen(command, stderr=subprocess.PIPE, start_new_session=True) as process:
            try:
                self.assertTrue(select.select([process.stderr], [], [], 5)[0])
                self.assertTrue(self.db.exists())
            finally:
                os.killpg(process.pid, signal.SIGTERM)
                process.wait(timeout=5)
        (self.native / "history").write_text("native")
        (self.workspace / "run").write_text("project")
        (self.workspace / "run").chmod(0o750)
        (self.other / "excluded").touch()
        (self.root / "client.env").touch()
        return args

    def test_upgrade_requires_matching_daemon_restore_record_and_trees(self):
        backup = self.initialized_daemon()
        self.definition["root"] += "/"
        self.instances.write_text(json.dumps(dict(instances=[self.definition])))
        args = self.upgrade("daemon", backup)
        report = self.check(0, "本机预检通过", args)
        self.assertEqual(report.count("数据库结构通过"), 2)
        self.assertIn("实例根和工作区", report)
        extra = self.output / "daemon/identity.json"
        extra.touch(mode=0o600)
        self.check(1, "额外", args)
        extra.unlink()
        run = self.output / "work/run"
        run.unlink()
        run.symlink_to(self.workspace / "run")
        self.check(1, "链接", args)
        run.unlink()
        restore = self.output / "restore.json"
        original = restore.read_text()
        restore.write_text(original.replace("a" * 40, "c" * 40))
        self.check(1, "恢复记录", args)
        restore.write_text(json.dumps(dict(json.loads(original), native=str(self.other))))
        self.check(1, "恢复记录", args)
        restore.write_text(original)
        (self.output / "native").rename(self.root.parent / "removed")
        self.check(1, "缺失", args)

    def test_daemon_backup_keeps_only_selected_trees_and_private_restore_paths(self):
        args = self.initialized_daemon()
        report = self.check(0, "数据库结构通过", args, cold=False)
        for label in ("restore.json", "旧身份", "独立目录", "Daemon 库 5"):
            self.assertIn(label, report)
        self.assertEqual(set(p.name for p in self.output.iterdir()), {"daemon", "native", "work", "restore.json"})
        self.assertEqual(set(p.name for p in (self.output / "daemon").iterdir()),
                         {"daemon-state", "instances.json", "ca.pem"})
        paths = json.loads((self.output / "restore.json").read_text())
        for rel, source in (("daemon/daemon-state", self.state), ("daemon/ca.pem", self.cert),
                            ("daemon/instances.json", self.instances), ("native", self.native),
                            ("work", self.workspace)):
            self.assertEqual(paths[rel], str(source))
            for item in [source, *source.rglob("*")]:
                copy = self.output / rel / item.relative_to(source)
                self.assertFalse(copy.samefile(item))
                if item.is_file():
                    self.assertTrue(copy.read_bytes() == item.read_bytes())
        self.assertEqual(list((self.output / "work").iterdir()), [self.output / "work/run"])
        self.assertEqual((self.output / "work/run").stat().st_mode & 0o777, 0o700)
        for path in [self.output, *self.output.rglob("*")]:
            self.assertEqual(path.stat().st_mode & 0o077, 0)

    def hermes_backup(self):
        args = self.initialized_daemon()
        self.installs = self.root.parent / "installs"
        self.installs.mkdir()
        (self.installs / "dependency").symlink_to(self.installs)
        self.definition.update(tool="hermes", config_sources=[
            dict(kind="hermes_installs_read_only_link", path=str(self.installs))])
        self.instances.write_text(json.dumps(dict(instances=[self.definition])))
        self.home = self.native / "hermes-sessions" / ("s-" + "a" * 32) / "home/.hermes"
        self.home.mkdir(parents=True)
        return args

    def bind_gateway(self, gateway):
        # Bind through an alias so even a long temporary path fits sockaddr_un.
        fd = os.open(self.home, os.O_PATH)
        try:
            gateway.bind(f"/proc/self/fd/{fd}/gateway.sock")
        finally:
            os.close(fd)

    def test_daemon_backup_keeps_hermes_data_without_runtime_dependencies(self):
        args = self.hermes_backup()
        # The adapter canonicalizes the validated declaration, not the link.
        self.definition["config_sources"][0]["path"] = f"{self.installs}/."
        self.instances.write_text(json.dumps(dict(instances=[self.definition])))
        (self.home / "installs").symlink_to(self.installs)
        with socket.socket(socket.AF_UNIX) as gateway:
            self.bind_gateway(gateway)
        (self.home / "sessions").mkdir()
        (self.home / "sessions/chat.json").write_text("history")
        (self.home / "MEMORY.md").write_text("memory")
        preflight = self.upgrade("daemon", args)
        self.check(0, "本机预检通过", preflight)
        copy = self.output / "native" / self.home.relative_to(self.native)
        self.assertEqual(set(p.name for p in copy.iterdir()), {"sessions", "MEMORY.md"})
        self.assertEqual((copy / "sessions/chat.json").read_text(), "history")
        self.assertEqual((copy / "MEMORY.md").read_text(), "memory")
        self.assertEqual((self.output / "work/run").read_text(), "project")
        (copy / "installs").symlink_to(self.installs)
        self.check(1, "链接", preflight)

    def test_daemon_backup_refuses_live_hermes_gateways_without_sending_or_queuing(self):
        args = self.hermes_backup()
        for kind in (socket.SOCK_STREAM, socket.SOCK_DGRAM):
            with self.subTest(kind=kind), socket.socket(socket.AF_UNIX, kind) as gateway:
                self.bind_gateway(gateway)
                if kind == socket.SOCK_STREAM:
                    gateway.listen()
                self.check(1, "网关", args, cold=False)
                self.assertEqual(select.select([gateway], [], [], 0)[0], [])
                self.assertFalse(self.output.exists())
            (self.home / "gateway.sock").unlink()

    def test_daemon_backup_rejects_misplaced_or_unmanaged_hermes_entries(self):
        args = self.hermes_backup()
        link = self.home / "installs"
        for path, target in (
            (link, self.other),
            (link, str(self.installs) + "/"),
            (self.home / "other", self.installs),
            (self.home.parent / "installs", self.installs),
            (self.native / "hermes-sessions/s-bad/home/.hermes/installs", self.installs),
            (self.workspace / link.relative_to(self.native), self.installs),
        ):
            with self.subTest(path=path, target=target):
                path.parent.mkdir(parents=True, exist_ok=True)
                path.symlink_to(target)
                self.check(1, "链接", args, cold=False)
                path.unlink()
        for path in (link, self.home / "gateway.sock"):
            path.touch()
            self.check(1, "类型", args, cold=False)
            path.unlink()
        link.mkdir()
        self.check(1, "类型", args, cold=False)
        link.rmdir()
        link.symlink_to(self.installs)
        for tool in ("hermes", "opencode"):
            self.definition.update(tool=tool, config_sources=[])
            self.instances.write_text(json.dumps(dict(instances=[self.definition])))
            self.check(1, "链接", args, cold=False)
        self.assertFalse(self.output.exists())

    def test_daemon_backup_refuses_hermes_installation_inside_source(self):
        args = self.hermes_backup()
        installs = self.installs.rename(self.native / "installs")
        (installs / "dependency").unlink()
        self.definition["config_sources"][0]["path"] = str(installs)
        self.instances.write_text(json.dumps(dict(instances=[self.definition])))
        (self.home / "installs").symlink_to(installs)
        self.check(1, "重叠", args, cold=False)
        self.assertFalse(self.output.exists())

    def test_daemon_backup_rechecks_excluded_hermes_socket_before_publishing(self):
        args = self.hermes_backup()
        with socket.socket(socket.AF_UNIX) as gateway:
            self.bind_gateway(gateway)
        node = self.home / "gateway.sock"
        node.chmod(0o400)
        self.check(1, "网关", args, cold=False)
        node.chmod(0o600)
        # Change only the socket ctime as the read-only diagnosis begins.
        wrapper = self.root.parent / "bwrap"
        wrapper.write_text('#!/bin/sh\nset -e\nchmod 600 "$NODE"\nexec "$BWRAP" "$@"\n')
        wrapper.chmod(0o700)
        env = ["env", f"PATH={wrapper.parent}:{os.environ['PATH']}", f"NODE={node}",
               f"BWRAP={shutil.which('bwrap')}"]
        self.check(1, "有变化", [*env, *args], cold=False)
        self.assertFalse(self.output.exists())
        self.assertFalse(list(self.output.parent.glob(".clowder-*")))

    def test_daemon_backup_rejects_ambiguous_roots_or_identity_before_publication(self):
        args = self.daemon_backup()
        self.database(5)
        self.identity.write_bytes(secrets.token_bytes(32))
        self.check(2, "停写", args[:-1], cold=False)
        self.check(1, "授权", [*args[:-4], self.native, *args[-3:]], cold=False)
        self.instances.write_text("[[]]")
        self.check(1, "实例配置", args, cold=False)
        other = dict(self.definition, id="other")
        for definitions, reason in (
            ([self.definition, self.definition], "实例配置"),
            ([self.definition, other], "重叠"),
            ([dict(self.definition, root=str(self.workspace))], "重叠"),
            ([dict(self.definition, root=str(self.state))], "重叠"),
            ([self.definition, dict(other, root=str(self.workspace))], "重叠"),
        ):
            self.instances.write_text(json.dumps(dict(instances=definitions)))
            self.check(1, reason, args, cold=False)
        self.instances.write_text(json.dumps(dict(instances=[self.definition])))
        for path, reason in ((self.workspace / "identity.json", "身份"), (self.state / "identity.json.old", "身份"),
                             (self.state / "chat.sqlite-wal", "旁文件")):
            path.touch()
            self.check(1, reason, args, cold=False)
            path.unlink()
        self.check(1, "只读诊断", args, cold=False)
        self.cert.unlink()
        self.check(1, "缺失", args, cold=False)
        self.assertFalse(self.output.exists())
        self.output.mkdir()
        saved = self.output / "old"
        saved.write_text("kept")
        self.check(1, "已存在", args, cold=False)
        self.assertEqual(saved.read_text(), "kept")

    def test_daemon_backup_does_not_follow_links_or_write_into_another_instance(self):
        args = self.daemon_backup()
        self.database(5)
        self.identity.write_bytes(secrets.token_bytes(32))
        other = self.root.parent / "other"
        other.mkdir(mode=0o700)
        catalog = [self.definition, dict(self.definition, id="other", root=str(other))]
        self.instances.write_text(json.dumps(dict(instances=catalog)))
        link = self.workspace / "outside"
        link.symlink_to(other)
        self.check(1, "链接", args, cold=False)
        link.unlink()
        link.hardlink_to(self.cert)
        self.check(1, "链接", args, cold=False)
        link.unlink()
        nested = ["bwrap", "--ro-bind", "/", "/", "--bind", self.root.parent, self.root.parent,
                  "--ro-bind", self.other, self.workspace]
        self.check(1, "挂载", [*nested, *args], cold=False)
        child = self.native / "child"
        child.mkdir(mode=0o700)
        self.definition.update(allowed_directories=[str(self.workspace)])
        self.instances.write_text(json.dumps(dict(instances=catalog)))
        self.check(1, "重叠", [*nested[:-2], child, self.workspace, *args], cold=False)
        self.check(1, "重叠", [*args[:-2], other / "new", args[-1]], cold=False)
        self.assertEqual(list(other.iterdir()), [])
        self.assertFalse(self.output.exists())

        # A root can alias a descendant of a tree that must never be scanned.
        private = other / "private"
        private.mkdir(mode=0o700)
        (private / "unselected").touch()
        before = self.output.parent.stat().st_mtime_ns
        for target in (self.workspace, self.native):
            with self.subTest(target=target.name):
                self.check(1, "重叠", [*nested[:-2], private, target, *args], cold=False)
                self.assertEqual(self.output.parent.stat().st_mtime_ns, before)
                self.assertFalse(self.output.exists())

    def test_before_first_connect_no_create(self):
        self.daemon()
        self.check(1, "缺失")
        self.args.append("--before-first-connect")
        self.assertNotIn("结构通过", self.check(0, "未初始化"))
        self.check(1, "未检查", cold=False)
        self.db.with_name("chat.sqlite-shm").touch()
        self.check(1, "未检查")
        self.db.with_name("chat.sqlite-shm").unlink()
        self.database(3)
        self.check(1, "版本不兼容")
        self.db.unlink()
        self.identity.chmod(0o644)
        self.check(1, "身份文件权限")
        self.identity.unlink()
        self.check(1, "身份文件缺失")

    def test_snapshot_boundary(self):
        self.daemon()
        self.args.append("--before-first-connect")
        self.check(1, "未检查", [*self.args[:8], self.manifest, *self.args[9:]])
        self.check(1, "路径", [*self.args[:8], self.identity, *self.args[9:]])
        self.state.chmod(0o755)
        self.check(1, "状态目录权限")

    def test_offline_instances(self):
        self.daemon()
        self.args.append("--before-first-connect")
        for invalid in (dict(id=".."), dict(args=["--command"]), dict(tool="unknown"),
                        dict(system_account="mismatched-account"), dict(binary="relative")):
            self.instances.write_text(json.dumps(dict(instances=[self.definition | invalid])))
            self.check(1, "实例配置")
        self.instances.write_text(json.dumps(dict(instances=[self.definition])))
        self.tool.unlink()
        self.check(1, "实例程序")
        self.instances.unlink()
        self.check(1, "实例配置缺失")

    def test_missing_instance_directory_and_permissions(self):
        self.daemon()
        self.args.append("--before-first-connect")
        work = self.root / "workspace"
        self.definition["allowed_directories"] = [str(work)]
        self.instances.write_text(json.dumps(dict(instances=[self.definition])))
        self.check(1, "实例配置目录")
        work.mkdir(mode=0)
        self.check(1, "实例配置目录")

    def test_wrong_state_dir(self):
        self.daemon()
        self.args.append("--before-first-connect")
        (self.root / "chat.sqlite").touch()
        self.check(1, "未检查")

    def test_help_and_subcommand_usage(self):
        daemon = self.server.with_name("clowder-daemon")
        for program, command in [(self.server, "check-db"), (daemon, "check-db"),
                                 (daemon, "check-instances")]:
            self.check(0, command, [program, command, "--help"])
            self.check(2, "参数无效", [program, command, "--help", "--other"])
            self.check(2, "参数无效", [program, command, "unexpected"])
        self.check(0, "--role", ["deploy/doctor.sh", "--help"])

    def test_unusable_program_and_mixed_protocol(self):
        self.server.chmod(0o600)
        self.check(1, "不可执行")
        self.server.chmod(0o700)
        self.server.write_text("#!/bin/sh\necho 'clowder-server 0.1.0 (protocol 2)'\n")
        self.write_sums()
        self.check(1, "协议不匹配")

    def test_invalid_program_format_reports_program_without_path(self):
        self.server.write_text("not an executable")
        self.write_sums()
        output = self.check(1, "clowder-server", self.args[:5])
        self.assertIn("启动失败", output)
        self.assertIn("请", output)
        self.assertNotIn(str(self.prefix), output)

    def test_version_timeout_reports_only_the_program(self):
        daemon = self.server.with_name("clowder-daemon")
        daemon.write_text('#!/bin/sh\necho "$0" >&2\nexec sleep 30\n')
        self.write_sums()
        output = self.check(1, "clowder-daemon", self.args[:5], timeout=15)
        self.assertIn("超时", output)
        self.assertIn("请", output)
        self.assertNotIn(str(self.prefix), output)

    def test_snapshot_aliases_and_wal_header(self):
        self.database(12)
        with self.db.open("r+b") as database:
            database.seek(18)
            database.write(bytes([2, 2]))
        self.check(1, "未检查")
        self.db.unlink()
        self.db.symlink_to(self.key)
        self.check(1, "未检查", [self.server, "check-db", "--snapshot", self.db])
        self.db.unlink()
        self.db.hardlink_to(self.key)
        self.check(1, "未检查", [self.server, "check-db", "--snapshot", self.db])

    def test_unconfirmed_database_result(self):
        self.server.write_text(
            "#!/bin/sh\n"
            "if [ \"$1\" = --version ]; then echo 'clowder-server 0.1.0 (protocol 1)'; "
            "else echo \"$3\"; fi\n"
        )
        self.write_sums()
        output = self.check(1, "未检查")
        self.assertIn("clowder-server check-db", output)

    def test_unconfirmed_instance_check_identifies_command(self):
        self.daemon()
        daemon = self.server.with_name("clowder-daemon")
        daemon.write_text(
            "#!/bin/sh\n"
            'if [ "$1" = --version ]; then echo "clowder-daemon 0.1.0 (protocol 1)"; '
            'else echo "$0" >&2; exit 2; fi\n'
        )
        self.write_sums()
        output = self.check(1, "未检查")
        self.assertIn("clowder-daemon check-instances", output)
        self.assertNotIn(str(self.prefix), output)

    def test_first_connect_rejects_server_state(self):
        self.daemon()
        self.args.append("--before-first-connect")
        (self.state / "clowder.db").touch()
        self.check(1, "未检查")


if __name__ == "__main__":
    unittest.main()
