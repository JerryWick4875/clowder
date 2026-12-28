"""Install a verified local package under install.sh's parent directory lock."""
import hashlib
import os
from pathlib import Path
import platform
import shutil
import sys
import tarfile
import tempfile
import zlib

from doctor import PROGRAMS, Problem, inventory, program_version, run_program
from package import check_elf, check_web, web_assets


def unpack(archive, stage):
    programs = {f"bin/{name}" for name in PROGRAMS}
    index = "web/index.html"
    with tarfile.open(archive, "r:gz") as tar:
        entries = {}
        for entry in tar:
            mode = 0o700 if entry.name in programs else 0o600
            if (entry.type != tarfile.REGTYPE or entry.name in entries or entry.size <= 0
                    or entry.mode != mode or entry.pax_headers or entry.sparse is not None):
                raise Problem("包内文件类型、权限、大小或名称异常")
            if entry.name in programs:
                with tar.extractfile(entry) as file:
                    check_elf(file)
            entries[entry.name] = entry
        # Tar iteration stops at the first zero block. Read through gzip EOF to
        # verify its checksum and reject any data after the USTAR end markers.
        tar.fileobj.seek(tar.offset)
        end = 2 * tarfile.BLOCKSIZE
        padding = -(tar.offset + end) % tarfile.RECORDSIZE
        if tar.fileobj.read(end + padding + 1) != bytes(end + padding):
            raise Problem("包内结束标记异常")
        if index not in entries:
            raise Problem("缺少 Web 入口")
        with tar.extractfile(entries[index]) as file:
            assets = web_assets(file.read().decode("utf-8"))
        if entries.keys() != programs | assets | {index, "manifest.json", "SHA256SUMS"}:
            raise Problem("包内文件缺失或有额外产物")
        # Use only validated names, never restore archive paths, links or ownership.
        stage.mkdir(mode=0o700)
        (stage / "web").mkdir(mode=0o700)
        for name, entry in entries.items():
            path = stage / name
            path.parent.mkdir(exist_ok=True, mode=0o700)
            with tar.extractfile(entry) as src, path.open("xb") as dest:
                shutil.copyfileobj(src, dest)
            path.chmod(entry.mode)


def install(prefix, source, expected):
    if platform.system() != "Linux" or platform.machine() != "x86_64":
        raise Problem("仅支持 Linux x86_64")
    if not source.is_file():
        raise Problem("请提供本地常规文件")
    with tempfile.TemporaryDirectory(dir=prefix.parent, prefix=".clowder.") as tmp:
        # Freeze the bytes so later reads cannot see a changed input.
        archive = Path(tmp) / "package"
        shutil.copyfile(source, archive)
        with archive.open("rb") as file:
            if hashlib.file_digest(file, "sha256").hexdigest() != expected.lower():
                raise Problem("包的 SHA-256 与独立预期摘要不符")
        stage = Path(tmp) / "install"
        unpack(archive, stage)
        manifest, programs, hashes = inventory(stage)
        program_version(programs)
        cli = run_program([programs[2], "--help"], timeout=10)
        if cli.returncode != 2 or cli.stdout != b'{"error":"usage"}\n':
            raise Problem("clowder-cli 无法正常启动")
        commit = manifest["commit"]
        if os.path.lexists(prefix):
            _, _, installed = inventory(prefix)
            check_web(prefix / "web")
            if installed != hashes or any(
                path.stat().st_mode != (prefix / path.relative_to(stage)).stat().st_mode
                for path in [stage, *stage.rglob("*")]
            ):
                raise Problem("安装目录冲突，未覆盖")
            print(f"复用现有 Clowder {commit}")
        else:
            stage.rename(prefix)
            print(f"已安装 Clowder {commit}")


if __name__ == "__main__":
    os.umask(0o077)
    try:
        install(Path(sys.argv[1]), Path(sys.argv[2]), sys.argv[3])
    except Problem as error:
        sys.exit(str(error))
    except (OSError, EOFError, ValueError, tarfile.TarError, zlib.error, RecursionError):
        sys.exit("安装失败，请核对路径、权限和包内容")
