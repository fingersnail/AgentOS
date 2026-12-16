#!/usr/bin/env bash
# Mirror the worktree and run a command with private build and scratch directories.
set -euo pipefail
(( $# )) || { echo "usage: $0 command [argument ...]" >&2; exit 2; }
cd "$(git rev-parse --show-toplevel)"
if [[ ${AGENT_OS_REMOTE_WORKER:-} == 1 ]]; then
  if [[ $(hostname -s) == gpusrv62 && -z ${AGENT_OS_TASK_DIR:-} ]]; then
    exec python3 -B tools/worker_scratch.py exec "$@"
  fi
  exec "$@"
fi
host=${AGENT_OS_BUILD_HOST:?set AGENT_OS_BUILD_HOST to your SSH worker}
cpus=${AGENT_OS_BUILD_CPUS:-18-23}
vm_cpus=${AGENT_OS_QEMU_CHECK_CPUS:-24-31}
[[ $host =~ ^[a-zA-Z0-9][a-zA-Z0-9_.@-]*$ && $cpus =~ ^[0-9,-]+$ && $vm_cpus =~ ^[0-9,-]+$ ]]
key=$(printf '%s\0' "$(hostname)" "$PWD" | sha256sum | cut -c1-24)
exec 8>"$(git rev-parse --absolute-git-dir)/remote-exec.lock"
flock 8
if [[ $(hostname -s) == gpusrv62 ]]; then
  base=$(python3 -B tools/worker_scratch.py base)
  stage=$(mktemp -d "$base/stage.XXXXXXXX")
else
  stage=$(mktemp -d)
fi
trap 'rm -rf -- "$stage"' EXIT
git -C "$stage" init -q
revision=$(git rev-parse --verify --end-of-options "${AGENT_OS_CHECK_COMMIT:-HEAD}^{commit}")
git -C "$stage" -c protocol.file.allow=always fetch -q --depth=1 --no-tags "$PWD" "$revision"
if [[ -n ${AGENT_OS_CHECK_COMMIT:-} ]]; then
  # Landing checks use the exact tree that can be fast-forwarded into main.
  git -C "$stage" reset -q --hard FETCH_HEAD
else
  git -C "$stage" reset -q --mixed FETCH_HEAD
  git ls-files -co --exclude-standard -z --deduplicate | while IFS= read -r -d '' path; do
    if [[ -e $path || -L $path ]]; then printf '%s\0' "$path"; fi
  done | rsync -a --from0 --files-from=- --link-dest="$PWD" ./ "$stage/"
fi
if [[ -n ${AGENT_OS_CHECK_BASE:-} ]]; then
  base=$(git rev-parse --verify --end-of-options "$AGENT_OS_CHECK_BASE^{commit}")
  git -C "$stage" -c protocol.file.allow=always fetch -q --depth=1 --no-tags "$PWD" "$base:refs/agent-os/check-base"
fi
remote=(ssh -T -o BatchMode=yes "$host")
root=$("${remote[@]}" "taskset -c $cpus bash -s" -- "$key" <<'REMOTE'
set -eu
umask 077
if [[ $(hostname -s) == gpusrv62 ]]; then
  base=/data/agent-os-results/.scratch-$(id -u)
  mkdir -m 700 "$base" 2>/dev/null || [[ -d $base ]]
  [[ -O $base && ! -L $base && $(realpath "$base") == "$base" && $(stat -c %a "$base") == 700 ]]
  root=$(mktemp -d "$base/build-$1.XXXXXXXX")
  mkdir "$root/src"
  printf '%s\n' "$root"
  exit 0
fi
base=/tmp/agent-os-build-$(id -u)
for dir in "$base" "$base/$1" "$base/$1/src" "$base/$1/tmp" "$base/$1/target"; do
  mkdir -m 700 -p "$dir"
  [[ -O $dir && ! -L $dir && $(stat -c %a "$dir") == 700 ]]
done
printf '%s\n' "$base/$1"
REMOTE
)
runner="bash tools/remote-worker.sh"
if [[ $root =~ ^/data/agent-os-results/\.scratch-[0-9]+/build-$key\.[a-zA-Z0-9]{8}$ ]]; then
  # Use the launcher's cleanup policy even for a pinned older checkout.
  rsync -a tools/worker_scratch.py "$host:$root/"
  runner="python3 -B ../worker_scratch.py mirror $runner"
else
  [[ $root =~ ^/tmp/agent-os-build-[0-9]+/$key$ ]]
fi
rsync -a --delete --exclude=/target --exclude=/tests/results --rsync-path="taskset -c $cpus rsync" "$stage/" "$host:$root/src/"
printf -v args ' %q' "$root" "${AGENT_OS_TOOLCHAIN_DIR:-}" "$vm_cpus" "${CARGO_BUILD_JOBS:-6}" "$@"
# The checkout may change during SSH. Parse the exit with the worker command
# so the shell cannot resume at a stale offset in a different launcher.
{
  "${remote[@]}" "cd $root/src && exec taskset -c $cpus $runner$args"
  exit 0
}
