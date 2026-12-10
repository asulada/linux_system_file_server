#!/usr/bin/env python3
"""长跑稳定性（soak）测试。

目的：不是测吞吐，是测**内存/fd/线程会不会随时间单调涨**。所以：
- 写线程持续制造 create / delete / rm -rf 子树 / 目录改名；
- 读线程持续打 search / list / digest / changed / history；
- 采样线程每 10s 记一次 /proc/<pid> 的 RSS、线程数、fd 数、累计请求数、错误数、p95 延迟；
- 结束时对 RSS 做最小二乘，给出「每小时涨多少 MB」——这才是稳定性结论。

用法：
  python3 soak.py <base> <root> --pid <sfsd pid> [--minutes 120] [--writers 1] [--readers 4] \
      [--out soak.csv] [--churn /opt/sfs-run/soak/churn]

磁盘紧张时 --churn 必须落在被索引的根里（inotify 才看得到），且每个周期创建与删除数量相等，
保持稳态占用；否则 2 小时能把盘写满。
"""
import argparse, json, os, random, shutil, statistics, sys, threading, time, urllib.request, urllib.error

KW = ["报表", "合同", "台账", "明细", "日志", "截图", "会议纪要", "供应商", "验收", "预算"]
lock = threading.Lock()
stat = {"q": 0, "err": 0, "lat": [], "missed": 0}
STOP = threading.Event()


def call(base, path, body=None, tok=None, raw=False, timeout=30):
    data = None if body is None else json.dumps(body).encode()
    h = {"Content-Type": "application/json"}
    if tok:
        h["token"] = tok
    req = urllib.request.Request(base + path, data=data, headers=h)
    try:
        with urllib.request.urlopen(req, timeout=timeout) as r:
            b = r.read()
            return r.status, (b if raw else json.loads(b))
    except urllib.error.HTTPError as e:
        b = e.read()
        try:
            return e.code, json.loads(b)
        except Exception:
            return e.code, {"raw": b[:200].decode("utf-8", "replace")}
    except Exception as e:
        return 0, {"err": str(e)}


def rec(lat, err):
    with lock:
        stat["q"] += 1
        if err:
            stat["err"] += 1
        stat["lat"].append(lat)
        if len(stat["lat"]) > 5000:
            del stat["lat"][:2500]


def reader(base, root, tok, i):
    rnd = random.Random(1000 + i)
    while not STOP.is_set():
        t0 = time.time()
        kind = rnd.randint(0, 4)
        if kind == 0:
            st, r = call(base, "/filess/search", {"key": [rnd.choice(KW)], "limit": 50}, tok)
        elif kind == 1:
            st, r = call(base, "/filess/list", {"path": root, "recursive": rnd.random() < 0.3, "limit": 100}, tok)
        elif kind == 2:
            st, r = call(base, "/filess/list", {"path": "%s/部门%03d" % (root, rnd.randint(0, 39)), "limit": 100}, tok)
        elif kind == 3:
            st, r = call(base, "/filess/digest", {"path": root}, tok)
        else:
            st, r = call(base, "/filess/changed", {"path": root, "since": 0, "limit": 50}, tok)
        # 统一信封是 {"data","message","status"}（不是 code），status=200 才算业务成功
        ok = st == 200 and isinstance(r, dict) and r.get("status", 200) == 200
        rec((time.time() - t0) * 1000, not ok)
        time.sleep(rnd.uniform(0.0, 0.02))


def writer(base, root, churn, tok, i, created):
    """写线程：落盘 → **等索引看见** → 删。

    必须先等看见再删，否则删的是「索引里还不存在的路径」，服务照回 200 但既不落历史也不动索引，
    soak 就变成了空转（第一次跑 25 分钟历史表 0 行，就是这么发现的）。
    """
    rnd = random.Random(2000 + i)
    seq = 0
    missed = 0
    os.makedirs(churn, exist_ok=True)

    def visible(names, timeout=6.0):
        t0 = time.time()
        while time.time() - t0 < timeout:
            st, r = call(base, "/filess/list", {"path": churn, "limit": 500}, tok)
            got = {it.get("name") for it in ((r.get("data") or {}).get("items") or [])}
            if all(n in got for n in names):
                return True
            time.sleep(0.05)
        return False

    while not STOP.is_set():
        seq += 1
        # 1) 直接落盘写文件（走 inotify），等索引看见后删
        paths, names = [], []
        for k in range(3):
            name = "churn_%d_%d_%d_%s.txt" % (i, seq, k, rnd.choice(KW))
            p = os.path.join(churn, name)
            with open(p, "wb") as f:
                f.write(b"y" * rnd.randint(50, 400))
            paths.append(p)
            names.append(name)
        if not visible(names):
            missed += 1
        for p in paths:
            st, r = call(base, "/filess/delete", {"path": p}, tok)
            rec(0, not (st == 200))
        # 2) 每 20 轮：建一棵小树、等看见、再删整棵树（走 rm -rf 语义）
        if seq % 20 == 0:
            td = os.path.join(churn, "树_%d_%d" % (i, seq))
            for d in range(3):
                sd = os.path.join(td, "子%d" % d)
                os.makedirs(sd, exist_ok=True)
                for f in range(5):
                    with open(os.path.join(sd, "f%d.pdf" % f), "wb") as fh:
                        fh.write(b"z" * 100)
            if not visible([os.path.basename(td)]):
                missed += 1
            call(base, "/filess/delete", {"path": td}, tok)
        # 3) 每 50 轮：登记一个非法名（不落盘，只进无效集合）
        if seq % 50 == 0:
            call(base, "/filess/create", {"names": ["非法<>名_%d_%d.mp4" % (i, seq)]}, tok)
        # 4) 每 37 轮：查一次历史（顺便让 db 增长）
        if seq % 37 == 0:
            t0 = time.time()
            st, r = call(base, "/filess/history", {"path": root, "limit": 20}, tok)
            rec((time.time() - t0) * 1000, st != 200)
        with lock:
            stat["missed"] = missed
        time.sleep(0.02)


