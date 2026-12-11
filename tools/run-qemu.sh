#!/usr/bin/env bash
# Build and run one Multiboot kernel scenario. Only COM1 goes to stdout.
set -euo pipefail
usage() {
  echo "usage: tools/run-qemu.sh [--scenario NAME] [--host-port PORT | --no-forward] [--net-backend user|vde|gvisor] [--net-event-idx on|off] [--net-ioeventfd on|off] [--accel auto|kvm|tcg] [--timeout SECONDS | --no-timeout] [--smp CPUS] [--vcpu-affinity off|auto|ordered] [--vcpu-map HOST_CPU,...] [--prealloc off|on] [--placement-log JSON] [--memory-mib N] [--disk RAW_IMAGE] [--scratch-disk RAW_IMAGE] [--scratch-read-bps N] [--scratch-error-sector N] [--tool-volume READ_ONLY_IMAGE] [--block-cache writeback|none|writethrough|directsync] [--block-aio auto|threads|native|io_uring] [--block-iothread on|off] [--block-event-idx on|off] [--trace-block LOG] [--kernel ELF64] [--config FILE] [--file NAME=PATH]..." >&2
}
if [[ $# == 1 && ( $1 == --help || $1 == -h ) ]]; then usage; exit 0; fi
invocation=$PWD
arguments=("$@")
cd "$(dirname "$0")/.."
source scripts/env.sh

die() { echo "run-qemu: $*" >&2; exit 1; }
scenario=boot
smp=1
memory_mib=128
affinity=off
vcpu_map=()
prealloc=off
placement_log=
port=18080
net_backend=user
net_event_idx=on
net_ioeventfd=on
accel=auto
seconds=15
disk=
scratch_disk=
scratch_bps=
scratch_error=
tool_volume=${AGENT_OS_TOOL_VOLUME:-}
# A suite can reuse one frozen build across boots. --kernel takes precedence.
elf=${AGENT_OS_KERNEL:-}
fw_config=()
config=
fw_files=()
net_trace=()
block_trace=()
block_cache=writeback
block_aio=auto
block_iothread=on
block_event_idx=on
declare -A file_names=()
file_bytes=0
add_boot_file() {
  local LC_ALL=C name path size
  [[ $1 == *=* ]] || die "--file requires NAME=PATH"
  name=${1%%=*}
  path=${1#*=}
  # The directory entry holds 56 bytes including NUL; the prefix uses 18.
  [[ $name =~ ^[A-Za-z0-9_.-]{1,37}$ ]] || die "invalid --file name (use 1..37 ASCII letters, digits, -, _, or .)"
  [[ ! -v "file_names[$name]" ]] || die "duplicate --file name: $name"
  [[ $path = /* ]] || path=$invocation/$path
  [[ -f $path && -r $path ]] || die "--file $name requires a readable regular file"
  size=$(stat -Lc %s -- "$path")
  (( size <= 32 * 1024 * 1024 - file_bytes )) || die "--file inputs exceed 32 MiB combined"
  file_bytes=$((file_bytes + size))
  file_names[$name]=1
  fw_files+=(-fw_cfg "name=opt/agent-os/file/$name,file=${path//,/,,}")
}
while (($#)); do
  case $1 in
    --help|-h) usage; exit 0 ;;
    --trace-rx)
      (( $# >= 3 )) || die "--trace-rx requires a QEMU event log and a loopback collector port"
      [[ $3 =~ ^[1-9][0-9]{0,4}$ ]] && (( $3 <= 65535 )) || die "invalid trace port"
      net_trace=(-msg timestamp=on -D "$2" -trace enable=virtqueue_fill -trace enable=virtqueue_flush
        -trace enable=virtio_notify -chardev "udp,id=rx_capture,host=127.0.0.1,port=$3"
        -object "filter-mirror,id=rx_mirror,netdev=net0,queue=tx,outdev=rx_capture")
      shift 3; continue ;;
    --no-forward) port=; shift; continue ;;
    --no-timeout) seconds=0; shift ;;
    --scenario|--smp|--memory-mib|--vcpu-affinity|--vcpu-map|--prealloc|--placement-log|--host-port|--net-backend|--net-event-idx|--net-ioeventfd|--accel|--timeout|--disk|--scratch-disk|--scratch-read-bps|--scratch-error-sector|--tool-volume|--block-cache|--block-aio|--block-iothread|--block-event-idx|--trace-block|--kernel|--config|--file)
      (($# >= 2)) || die "$1 requires a value"
      case $1 in
        --scenario) scenario=$2 ;;
        --smp) smp=$2; [[ $smp =~ ^[1-9][0-9]?$ ]] && ((smp <= 32)) || die "CPU count must be 1..32" ;;
        --vcpu-affinity) affinity=$2 ;;
        --vcpu-map) vcpu_map=(--vcpu-map "$2") ;;
        --prealloc) prealloc=$2 ;;
        --placement-log) placement_log=$2; [[ $placement_log == /* ]] || placement_log=$invocation/$placement_log ;;
        --memory-mib) memory_mib=$2; [[ $memory_mib =~ ^[1-9][0-9]{0,4}$ ]] && ((memory_mib >= 32 && memory_mib <= 32768)) || die "memory size must be 32..32768 MiB" ;;
        --host-port) port=$2; [[ $port =~ ^[1-9][0-9]{0,4}$ ]] && ((port <= 65535)) || die "invalid TCP port" ;;
        --accel) accel=$2 ;;
        --net-backend) net_backend=$2 ;;
        --net-event-idx) net_event_idx=$2 ;;
        --net-ioeventfd) net_ioeventfd=$2 ;;
        --timeout) [[ $2 =~ ^[1-9][0-9]*$ ]] || die "timeout must be positive seconds"; seconds=$2 ;;
        --disk) disk=$2 ;;
        --scratch-disk) scratch_disk=$2 ;;
        --scratch-read-bps) [[ $2 =~ ^[1-9][0-9]*$ ]] || die "invalid scratch read limit"; scratch_bps=$2 ;;
        --scratch-error-sector) [[ $2 =~ ^[0-9]+$ ]] || die "invalid scratch error sector"; scratch_error=$2 ;;
        --tool-volume) tool_volume=$2 ;;
        --block-cache) block_cache=$2 ;;
        --block-aio) block_aio=$2 ;;
        --block-iothread) block_iothread=$2 ;;
        --block-event-idx) block_event_idx=$2 ;;
        --trace-block)
          block_trace=(-msg timestamp=on -D "$2")
          for event in serial_write virtqueue_pop virtio_blk_handle_read virtio_blk_handle_write virtio_blk_req_complete virtio_notify virtio_notify_irqfd virtio_notify_irqfd_deferred_fn file_paio_submit thread_pool_submit thread_pool_complete; do
            block_trace+=(-trace "enable=$event")
          done ;;
        --kernel) elf=$2 ;;
        --file) add_boot_file "$2" ;;
        --config)
          config=$2
          [[ $config = /* ]] || config=$invocation/$config
          [[ -f $config && -r $config ]] || die "configuration must be a readable file"
          (( $(stat -Lc %s -- "$config") <= 65536 )) || die "configuration exceeds 64 KiB"
          fw_config=(-fw_cfg "name=opt/agent-os/config,file=${config//,/,,}") ;;
      esac
      shift 2 ;;
    *) usage; die "unknown argument $1" ;;
  esac
done
[[ $scenario =~ ^[A-Za-z0-9_-]+$ ]] || die "invalid scenario name"
[[ $net_event_idx == on || $net_event_idx == off ]] || die "invalid --net-event-idx"
[[ $net_ioeventfd == on || $net_ioeventfd == off ]] || die "invalid --net-ioeventfd"
[[ $affinity == auto || $affinity == ordered || $affinity == off ]] || die "invalid --vcpu-affinity"
[[ $prealloc == on || $prealloc == off ]] || die "invalid --prealloc"
if [[ $accel = auto ]]; then
  if [[ -r /dev/kvm && -w /dev/kvm ]]; then accel=kvm; else accel=tcg; fi
fi
case $accel in
  kvm) cpu=host ;;
  tcg) cpu=max ;;
  *) die "invalid accelerator" ;;
esac

if [[ -z $elf ]]; then
  cargo build -q -j "${CARGO_BUILD_JOBS:-6}" --release --target x86_64-unknown-none -p agent-kernel --bin agent-kernel >&2
  elf=${CARGO_TARGET_DIR:-target}/x86_64-unknown-none/release/agent-kernel
  [[ $elf == /* ]] || elf=$PWD/$elf
elif [[ $elf != /* ]]; then
  elf=$invocation/$elf
fi
if [[ ${AGENT_OS_REMOTE_WORKER:-} == 1 && ${AGENT_OS_VM_RESERVED:-} != 1 ]]; then
  tools_dir=$PWD/tools
  cd "$invocation"
  AGENT_OS_KERNEL="$elf" exec "$tools_dir/remote-vm-run.sh" "$tools_dir/run-qemu.sh" "${arguments[@]}"
fi
tmp=$(mktemp -d)
net_pid=
cleanup() {
  if [[ -n $net_pid ]]; then
    kill "$net_pid" 2>/dev/null || :
    wait "$net_pid" 2>/dev/null || :
  fi
  rm -rf -- "$tmp"
}
trap cleanup EXIT
# A benchmark harness may supply its own --config. Allow explicit diagnostic
# boot settings to be appended without changing the harness or its workload.
block_capture=()
trace_command=()
if [[ -n ${AGENT_OS_BLOCK_CAPTURE:-} ]]; then
  mkdir -p -- "$AGENT_OS_BLOCK_CAPTURE"
  capture=$(mktemp -d -- "$AGENT_OS_BLOCK_CAPTURE/$scenario-XXXXXX")
  capture=$(realpath -- "$capture")
  export AGENT_OS_BLOCK_TIMELINE=1
  block_capture=(-chardev "file,id=blklog,path=${capture//,/,,}/guest.bin" -device isa-debugcon,iobase=0xe9,chardev=blklog)
  block_capture+=(-msg timestamp=on -D "$capture/qemu.log")
  for event in virtio_blk_handle_read virtio_blk_handle_write virtio_blk_req_complete file_paio_submit luring_co_submit luring_process_completion; do
    block_capture+=(-trace "enable=$event")
  done
  trace_command=(strace -D -f -qq --seccomp-bpf -ttt -T -y -o "$capture/host.log" -e signal=none -e trace=pread64,preadv,preadv2,pwrite64,pwritev,pwritev2)
  if [[ $scenario == bench-q1-trace ]]; then
    export AGENT_OS_TRACE_TURN_DETAIL=1 AGENT_OS_TURN_PROFILE_COSTS=1
    # The trace scorer joins registration, wake and completion markers in serial order.
    exec > >(tee >(LC_ALL=C rg -a --crlf '^(agent\.(turn |volume |clock |finished \{)|q1 trace \{)' >"$capture/turns.log"))
  fi
fi
if [[ -n ${AGENT_OS_WAKE_CAPTURE:-} ]]; then
  mkdir -p -- "$AGENT_OS_WAKE_CAPTURE"
  wake_dir=$(mktemp -d -- "$AGENT_OS_WAKE_CAPTURE/$scenario-XXXXXX")
  wake_dir=$(realpath -- "$wake_dir")
  export AGENT_OS_BASE_WAKE_TRACE=1
  if [[ ${AGENT_OS_BASE_WAKE_STEAL:-0} == 1 ]]; then
    block_capture+=(-chardev "file,id=steallog,path=${wake_dir//,/,,}/steal.bin" -device isa-debugcon,iobase=0xec,chardev=steallog)
  fi
  if [[ ${AGENT_OS_BASE_QUEUE_TRACE:-0} == 1 ]]; then
    block_capture+=(-chardev "file,id=queuelog,path=${wake_dir//,/,,}/queue.bin" -device isa-debugcon,iobase=0xeb,chardev=queuelog)
  fi
  block_capture+=(-chardev "file,id=wakelog,path=${wake_dir//,/,,}/guest.bin" -device isa-debugcon,iobase=0xea,chardev=wakelog)
fi
for key in BASE_STACK_TRACE NET_WAITER_TRACE BASE_HEAP_TRACE BASE_MEM_TRACE BASE_WAKE_TRACE BASE_WAKE_STEAL BASE_QUEUE_TRACE BASE_IDLE_POLL BASE_IPI_ELIDE BASE_PV_IPI BASE_LOCK_YIELD BLOCK_HANDOFF BLOCK_TIMELINE TRACE_TURN_DETAIL TURN_PROFILE_COSTS TRACE_MEMORY_SAMPLE TRACE_EVENT_MEASURE; do
  variable=AGENT_OS_$key
  if [[ -v $variable ]]; then
    value=${!variable}
    [[ $value == 0 || $value == 1 ]] || die "$variable must be 0 or 1"
    if [[ ! -e $tmp/wake.conf ]]; then
      if [[ -n $config ]]; then cat -- "$config" >"$tmp/wake.conf"; fi
      echo >>"$tmp/wake.conf"
    fi
    echo "$key=$value" >>"$tmp/wake.conf"
    fw_config=(-fw_cfg "name=opt/agent-os/config,file=${tmp//,/,,}/wake.conf")
  fi
done
if [[ -f $tmp/wake.conf ]]; then
  (( $(stat -Lc %s -- "$tmp/wake.conf") <= 65536 )) || die "configuration exceeds 64 KiB"
fi
# QEMU's Multiboot v1 loader expects an ELF32 container. Addresses and entry
# are below 4 GiB. Conversion preserves the 64-bit kernel instructions.
objcopy --strip-all -O elf32-i386 "$elf" "$tmp/multiboot.elf"
prepare_disk() {
  local -n target_disk=$1
  if [[ -z $target_disk ]]; then
    target_disk=$tmp/$1.img
    dd if=/dev/zero of="$target_disk" bs=1M count=16 status=none
  else
    [[ $target_disk = /* ]] || target_disk=$invocation/$target_disk
    [[ -f $target_disk ]] || die "disk image missing: $target_disk"
  fi
}
prepare_disk disk
prepare_disk scratch_disk
tool_drive=()
if [[ -n $tool_volume ]]; then
  [[ $tool_volume = /* ]] || tool_volume=$invocation/$tool_volume
  [[ -f $tool_volume && -r $tool_volume ]] || die "cannot read tool volume: $tool_volume"
  [[ ! $tool_volume -ef $disk && ! $tool_volume -ef $scratch_disk ]] || die "tool volume overlaps a writable disk"
  tool_drive=(-drive "file=${tool_volume//,/,,},format=raw,if=none,id=tools,readonly=on"
             -device "virtio-blk-pci,drive=tools,addr=0x07")
fi
case $block_cache in writeback|none|writethrough|directsync) ;; *) die "invalid --block-cache" ;; esac
if [[ $block_aio == auto ]]; then
  block_aio=threads
  if command -v qemu-io >/dev/null && qemu-io -r -f raw -i io_uring -c length "$scratch_disk" >/dev/null 2>&1; then
    block_aio=io_uring
  fi
fi
case $block_aio in threads|native|io_uring) ;; *) die "invalid --block-aio" ;; esac
[[ $block_aio != native || $block_cache == none || $block_cache == directsync ]] || die "native AIO requires direct I/O"
[[ $block_event_idx == off || $block_event_idx == on ]] || die "invalid --block-event-idx"
(( ${#net_trace[@]} == 0 || ${#block_trace[@]} == 0 )) || die "select one QEMU trace log"
block_backend="cache=$block_cache,aio=$block_aio"
block_device="event_idx=$block_event_idx"
io_thread=()
case $block_iothread in
  on) io_thread=(-object iothread,id=block-io); block_device+=,iothread=block-io ;;
  off) ;;
  *) die "invalid --block-iothread" ;;
esac
[[ ! $disk -ef $scratch_disk ]] || die "--disk and --scratch-disk must use different files"
# Attach the selected raw medium directly. The guest owns the per-boot swap
# allocation map, so old sectors cannot become allocations in this boot.
# QEMU doubles commas inside a key/value option value.
disk=${disk//,/,,}
scratch_disk=${scratch_disk//,/,,}
scratch_backend=$block_backend
if [[ -n $scratch_bps ]]; then scratch_backend+=",throttling.bps-read=$scratch_bps"; fi
if [[ -n $scratch_error ]]; then
  cat >"$tmp/scratch-error.conf" <<EOF
[inject-error]
event = "read_aio"
errno = "5"
sector = "$scratch_error"
once = "on"
EOF
  scratch_disk="blkdebug:$tmp/scratch-error.conf:$scratch_disk"
  scratch_backend+=,rerror=report
fi
if [[ -n ${AGENT_OS_NET_PCAP:-} ]]; then
  pcap=$AGENT_OS_NET_PCAP
  [[ $pcap = /* ]] || pcap=$invocation/$pcap
  net_trace+=(-object "filter-dump,id=ethernet_capture,netdev=net0,file=${pcap//,/,,}")
fi
case $net_backend in
  user)
    net=user,id=net0
    if [[ -n $port ]]; then net+=,hostfwd=tcp:127.0.0.1:${port}-:8080; fi ;;
  gvisor)
    gateway=${AGENT_OS_QEMU_GATEWAY:-$PWD/target/qemu-gateway}
    if [[ -z ${AGENT_OS_QEMU_GATEWAY:-} && ! -x $gateway ]]; then
      gateway=$(command -v agent-os-qemu-gateway || :)
    fi
    [[ -x $gateway ]] || die "build the gVisor backend with (cd tools/qemu-gateway && go build -mod=readonly -o ../../target/qemu-gateway .)"
    # One guest Ethernet queue and one host socket path share two Go workers.
    GOMAXPROCS=${GOMAXPROCS:-2} "$gateway" -socket "$tmp/net" -forward "${port:-0}" </dev/null >&2 &
    net_pid=$!
    sock=${tmp//,/,,}/net
    net=stream,id=net0,server=off,addr.type=unix,addr.path=$sock ;;
  vde)
    # The VDE ptp peer binds path+"+". Both sockets live in this boot's directory.
    command -v vde_plug >/dev/null || die "--net-backend vde needs vde_plug and libvdeplug-slirp"
    slirp=slirp://
    if [[ -n $port ]]; then slirp+=/tcpfwd=127.0.0.1:$port:10.0.2.15:8080; fi
    vde_plug "ptp://$tmp/net" "$slirp" </dev/null >&2 &
    net_pid=$!
    sock=${tmp//,/,,}/net
    net=dgram,id=net0,local.type=unix,local.path=$sock+,remote.type=unix,remote.path=$sock ;;
  *) die "invalid --net-backend" ;;
esac
if [[ -n $net_pid ]]; then
  for ((i=0; i<200; i++)); do
    [[ -S $tmp/net ]] && break
    kill -0 "$net_pid" 2>/dev/null || die "$net_backend network setup failed"
    sleep 0.01
  done
  [[ -S $tmp/net ]] || die "$net_backend socket did not appear"
fi
status=0
launcher=(python3 tools/qemu-placement.py --socket "$tmp/qmp" --count "$smp" --accel "$accel" --affinity "$affinity" --prealloc "$prealloc" --scenario "$scenario" "${vcpu_map[@]}")
if [[ -n $placement_log ]]; then launcher+=(--log "$placement_log"); fi
launcher+=(--)
if [[ ${AGENT_OS_REMOTE_WORKER:-} == 1 ]]; then
  launcher=(taskset -c "${AGENT_OS_QEMU_CHECK_CPUS:?}" "${launcher[@]}")
fi
machine=pc,accel=$accel
ram=()
if [[ $prealloc == on ]]; then
  ram=(-object "memory-backend-ram,id=guest-ram,size=${memory_mib}M,prealloc=on")
  machine+=,memory-backend=guest-ram
fi
timeout --foreground --kill-after=2 "$seconds" "${launcher[@]}" "${trace_command[@]}" qemu-system-x86_64 \
  -machine "$machine" "${ram[@]}" -cpu "$cpu" -smp "cpus=$smp,sockets=1,cores=$smp,threads=1" -m "${memory_mib}M" \
  -kernel "$tmp/multiboot.elf" -append "scenario=$scenario qemu-test" -rtc base=utc "${fw_config[@]}" "${fw_files[@]}" \
  -display none -monitor none -serial stdio -no-reboot \
  -device isa-debug-exit,iobase=0xf4,iosize=4 \
  "${io_thread[@]}" "${block_trace[@]}" "${block_capture[@]}" \
  -drive "file=$disk,format=raw,if=none,id=d0,$block_backend" -device "virtio-blk-pci,drive=d0,addr=0x05,$block_device" \
  -drive "file=$scratch_disk,format=raw,if=none,id=d1,$scratch_backend" -device "virtio-blk-pci,drive=d1,addr=0x06,$block_device" \
  "${tool_drive[@]}" \
  -netdev "$net" -device "virtio-net-pci,netdev=net0,event_idx=$net_event_idx,ioeventfd=$net_ioeventfd" "${net_trace[@]}" || status=$?
case $status in
  33) exit 0 ;; # isa-debug-exit (0x10 << 1) | 1
  124|137) echo "run-qemu: scenario $scenario timed out" >&2; exit 124 ;;
  129|130|143) echo "run-qemu: scenario $scenario interrupted (status $status)" >&2; exit "$status" ;;
  *) die "scenario $scenario failed (QEMU status $status)" ;;
esac
