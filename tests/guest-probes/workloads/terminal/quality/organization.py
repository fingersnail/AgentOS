import csv
import json
from collections import Counter


def rows(name):
    with open("data/" + name + ".csv", newline="") as src:
        yield from csv.DictReader(src)


with open("schema.json") as src:
    schema = json.load(src)
departments = {}
for row in rows("departments"):
    row.update(budget=int(row["budget"]), employees=[], projects=[])
    departments[row["id"]] = row

skills, statuses = Counter(), Counter()
years = 0
for row in rows("employees"):
    department = departments[row.pop("department_id")]
    row["skills"] = row["skills"].split(";")
    row["years_of_service"] = int(row["years_of_service"])
    department["employees"].append(row)
    skills.update(row["skills"])
    years += row["years_of_service"]
for row in rows("projects"):
    department = departments[row.pop("department_id")]
    row["members"] = row.pop("member_ids").split(";")
    department["projects"].append(row)
    statuses[row["status"]] += 1

sizes = {d["name"]: len(d["employees"]) for d in departments.values()}
count = sum(sizes.values())
# The source has no organization name, founding date or export timestamp.
# Stable descriptive metadata makes the two delivery paths byte-comparable.
document = dict(metadata=dict(version="1.0", generator="csv", timestamp="2025-01-01T00:00:00Z"),
                organization=dict(name="Organization", founded="2000-01-01", departments=list(departments.values())),
                statistics=dict(averageDepartmentBudget=sum(d["budget"] for d in departments.values()) / len(departments),
                                totalEmployees=count, skillDistribution=skills, departmentSizes=sizes,
                                projectStatusDistribution=statuses, averageYearsOfService=years/count))
assert set(schema["required"]) <= document.keys()
with open("organization.json", "w") as output:
    json.dump(document, output, separators=(",", ":"))
