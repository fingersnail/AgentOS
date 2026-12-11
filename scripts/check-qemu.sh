#!/usr/bin/env bash
# Run the guest portion against the kernel already built by check.sh.
set -euo pipefail
cd "$(dirname "$0")/.."
if [[ -n ${AGENT_OS_BUILD_HOST:-} && ${AGENT_OS_REMOTE_WORKER:-} != 1 ]]; then
  exec tools/remote-exec.sh scripts/check-qemu.sh
fi
AGENT_OS_KERNEL="${CARGO_TARGET_DIR:-target}/x86_64-unknown-none/release/agent-kernel" tools/smoke.sh boot 'boot: ok'
kernel=$(python3 tests/guest-probes/build.py --debug --features "")
export AGENT_OS_KERNEL="$kernel"
tools/smoke.sh carriers 'carriers: ok'
config=$(mktemp)
trap 'rm -f -- "$config"' EXIT
printf 'profile=cpu\n' > "$config"
fragment=$(tools/smoke.sh fragment 'fragment: ok' --config "$config")
printf '%s\n' "$fragment"
grep -Eq '^base-profile workload wall [1-9][0-9]*$' <<< "$fragment"
tools/smoke.sh domain-basic 'domain-basic: ok'
tools/smoke.sh echo 'smoke: ok'
tools/smoke.sh arp 'arp: ok'
python3 -B tools/test_boot_files.py --kernel "$kernel"
python3 -B tests/serial_tx.py --kernel "$kernel"
python3 tools/tls-client.py --kernel "$kernel"
python3 tools/tls-proxy.py check --kernel "$kernel"
tools/smoke.sh smp 'smp: ok' --smp 4
tools/smoke.sh domain-smp 'domain-smp: ok' --smp 4
tools/smoke.sh measure-echo 'measure-echo: ok' | tools/decode-measure.py >/dev/null
