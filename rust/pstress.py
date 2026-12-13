#!/usr/bin/env python3
"""同口径压测：分段采 CPU（/proc/<pid>/stat utime+stime）与内存（VmRSS / VmHWM / RssAnon），
同时打查询延迟，分三段：idle / query(8线程) / churn(写入) + 查询(4线程)。

用法：python3 pstress.py <base> <pid> <out_prefix> [idle query churn workers rate]
输出：<out_prefix>.csv（采样）、<out_prefix>.json（分段统计）
"""
import json
import os
import statistics
import sys
import threading
import time
import urllib.parse
import urllib.request

BASE = sys.argv[1].rstrip("/")
PID = int(sys.argv[2])
OUT = sys.argv[3]
IDLE = int(sys.argv[4]) if len(sys.argv) > 4 else 30
QSEC = int(sys.argv[5]) if len(sys.argv) > 5 else 60
CSEC = int(sys.argv[6]) if len(sys.argv) > 6 else 60
WORKERS = int(sys.argv[7]) if len(sys.argv) > 7 else 8
RATE = int(sys.argv[8]) if len(sys.argv) > 8 else 1000
ROOT = os.environ.get("CHURN_ROOT", "/opt/sfs-run/soak/root")
KEYS = ["txt", "xlsx", "pdf", "doc", "合同", "截图", "日志"]

_req = urllib.request.Request(
    BASE + "/filess/login",
    data=json.dumps({"name": "admin", "pwd": "admin"}).encode(),
    headers={"Content-Type": "application/json"},
)
TOK = json.loads(urllib.request.urlopen(_req, timeout=10).read())["data"]

phase = ["idle"]
stop = threading.Event()
samples = []          # (ts, phase, utime, stime, rss, hwm, anon)
lat = []              # (phase, ms, ok)
churn_count = [0]
n_query = [0]
errs_seen = []


def sampler():
    clk = os.sysconf("SC_CLK_TCK")
    while not stop.is_set():
        try:
            st = open("/proc/%d/stat" % PID).read().split()
            ut, si = int(st[13]) / clk, int(st[14]) / clk
            s = {}
            for line in open("/proc/%d/status" % PID):
                if ":" in line:
                    k, v = line.split(":", 1)
                    s[k] = v.split()
            samples.append(
                (
                    time.time(),
                    phase[0],
                    ut,
                    si,
                    int(s["VmRSS"][0]),
                    int(s["VmHWM"][0]),
                    int(s["RssAnon"][0]),
                )
            )
        except Exception:
            pass
        time.sleep(0.25)


def search(k, lim=20):
    body = json.dumps({"key": [k], "sortBy": 0, "sortOrder": 0, "offset": 0, "limit": lim}).encode()
    r = urllib.request.Request(
        BASE + "/filess/search", data=body, headers={"token": TOK, "Content-Type": "application/json"}
    )
    with urllib.request.urlopen(r, timeout=15) as resp:
        return json.loads(resp.read())


def reader():
    while not stop.is_set():
        p = phase[0]
        if p not in ("query", "churn"):
            time.sleep(0.05)
            continue
        k = KEYS[(n_query[0] + threading.get_ident()) % len(KEYS)]
        t0 = time.time()
        ok = True
        try:
            search(k)
        except Exception as e:
            ok = False
            if len(errs_seen) < 5:
                errs_seen.append("%s: %s" % (type(e).__name__, str(e)[:80]))
        lat.append((p, (time.time() - t0) * 1000.0, ok))
        n_query[0] += 1


def churner():
    d = os.path.join(ROOT, "churnbench")
    os.makedirs(d, exist_ok=True)
    interval = 1.0 / RATE
    t0 = time.time()
    n = 0
    while not stop.is_set():
        now = time.time()
        target = t0 + n * interval
        if target > now:
            time.sleep(min(target - now, 0.05))
        q = os.path.join(d, "f%d.txt" % n)
        try:
            open(q, "wb").close()
            churn_count[0] += 1
        except Exception:
            pass
        if n >= 500:
            old = os.path.join(d, "f%d.txt" % (n - 500))
            try:
                os.unlink(old)
            except Exception:
                pass
        n += 1


def run_phase(name, secs):
    phase[0] = name
    time.sleep(secs)


def pct(xs, p):
    if not xs:
        return 0.0
    xs = sorted(xs)
    i = min(len(xs) - 1, int(len(xs) * p))
    return round(xs[i], 1)


threading.Thread(target=sampler, daemon=True).start()
readers = [threading.Thread(target=reader, daemon=True) for _ in range(WORKERS)]
for t in readers:
    t.start()

print("[pstress] idle %ds" % IDLE, flush=True)
run_phase("idle", IDLE)
print("[pstress] query %ds × %d 线程" % (QSEC, WORKERS), flush=True)
run_phase("query", QSEC)
print("[pstress] churn %ds @ %d/s" % (CSEC, RATE), flush=True)
threading.Thread(target=churner, daemon=True).start()
run_phase("churn", CSEC)
stop.set()
time.sleep(0.6)

with open(OUT + ".csv", "w") as f:
    f.write("ts,phase,utime,stime,rss_kb,hwm_kb,anon_kb\n")
    for s in samples:
        f.write("%.3f,%s,%.2f,%.2f,%d,%d,%d\n" % s)

summary = {"pid": PID, "err_sample": errs_seen, "cores": os.cpu_count(), "queries": len(lat), "churn_files": churn_count[0]}
for ph in ("idle", "query", "churn"):
    ss = [s for s in samples if s[1] == ph]
    ll = [m for (p, m, ok) in lat if p == ph]
    errs = len([1 for (p, m, ok) in lat if p == ph and not ok])
    if len(ss) >= 2:
        dt = ss[-1][0] - ss[0][0]
        cpu = ((ss[-1][2] + ss[-1][3]) - (ss[0][2] + ss[0][3])) / dt * 100.0
    else:
        cpu = 0.0
    summary[ph] = {
        "secs": round(ss[-1][0] - ss[0][0], 1) if ss else 0,
        "cpu_pct_one_core": round(cpu, 1),
        "cpu_pct_of_all_cores": round(cpu / (os.cpu_count() or 1), 1),
        "rss_start_kb": ss[0][4] if ss else 0,
        "rss_end_kb": ss[-1][4] if ss else 0,
        "rss_max_kb": max([s[4] for s in ss]) if ss else 0,
        "hwm_kb": max([s[5] for s in ss]) if ss else 0,
        "anon_max_kb": max([s[6] for s in ss]) if ss else 0,
        "q": len(ll),
        "err": errs,
        "p50": pct(ll, 0.50),
        "p95": pct(ll, 0.95),
        "p99": pct(ll, 0.99),
        "max": round(max(ll), 1) if ll else 0.0,
    }
with open(OUT + ".json", "w") as f:
    json.dump(summary, f, ensure_ascii=False, indent=2)
print(json.dumps(summary, ensure_ascii=False, indent=2))
