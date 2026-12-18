#!/usr/bin/env python3
"""VM 集成测试：.needs-rescan 只提示，普通重启不重扫；只有 --rescan 才重扫。"""
import json, os, shutil, signal, socket, subprocess, sys, time, urllib.request, urllib.error

BASE_DIR = "/opt/sfs-rescan-policy"
ROOT = os.path.join(BASE_DIR, "root")
BIN = "/opt/sfs-rust/rust/target/release/sfsd"
CFG = os.path.join(BASE_DIR, "sfs.yaml")
LOG = os.path.join(BASE_DIR, "sfsd.log")
SNAP = os.path.join(BASE_DIR, "index.db")
MARKER = os.path.join(BASE_DIR, "index.needs-rescan")
PORT = 19132
API = "http://127.0.0.1:%d" % PORT

proc = None
lf = None


def run(cmd, check=True):
    r = subprocess.run(cmd, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
    if check and r.returncode != 0:
        raise RuntimeError("命令失败 %s -> %s\n%s" % (cmd, r.returncode, r.stdout))
    return r


def read_log():
    try:
        with open(LOG, "r", errors="replace") as f:
            return f.read()
    except FileNotFoundError:
        return ""


def assert_log_has(substr):
    txt = read_log()
    assert substr in txt, "日志缺少 %r\n--- 日志 ---\n%s" % (substr, txt[-3000:])


def assert_log_lacks(substr):
    txt = read_log()
    assert substr not in txt, "日志不应出现 %r\n--- 日志 ---\n%s" % (substr, txt[-3000:])


def call(path, body=None, tok=None, timeout=10):
    data = None if body is None else json.dumps(body).encode()
    h = {"Content-Type": "application/json"}
    if tok:
        h["token"] = tok
    req = urllib.request.Request(API + path, data=data, headers=h)
    try:
        with urllib.request.urlopen(req, timeout=timeout) as r:
            return r.status, json.loads(r.read())
    except urllib.error.HTTPError as e:
        raw = e.read()
        try:
            return e.code, json.loads(raw)
        except Exception:
            return e.code, {"raw": raw[:300].decode("utf-8", "replace")}


def login():
    st, r = call("/filess/login", {"name": "admin", "pwd": "admin"})
    tok = r.get("data") if isinstance(r, dict) and isinstance(r.get("data"), str) else None
    if not tok:
        raise RuntimeError("login 失败: %s %s" % (st, r))
    return tok


def list_files(tok):
    st, r = call("/filess/list", {"path": ROOT, "recursive": True, "limit": 500}, tok)
    if st != 200 or not isinstance(r, dict) or r.get("status") != 200:
        raise RuntimeError("list 失败: %s %s" % (st, r))
    data = r.get("data") or {}
    return [it.get("name") for it in data.get("items", [])]


def wait_files(tok, expect=(), absent=(), timeout=8.0):
    t0 = time.time()
    last = None
    while time.time() - t0 < timeout:
        last = list_files(tok)
        if all(x in last for x in expect) and all(x not in last for x in absent):
            return last
        time.sleep(0.1)
    raise AssertionError("list 未达到预期: expect=%s absent=%s\n实际=%s\n--- 日志 ---\n%s" % (
        list(expect), list(absent), last, read_log()[-2500:]))


def start_server(extra=()):
    global proc, lf
    with open(LOG, "w") as f:
        f.truncate(0)
    lf = open(LOG, "ab")
    cmd = [BIN] + list(extra) + ["-c", CFG]
    proc = subprocess.Popen(cmd, stdout=lf, stderr=subprocess.STDOUT, cwd=BASE_DIR)
    t0 = time.time()
    while time.time() - t0 < 15:
        if proc.poll() is not None:
            raise RuntimeError("sfsd 启动失败，退出码 %s\n%s" % (proc.returncode, read_log()))
        s = socket.socket()
        s.settimeout(0.2)
        try:
            s.connect(("127.0.0.1", PORT))
            s.close()
            break
        except OSError:
            s.close()
            time.sleep(0.05)
    else:
        raise RuntimeError("等待 sfsd 监听超时\n%s" % read_log())
    t0 = time.time()
    while time.time() - t0 < 5:
        try:
            return login()
        except Exception:
            time.sleep(0.05)
    raise RuntimeError("HTTP 登录未就绪\n%s" % read_log())


def stop_server():
    global proc, lf
    if proc is not None and proc.poll() is None:
        proc.send_signal(signal.SIGINT)
        try:
            proc.wait(timeout=8)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait(timeout=3)
    if lf is not None:
        lf.close()
    time.sleep(0.1)
    proc = None
    lf = None


def phase(name):
    print("\n=== %s ===" % name, flush=True)


def touch(path, content="x"):
    with open(path, "w") as f:
        f.write(content)


def main():
    if os.path.exists(BASE_DIR):
        shutil.rmtree(BASE_DIR, ignore_errors=True)
    os.makedirs(ROOT)
    for n in ("a.txt", "b.txt", "c.txt"):
        touch(os.path.join(ROOT, n), "content of " + n)
    with open(CFG, "w") as f:
        f.write("\n".join([
            "roots:",
            "  - " + ROOT,
            "account: admin",
            "password: admin",
            "jwtSecret: rescan-policy-test",
            "listen: 127.0.0.1:%d" % PORT,
            "static_dir: " + os.path.join(BASE_DIR, "static"),
            "watch: false",
            "snapshotPath: " + SNAP,
            "snapshotInterval: 0",
            "historyEnabled: false",
            "cacheTtlSecs: 0",
            "threads: 2",
            "compactCheckMs: 60000",
        ]) + "\n")

    try:
        phase("阶段 1：首次冷启动建库并落快照")
        tok = start_server()
        names = wait_files(tok, expect=("a.txt", "b.txt", "c.txt"))
        print("阶段1 列表:", sorted(names))
        assert_log_has("首次建库")
        stop_server()
        assert os.path.exists(SNAP) and os.path.getsize(SNAP) > 300, "快照未生成"
        print("快照大小: %d" % os.path.getsize(SNAP))

        phase("准备：停机期间盘上新增文件，写入 .needs-rescan 标记")
        touch(os.path.join(ROOT, "disk-added.txt"), "added while stopped")
        touch(MARKER, "test marker\n")
        snap_before = open(SNAP, "rb").read()

        phase("阶段 2：普通重启不重扫，加载旧快照并保留标记")
        tok = start_server()
        names = wait_files(tok, expect=("a.txt", "b.txt", "c.txt"), absent=("disk-added.txt",))
        print("阶段2 列表:", sorted(names))
        assert_log_has("本次仍按快照加载，**没有**重扫（标记保留）")
        assert_log_has("快照加载成功: 5 节点")
        assert_log_lacks("--rescan：已删除快照与增量段")
        assert os.path.exists(MARKER), "普通重启不得删除 .needs-rescan 标记"
        stop_server()
        assert open(SNAP, "rb").read() == snap_before, "普通重启不应改写/重建快照"
        print("阶段2 通过：列表无 disk-added.txt，快照不变，标记保留")

        phase("阶段 3：人工 --rescan 删除快照/标记并全量扫盘")
        tok = start_server(extra=("--rescan",))
        names = wait_files(tok, expect=("a.txt", "b.txt", "c.txt", "disk-added.txt"))
        print("阶段3 列表:", sorted(names))
        assert_log_has("--rescan：已删除快照与增量段")
        assert_log_has("首次建库：全量扫盘")
        assert not os.path.exists(MARKER), "--rescan 应删除 .needs-rescan 标记"
        stop_server()
        assert os.path.exists(SNAP) and os.path.getsize(SNAP) > 300, "--rescan 后退出应落新快照"
        assert open(SNAP, "rb").read() != snap_before, "重扫后快照应变化"
        print("阶段3 通过：disk-added.txt 已入索引，标记已删，新快照已生成")
        print("\nALL-PASS", flush=True)
    finally:
        stop_server()


if __name__ == "__main__":
    main()
