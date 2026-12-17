"""Check additional pure Python behaviors across the two interpreters."""
from pathlib import Path
import sys

from differential import exercise
from isolation import probe_lease


def main(image):
    cases = [
        """import csv
with open('data.csv','w',newline='') as f:
    w=csv.writer(f, delimiter=';')
    w.writerow(['a;b','"new"','line\\n2',42,None])
""",
        """from fractions import Fraction
from functools import reduce
import itertools, math
seq = itertools.chain([Fraction(1, 7)], [Fraction(2, 3), Fraction(4, 9)])
print(reduce(lambda x,y: x+y,seq),math.gcd(198,-66))
""",
        """v=(x*x for x in [3,2,5])
print(next(v),next(v),list(v),next(v,'end'))
""",
        """from datetime import datetime,timedelta
for d in [datetime(2000,3,1),datetime(2100,3,1),datetime(1999,1,1)]:
    y=d-timedelta(minutes=20)
    print(y.year,y.month,y.day,y.weekday(),y.replace(minute=0).strftime('%Y-%m-%d %H:%M:%S'))
""",
        """rows=[('aba',3),('d',5),('a',3),('z',4)]
rows.sort(key=lambda v: (-v[1],v[0]))
print(rows)
""",
        """import sys
sys.path.insert(0,'local')
print(sys.path[0])
""",
        """for base in [1.07,1.11,0.9825,2.25,1.002]:
    print([(base**k) for k in [-3,2,3,4,7,10]])
""",
    ]
    with probe_lease():
        for code in cases:
            exercise(image, ['-c', code])
        exercise(image, ['-c', 'from fractions import Fraction;Fraction(1,0)'],
                 failure=b'ZeroDivisionError')
        exercise(image, ['-c', 'from datetime import datetime;datetime(2024,2,29).replace(year=2100)'],
                 failure=b'ValueError')
    print(len(cases)+2, 'additional Python differentials passed')


if __name__ == '__main__':
    main(Path(sys.argv[1]))
