"""Task instances and the shared, execution-independent quality oracle."""
from contextlib import closing
from dataclasses import dataclass
import json
from pathlib import Path
import random
import sqlite3


@dataclass
class Task:
    name: str
    family: str
    instruction: str
    files: dict
    output: str
    expected: object
    sql_cases: tuple = ()
    endpoint: str = ""
    timeout_s: int = 180
    seed: int | None = None

    def prompt(self, base_url="", delivery="message"):
        detail = self.instruction
        if self.endpoint:
            detail += f" 本次本地服务的 JSON 输入位于 {base_url}/{self.endpoint}。"
        if delivery == "files":
            return f"{detail} 将结果保存为 {self.output}。"
        if delivery != "message":
            raise ValueError("unknown task delivery: " + delivery)
        return (f"{detail} 输入文件的名称与全文如下。\n" + json.dumps(self.files, ensure_ascii=False)
                + f"\n最终回复只给出 {self.output} 的完整内容。")

    def materialize(self, directory):
        for name, content in self.files.items():
            target = directory / name
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_text(content, encoding="utf-8")


def instances(seed):
    rng = random.Random(seed)
    a, b, c, d = rng.sample(range(3, 49), 4)
    samples = f"label,value\nA,{a}\nB,{b}\nA,{c}\nB,{d}\n"
    lines = {"notes/a.txt": " violet \nAMBER\n\nviolet\n", "notes/b.txt": "amber\nTeal\nTEAL\n"}
    sql_cases = (((1, "A", a), (2, "B", -b), (3, "A", c), (4, "B", 0)),
                 ((8, "Z", -5), (6, "Z", 9), (7, "Y", 2), (3, "Y", 2)), ())
    schema = "CREATE TABLE items(id INTEGER PRIMARY KEY, label TEXT, value INTEGER);\n"
    def query(name, family, goal, oracle, original=None):
        files = {"schema.sql": schema}
        if original:
            files["query.sql"] = original + "\n"
        return Task(name, family, goal + " 输入表由 schema.sql 定义，提交一个 SQLite 查询，行序任意。",
                    files, "query.sql", None, tuple((rows, oracle(rows)) for rows in sql_cases))
    stock = {"stock": {"west": a, "east": c, "reserve": b},
             "rates": {"small": b, "large": d}}
    tasks = [
        Task("group-sums", "statistics", "按类别合计 samples.csv 的 value，输出类别到合计数的 JSON 对象。",
             {"samples.csv": samples}, "answer.json", {"A": a+c, "B": b+d}),
        Task("range-counts", "statistics", "读取 numbers.txt，输出 JSON 对象，含 min、max、count 三个整数。",
             {"numbers.txt": f"{a}\n{b}\n{c}\n{d}\n{b}\n"}, "answer.json",
             dict(min=min(a,b,c,d), max=max(a,b,c,d), count=5)),
        query("fix-positive", "repair", "修复 query.sql，只返回值严格大于零的所有 id，共一列。",
              lambda rows: [(i,) for i, _, v in rows if v > 0], "SELECT id FROM items WHERE value >= 0;"),
        query("fix-label-total", "repair", "修复 query.sql，返回每个 label 和它的 value 合计，共两列。",
              lambda rows: [(k, sum(v for _, s, v in rows if s == k)) for k in {r[1] for r in rows}],
              "SELECT label, count(value) FROM items GROUP BY label;"),
        query("write-maxima", "program", "编写查询，返回每个 label 和该组的最大 value，共两列。",
              lambda rows: [(k, max(v for _, s, v in rows if s == k)) for k in {r[1] for r in rows}]),
        query("write-duplicates", "program", "编写查询，输出出现至少两次的 value 及其出现次数，共两列。",
              lambda rows: [(v, sum(row[2] == v for row in rows)) for v in {row[2] for row in rows}
                            if sum(row[2] == v for row in rows) >= 2]),
        Task("word-counts", "text", "合并 notes 下所有文件，按行去空白和空行，不区分大小写，输出小写词到频次的 JSON 对象。",
             lines, "answer.json", {"violet": 2, "amber": 2, "teal": 2}),
        Task("file-counts", "text", "统计 notes 各文件的非空行数，输出相对路径到行数的 JSON 对象。",
             lines, "answer.json", {"notes/a.txt": 3, "notes/b.txt": 3}),
        Task("stock-total", "external", "读取库存接口，只合计请求文件中指定仓库，输出含 total 的 JSON 对象。",
             {"order.json": '["west","east"]\n'}, "answer.json", {"total": a+c}, endpoint="stock"),
        Task("price-order", "external", "用报价接口中各型号单价计算订单总价，输出含 price 的 JSON 对象。",
             {"order.json": '{"small":2,"large":3}\n'}, "answer.json", {"price": 2*b+3*d}, endpoint="rates"),
    ]
    for task in tasks:
        task.seed = seed
    return {t.name: t for t in tasks}, stock


def select(catalog, names):
    if not names:
        return list(catalog.values())
    if names == ["smoke"]:
        by_family = {}
        for task in catalog.values():
            by_family.setdefault(task.family, task)
        return list(by_family.values())
    return [catalog[name] for name in names]


def evaluate_query(source, rows):
    with closing(sqlite3.connect(":memory:", isolation_level=None)) as db:
        db.execute("CREATE TABLE items(id INTEGER PRIMARY KEY, label TEXT, value INTEGER)")
        db.executemany("INSERT INTO items VALUES(?,?,?)", rows)
        db.execute("PRAGMA query_only=ON")
        db.setlimit(sqlite3.SQLITE_LIMIT_LENGTH, 65536)
        db.setlimit(sqlite3.SQLITE_LIMIT_SQL_LENGTH, 32768)
        def authorize(action, arg1, arg2, database, origin):
            if action == sqlite3.SQLITE_FUNCTION and arg2 not in ("load_extension", "writefile", "readfile"):
                return sqlite3.SQLITE_OK
            return sqlite3.SQLITE_OK if action in (sqlite3.SQLITE_SELECT, sqlite3.SQLITE_READ,
                                                    sqlite3.SQLITE_RECURSIVE) else sqlite3.SQLITE_DENY
        db.set_authorizer(authorize)
        db.set_progress_handler(lambda: 1, 200_000)
        return db.execute(source).fetchmany(100)


def check(task, content):
    if hasattr(task, "check_output"):
        return task.check_output(content)
    if not isinstance(content, str):
        return False, f"缺少产物 {task.output}"
    try:
        if task.sql_cases:
            for index, (rows, expected) in enumerate(task.sql_cases):
                actual = evaluate_query(content, rows)
                if sorted(actual, key=repr) != sorted(expected, key=repr):
                    return False, f"数据集 {index + 1} 期望 {expected!r}，实得 {actual!r}"
        else:
            actual = json.loads(content)
            if json.dumps(actual, sort_keys=True) != json.dumps(task.expected, sort_keys=True):
                return False, f"期望 {task.expected!r}，实得 {actual!r}"
    except (ValueError, sqlite3.Error) as err:
        return False, str(err)
    return True, ""


def read_output(task, directory, *, binary=False):
    path = Path(directory) / task.output
    if path.is_symlink() or not path.is_file() or path.stat().st_size > 65536:
        return None
    return path.read_bytes() if binary else path.read_text(encoding="utf-8", errors="replace")
