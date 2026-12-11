import csv


def temperatures(path):
    values = {}
    with open(path, newline="") as src:
        for row in csv.DictReader(src):
            parts = row["date"].split()[0].replace("/", "-").split("-")
            if len(parts[0]) != 4:
                parts = [parts[2], parts[0], parts[1]]
            key = tuple(map(int, parts))
            assert key not in values
            values[key] = float(row["temperature"])
    return values


high = temperatures("daily_temp_sf_high.csv")
low = temperatures("daily_temp_sf_low.csv")
common = high.keys() & low.keys()
with open("avg_temp.txt", "w") as output:
    output.write(str(sum(high[d] - low[d] for d in sorted(common)) / len(common)))
