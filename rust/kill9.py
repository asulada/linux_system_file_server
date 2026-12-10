#!/usr/bin/env python3
"""故障注入：`kill -9` 打断历史刷盘，验 db 能否恢复、会不会重复记账。

每轮做四件事：
1. 起 sfsd（自带 root，独立端口），等索引就绪；
2. 用 API 连续删 200 个文件（制造历史待提交区里的积压），
   在「刚写完、还没到 3s 静默提交」的窗口里 `kill -9`；
3. 用 `sqlite3` 跑 `PRAGMA integrity_check`、数重复行、数总行；
4. 重启 sfsd，再查一次 `/filess/history`，确认能读、条数合理、没有 (path, deleted_at, reason) 全重复。

用法：
  python3 kill9.py <dir> [--rounds 3] [--port 19107] [--bin /opt/sfs-rust/rust/target/release/sfsd]
"""
import argparse, json, os, shutil, signal, sqlite3, subprocess, sys, time, urllib.request, urllib.error


def call(base, path, body=None, tok=None, timeout=10):
    data = None if body is None else json.dumps(body).encode()
    h = {"Content-Type": "application/json"}
    if tok:
        h["token"] = tok
    req = urllib.request.Request(base + path, data=data, headers=h)
    try:
        with urllib.request.urlopen(req, timeout=timeout) as r:
            return r.status, json.loads(r.read())
    except urllib.error.HTTPError as e:
        try:
            return e.code, json.loads(e.read())
        except Exception:
            return e.code, {}
    except Exception as e:
        return 0, {"err": str(e)}


def wait_ready(base, tok, timeout=30):
    t0 = time.time()
    while time.time() - t0 < timeout:
        st, r = call(base, "/filess/list", {"path": "/", "limit": 1}, tok)
        if st in (200, 404, 400):
            return True
        time.sleep(0.3)
    return False


def start(binp, yml, base, log):
    p = subprocess.Popen([binp, "-c", yml, "-l", base.split("//")[1]],
                         stdout=open(log, "ab"), stderr=subprocess.STDOUT,
                         preexec_fn=os.setsid)
    return p


def login(base):
    for _ in range(40):
        st, r = call(base, "/filess/login", {"name": "admin", "pwd": "admin"})
        d = r.get("data") if isinstance(r, dict) else None
        if isinstance(d, str) and d:
            return d
        time.sleep(0.25)
    return None


def find_pid(port):
    out = subprocess.run(["bash", "-lc", "ss -lptn 'sport = :%d' | grep -o 'pid=[0-9]*' | head -1" % port],
                         capture_output=True, text=True).stdout.strip()
    return int(out.split("=")[1]) if out else None


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("dir")
    ap.add_argument("--rounds", type=int, default=3)
    ap.add_argument("--port", type=int, default=19107)
    ap.add_argument("--bin", default="/opt/sfs-rust/rust/target/release/sfsd")
    ap.add_argument("--files", type=int, default=200)
    a = ap.parse_args()

    d = a.dir
    root = os.path.join(d, "root")
    db = os.path.join(d, "deleted.db")
    yml = os.path.join(d, "k.yaml")
    base = "http://127.0.0.1:%d" % a.port
    os.makedirs(root, exist_ok=True)
    with open(yml, "w") as f:
        f.write("roots:\n  - %s\naccount: admin\npassword: admin\njwtSecret: s3cret\n"
                "historyEnabled: true\nhistoryPath: %s\nhistoryRetentionDays: 30\n"
                "static_dir: /opt/sfs-rust/rust/static\nwatch: false\n" % (root, db))
    subprocess.run(["mountpoint", "-q", root], capture_output=True)
    subprocess.run(["bash", "-lc", "mountpoint -q %s || mount --bind %s %s" % (root, root, root)],
                   capture_output=True)

    ok_all = True
    for rnd in range(1, a.rounds + 1):
        # 每轮铺一批新文件（历史行才会增长）
        batch = os.path.join(root, "批%d" % rnd)
        os.makedirs(batch, exist_ok=True)
        for i in range(a.files):
            with open(os.path.join(batch, "f%03d.txt" % i), "wb") as fh:
                fh.write(b"k" * 80)
        p = start(a.bin, yml, base, os.path.join(d, "srv.log"))
        tok = login(base)
        if not tok:
            print("round %d: 登录失败" % rnd)
            return 1
        wait_ready(base, tok)
        # 连续删除：历史先进内存缓冲，3s 静默后才落盘
        for i in range(a.files):
            call(base, "/filess/delete", {"path": os.path.join(batch, "f%03d.txt" % i)}, tok)
        pid = find_pid(a.port) or p.pid
        os.kill(pid, signal.SIGKILL)   # 就在「攒着还没提交」的窗口里砍
        try:
            p.wait(timeout=5)
        except Exception:
            pass
        time.sleep(0.3)

        # 1) db 完整性
        integ = "n/a"
        rows = dup = 0
        if os.path.exists(db):
            con = sqlite3.connect(db)
            try:
                integ = con.execute("PRAGMA integrity_check").fetchone()[0]
                rows = con.execute("select count(*) from deleted_items").fetchone()[0]
                dup = con.execute("select count(*) from (select path,deleted_at,reason,count(*) c "
                                  "from deleted_items group by path,deleted_at,reason having c>1)").fetchone()[0]
            except Exception as e:
                integ = "查询失败: %s" % e
            finally:
                con.close()
        # 2) 重启后还能不能读
        p2 = start(a.bin, yml, base, os.path.join(d, "srv.log"))
        tok2 = login(base)
        st, r = call(base, "/filess/history", {"path": root, "limit": 5}, tok2) if tok2 else (0, {})
        readable = st == 200 and isinstance(r.get("data"), dict)
        total = (r.get("data") or {}).get("total") if readable else None
        os.kill(find_pid(a.port) or p2.pid, signal.SIGKILL)
        try:
            p2.wait(timeout=5)
        except Exception:
            pass

        good = integ == "ok" and dup == 0 and readable
        ok_all = ok_all and good
        print("round %d: integrity=%s 行数=%d 重复=%d 重启后可读=%s(total=%s) -> %s"
              % (rnd, integ, rows, dup, readable, total, "PASS" if good else "FAIL"))
    print("KILL9-%s" % ("PASS" if ok_all else "FAIL"))
    return 0 if ok_all else 2


if __name__ == "__main__":
    sys.exit(main())
