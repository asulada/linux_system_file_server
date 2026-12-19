#!/bin/bash
# 增量段（index.db.N.delta）端到端验证：改文件 → checkpoint 封存 → 重启重放
set -u
cd /opt/sfs-run/mig2 || exit 1
ps -ef | grep '[s]fsd' | awk '{print $2}' | xargs -r kill
sleep 1
rm -f index.rust.wal* index.rust.db.*.delta
cat > dl.yaml <<'EOF'
roots:
  - /opt/sfs-run/mig2/root
account: admin
password: admin
jwtSecret: dsh-test-secret
listen: 0.0.0.0:19123
static_dir: /opt/sfs-run/static
watch: true
watch_debounce_ms: 300
snapshotPath: ./index.rust.db
walPath: ./index.rust.wal
snapshotInterval: 5
deltaMergeRatio: 4
EOF
setsid /opt/sfs-rust/rust/target/release/sfsd -c dl.yaml > dl.log 2>&1 &
sleep 2
echo a > root/部门A/新增甲.txt
echo b > root/新增乙.txt
sleep 8
echo "=== files"
ls -l index.rust.db* index.rust.wal* 2>/dev/null
echo "=== log"
grep -E 'checkpoint|增量|封存|快照|重放' dl.log | tail -8
echo "=== 重启后能否搜到新文件"
ps -ef | grep '[s]fsd' | awk '{print $2}' | xargs -r kill
sleep 2
setsid /opt/sfs-rust/rust/target/release/sfsd -c dl.yaml > dl2.log 2>&1 &
sleep 3
head -6 dl2.log
T=$(curl -s http://127.0.0.1:19123/filess/login -d '{"name":"admin","pwd":"admin"}' | sed -n 's/.*"data":"\([^"]*\)".*/\1/p')
for k in 新增甲 新增乙; do
  r=$(curl -s http://127.0.0.1:19123/filess/search -H "token: $T" -H 'Content-Type: application/json' -d "{\"key\":[\"$k\"],\"limit\":3}" | sed -n 's/.*"total":\([0-9]*\).*/\1/p')
  echo "rs $k=$r"
done
