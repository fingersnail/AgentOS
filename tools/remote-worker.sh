#!/usr/bin/env bash
set -euo pipefail
root=$1
export AGENT_OS_TOOLCHAIN_DIR=${2:-/data/agent-os-toolchain-$(id -u)}
export AGENT_OS_QEMU_CHECK_CPUS=$3 CARGO_BUILD_JOBS=$4
shift 4
export AGENT_OS_REMOTE_WORKER=1 CARGO_NET_OFFLINE=true PYTHONDONTWRITEBYTECODE=1
export TMPDIR="$root/tmp" CARGO_TARGET_DIR="$root/target" XDG_CACHE_HOME="$root/cache"
mkdir -p "$XDG_CACHE_HOME" "$root/results"
if [[ ! -e target ]]; then ln -s "$CARGO_TARGET_DIR" target; fi
if [[ -d tests && ! -e tests/results ]]; then ln -s "$root/results" tests/results; fi
export PATH="$PWD/tools/remote-bin:$AGENT_OS_TOOLCHAIN_DIR/vm/bin:$PATH"
kit=$AGENT_OS_TOOLCHAIN_DIR/linux-ext
if [[ -r $kit/release ]]; then
  read -r AGENT_OS_LINUX_RELEASE < "$kit/release"
  export AGENT_OS_LINUX_RELEASE AGENT_OS_LINUX_CACHE="$kit"
  export AGENT_OS_MODULE_ROOT="$kit/modules" AGENT_OS_BPFTOOL="$kit/bin/bpftool"
  export PATH="$PATH:$kit/bin"
fi
source scripts/env.sh
exec "$@"
