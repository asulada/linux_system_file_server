#!/bin/bash
# 验证 ②：让对账忙起来（一次新增 6 万个），趁它在忙时再灌 2 万个，
# 超出内核队列上限 16384，逼出 inotify 溢出，观察是否由后台线程重建。
set -u
R=/opt/sfs-run/ovf3/root
B=http://127.0.0.1:19135
S=/opt/sfs-rust/rust/target/release/sfsd
pkill -f "ovf3/s.yaml" 2>/dev/null || true
sleep 1
umount -l $R 2>/dev/null || true
rm -rf /opt/sfs-run/ovf3; mkdir -p $R
mount --bind $R $R
cd /opt/sfs-run/ovf3
cat > ./s.yaml <<'YAML'
roots:
  - /opt/sfs-run/ovf3/root
account: admin
password: admin123
jwtSecret: k
listen: 127.0.0.1:19135
watch: true
watch_debounce_ms: 300
snapshotPath: /opt/sfs-run/ovf3/index.db
walPath: /opt/sfs-run/ovf3/index.db.wal
snapshotInterval: 0
YAML
for i in $(seq 1 100); do : > $R/f$i.txt; done
$S -c ./s.yaml > ./log.txt 2>&1 &
PID=$!
sleep 6
TOK=$(curl -s -XPOST $B/filess/login -d '{"name":"admin","pwd":"admin123"}' | python3 -c 'import sys,json;print(json.load(sys.stdin)["data"])')
echo "=== 起始：$(grep -o '索引就绪：[0-9]* 节点' ./log.txt)"
for i in $(seq 1 60000); do : > $R/a$i.txt; done
sleep 2; echo "=== 第一批 60000 写完并等对账开工，再灌 20000"
for i in $(seq 1 20000); do : > $R/b$i.txt; done
T2=$(date +%s%N)
curl -s -o /dev/null -XPOST $B/filess/search -H "token: $TOK" -d '{"key":["txt"],"limit":1}'
T3=$(date +%s%N)
echo "=== 灌完后 1 次查询 $(((${T3}-${T2})/1000000))ms"
for i in 1 2 3 4 5 6 7 8; do
  sleep 3
  N=$(curl -s -XPOST $B/filess/search -H "token: $TOK" -d '{"key":["txt"],"limit":1}' | python3 -c 'import sys,json;print(json.load(sys.stdin)["data"]["total"])')
  echo "t=${i}x3s 索引总数 $N  RSS $(awk '/VmRSS/{print $2}' /proc/$PID/status)kB"
done
echo "=== 日志"; grep -E "溢出|全量重建|补一轮|增量更新" ./log.txt | head -40
echo "=== 盘上文件数 $(ls $R | wc -l)"
kill $PID 2>/dev/null || true
umount -l $R 2>/dev/null || true
