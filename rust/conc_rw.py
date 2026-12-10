#!/usr/bin/env python3
"""混读写并发：读线程狂查的同时，写线程删/建同一个文件，验「索引与缓存不脏读、服务不崩」。

关键断言只有一条：写线程刚用 API 删掉的文件，必须在一个很短的窗口内从 search 结果里消失。
这条能同时抓住「删除只打墓碑不过滤」和「缓存没失效」两类 bug——它们在有并发读的时候最容易露头。

用法：
  python3 conc_rw.py <base> <root> [--seconds 600] [--readers 6] [--writers 2] [--ghost-ms 200]
"""
import argparse, json, os, random, statistics, sys, threading, time, urllib.request, urllib.error

KW = ["报表", "合同", "台账", "明细", "日志", "截图", "会议纪要", "供应商", "验收", "预算"]
stat = {"q": 0, "err": 0, "err_http": [], "ghost": 0, "ghost_ms": [], "lat": []}
lock = threading.Lock()
STOP = threading.Event()


def call(base, path, body=None, tok=None, timeout=20):
    data = None if body is None else json.dumps(body).encode()
    h = {"Content-Type": "application/json"}
    if tok:
        h["token"] = tok
    req = urllib.request.Request(base + path, data=data, headers=h)
    try:
        with urllib.request.urlopen(req, timeout=timeout) as r:
            return r.status, json.loads(r.read())
    except urllib.error.HTTPError as e:
        b = e.read()
        try:
            return e.code, json.loads(b)
        except Exception:
            return e.code, {"raw": b[:120].decode("utf-8", "replace")}
    except Exception as e:
        return 0, {"err": str(e)}


def rec(lat, err, bad=None):
    with lock:
        stat["q"] += 1
        if err:
            stat["err"] += 1
            if bad and len(stat["err_http"]) < 20:
                stat["err_http"].append(bad)
        stat["lat"].append(lat)
        if len(stat["lat"]) > 8000:
            del stat["lat"][:4000]


def search_total(base, tok, kw):
    st, r = call(base, "/filess/search", {"key": [kw], "limit": 200}, tok)
    d = (r.get("data") or {}) if isinstance(r, dict) else {}
    return st, d.get("total", 0), d


def reader(base, root, tok, i):
    rnd = random.Random(500 + i)
    while not STOP.is_set():
        t0 = time.time()
        k = rnd.randint(0, 2)
        if k == 0:
            st, r = call(base, "/filess/search", {"key": [rnd.choice(KW)], "limit": 100}, tok)
        elif k == 1:
            st, r = call(base, "/filess/list", {"path": root, "recursive": False, "limit": 200}, tok)
        else:
            st, r = call(base, "/filess/list", {"path": root, "limit": 200, "sortBy": 2}, tok)
        ok = st == 200 and isinstance(r, dict) and r.get("status", 200) == 200
        rec((time.time() - t0) * 1000, not ok, (st, str(r)[:120]))


def writer(base, root, tok, i, ghost_ms):
    """建 → 等可见 → 删 → 等不可见。每次用全新文件名，靠名字做唯一关键词。"""
    rnd = random.Random(700 + i)
    seq = 0
    d = os.path.join(root, "_conc")
    while not STOP.is_set():
        seq += 1
        # 名字里带一个唯一 token，且 token 由「中文 + 数字」组成（Go 的 gram 规则只切非字母数字）
        token = "并发探针%d%d%s" % (i, seq, rnd.choice(["甲", "乙", "丙"]))
        p = os.path.join(d, token + ".txt")
        try:
            os.makedirs(d, exist_ok=True)
            with open(p, "wb") as f:
                f.write(b"c" * 60)
        except Exception as e:
            rec(0, True, ("fs", str(e)))
            continue
        t0 = time.time()
        # 等索引看见它
        seen = False
        while time.time() - t0 < 10:
            st, tot, _ = search_total(base, tok, token)
            if st == 200 and tot >= 1:
                seen = True
                break
            time.sleep(0.05)
        rec((time.time() - t0) * 1000, not seen, ("not-indexed", token))
        if not seen:
            continue
        # 删掉它
        t1 = time.time()
        st, r = call(base, "/filess/delete", {"path": p}, tok)
        rec((time.time() - t1) * 1000, not (st == 200), ("delete", st))
        if st != 200:
            continue
        # 关键断言：不超过 ghost_ms 就必须搜不到
        t2 = time.time()
        gone = False
        while time.time() - t2 < 10:
            st, tot, _ = search_total(base, tok, token)
            if st == 200 and tot == 0:
                gone = True
                break
            time.sleep(0.02)
        el = (time.time() - t2) * 1000
        with lock:
            stat["ghost_ms"].append(el)
            if not gone or el > ghost_ms:
                stat["ghost"] += 1
        if not gone:
            rec(el, True, ("ghost-forever", token))


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("base")
    ap.add_argument("root")
    ap.add_argument("--seconds", type=float, default=600)
    ap.add_argument("--readers", type=int, default=6)
    ap.add_argument("--writers", type=int, default=2)
    ap.add_argument("--ghost-ms", type=float, default=200.0)
    a = ap.parse_args()

    st, r = call(a.base, "/filess/login", {"name": "admin", "pwd": "admin"})
    tok = r.get("data") if isinstance(r, dict) and isinstance(r.get("data"), str) else None
    if not tok:
        print("login 失败:", st, r)
        return 1

    ths = [threading.Thread(target=reader, args=(a.base, a.root, tok, i), daemon=True)
           for i in range(a.readers)]
    ths += [threading.Thread(target=writer, args=(a.base, a.root, tok, i, a.ghost_ms), daemon=True)
            for i in range(a.writers)]
    for t in ths:
        t.start()
    time.sleep(a.seconds)
    STOP.set()
    time.sleep(0.5)

    lat = sorted(stat["lat"])
    n = max(1, len(lat))
    print("\n===== 混读写结论（%.0fs，%d 读 %d 写）=====" % (a.seconds, a.readers, a.writers))
    print("请求 %d，错误 %d（%.2f%%）" % (stat["q"], stat["err"], 100.0 * stat["err"] / max(1, stat["q"])))
    print("延迟 p50=%.1fms p95=%.1fms p99=%.1fms max=%.1fms"
          % (lat[n // 2] if lat else 0, lat[int(n * 0.95)] if lat else 0,
             lat[int(n * 0.99)] if lat else 0, lat[-1] if lat else 0))
    g = sorted(stat["ghost_ms"])
    if g:
        print("删除可见性：样本 %d，p95=%.0fms max=%.0fms，超阈值 %d 次"
              % (len(g), g[int(len(g) * 0.95)], g[-1], stat["ghost"]))
    if stat["err_http"]:
        print("错误样本：", stat["err_http"][:5])
    bad = stat["err"] > 0 or stat["ghost"] > 0
    print("CONC-%s" % ("FAIL" if bad else "PASS"))
    return 2 if bad else 0


if __name__ == "__main__":
    sys.exit(main())
