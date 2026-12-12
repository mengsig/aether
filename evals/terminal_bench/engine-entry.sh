#!/bin/sh
exec /opt/tb-python/bin/python3.12 /opt/tb/engine_gate.py "${0##*/}" "$@"
