#!/usr/bin/env python3
"""重建确定性语料：/tmp/cmp/root 下 40 个目录，各 26 个文件 + 1 个子目录（子目录里 10 个文件），
文件名由中文关键词池组合，大小 20~60 字节，mtime 逐条递增且互不相同。"""
import os, random, shutil

ROOT = "/tmp/cmp/root"
WORDS = ["报告", "合同", "台账", "明细", "供应商", "会议纪要", "截图", "日志", "汇总", "设备清单",
         "预算", "发票", "章程", "方案", "清单", "记录", "模板", "通知", "批复", "验收",
         "Final", "mp4", "2021", "2023", "xlsx", "doc", "pdf", "zip"]
EXTS = ["doc", "xlsx", "pdf", "txt", "md"]

if os.path.isdir(ROOT):
    shutil.rmtree(ROOT)
os.makedirs(ROOT)

random.seed(20261209)
t = 1793400000
paths = []
for i in range(40):
    d = os.path.join(ROOT, f"d{i:02d}")
    os.makedirs(d)
    for j in range(260):
        w1 = random.choice(WORDS)
        w2 = random.choice(WORDS)
        n = f"{w1}{w2}{random.randint(0, 999)}_{random.choice(['纪要', '清单', '制度', '通知'])}.{random.choice(EXTS)}"
        p = os.path.join(d, n)
        with open(p, "wb") as f:
            f.write(b"x" * random.randint(20, 60))
        paths.append(p)
    sd = os.path.join(d, f"子目录{i % 10}")
    os.makedirs(sd)
    for j in range(10):
        n = f"{random.choice(WORDS)}{random.randint(0, 999)}.{random.choice(EXTS)}"
        p = os.path.join(sd, n)
        with open(p, "wb") as f:
            f.write(b"y" * random.randint(20, 60))
        paths.append(p)

allp = []
for dp, dns, fns in os.walk(ROOT):
    allp.append(dp)
    for dn in dns:
        allp.append(os.path.join(dp, dn))
    for fn in fns:
        allp.append(os.path.join(dp, fn))
allp.sort()
t = 1793400000
for p in allp:
    t += 37 + random.randint(0, 40)
    os.utime(p, (t, t))
print("语料重建完成：节点", len(allp), "文件", len(paths))
