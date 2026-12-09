#!/usr/bin/env python3
"""阶段 2 增量对拍：对 /tmp/cmp/root 做真实文件操作，等两边 watcher 收敛后
比较 Go 与 Rust 的 list 结果（集合级）。"""
import json, os, shutil, time, urllib.request

GO, RS = "http://127.0.0.1:9102", "http://127.0.0.1:19102"
ROOT = "/tmp/cmp/root"
WAIT = 3.0


def post(base, path, body, tok=None):
    h = {"Content-Type": "application/json"}
    if tok:
        h["token"] = tok
    req = urllib.request.Request(base + path, data=json.dumps(body).encode(), headers=h)
    with urllib.request.urlopen(req, timeout=60) as r:
        return json.loads(r.read())


TG = post(GO, "/filess/login", {"name": "admin", "pwd": "admin"})["data"]
TR = post(RS, "/filess/login", {"name": "admin", "pwd": "admin"})["data"]


def listing(base, tok, path, recursive=False):
    d = post(base, "/filess/list",
             {"path": path, "recursive": recursive, "limit": 2000, "sortBy": 1, "sortOrder": 1},
             tok)["data"]
    return sorted((i["path"], i["size"], i["isDir"]) for i in d["items"]), d["count"]


def step(name, fn, check_paths, recursive=False):
    fn()
    time.sleep(WAIT)
    ok = True
    for p in check_paths:
        (ag, cg), (ar, cr) = listing(GO, TG, p, recursive), listing(RS, TR, p, recursive)
        if ag != ar or cg != cr:
            ok = False
            sg, sr = set(ag), set(ar)
            print(f"  ✗ {name} @ {p}: count go={cg} rs={cr}")
            for x in sorted(sg - sr)[:5]:
                print("      only-go ", x)
            for x in sorted(sr - sg)[:5]:
                print("      only-rs ", x)
        else:
            print(f"  ✓ {name} @ {p}: {cg} 条一致")
    return ok


def w(p, data=b"x" * 100):
    with open(p, "wb") as f:
        f.write(data)


D = ROOT + "/d00"
SUB = D + "/子目录0"
fails = 0

print("1) 新建文件")
fails += not step("新建", lambda: w(D + "/新增_合同.txt"), [D, ROOT], recursive=False)

print("2) 修改文件大小")
fails += not step("改大小", lambda: w(D + "/新增_合同.txt", b"y" * 4321), [D])

print("3) 重命名")
fails += not step("重命名", lambda: os.rename(D + "/新增_合同.txt", D + "/改名_台账.txt"), [D])

print("4) 跨目录搬移")
fails += not step("搬移", lambda: os.rename(D + "/改名_台账.txt", SUB + "/改名_台账.txt"), [D, SUB])

print("5) 新建嵌套目录 + 文件")
def mk_nested():
    os.makedirs(D + "/新目录A/内层B", exist_ok=True)
    w(D + "/新目录A/内层B/深_报告.txt", b"z" * 777)
fails += not step("新建嵌套", mk_nested, [D, D + "/新目录A", D + "/新目录A/内层B"])

print("6) 删除文件")
def rm_file():
    os.remove(SUB + "/改名_台账.txt")
fails += not step("删文件", rm_file, [SUB])

print("7) 删除整棵目录树")
fails += not step("删目录树", lambda: shutil.rmtree(D + "/新目录A"), [D, ROOT])

print("8) 目录改名（含内容）")
def mv_dir():
    os.makedirs(D + "/待改名", exist_ok=True)
    w(D + "/待改名/内容_方案.doc", b"q" * 321)
    time.sleep(WAIT)
    os.rename(D + "/待改名", D + "/已改名")
fails += not step("目录改名", mv_dir, [D])

print("9) 搜索侧：新建文件能否被搜到")
def mk_search():
    w(ROOT + "/d01/新词_设备清单_合同.txt", b"s" * 55)
fails += not step("搜索新建", mk_search, [ROOT + "/d01"])
s1 = post(GO, "/filess/search", {"keywords": ["设备清单"], "limit": 50}, TG)["data"]
s2 = post(RS, "/filess/search", {"keywords": ["设备清单"], "limit": 50}, TR)["data"]
if s1["total"] != s2["total"]:
    fails += 1
    print(f"  ✗ 搜索 total: go={s1['total']} rs={s2['total']}")
else:
    print(f"  ✓ 搜索 total 一致: {s1['total']}")

print("10) 大文件快速写入（close_write 合并）")
def burst():
    for i in range(30):
        w(D + f"/突发_{i:02d}.txt", b"b" * (i + 1))
fails += not step("突发新建", burst, [D])

def burst_del():
    for i in range(30):
        os.remove(D + f"/突发_{i:02d}.txt")
fails += not step("突发删除", burst_del, [D])

print("失败步数:", fails)
