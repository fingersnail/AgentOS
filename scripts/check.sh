#!/usr/bin/env bash
# Build the release kernel and exercise its host contracts, guest ABI and firmware.
set -euo pipefail
cd "$(dirname "$0")/.."
if [[ -n ${AGENT_OS_BUILD_HOST:-} && ${AGENT_OS_REMOTE_WORKER:-} != 1 ]]; then
  exec tools/remote-exec.sh scripts/check.sh
fi
source scripts/env.sh
export CARGO_BUILD_JOBS=${CARGO_BUILD_JOBS:-2} PYTHONDONTWRITEBYTECODE=1
python3 scripts/check-purity.py
cargo build --locked --workspace --target x86_64-unknown-none
cargo build --locked --release -p agent-kernel --target x86_64-unknown-none
cargo test --locked --workspace --lib
cargo test --locked --manifest-path tests/iface-acceptance/Cargo.toml
cargo test --locked --manifest-path tests/guest-probes/Cargo.toml --workspace --lib
cargo test --locked --manifest-path base/crypto-simd/Cargo.toml --lib
AGENT_OS_KERNEL="${CARGO_TARGET_DIR:-$PWD/target}/x86_64-unknown-none/release/agent-kernel" node --test tests/*.test.mjs
export PYTHONPATH="$PWD/tests:$PWD/tests/campaigns/rebuttal:$PWD/tools${PYTHONPATH:+:$PYTHONPATH}"
for dir in tools tools/model-forward tests tests/campaigns/rebuttal tests/guest-probes/runtime-scenarios/host; do
  python3 -m unittest discover -s "$dir" -p 'test_*.py'
done
scripts/check-qemu.sh
tools/baremetal/check-remote.sh
