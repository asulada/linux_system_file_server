#!/bin/bash
set -e
R=/opt/sfs-run/churn/root
B=http://127.0.0.1:19129
pkill -f "churn/s.yaml" 2>/dev/null || true
sleep 1
umount -l $R 2>/dev/null || true
rm -rf /opt/sfs-run/churn; mkdir -p $R
for i in $(seq 1 4000); do : > $R/f$i.txt; done
mount --bind $R $R
cd /opt/sfs-run/churn
cat > ./s.yaml <<'YAML'
roots:
  - /opt/sfs-run/churn/root
account: admin
password: admin123
jwtSecret: k
listen: 127.0.0.1:19129
watch: true
watch_debounce_ms: 300
snapshotPath: /opt/sfs-run/churn/index.db
walPath: /opt/sfs-run/churn/index.db.wal
snapshotInterval: 0
YAML
/opt/sfs-rust/rust/target/release/sfsd -c ./s.yaml > ./log.txt 2>&1 &
PID=$!
sleep 6
TOK=$(curl -s -XPOST $B/filess/login -d '{"name":"admin","pwd":"admin123"}' | python3 -c 'import sys,json;print(json.load(sys.stdin)["data"])')
echo "=== warm RSS $(awk '/VmRSS/{print $2}' /proc/$PID/status)kB  $(grep -o '索引就绪：[0-9]* 节点' ./log.txt)"
T0=$(date +%s%N)
for i in $(seq 1 40); do curl -s -o /dev/null -XPOST $B/filess/delete -H "token: $TOK" -d "{\"path\":\"$R/f$i.txt\"}"; done
T1=$(date +%s%N)
echo "=== 40 次 HTTP 删除：总计 $(((${T1}-${T0})/1000000))ms，平均 $(((${T1}-${T0})/1000000/40))ms/次"
for i in $(seq 1 400); do : > $R/c$i.txt; done
sleep 1
for i in $(seq 1000 2999); do rm -f $R/f$i.txt; done
sleep 2
echo "=== churn 后 RSS $(awk '/VmRSS/{print $2}' /proc/$PID/status)kB"
for s in 20 40 60 80 100; do sleep 20; echo "t=${s}s RSS=$(awk '/VmRSS/{print $2}' /proc/$PID/status)kB"; done
echo "=== 回收日志"; grep -E "墓碑回收|增量更新" ./log.txt | tail -6
echo "=== txt 总数 rs=$(curl -s -XPOST $B/filess/search -H "token: $TOK" -d '{"key":["txt"],"limit":1}' | python3 -c 'import sys,json;print(json.load(sys.stdin)["data"]["total"])')"
kill $PID 2>/dev/null || true
umount -l $R 2>/dev/null || true
