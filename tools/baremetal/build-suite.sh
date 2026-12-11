#!/usr/bin/env bash
# Build the diagnostic ESPs once. The same ELF is used for all devices.
set -euo pipefail
out=$(realpath -m "${1:?provide a new output directory}")
cd "$(dirname "$0")/../.."
source scripts/env.sh
mkdir -p "$(dirname "$out")"
mkdir "$out"
elf=${AGENT_OS_PROBE_KERNEL:-}
if [[ -z $elf ]]; then elf=$(python3 tests/guest-probes/build.py --debug --features ""); fi
objcopy --strip-debug "$elf" "$out/kernel.elf"
printf 'T0391 ESP file\n' >"$out/asset.txt"
for scenario in smp boot-files physical-block arp tcp-client; do
  config="$out/$scenario.cfg"
  printf 'SCENARIO=%s\n' "$scenario" >"$config"
  files=()
  case $scenario in
    physical-block) echo PHYSICAL_SCRATCH=0 >>"$config" ;;
    boot-files) files=(--file "asset.txt=$out/asset.txt") ;;
  esac
  tools/build-uefi-image.py "$out/$scenario.img" --kernel "$out/kernel.elf" --config "$config" "${files[@]}"
done
