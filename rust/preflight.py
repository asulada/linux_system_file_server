#!/usr/bin/env python3
"""上线前配置核对：每个 root 按 root-types.yaml 的 mount/normal 检查，static_dir 必须含 index-go.html 或 index.html。

root-types.yaml 默认在 go.yaml 同目录（sfsd 首次启动生成），也可用 go.yaml 的
rootConfigPath 指定。没有记录的 root 按 sfsd 首次启动的识别规则检查：在挂载盘上算
mount，否则算 normal。不改任何配置，只打印 PASS/FAIL；任一项 FAIL 退出码 2。
"""
import os
import re
import sys


def parse_cfg(path):
    roots = []
    static_dir = None
    root_config_path = None
    in_roots = False
    with open(path, "r", encoding="utf-8") as fh:
        for raw in fh:
            line = raw.split("#", 1)[0].rstrip()
            if not line.strip():
                continue
            if re.match(r"^roots\s*:", line):
                in_roots = True
                val = line.split(":", 1)[1].strip()
                if val.startswith("[") and val.endswith("]"):
                    roots += [x.strip().strip("'\"") for x in val[1:-1].split(",") if x.strip()]
                    in_roots = False
                continue
            if in_roots:
                m = re.match(r"^\s+-\s*(.+?)\s*$", line)
                if m:
                    roots.append(m.group(1).strip("'\""))
                    continue
                if line.startswith((" ", "\t")):
                    continue
                in_roots = False
            m = re.match(r"^\s*static_dir\s*:\s*(.+?)\s*$", line)
            if m:
                static_dir = m.group(1).strip("'\"")
            m = re.match(r"^\s*rootConfigPath\s*:\s*(.+?)\s*$", line)
            if m:
                root_config_path = m.group(1).strip("'\"")
    return roots, static_dir or "main/static", root_config_path


def resolve_root_config(cfg_path, configured):
    if configured:
        if os.path.isabs(configured):
            return configured
        return os.path.normpath(os.path.join(os.path.dirname(os.path.abspath(cfg_path)), configured))
    return os.path.join(os.path.dirname(os.path.abspath(cfg_path)), "root-types.yaml")


def parse_root_modes(path):
    modes = {}
    if not os.path.isfile(path):
        return None
    in_roots = False
    with open(path, "r", encoding="utf-8") as fh:
        for raw in fh:
            line = raw.rstrip("\n")
            stripped = line.strip()
            if not stripped or stripped.startswith("#"):
                continue
            if re.match(r"^roots\s*:", line):
                in_roots = True
                continue
            if in_roots:
                if not line.startswith((" ", "\t")):
                    in_roots = False
                    continue
                if ":" not in stripped:
                    continue
                key, val = stripped.rsplit(":", 1)
                key = key.strip().strip("'\"")
                val = val.split("#", 1)[0].strip().strip("'\"")
                if val in ("mount", "normal"):
                    modes[key] = val
    return modes


def mount_ready(path):
    """与 sfsd is_mount_ready 对齐：路径或其祖先里有非 / 的挂载点。"""
    p = os.path.abspath(path)
    while True:
        if os.path.ismount(p):
            return p != "/"
        parent = os.path.dirname(p)
        if parent == p:
            return False
        p = parent


def main():
    if len(sys.argv) != 2:
        print("用法: preflight.py <go.yaml>")
        return 1
    roots, static_dir, configured = parse_cfg(sys.argv[1])
    mode_path = resolve_root_config(sys.argv[1], configured)
    modes = parse_root_modes(mode_path)
    if modes is not None:
        print("INFO root-types: %s（%d 条）" % (mode_path, len(modes)))
    else:
        print("INFO root-types: %s 尚未生成，首次启动会自动生成" % mode_path)
    bad = False
    if not roots:
        print("FAIL roots: 未配置任何根目录")
        bad = True
    for r in roots:
        if r == "/":
            print("FAIL root %s: / 不算挂载点，也会扫整盘，不能作为 root" % r)
            bad = True
            continue
        if not os.path.isdir(r):
            print("FAIL root %s: 目录不存在" % r)
            bad = True
            continue
        mode = modes.get(r) if modes is not None else None
        auto = ""
        if mode is None:
            mode = "mount" if mount_ready(r) else "normal"
            auto = "（配置里暂无此条，首次启动将自动记为 %s）" % mode
        if mode == "normal":
            print("PASS root %s: 普通路径 normal%s" % (r, auto))
        elif mount_ready(r):
            print("PASS root %s: 挂载盘路径 mount%s" % (r, auto))
        else:
            print("FAIL root %s: 配置为 mount 但当前不是挂载盘，sfsd 会暂不索引%s" % (r, auto))
            bad = True
    idx_go = os.path.join(static_dir, "index-go.html")
    idx = os.path.join(static_dir, "index.html")
    if os.path.isfile(idx_go):
        print("PASS static_dir %s: 存在 index-go.html" % static_dir)
    elif os.path.isfile(idx):
        print("PASS static_dir %s: 存在 index.html" % static_dir)
    else:
        print("FAIL static_dir %s: 缺少 index-go.html / index.html（/ 与 /static/* 会 404）" % static_dir)
        bad = True
    print("PREFLIGHT-%s" % ("FAIL" if bad else "PASS"))
    return 2 if bad else 0


if __name__ == "__main__":
    sys.exit(main())
