set -e
cat /data/input.csv
wc -l < /data/input.csv
awk -F, 'NR > 1 { sum[$1] += $2; count[$1]++ } END { print "A", sum["A"]/count["A"]; print "B", sum["B"]/count["B"] }' /data/input.csv
