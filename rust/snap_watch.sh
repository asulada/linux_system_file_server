#!/bin/bash
# 快照 + 定时落盘：改文件后等自动落盘，重启走快照也要看得见改动
cd /opt/sfs-run || exit 1
BIN=/opt/sfs-rust/rust/target/release/sfsd
YAML=/opt/sfs-run/rs-autosave.yaml
SNAP=/opt/sfs-run/rs-snap/auto.db
PORT=19109
TOKEN=""

wait_ready() {
  local r
  for i in $(seq 1 600); do
    r=$(curl -s -m 2 -X POST 127.0.0.1:$PORT/filess/login \
      -H "Content-Type: application/json" -d '{"name":"admin","pwd":"admin"}')
    TOKEN=$(echo "$r" | jq -r '.data // empty' 2>/dev/null)
    [ -n "$TOKEN" ] && return 0
    sleep 0.1
  done
  return 1
}
tot() { curl -s -X POST 127.0.0.1:$PORT/filess/search -H "token: $TOKEN" \
  -H "Content-Type: application/json" -d "{\"key\":[\"$1\"],\"offset\":0,\"limit\":1}" | jq -r '.data.total // "ERR"'; }
stop_srv() { pkill -f "sfsd -c $YAML" 2>/dev/null; sleep 1; }

rm -f $SNAP
stop_srv
: > /tmp/auto.log
setsid nohup $BIN -c $YAML >> /tmp/auto.log 2>&1 &
wait_ready || { echo "起不来"; exit 1; }
echo "首轮 快照关键字: $(tot 快照探针)"
mkdir -p /opt/sfs-run/soak/root/快照探针
echo hi > /opt/sfs-run/soak/root/快照探针/快照探针文件.txt
sleep 3
echo "写入后 快照关键字: $(tot 快照探针)"
echo "等定时落盘（snapshotInterval=2s）..."
sleep 4
grep -E "定时落盘|快照" /tmp/auto.log | tail -3 | sed 's/^/    /'
ls -l $SNAP 2>/dev/null | awk '{print "    快照:", $5, "字节"}'
stop_srv

echo "--- 重启（应走快照，且看到刚建的文件）---"
: > /tmp/auto2.log
setsid nohup $BIN -c $YAML >> /tmp/auto2.log 2>&1 &
wait_ready || { echo "起不来"; exit 1; }
grep -E "快照加载成功|索引就绪" /tmp/auto2.log | sed 's/^/    /'
echo "重启后 快照关键字: $(tot 快照探针)"
stop_srv
rm -rf /opt/sfs-run/soak/root/快照探针
echo DONE
