import csv
import json
from pathlib import Path
from statistics import mean, median
import sys

with Path(sys.argv[1]).open(newline="") as source:
    values = [int(row["value"]) for row in csv.DictReader(source)]
print(json.dumps({"mean": mean(values), "median": median(values)}, sort_keys=True))
