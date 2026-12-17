"""Exercise native library bindings without an external model or OS tools."""
from pathlib import Path
import base64
import json
import sqlite3
import sys
from differential import exercise
from isolation import probe_lease
from probe import boot


def sqlite(image):
    original=sqlite3.connect(':memory:')
    original.execute('create table samples(k integer primary key,v text)')
    original.executemany('insert into samples values (?,?)',[(3,'oak'),(1,'elm')])
    original.commit()
    script="""import sqlite3
db=sqlite3.connect('sample.db')
cursor=db.cursor()
cursor.execute('insert into samples values (?,?)',(2,'cedar'))
db.commit()
cursor.execute('delete from samples where k=?',(3,))
db.rollback()
print(db.execute('select k,v from samples order by k').fetchall())
db.close()
"""
    for mode in (0o644,0o400):
        files={'/db/sample.db':dict(mode=mode,data_b64=base64.b64encode(original.serialize()).decode())}
        q=dict(v=1,argv=['python','-c',script],cwd='/db',files=files)
        reply=json.loads(boot(image,json.dumps(q).encode(),15))
        if mode==0o400:
            assert reply['status']==1 and not reply['writes']
            assert b'OperationalError' in base64.b64decode(reply['stderr_b64'])
        else:
            assert reply['status']==0,base64.b64decode(reply['stderr_b64'])
            delta=reply['writes']['/db/sample.db']
            assert delta['mode']==mode
            check=sqlite3.connect(':memory:')
            check.deserialize(base64.b64decode(delta['data_b64']))
            assert check.execute('pragma integrity_check').fetchall()==[('ok',)]
            values=check.execute('select k,v from samples order by k').fetchall()
            assert values==[(1,'elm'),(2,'cedar'),(3,'oak')]
            assert base64.b64decode(reply['stdout_b64'])==(str(values)+'\n').encode()


def main(image):
    with probe_lease():
        for payload in [b'15:otter\n78:birch\n',b'35:zero\n#1:blank\n21:oak\n']:
            exercise(image,['-c',r"""import re,sys
s=sys.stdin.read()
print(re.findall(r'^(\d+):(\w+)$',s,re.MULTILINE))
print(re.search(r'(?<=:)\w+',s).group())
print(re.compile(r'(?i)O\w+').findall(s))
"""], data=payload)
        for iterations in (1,267):
            exercise(image,['-c',"""import sys, hashlib
p=bytes.fromhex(sys.argv[1])
h=hashlib.sha256(p)
h.update(b'test')
print(h.hexdigest())
print(hashlib.pbkdf2_hmac('sha256',p,b'public',int(sys.argv[2]),dklen=46).hex())""",'c0ffee',str(iterations)])
        exercise(image,['-c',"""import sqlite3
db=sqlite3.connect(':memory:')
db.execute('create table t(a integer, b text)')
for i in range(6):
    db.execute('insert into t values (?,?)',(i,str(i)))
db.commit()
c=db.execute('select a,b from t where a>? order by a',(2,))
print(c.fetchone(),c.fetchall(),c.fetchone())
db.close()"""])
        sqlite(image)
    print('2 regex, 2 hashing and 3 SQL comparisons passed')


if __name__=='__main__':
    main(Path(sys.argv[1]))
