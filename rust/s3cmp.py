import json, os, re, sys

BASE = sys.argv[1] if len(sys.argv) > 1 else "/opt/sfs-run/s3"
VOLATILE = {"elapsedMs", "nextDeletedAt", "nextId"}
TIME_KEYS = {"deletedAt", "deletedAtText", "modTime", "modTimeText"}

def norm(obj):
    if isinstance(obj, dict):
        out = {}
        for k, v in obj.items():
            if k in VOLATILE:
                out[k] = "*"
            elif k in TIME_KEYS and not isinstance(v, (dict, list)):
                out[k] = "T"
            else:
                out[k] = norm(v)
        return out
    if isinstance(obj, list):
        # 列表内元素顺序对「无效名称集合」没有语义，统一按序列化结果排序后比集合
        return sorted((norm(x) for x in obj), key=lambda x: json.dumps(x, sort_keys=True, ensure_ascii=False))
    if isinstance(obj, str):
        return re.sub(r"/s3/(go|rs)/", "/s3/X/", obj)
    return obj

def load(p):
    try:
        with open(p, encoding="utf-8") as f:
            raw = f.read()
    except OSError:
        return ("MISSING", None)
    if raw.lstrip().startswith("HTTP/"):
        status = raw.splitlines()[0].strip()
        fname = re.search(r"filename=([^\r\n]+)", raw)
        body = raw.split("\r\n\r\n", 1)[1] if "\r\n\r\n" in raw else ""
        try:
            return ("HTTP", {"status": status,
                             "filename": re.sub(r"\d{8}_\d{6}", "TS", fname.group(1).strip()) if fname else None,
                             "body": norm(json.loads(body))})
        except Exception:
            return ("HTTP", {"status": status, "body": body.strip()[:200]})
    try:
        return ("JSON", norm(json.loads(raw)))
    except Exception:
        for l in raw.splitlines():
            l = l.strip()
            if not l:
                continue
            try:
                return ("TEXT", norm(json.loads(l)))
            except Exception:
                continue
        return ("TEXT", {"_raw": re.sub(r"\d{8}_\d{6}", "TS", raw.strip())})

diffs = 0
names = sorted(n for n in (set(os.listdir(f"{BASE}/go")) | set(os.listdir(f"{BASE}/rs"))) if n.startswith("c"))
for n in names:
    kg, vg = load(f"{BASE}/go/{n}")
    kr, vr = load(f"{BASE}/rs/{n}")
    if vg != vr:
        diffs += 1
        print(f"DIFF {n}\n  go: {vg}\n  rs: {vr}")
print(f"SEMANTIC-DIFFS {diffs} / {len(names)} files")
