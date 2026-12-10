import json, sys, os
BASE = sys.argv[1] if len(sys.argv) > 1 else "/opt/sfs-run/s3"
SKIP = {"elapsedMs", "nextDeletedAt", "nextId", "modTime", "modTimeText", "deletedAt", "deletedAtText"}

def walk(a, b, p, out):
    if isinstance(a, dict) and isinstance(b, dict):
        for k in sorted(set(a) | set(b)):
            if k in SKIP:
                continue
            if k not in a or k not in b:
                out.append((p + "/" + k, a.get(k, "<missing>"), b.get(k, "<missing>")))
            else:
                walk(a[k], b[k], p + "/" + k, out)
    elif isinstance(a, list) and isinstance(b, list):
        if len(a) != len(b):
            out.append((p + "/len", len(a), len(b)))
        for i in range(min(len(a), len(b))):
            walk(a[i], b[i], p + "[%d]" % i, out)
    elif a != b:
        out.append((p, a, b))

for name in sys.argv[2:] or []:
    pass
dirs = os.listdir(os.path.join(BASE, "go"))
for f in sorted(dirs):
    if not f.endswith(".json"):
        continue
    gp = os.path.join(BASE, "go", f)
    rp = os.path.join(BASE, "rs", f)
    if not os.path.exists(rp):
        continue
    g = json.load(open(gp))
    r = json.load(open(rp))
    out = []
    walk(g, r, "", out)
    if out:
        print("DIFF", f)
        for p, a, b in out[:8]:
            print("   ", p, "go=", a, "rs=", b)
