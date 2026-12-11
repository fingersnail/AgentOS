set -e
bb() { /bin/busybox "$@"; }
printf 'aa\nbb\naa\n' | bb grep a | bb sort | bb uniq -c
cd "${CASE_DIR:-/data}"
export MESSAGE=agent
bb cat input.csv > existing
bb grep A existing | bb cut -d, -f2 | bb sort | bb uniq > created
value=$(bb cat created | bb tr '\n' ' ')
printf '%s=%s\n' "$MESSAGE" "$value"
bb awk -F, 'NR>1 {sum+=$2} END {print sum}' input.csv
bb sed -n '2p' input.csv
bb head -n 2 input.csv | bb tail -n 1 | bb wc -l
printf 'x y\n' | bb xargs /bin/busybox echo
bb find created existing -type f | bb sort
bb ls -1 created existing
for n in 2 3; do
    if bb test "$n" -gt 2; then bb expr "$n" + 5; fi
done
(exit 7) <input.csv &
if wait "$!"; then exit 99; else printf 'job=%s\n' "$?"; fi
bb printf 'done\n'
