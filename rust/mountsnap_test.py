#!/usr/bin/env python3
"""VM 集成测试：启动时未挂载 mount 根保留快照节点、同盘只重挂、换盘重扫。"""
import json, os, shutil, signal, socket, subprocess, sys, time, urllib.request, urllib.error

BASE_DIR = "/opt/sfs-mountsnap"
ROOT = os.path.join(BASE_DIR, "root")
D2 = os.path.join(BASE_DIR, "d2")
BIN = "/opt/sfs-rust/rust/target/release/sfsd"
CFG = os.path.join(BASE_DIR, "sfs.yaml")
LOG = os.path.join(BASE_DIR, "sfsd.log")
PORT = 19131
API = "http://127.0.0.1:%d" % PORT

proc = None
lf = None
loops = []


def run(cmd, check=True):
    r = subprocess.run(cmd, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
    if check and r.returncode != 0:
        raise RuntimeError("命令失败 %s -> %s\n%s" % (cmd, r.returncode, r.stdout))
    return r


def is_mounted(path):
    return os.path.ismount(path)


def umount(path):
    if is_mounted(path):
        run(["umount", path])
    subprocess.run(["umount", "-l", path], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)


def mount(dev, path):
    run(["mount", dev, path])


def make_disk(name, size_mb):
    img = os.path.join(BASE_DIR, name)
    if os.path.exists(img):
        os.remove(img)
    run(["truncate", "-s", "%dM" % size_mb, img])
    r = subprocess.run(["mkfs.ext4", "-q", "-F", img], stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
    if r.returncode != 0:
        raise RuntimeError("mkfs.ext4 失败: " + r.stdout)
    dev = run(["losetup", "--find", "--show", img]).stdout.strip()
    loops.append(dev)
    return img, dev


def read_log():
    try:
        with open(LOG, "r", errors="replace") as f:
            return f.read()
    except FileNotFoundError:
        return ""


def wait_log(substr, timeout=8.0):
    t0 = time.time()
    while time.time() - t0 < timeout:
        if substr in read_log():
            return
        time.sleep(0.05)
    raise AssertionError("等待日志超时: %r\n--- 最后日志 ---\n%s" % (substr, read_log()[-3000:]))


def assert_log_has(substr):
    txt = read_log()
    assert substr in txt, "日志缺少 %r\n--- 日志 ---\n%s" % (substr, txt[-3000:])


def assert_log_lacks(substr):
    txt = read_log()
    assert substr not in txt, "日志不应出现 %r\n--- 日志 ---\n%s" % (substr, txt[-3000:])


def start_server():
    global proc, lf
    with open(LOG, "w") as f:
        f.truncate(0)
    lf = open(LOG, "ab")
    proc = subprocess.Popen([BIN, "-c", CFG], stdout=lf, stderr=subprocess.STDOUT, cwd=BASE_DIR)
    t0 = time.time()
    while time.time() - t0 < 10:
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
    # 等 HTTP 可用
    t0 = time.time()
    while time.time() - t0 < 5:
        try:
            tok = login()
            if tok:
                return tok
        except Exception:
            pass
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


def phase(name):
    print("\n=== %s ===" % name, flush=True)


def touch(path, content="x"):
    with open(path, "w") as f:
        f.write(content)


def main():
    global proc, lf
    if os.path.exists(BASE_DIR):
        # 清理上次失败留下的挂载
        if is_mounted(ROOT):
            umount(ROOT)
        shutil.rmtree(BASE_DIR, ignore_errors=True)
    os.makedirs(BASE_DIR)
    os.makedirs(ROOT)
    os.makedirs(D2)
    with open(CFG, "w") as f:
        f.write("\n".join([
            "roots:",
            "  - " + ROOT,
            "account: admin",
            "password: admin",
            "jwtSecret: mountsnap-test-secret",
            "listen: 127.0.0.1:%d" % PORT,
            "static_dir: " + os.path.join(BASE_DIR, "static"),
            "watch: true",
            "mountCheckInterval: 1",
            "rootConfigPath: " + os.path.join(BASE_DIR, "root-types.yaml"),
            "snapshotPath: " + os.path.join(BASE_DIR, "index.db"),
            "snapshotInterval: 0",
            "historyEnabled: false",
            "cacheTtlSecs: 0",
            "threads: 2",
            "compactCheckMs: 60000",
        ]) + "\n")

    img1, dev1 = make_disk("disk1.img", 16)
    img2, dev2 = make_disk("disk2.img", 24)
    print("disks:", dev1, img1, "/", dev2, img2)

    # 盘 1 内容
    mount(dev1, ROOT)
    os.makedirs(os.path.join(ROOT, "docs"), exist_ok=True)
    touch(os.path.join(ROOT, "alpha.txt"), "alpha on disk1")
    touch(os.path.join(ROOT, "docs", "needle-same.txt"), "needle on disk1")
    umount(ROOT)

    # 盘 2 内容
    mount(dev2, D2)
    os.makedirs(os.path.join(D2, "docs"), exist_ok=True)
    touch(os.path.join(D2, "beta.txt"), "beta on disk2")
    touch(os.path.join(D2, "docs", "needle-new.txt"), "new disk needle")
    umount(D2)

    try:
        phase("阶段 1：盘1已挂载，首次启动生成快照与 rootdev")
        mount(dev1, ROOT)
        tok = start_server()
        names = wait_files(tok, expect=("alpha.txt", "needle-same.txt"))
        print("阶段1 列表:", names)
        assert_log_has("首次建库")
        roots_yaml = open(os.path.join(BASE_DIR, "root-types.yaml"), encoding="utf-8").read()
        print("root-types.yaml:\n" + roots_yaml.strip())
        assert "mount" in roots_yaml
        stop_server()
        snap = os.path.join(BASE_DIR, "index.db")
        rdev = os.path.join(BASE_DIR, "rootdev.json")
        assert os.path.getsize(snap) > 500, "快照太小"
        assert os.path.exists(rdev), "rootdev.json 未生成"
        print("快照大小: %d，rootdev: %s" % (os.path.getsize(snap), open(rdev).read().strip()))

        phase("准备：卸盘、底层目录放标记、盘1离线新增文件")
        umount(ROOT)
        touch(os.path.join(ROOT, "underlying-marker.txt"), "underlying normal dir, must NOT be indexed")
        mount(dev1, D2)
        touch(os.path.join(D2, "offline-sneak.txt"), "added offline, snapshot doesn't know it")
        umount(D2)

        phase("阶段 2：启动时盘1未挂载 → 保留快照节点（不扫底层目录）")
        tok = start_server()
        names = wait_files(tok, expect=("alpha.txt", "needle-same.txt"),
                           absent=("underlying-marker.txt", "offline-sneak.txt"))
        print("阶段2 列表:", names)
        assert_log_has("快照加载成功")
        assert_log_has("沿用快照节点")
        assert_log_lacks("清空重扫")

        phase("阶段 3：同盘挂回 → 只重挂监听（不读盘）")
        mount(dev1, ROOT)
        wait_log("挂载点恢复，仅重挂监听（未读盘）", timeout=8)
        wait_log("监听已重挂", timeout=8)
        assert_log_lacks("清空重扫")
        # offline-sneak 在挂载前就存在于盘1；未重扫意味着索引里不应立刻出现
        time.sleep(0.4)
        names = list_files(tok)
        print("重挂后（未重扫）列表:", names)
        assert "offline-sneak.txt" not in names, "同盘恢复不应读盘重扫"
        # 重挂监听确实生效：重挂后新建文件能被 inotify 索引
        touch(os.path.join(ROOT, "remount-new.txt"), "created after remount")
        names = wait_files(tok, expect=("remount-new.txt", "alpha.txt"))
        print("重挂后新建文件可见:", names)

        phase("阶段 4：运行中卸盘再挂盘2 → 身份不符，清空重扫")
        umount(ROOT)
        wait_log("索引冻结等恢复", timeout=8)
        assert_log_has("IN_UNMOUNT")
        mount(dev2, ROOT)
        wait_log("挂载点恢复但身份不符（换盘），清空重扫", timeout=8)
        wait_log("监听已重挂", timeout=8)
        names = wait_files(tok, expect=("beta.txt", "needle-new.txt"),
                           absent=("alpha.txt", "remount-new.txt", "offline-sneak.txt",
                                   "underlying-marker.txt", "needle-same.txt"))
        print("换盘重扫后列表:", names)
        touch(os.path.join(ROOT, "newdisk-new.txt"), "created on disk2")
        names = wait_files(tok, expect=("newdisk-new.txt", "beta.txt"))
        print("换盘后新建文件可见:", names)

        stop_server()
        print("\nRESULT: ALL PASS")
        return 0
    except Exception as e:
        print("\nRESULT: FAIL: %s" % e, flush=True)
        print("--- sfsd 日志尾部 ---\n" + read_log()[-4000:], flush=True)
        return 1
    finally:
        try:
            stop_server()
        except Exception as e:
            print("stop_server cleanup error:", e)
        try:
            umount(ROOT)
            umount(D2)
        except Exception as e:
            print("umount cleanup error:", e)
        for d in list(loops):
            subprocess.run(["losetup", "-d", d], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        print("\ncleanup: umount ROOT/D2, detach", " ".join(loops))


if __name__ == "__main__":
    sys.exit(main())
