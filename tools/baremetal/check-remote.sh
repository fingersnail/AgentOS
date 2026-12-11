#!/usr/bin/env bash
# Build and boot the firmware suite on the configured worker.
set -euo pipefail
cd "$(dirname "$0")/../.."
if [[ -n ${AGENT_OS_BUILD_HOST:-} && ${AGENT_OS_REMOTE_WORKER:-} != 1 ]]; then
  exec tools/remote-exec.sh tools/baremetal/check-remote.sh
fi
scratch=$(mktemp -d)
trap 'rm -rf -- "$scratch"' EXIT
tools/baremetal/build-suite.sh "$scratch/images"
ovmf=${AGENT_OS_OVMF_DIR:-/usr/share/OVMF}
runner=()
if [[ ${AGENT_OS_REMOTE_WORKER:-} == 1 ]]; then
  ovmf=${AGENT_OS_OVMF_DIR:-$AGENT_OS_TOOLCHAIN_DIR/vm/ovmf}
  runner=(tools/remote-vm-run.sh)
fi
"${runner[@]}" tools/baremetal/run-suite.sh "$scratch/images" --ovmf-code "$ovmf/OVMF_CODE_4M.fd" --ovmf-vars "$ovmf/OVMF_VARS_4M.fd"