def proc_stat(pid):
    rss = thr = None
    try:
        with open("/proc/%d/status" % pid) as f:
            for line in f:
                if line.startswith("VmRSS:"):
                    rss = int(line.split()[1])
                elif line.startswith("Threads:"):
                    thr = int(line.split()[1])
    except Exception:
        pass
    try:
        fds = len(os.listdir("/proc/%d/fd" % pid))
    except Exception:
        fds = None
    return rss, thr, fds


def slope(xs, ys):
    n = len(xs)
    if n < 3:
        return 0.0
    mx, my = sum(xs) / n, sum(ys) / n
    den = sum((x - mx) ** 2 for x in xs)
    if den == 0:
        return 0.0
    return sum((x - mx) * (y - my) for x, y in zip(xs, ys)) / den


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("base")
    ap.add_argument("root")
    ap.add_argument("--pid", type=int, required=True)
    ap.add_argument("--minutes", type=float, default=120)
    ap.add_argument("--writers", type=int, default=1)
    ap.add_argument("--readers", type=int, default=4)
    ap.add_argument("--out", default="soak.csv")
    ap.add_argument("--churn", default="/opt/sfs-run/soak/churn")
    ap.add_argument("--interval", type=float, default=10.0)
    a = ap.parse_args()

    st, r = call(a.base, "/filess/login", {"name": "admin", "pwd": "admin"})
    # 注意：`/filess/login` 的 data 直接就是 JWT 字符串，不是对象
    tok = r.get("data") if isinstance(r, dict) and isinstance(r.get("data"), str) else None
    if not tok:
        print("login 失败:", st, r)
        return 1

    if not a.churn.rstrip("/").startswith(a.root.rstrip("/") + "/"):
        print("警告：--churn(%s) 不在被索引的 root(%s) 里，写操作不会被索引看见，历史也会是空的"
              % (a.churn, a.root), flush=True)

    end = time.time() + a.minutes * 60
    ths = []
    for i in range(a.readers):
        ths.append(threading.Thread(target=reader, args=(a.base, a.root, tok, i), daemon=True))
    for i in range(a.writers):
        ths.append(threading.Thread(target=writer, args=(a.base, a.root, a.churn, tok, i, {}), daemon=True))
    for t in ths:
        t.start()

    f = open(a.out, "w")
    f.write("t_s,rss_kb,threads,fds,q,err,p95_ms\n")
    t0 = time.time()
    xs, ys, fds0, thr0, rss0 = [], [], None, None, None
    try:
        while time.time() < end:
            time.sleep(a.interval)
            el = time.time() - t0
            rss, thr, fds = proc_stat(a.pid)
            with lock:
                q, err = stat["q"], stat["err"]
                lats = sorted(stat["lat"])
            p95 = lats[int(len(lats) * 0.95)] if lats else 0
            if rss:
                xs.append(el / 60.0)
                ys.append(rss / 1024.0)
                if rss0 is None:
                    rss0, thr0, fds0 = rss, thr, fds
            f.write("%.0f,%s,%s,%s,%d,%d,%.1f\n" % (el, rss, thr, fds, q, err, p95))
            f.flush()
            print("[%5.0fs] RSS=%sMB threads=%s fds=%s q=%d err=%d p95=%.1fms"
                  % (el, (rss or 0) // 1024, thr, fds, q, err, p95), flush=True)
    except KeyboardInterrupt:
        print("中断")
    finally:
        STOP.set()
        f.close()

    el_h = (time.time() - t0) / 3600.0
    s = slope(xs, ys) if xs else 0.0
    print("\n===== soak 结论（%.2f 小时）=====" % el_h)
    if ys:
        print("RSS 起 %dMB / 终 %dMB / 峰 %dMB" % (ys[0], ys[-1], max(ys)))
        print("RSS 线性斜率 %.1f MB/小时（%.1f MB/天）" % (s * 60, s * 60 * 24))
    print("线程 起 %s / 终 %s，fd 起 %s / 终 %s" % (thr0, thr, fds0, fds))
    print("请求 %d，错误 %d（%.2f%%），写后未进索引就删 %d 次" % (stat["q"], stat["err"], 100.0 * stat["err"] / max(1, stat["q"]), stat["missed"]))
    return 0


if __name__ == "__main__":
    sys.exit(main())
