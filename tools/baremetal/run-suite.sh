#!/usr/bin/env bash
# Run on the VM host. Caller can supply a pinned QEMU wrapper and local OVMF.
set -euo pipefail
images=$(realpath "${1:?provide the suite image directory}")
shift
runner=$(dirname "$0")/../run-baremetal-qemu.py
run() {
  local scenario=$1 device=$2
  shift 2
  "$runner" --image "$images/$scenario.img" --device "$device" --scenario "$scenario" "$@"
}
run smp smp "$@" --accel tcg
run smp smp "$@" --accel kvm
run boot-files smp "$@" --expect-file asset.txt "$images/asset.txt"
for disk in nvme ahci; do run physical-block "$disk" "$@"; done
for nic in e1000e igb; do
  run arp "$nic" "$@"
  run tcp-client "$nic" "$@"
done
