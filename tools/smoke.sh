#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
scenario=$1
marker=$2
shift 2
kernel=()
if [[ -n ${AGENT_OS_KERNEL:-} ]]; then
  kernel=(--kernel "$AGENT_OS_KERNEL")
elif [[ $scenario != boot ]]; then
  kernel=(--kernel "$(python3 tests/guest-probes/build.py --debug --features "")")
fi
if ! serial=$(tools/run-qemu.sh "${kernel[@]}" --scenario "$scenario" --no-forward "$@"); then
  echo "$serial" >&2
  exit 1
fi
echo "$serial"
if grep -Fq 'panic:' <<< "$serial" || ! grep -Fxq "$marker" <<< "$serial"; then
  echo "smoke: missing success marker or panic in $scenario" >&2
  exit 1
fi
