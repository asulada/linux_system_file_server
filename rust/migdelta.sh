#!/bin/bash
# 迁移读 Go 增量段：干净起一份 Go → 改文件 → SIGTERM 让 Go 写 DLTGO001 → sfs_migrate 读基线+增量
set -u
D=/opt/sfs-run/mig4
mkdir -p $D/root/甲 $D/root/乙
echo h1 > $D/root/甲/旧文件.txt
mountpoint -q $D/root || mount --bind $D/root $D/root
cd $D
rm -rf index.db* index.wal* index.rust.db* roots.dev logs
cat > go.yaml <<'EOF'
log:
  isstdout: true
dumpPath: ./index.db
walPath: ./index.wal
roots:
  - /opt/sfs-run/mig4/root
account: admin
password: admin
jwtSecret: dsh-test-secret
EOF
setsid /opt/sfs-run/sfs-final > go.log 2>&1 &
sleep 5
echo h2 > root/乙/新增文件.txt
echo h3 > root/乙/再新增.txt
sleep 2
echo "=== 退出前"
ls -l index.db index.wal 2>/dev/null | awk '{print $5, $9}'
ps -ef | grep '[s]fs-final' | awk '{print $2}' | xargs -r kill -TERM
sleep 4
echo "=== 退出后（应出现 index.db.0.delta）"
ls -l index.db index.db.*.delta index.wal 2>/dev/null | awk '{print $5, $9}'
grep -E '退出|增量|delta' go.log | tail -3
echo "=== 迁移（读基线 + 增量）"
/opt/sfs-rust/rust/target/release/sfs_migrate --go ./index.db --root $D/root --out ./index.rust.db 2>&1 | tail -4
echo "=== 迁移后搜索"
printf 'roots:\n  - %s/root\naccount: admin\npassword: admin\njwtSecret: dsh-test-secret\nlisten: 0.0.0.0:19125\nstatic_dir: /opt/sfs-run/static\nwatch: false\nsnapshotPath: ./index.rust.db\nwalPath: ./index.rust.wal\nsnapshotInterval: 0\n' "$D" > rs.yaml
setsid /opt/sfs-rust/rust/target/release/sfsd -c rs.yaml > rs.log 2>&1 &
sleep 2
head -2 rs.log
T=$(curl -s http://127.0.0.1:19125/filess/login -d '{"name":"admin","pwd":"admin"}' | sed -n 's/.*"data":"\([^"]*\)".*/\1/p')
for k in 旧文件 新增文件 再新增; do
  r=$(curl -s http://127.0.0.1:19125/filess/search -H "token: $T" -H 'Content-Type: application/json' -d "{\"key\":[\"$k\"],\"limit\":3}" | sed -n 's/.*"total":\([0-9]*\).*/\1/p')
  echo "rs $k=$r"
done
