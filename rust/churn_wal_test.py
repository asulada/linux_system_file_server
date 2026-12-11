import os, time, subprocess, sys

root = sys.argv[2] if len(sys.argv) > 2 else "/opt/sfs-run/t10/root/c"
os.makedirs(root, exist_ok=True)
for f in os.listdir(root):
    os.unlink(os.path.join(root, f))

pid = open(sys.argv[1] if len(sys.argv) > 1 else "/opt/sfs-run/sfsd.pid").read().strip()

def cpu():
    with open(f"/proc/{pid}/stat") as fh:
        p = fh.read().split()
    return (int(p[13]) + int(p[14])) / os.sysconf("SC_CLK_TCK")

def rss():
    with open(f"/proc/{pid}/status") as fh:
        for line in fh:
            if line.startswith("VmRSS"):
                return int(line.split()[1])

c0 = cpu()
t0 = time.time()
n = 0
dur = 20.0
while time.time() - t0 < dur:
    for _ in range(50):
        n += 1
        with open(os.path.join(root, f"f{n}.txt"), "w") as fh:
            fh.write("x" * 8)
    time.sleep(0.010)
el = time.time() - t0
time.sleep(2)
c1 = cpu()
print(f"created {n} files in {el:.1f}s = {n/el:.0f}/s")
print(f"sfsd cpu {c1-c0:.1f}s over {el:.1f}s = {(c1-c0)/el*100:.0f}% of one core")
print(f"sfsd cpu per file = {(c1-c0)/n*1000:.3f}ms")
print(f"RSS {rss()} KB")
wal = sys.argv[3] if len(sys.argv) > 3 else "/opt/sfs-run/t10.db.wal"
print("WAL", os.path.getsize(wal) if os.path.exists(wal) else None)
