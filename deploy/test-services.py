"""Run only as a disposable user in an isolated Linux guest."""

import json
import os
from pathlib import Path
import pwd
import secrets
import ssl
import subprocess
import sys
import tempfile
import time
import unittest
import urllib.request

ORIGIN = "https://127.0.0.1:8443"
prefix = None


def command(*args, **kwargs):
    return subprocess.run(args, check=True, capture_output=True, **kwargs).stdout


def control(*args):
    return command("systemctl", "--user", *args).decode().strip()


def wait_for(check):
    deadline = time.monotonic() + 30
    while time.monotonic() < deadline:
        if result := check():
            return result
        time.sleep(0.2)
    raise TimeoutError("服务未达到预期状态")


class Services(unittest.TestCase):
    def setUp(self):
        if prefix is None:
            self.fail("必须显式指定隔离用户与安装路径")
        work = tempfile.TemporaryDirectory(prefix="clowder %u ${HOME} ")
        self.addCleanup(work.cleanup)
        self.data = Path(work.name)
        self.units = Path(os.environ["XDG_RUNTIME_DIR"]) / "systemd/user"
        self.units.mkdir(parents=True, exist_ok=True)
        self.addCleanup(control, "daemon-reload")
        self.server = self.render("server")
        self.password = secrets.token_hex(16)
        command(prefix / "bin/clowder-server", "init", "--username", "admin",
                "--database", self.data / "clowder.db", input=(self.password + "\n").encode())
        request = ("openssl", "req", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-256", "-nodes")
        command(*request, "-x509", "-days", "1", "-subj", "/CN=test-ca",
                "-addext", "basicConstraints=critical,CA:TRUE", "-addext", "keyUsage=critical,keyCertSign",
                "-keyout", "ca.key", "-out", "ca.pem", cwd=self.data)
        command(*request, "-subj", "/CN=127.0.0.1", "-addext", "subjectAltName=IP:127.0.0.1",
                "-keyout", "server.key", "-out", "server.csr", cwd=self.data)
        command("openssl", "x509", "-req", "-in", "server.csr", "-CA", "ca.pem", "-CAkey", "ca.key",
                "-copy_extensions", "copy", "-out", "server.pem", cwd=self.data)
        context = ssl.create_default_context(cafile=self.data / "ca.pem")
        self.browser = urllib.request.build_opener(urllib.request.ProxyHandler({}),
            urllib.request.HTTPSHandler(context=context), urllib.request.HTTPCookieProcessor())
        self.headers = {"Origin": ORIGIN, "Content-Type": "application/json"}

    def render(self, role):
        unit = self.units / f"clowder-test-{role}-{secrets.token_hex(6)}.service"
        body = command(sys.executable, Path(__file__).with_name("render-service.py"),
                       role, "--prefix", prefix, "--data-dir", self.data)
        with unit.open("xb") as output:
            self.addCleanup(unit.unlink)
            output.write(body)
        command("systemd-analyze", "--user", "verify", unit)
        control("daemon-reload")
        self.addCleanup(control, "stop", unit.name)
        return unit.name

    def start_server(self, action="start"):
        control(action, self.server)

        def ready():
            try:
                with self.browser.open(ORIGIN, timeout=5) as response:
                    return response.read()
            except urllib.error.URLError as error:
                if not isinstance(error.reason, ConnectionError):
                    raise

        self.assertEqual(wait_for(ready), (prefix / "web/index.html").read_bytes())
        pid = control("show", "-p", "MainPID", "--value", self.server)
        self.assertEqual(Path(f"/proc/{pid}/exe").resolve(), prefix / "bin/clowder-server")
        self.assertEqual(Path(f"/proc/{pid}/cwd").resolve(), self.data)
        return pid

    def api(self, path, body=None):
        payload = None if body is None else json.dumps(body).encode()
        request = urllib.request.Request(ORIGIN + "/api/" + path, payload, self.headers)
        with self.browser.open(request, timeout=20) as response:
            return json.loads(response.read() or b"null")

    def pair(self):
        login = self.api("auth/login", {"username": "admin", "password": self.password})
        self.headers["X-CSRF-Token"] = login["csrf_token"]
        invite = self.api("pairing/invitations", {})
        pair = [prefix / "bin/clowder-daemon", "pair", "--server", ORIGIN,
                "--ca-cert", self.data / "ca.pem", "--state-dir", self.data / "daemon-state",
                "--account", pwd.getpwuid(os.getuid()).pw_name, "--device", "guest"]
        with subprocess.Popen(pair, stdin=subprocess.PIPE, stdout=subprocess.DEVNULL) as process:
            try:
                process.stdin.write((invite["code"] + "\n").encode())
                process.stdin.close()
                wait_for(lambda: self.api("pairing")["invitations"][0]["status"] == "claimed")
                self.api(f"pairing/{invite['invitation']['id']}/approve", {})
                self.assertEqual(process.wait(timeout=20), 0)
            finally:
                process.kill()
        identity = json.loads((self.data / "daemon-state/identity.json").read_bytes())
        self.private = (self.password, invite["code"], login["csrf_token"], identity["credential"], "PRIVATE KEY")
        (self.data / "instances.json").write_text('{"instances": []}')

    def online(self):
        environment, = self.api("environments")["environments"]
        if environment["status"] == "online":
            return environment["id"]

    def test_server_unit_restarts(self):
        before = self.start_server()
        self.assertNotEqual(before, self.start_server("restart"))

    def test_daemon_identity_survives_restart(self):
        daemon = self.render("daemon")
        server_pid = self.start_server()
        self.pair()
        control("start", daemon)
        identity = wait_for(self.online)
        control("stop", daemon)
        self.assertEqual(control("show", "-p", "MainPID", "--value", self.server), server_pid)
        wait_for(lambda: not self.online())
        control("start", daemon)
        self.assertEqual(wait_for(self.online), identity)
        daemon_pid = control("show", "-p", "MainPID", "--value", daemon)
        control("restart", daemon)
        self.assertEqual(wait_for(self.online), identity)
        restarted = control("show", "-p", "MainPID", "--value", daemon)
        self.assertNotEqual(restarted, daemon_pid)
        self.assertEqual(Path(f"/proc/{restarted}/exe").resolve(), prefix / "bin/clowder-daemon")
        self.assertEqual(Path(f"/proc/{restarted}/cwd").resolve(), self.data)
        self.start_server("restart")
        self.assertEqual(wait_for(self.online), identity)
        self.assertEqual(control("show", "-p", "MainPID", "--value", daemon), restarted)
        self.check_log(daemon)
        self.check_log(self.server)

    def test_missing_config_stops_cleanly(self):
        daemon = self.render("daemon")
        self.start_server()
        self.pair()
        (self.data / "instances.json").unlink()
        control("start", daemon)
        self.check_config_error(daemon, "--instances")
        key = self.data / "server.key"
        key.chmod(0)
        control("restart", self.server)
        self.check_config_error(self.server, "--key")

    def check_config_error(self, unit, hint):
        def settled():
            state = control("show", "-p", "ActiveState", "--value", unit)
            self.assertNotEqual(state, "activating", "不应反复尝试加载无效配置")
            return state == "failed"

        wait_for(settled)
        self.assertEqual(control("show", "-p", "NRestarts", "--value", unit), "0")
        self.check_log(unit, hint)

    def check_log(self, unit, hint=""):
        def journal():
            log = command("journalctl", "--user-unit", unit, "--no-pager").decode()
            return log if hint in log else None

        log = wait_for(journal)
        output = log + (self.units / unit).read_text()
        for secret in self.private:
            self.assertFalse(secret in output, "日志或单元泄露了私密值")


if __name__ == "__main__":
    if len(sys.argv) < 3 or sys.argv[1] != "--isolated-user" or not os.getuid():
        sys.exit("仅限隔离的普通用户管理器：python3 deploy/test-services.py --isolated-user PREFIX")
    prefix = Path(sys.argv[2]).resolve()
    del sys.argv[1:3]
    command("sha256sum", "--strict", "--check", "SHA256SUMS", cwd=prefix)
    unittest.main(verbosity=2)
