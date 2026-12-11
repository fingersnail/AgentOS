#!/usr/bin/env bash
# Acquire the reservation before the caller starts guest and measurement clocks.
set -eu
exec python3 -B "$(dirname "$0")/vm_lease.py" "$@"
