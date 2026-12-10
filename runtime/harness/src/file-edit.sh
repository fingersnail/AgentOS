data=$(/bin/busybox cat "$1" && printf .) || exit $?
data=${data%.}
case "$data" in *"$2"*) ;; *) echo 'fragment not found' >&2; exit 1;; esac
prefix=${data%%"$2"*}
match=${data#"$prefix"}
case "${match#?}" in *"$2"*) echo 'fragment occurs more than once' >&2; exit 1;; esac
printf '%s%s%s' "$prefix" "$3" "${match#"$2"}" > "$1"
