#!/bin/sh
# A CLI's stdio server sees one tool workspace and the system runtime.
set -eu
root=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
work=$(CDPATH= cd -- "$1" && pwd -P)
shift
if [ "$#" -eq 1 ]; then
    stats=$1
    set -- --bind "$stats" /stats.jsonl
    if [ "$stats" = /measure/deployment/interpreter.jsonl ] && [ -d /measure/recorded-sessions ]; then
        set -- "$@" --bind /measure/recorded-sessions /measure/recorded-sessions
    fi
else
    set --
fi
exec bwrap --die-with-parent --unshare-all --new-session --clearenv \
    --ro-bind /usr /usr --symlink usr/bin /bin --symlink usr/lib /lib --symlink usr/lib64 /lib64 \
    --proc /proc --dev /dev --tmpfs /tmp --ro-bind "$root" /ext \
    --bind "$work" /work --chdir /work --setenv HOME /tmp --setenv LANG C.UTF-8 \
    --setenv PATH /usr/bin:/bin "$@" /bin/sh -c \
    'if [ -f /stats.jsonl ]; then set -- --stats /stats.jsonl; fi; exec python3 -B /ext/mcp.py "$@"'
