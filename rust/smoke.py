import json, os, sys, time, urllib.request, urllib.error

BASE = sys.argv[1] if len(sys.argv) > 1 else "http://127.0.0.1:19105"
ROOT = sys.argv[2] if len(sys.argv) > 2 else "/opt/sfs-run/smoke/root"
fails = []

def call(path, body=None, tok=None, method="POST", raw=False):
    data = None if body is None else json.dumps(body).encode()
    hdr = {"Content-Type": "application/json"}
    if tok:
        hdr["token"] = tok
    req = urllib.request.Request(BASE + path, data=data, headers=hdr, method=method)
    try:
        with urllib.request.urlopen(req) as r:
            payload = r.read()
            return r.status, (payload if raw else json.loads(payload or b"{}")), r.headers
    except urllib.error.HTTPError as e:
        return e.code, (e.read() if raw else {}), e.headers

def check(name, cond, detail=""):
    print(("PASS " if cond else "FAIL ") + name + ("" if cond else f"  <- {detail}"))
    if not cond:
        fails.append(name)

def data(st, r):
    return (r or {}).get("data") or {}

st, r, _ = call("/filess/login", {"name": "admin", "pwd": "admin"})
tok = data(st, r) if isinstance(data(st, r), str) else (data(st, r).get("token") if isinstance(data(st, r), dict) else "")
check("login 拿到 token", st == 200 and isinstance(tok, str) and len(tok) > 20, (st, r))

st, r, _ = call("/filess/search", {"key": ["报表"], "limit": 100}, tok)
d = data(st, r)
check("search 命中", st == 200 and d.get("total", 0) >= 1, (st, r))
check("search 字段齐全(results/offset/total)", all(k in d for k in ("total", "offset", "results")), list(d))
check("search 返回 2 条报表", len(d.get("results") or []) == 2, [i["name"] for i in d.get("results") or []])

# Go 的怪癖：`limit` 不传（=0）时返回 `total=0, offset=真实总数, results=[]`
st, r, _ = call("/filess/search", {"key": ["报表"]}, tok)
d0 = data(st, r)
check("search 不传 limit 的怪癖", st == 200 and d0.get("total") == 0 and d0.get("offset") == 2 and d0.get("results") == [], (st, d0))

st, r, _ = call("/filess/search", {"key": ["报表"], "fileType": 3, "limit": 100}, tok)
check("search fileType=xlsx", st == 200 and data(st, r).get("total", 0) >= 1, (st, r))

st, r, _ = call("/filess/search", {"key": ["报表"], "sortBy": 2, "sortOrder": 1, "limit": 2}, tok)
check("search limit=2 生效", st == 200 and len(data(st, r).get("results") or []) == 2, (st, r))

st, r, _ = call("/filess/list", {"path": ROOT}, tok)
d = data(st, r)
check("list 根目录", st == 200 and d.get("count", 0) >= 2, (st, r))

st, r, _ = call("/filess/list", {"path": ROOT, "recursive": True}, tok)
check("list recursive", st == 200 and data(st, r).get("count", 0) >= 4, (st, r))

st, r, _ = call("/filess/list", {"path": ROOT, "onlyDirs": True}, tok)
check("list onlyDirs", st == 200 and all(i["isDir"] for i in data(st, r).get("items", [])), (st, r))

st, r, _ = call("/filess/digest", {"path": ROOT}, tok)
check("digest", st == 200 and data(st, r).get("totalSize", -1) > 0, (st, r))

st, r, _ = call("/filess/changed", {"path": ROOT, "start": 0, "end": 4102444800}, tok)
check("changed", st == 200 and data(st, r).get("count", -1) >= 0, (st, r))

st, r, _ = call("/filess/create", {"names": ["非法<>名.mp4", "合同扫描件?.pdf", "  ", ""]}, tok)
check("create 登记无效名（跳过空串）", st == 200 and r.get("message", "").endswith("2 个无效名称"), (st, r))

st, r, _ = call("/filess/create", {"names": []}, tok)
check("create 空列表→400", st == 400, (st, r))

st, raw, hdrs = call("/filess/exportInvalid", {}, tok, raw=True)
text = raw.decode("utf-8", "replace") if isinstance(raw, bytes) else str(raw)
cd = (hdrs.get("Content-Disposition") or "")
check("exportInvalid 是附件且含两个名字", st == 200 and "attachment" in cd and "非法<>名.mp4" in text and "合同扫描件?.pdf" in text, (st, cd, text[:120]))

st, r, _ = call("/filess/search", {"key": ["非法"], "limit": 100}, tok)
items = data(st, r).get("results") or []
inv_id = items[0]["id"] if items else 0
check("无效节点可搜到且标 invalid", bool(items) and items[0].get("invalid") is True, (st, items))

target = os.path.join(ROOT, "甲部门", "季度报表.xlsx")
check("待删文件存在", os.path.exists(target), target)
st, r, _ = call("/filess/delete", {"path": target}, tok)
check("delete 200 删除成功", st == 200 and r.get("message") == "删除成功", (st, r))
check("delete 落盘消失", not os.path.exists(target))

st, r, _ = call("/filess/search", {"key": ["季度报表"], "limit": 100}, tok)
check("删后搜不到", data(st, r).get("total", 0) == 0, (st, r))

# 历史是「静默 3s 后整批落盘」，轮询等它落下去（最多 10s），别用固定 sleep 赌边界
row = None
items = []
for _ in range(20):
    time.sleep(0.5)
    st, r, _ = call("/filess/history", {"path": ROOT}, tok)
    items = data(st, r).get("items") or []
    row = next((i for i in items if i.get("name") == "季度报表.xlsx"), None)
    if row:
        break
check("history 记到 deleted", bool(row) and row.get("reason") == "deleted", (st, items))

st, r, _ = call("/filess/history", {"path": ROOT, "limit": 1}, tok)
d = data(st, r)
check("history 游标 limit=1", st == 200 and d.get("returned") == 1, (st, d))

if inv_id:
    st, r, _ = call("/filess/deleteInvalid", {"id": inv_id}, tok)
    check("deleteInvalid 成功", st == 200 and r.get("message") == "删除成功", (st, r))
    st, r, _ = call("/filess/search", {"key": ["非法"], "limit": 100}, tok)
    check("删后无效节点消失", data(st, r).get("total", 0) == 0, (st, r))

st, r, _ = call("/filess/deleteInvalid", {"id": 123456789}, tok)
check("deleteInvalid 不存在→404", st == 404, (st, r))

st, r, _ = call("/filess/openUrl", tok=tok, method="GET")
check("openUrl", st == 200 and isinstance(data(st, r).get("replace"), str), (st, r))

st, body, _ = call("/", method="GET", raw=True)
check("首页 200", st == 200 and len(body) > 200, st)

st, body, _ = call("/static/index.html", method="GET", raw=True)
check("静态文件 200", st == 200 and len(body) > 200, st)

st, _, _ = call("/filess/search", {"key": ["报表"]}, None)
check("无 token 401", st == 401, st)

st, _, _ = call("/filess/list", {"path": "/etc"}, tok)
check("未索引路径 404", st == 404, st)

print(f"\nSMOKE-FAILS {len(fails)}" + ("" if not fails else " -> " + ", ".join(fails)))
sys.exit(1 if fails else 0)
