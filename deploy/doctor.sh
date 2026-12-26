#!/bin/sh
exec python3 -IB "$(dirname "$0")/doctor.py" "$@"
