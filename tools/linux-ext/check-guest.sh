#!/bin/sh
# Guest paths are supplied by guest.py. Commands below only touch this guest.
set -eu
ext=/m7/tools/linux-ext
case ${1:-all} in
    micro|matrix|prewarm|cohort|all) mode=${1:-all};;
    *) exit 2;;
esac
if [ "$#" -gt 0 ]; then shift; fi
attach=yes
case " $* " in *" --timed-cell "*) case " $* " in *" --scheduler off "*) attach=no;; esac;; esac
if [ "$attach" = yes ]; then
    python3 "$ext/scheduler.py" start --object /m7/wait.bpf.o --log /out/verifier.log
fi
trap 'if [ "$attach" = yes ]; then python3 "$ext/scheduler.py" stop; fi' EXIT
if [ "$mode" = micro ] || [ "$mode" = all ]; then
    python3 "$ext/micro-pairs.py" --out /out "$@"
fi
if [ "$mode" != micro ]; then
    # The nested CLI user namespace owns a native tmpfs. Collect its results in the
    # 9p export after it exits; host and guest UIDs need not have the same mapping.
    touch /out/host-events.jsonl
    chmod 600 /out/host-events.jsonl
    run_user() {
        python3 -c '
import os, sys
os.setgroups([])
os.setgid(int(os.environ["M7_FIXTURE_GID"]))
os.setuid(int(os.environ["M7_FIXTURE_UID"]))
os.execv(sys.executable, [sys.executable, *sys.argv[1:]])
' "$@"
    }
    export M7_GUEST_PROGRESS=/out/host-events.jsonl
    if [ "$mode" = cohort ]; then
        case " $* " in *" --timed-cell "*) ;; *) [ -d /sys/kernel/tracing/events/sched ] || mount -t tracefs tracefs /sys/kernel/tracing;; esac
        python3 -B "$ext/cohort.py" --guest --out /out "$@"
    elif [ "$mode" = prewarm ]; then
        for series in lazy warm; do
            export M7_GUEST_SERIES="$series/"
            rc=0
            run_user "$ext/bench.py" --interpreter-start "$series" --scheduler both --repeat 4 --clock /m7/step-clock \
                --out "/tmp/$series" --task group-sums range-counts word-counts pipeline "$@" || rc=$?
            cp -R "/tmp/$series" "/out/$series"
            [ "$rc" = 0 ] || exit "$rc"
        done
    else
        run_user "$ext/bench.py" --scheduler both --repeat 4 --clock /m7/step-clock --out /tmp/matrix --task group-sums range-counts word-counts
        python3 "$ext/summary.py" /tmp/matrix
        cp -R /tmp/matrix /out/matrix
    fi
fi
if [ "$attach" = yes ]; then
python3 "$ext/scheduler.py" status > /out/before-unload.json
python3 -c 'import json,os,sys; s=json.load(open("/out/before-unload.json")); assert os.sched_getscheduler(1)==0 and s["observing"] and (sys.argv[1]=="cohort" or s["counters"]["decisions"]>0)' "$mode"
python3 "$ext/scheduler.py" stop
fi
trap - EXIT
test "$(cat /sys/kernel/sched_ext/state)" = disabled
