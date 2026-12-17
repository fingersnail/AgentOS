"""Generated multi-source inputs. Decode the guest's own Parquet in PyArrow."""
import io
from differential import *

def compare(image):
    import pyarrow as pa
    import pyarrow.parquet as pq
    randomizer=random.Random(441)
    with probe_lease():
        for n in (2,17,111):
            source=pa.table({"id": list(range(n)), "code":[randomizer.choice(['a','b',None]) for _ in range(n)],
                             "visible":[i%3!=0 for i in range(n)]})
            blob=io.BytesIO()
            pq.write_table(source,blob,compression='snappy',use_dictionary=True)
            code="""import pandas as pd, pyarrow as pa, pyarrow.parquet as pq
df = pd.read_parquet('in.parquet')
filtered = df[df['visible']]
schema = pa.schema([pa.field('id', pa.int64(), nullable=False),pa.field('code',pa.string()),pa.field('visible',pa.bool_())])
pq.write_table(pa.Table.from_pandas(filtered,schema=schema),'out.parquet')
"""
            req=dict(v=1,argv=['python3','-c',code],cwd='/work',files={'/work/in.parquet':dict(mode=0o444,data_b64=encode(blob.getvalue()))})
            res=json.loads(boot(image,json.dumps(req).encode(),15))
            assert res['status']==0 and not res['stderr_b64'],base64.b64decode(res['stderr_b64'])
            desc=res['writes']['/work/out.parquet']
            assert desc['mode']==0o644
            dest=pq.ParquetFile(io.BytesIO(base64.b64decode(desc["data_b64"],validate=True))).read()
            expected=source.filter(source['visible'])
            assert dest.to_pydict()==expected.to_pydict() and not dest.schema.field(0).nullable
            assert dest.schema.names==expected.schema.names and dest.schema.types==expected.schema.types
        for size in (0, 4, 11, 12):
            source = pa.table({
                "small": pa.array(range(size), pa.int32()),
                "value": pa.array([None] * size, pa.int64()),
                "ratio": pa.array([i / 2 for i in range(size)], pa.float64()),
                "valid": pa.array([i % 3 != 0 for i in range(size)], pa.bool_()),
                "word": pa.array(["orange"] * size, pa.string()),
            })
            buf = io.BytesIO()
            pq.write_table(source, buf, row_group_size=3)
            exercise(image, ["-c", """import pyarrow.parquet as pq
f=pq.ParquetFile('in.parquet')
t=f.read()
print(f.schema.names, f.schema_arrow.names, t.column_names)
print(t.num_rows,t.num_columns)
print(t.schema)
print(t)
print(t.to_pydict())
"""], {"in.parquet": (0o444, buf.getvalue())})
        exercise(image, ["-c", """import pyarrow as pa
import pandas as pd
df=pd.read_csv('in.csv')
schema=pa.schema([pa.field('title',pa.string()),pa.field('n',pa.int64(),nullable=False)])
t=pa.Table.from_pandas(df,schema=schema,preserve_index=False)
print(t.to_pydict())
print(t)
"""], {"in.csv": (0o444,b"n,unused,title\n1,hi,apple\n5,lo,pear\n")})
        for day in ('01','29'):
            exercise(image,['-c',"""import pandas as pd
a=pd.read_csv('a.csv')
b=pd.read_csv('b.csv')
a['d']=pd.to_datetime(a['d'], format='%Y-%m-%d')
b['d']=pd.to_datetime(b['d'].astype(str).str.replace('/','-'), format='%m-%d-%Y %H:%M:%S').dt.normalize()
df=a.merge(b, on=['d'], how='inner')
df['change']=df['a']-df['b']
print(df.change.mean())
"""],{'a.csv':(0o444,b'd,a\n2024-02-01,20\n2024-02-29,30\n'),'b.csv':(0o444,f'd,b\n02/{day}/2024 02:03:04,17\n'.encode())})
    print("10 table differentials passed")

if __name__=='__main__':
    compare(Path(sys.argv[1]))
