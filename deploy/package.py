"""Package a trusted source installation for a compatible Linux machine."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import platform
import re
import subprocess
import sys
import tarfile
import tempfile
import tomllib

from doctor import Problem, directory_path, inventory, program_version

TARGET = "linux-x86_64"
ARCHIVE = f"clowder-{TARGET}.tar.gz"


def git(*args):
    return subprocess.check_output(["git", "-C", Path(__file__).parent, *args],
                                   stderr=subprocess.DEVNULL, text=True).strip()


def check_elf(file):
    # ELF64, little endian, EM_X86_64.
    header = file.read(20)
    if header[:6] != b"\x7fELF\x02\x01" or header[18:] != b"\x3e\x00":
        raise Problem("程序架构与 Linux x86_64 不符")


def versions(manifest, programs):
    commit = git("rev-parse", "HEAD")
    if manifest["commit"] != commit:
        raise Problem("安装版本与当前 Git 提交不一致")
    lock = tomllib.loads(git("show", f"{commit}:Cargo.lock"))
    components = {"web": commit}
    libraries = set()
    glibc = set()
    for binary in programs:
        app = binary.name
        # CLI has no --version. Resolve all three versions from the committed lockfile.
        version, = (p["version"] for p in lock["package"] if p["name"] == app)
        components[app] = version
        with binary.open("rb") as file:
            check_elf(file)
        info = subprocess.check_output(["readelf", "-dVW", binary], text=True,
                                       stderr=subprocess.DEVNULL, env={**os.environ, "LC_ALL": "C"})
        needed = re.findall(r"\(NEEDED\).*?\[(.*?)\]", info)
        # Weak symbols do not set the minimum required glibc version.
        required = re.findall(r"Name: GLIBC_(\d+(?:\.\d+)+)\s+Flags: none\b", info)
        if not required or not needed:
            raise Problem("无法确认程序的运行库要求")
        libraries.update(needed)
        glibc.update(required)
    build = program_version(programs)
    if any(build != components[p.name].encode() for p in programs[:2]):
        raise Problem("程序版本与当前提交不一致")
    minimum = max(glibc, key=lambda v: list(map(int, v.split("."))))
    return dict(target=TARGET, manifest=manifest, components=components,
                libraries=sorted(libraries), glibc=minimum)


def web_assets(html):
    # Both packer and installer require the entry bundles, notification worker and home screen assets.
    names = set(re.findall(r'(?:src|href)="/assets/(index-[a-zA-Z0-9_-]+\.(?:css|js))"', html))
    if sorted(Path(name).suffix for name in names) != [".css", ".js"]:
        raise Problem("Web 资源与构建入口不一致，请重新安装")
    return {f"web/assets/{name}" for name in names} | {
        "web/reminders/worker.js", "web/manifest.webmanifest", "web/clowder-192.png", "web/clowder-512.png",
    }


def check_web(web):
    expected = {web.parent / name for name in web_assets((web / "index.html").read_text("utf-8"))}
    if (set(web.rglob("*")) != {web / "index.html", web / "assets", web / "reminders", *expected}
            or any(not p.is_file() or not p.stat().st_size for p in expected)):
        raise Problem("Web 资源与构建入口不一致，请重新安装")


def package(prefix, output):
    if platform.system() != "Linux" or platform.machine() != "x86_64":
        raise Problem("仅支持 Linux x86_64")
    directory_path(output.parent, "输出父目录")
    if os.path.lexists(output):
        raise Problem("输出路径已存在，请另选新目录")
    manifest, programs, hashes = inventory(prefix)
    # Compare directory identities after rejecting links on both paths.
    if any(prefix.samefile(parent) for parent in output.parents):
        raise Problem("目录重叠，请将包保存在安装目录外")
    check_web(prefix / "web")
    info = versions(manifest, programs)
    with tempfile.TemporaryDirectory(dir=output.parent, prefix=".clowder-") as tmp:
        stage = Path(tmp) / "package"
        stage.mkdir()
        archive = stage / ARCHIVE
        with tarfile.open(archive, "w:gz", format=tarfile.USTAR_FORMAT, compresslevel=1) as tar:
            for name in hashes:
                path = prefix / name
                entry = tarfile.TarInfo(name)
                entry.size = path.stat().st_size
                entry.mode = 0o700 if name.startswith("bin/") else 0o600
                with path.open("rb") as file:
                    tar.addfile(entry, file)
        # Read back the actual archive against the verified inventory before publishing.
        with tarfile.open(archive, "r:gz") as tar:
            for entry in tar:
                digest = hashlib.file_digest(tar.extractfile(entry), "sha256").hexdigest()
                if digest != hashes.pop(entry.name, None):
                    raise Problem("包内摘要不匹配")
            if hashes:
                raise Problem("包内产物缺失")
        (stage / "versions.json").write_text(json.dumps(info, indent=2) + "\n")
        with archive.open("rb") as file:
            digest = hashlib.file_digest(file, "sha256").hexdigest()
        (stage / f"{ARCHIVE}.sha256").write_text(f"{digest}  {ARCHIVE}\n")
        stage.rename(output)
    print(f"已打包 {ARCHIVE}，SHA-256 {digest}")


if __name__ == "__main__":
    os.umask(0o077)
    parser = argparse.ArgumentParser()
    parser.add_argument("--prefix", required=True, type=Path)
    parser.add_argument("--output", required=True, type=Path)
    args = parser.parse_args()
    try:
        package(args.prefix.absolute(), args.output.absolute())
    except Problem as error:
        sys.exit(str(error))
    except (OSError, subprocess.SubprocessError, ValueError, tarfile.TarError, RecursionError):
        sys.exit("出包失败，请核对路径、构建环境及文件内容")
