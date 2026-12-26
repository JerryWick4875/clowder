"""Render one systemd user unit to stdout without contacting the manager."""

import argparse
import os
from pathlib import Path


def directory(value):
    path = Path(value)
    if (not path.is_absolute() or not value.isprintable() or '"' in value
            or "\\" in value or str(path).endswith(" ") or ".." in path.parts):
        raise argparse.ArgumentTypeError("请使用绝对路径，去掉控制字符、双引号、反斜杠、末尾空格及上级目录引用")
    return path


parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("role", choices=["server", "daemon"])
parser.add_argument("--prefix", required=True, type=directory)
parser.add_argument("--data-dir", required=True, type=directory)
args = parser.parse_args()
if args.data_dir.resolve().is_relative_to(args.prefix.resolve()):
    parser.error("私有数据必须放在安装目录外")

# Escape systemd specifiers. The ':' command prefix disables variable expansion.
template = Path(__file__).with_name(f"clowder-{args.role}.service.in")
print(template.read_text(encoding="utf-8").format(
    uid=os.getuid(),
    prefix=str(args.prefix).replace("%", "%%"),
    data=str(args.data_dir).replace("%", "%%"),
), end="")
