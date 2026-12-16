#!/bin/sh
# Thin compatibility wrapper for the direct DCMI telemetry collector.
# Preserves the legacy no-arg total/idle/busy_ids protocol (and --details /
# NEU_BOX_DEVICE_INFO_DETAILS=1 detail mode) without a vendor CLI subprocess or
# text parsing. Custom scripts via NEU_BOX_DEVICE_INFO_SCRIPT remain
# independent and are never redirected by this wrapper.
set -u
SCRIPT_DIR=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
DEFAULT_COLLECTOR="/usr/libexec/neu-box/neu-box-telemetry"
COLLECTOR="${NEU_BOX_TELEMETRY_COLLECTOR:-}"
if [ -z "$COLLECTOR" ]; then
    for candidate in \
        "$SCRIPT_DIR/neu-box-telemetry" \
        "$SCRIPT_DIR/../../../libexec/neu-box/neu-box-telemetry" \
        "$DEFAULT_COLLECTOR"; do
        if [ -x "$candidate" ]; then
            COLLECTOR=$candidate
            break
        fi
    done
fi
if [ -z "$COLLECTOR" ] || [ ! -x "$COLLECTOR" ]; then
    if [ "${1:-}" = "--details" ] || [ "${NEU_BOX_DEVICE_INFO_DETAILS:-0}" = "1" ]; then
        printf '%s\n' '{"total":0,"idle":0,"busy_ids":[],"vendor":"ascend","devices":[]}'
    else
        printf '%s\n' '{"total":0,"idle":0,"busy_ids":[]}'
    fi
    exit 0
fi
exec "$COLLECTOR" ascend "$@"
