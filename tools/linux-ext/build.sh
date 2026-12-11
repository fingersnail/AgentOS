#!/bin/sh
set -eu
src=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
cache=${1:-"$HOME/.cache/agent-os-linux-ext"}
mkdir -p "$cache"
exec 9>"$cache/build.lock"
flock 9
if [ ! -x "$cache/usr/bin/clang-18" ] || [ ! -f "$cache/usr/include/bpf/bpf_helpers.h" ] || [ ! -f "$cache/boot/vmlinuz-$(uname -r)" ]; then
    python3 "$src/fetch-toolchain.py" --cache "$cache"
fi
stage=$(mktemp -d "$cache/build.XXXXXXXX")
trap 'rm -rf -- "$stage"' EXIT
bpftool btf dump file /sys/kernel/btf/vmlinux format c > "$stage/vmlinux.h"
"$cache/usr/bin/clang-18" -target bpf -D__TARGET_ARCH_x86 -mcpu=v3 -O2 -g -Wall -Werror \
    -isystem "$stage" -I "$cache/usr/include" -c "$src/wait.bpf.c" -o "$stage/wait.bpf.o"
cc -O2 -Wall -Werror "$src/step-clock.c" -o "$stage/step-clock"
"$cache/usr/bin/clang-18" -target bpf -D__TARGET_ARCH_x86 -mcpu=v3 -O2 -g -Wall -Werror \
    -isystem "$stage" -I "$cache/usr/include" -c "$src/cohort-trace.bpf.c" -o "$stage/cohort-trace.o"
mv "$stage/vmlinux.h" "$stage/wait.bpf.o" "$stage/cohort-trace.o" "$stage/step-clock" "$cache/"
