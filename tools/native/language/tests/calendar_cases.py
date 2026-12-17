"""Calendar boundary and data comparison differentials independent of wall time."""
from pathlib import Path
import sys

from differential import exercise
from isolation import probe_lease


def main(image):
    with probe_lease():
        for epoch in (-1, 0, 951782400, 4107542400):
            exercise(image, ["-c", """import sys
from datetime import datetime,timezone,timedelta,date
d=datetime.fromtimestamp(int(sys.argv[1]),tz=timezone.utc)
print(d,d.date(),d.timestamp(),d.weekday(),d.tzinfo is timezone.utc)
print(d.strftime('%Y-%m-%dT%H:%M:%S%z %Z'))
print(datetime.fromisoformat(d.isoformat())==d, d.replace(tzinfo=None)==d)
print(isinstance(d,date),isinstance(d,datetime))
print((d+timedelta(seconds=1)).isoformat())
print(d.date()-timedelta(hours=1),d.date()-timedelta(hours=-1))
""", str(epoch)])
        exercise(image, ["-c", """import datetime
d=datetime.datetime.fromisoformat('2024-03-01T00:00:00Z')
print(d==datetime.datetime(2024,3,1,tzinfo=datetime.UTC))
print([d,d.date(),d.replace(tzinfo=None)])
"""])
        exercise(image, ["-c", """import json
m=json.loads('{"name":"x","list":[true,{"v":3}]}')
n={'list':[1,{'v':3}],'name':'x'}
print(m==n,m is n)
n['list'][1]['v']+=1
print(m==n,m!=n)
print({i:len(str(i)) for i in range(10)}=={j:1 for j in range(9,-1,-1)})
"""])
        exercise(image, ["-c", "from datetime import date;date.fromisoformat('2100-02-29')"],
                 failure=b"ValueError")
        exercise(image, ["-c", "from datetime import datetime,timezone;print(datetime(2000,1,1)-datetime(2000,1,1,tzinfo=timezone.utc))"],
                 failure=b"TypeError")
    print("8 calendar and mapping comparisons passed")


if __name__ == "__main__":
    main(Path(sys.argv[1]))
