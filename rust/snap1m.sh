#!/bin/bash
# 1M 规模快照：冷启动（扫盘+落盘） vs 热启动（加载），总量与首屏对拍
cd /opt/sfs-run || exit 1
BIN=/opt/sfs-rust/rust/target/release/sfsd
YAML=/opt/sfs-run/rs-1m.yaml
SNAP=/opt/sfs-run/rs-snap/index-1m.db
PORT=19108
TOKEN=""; READY_MS=0; PID=0
KW=(合同 报告 台账 xlsx 部 2021 部门000)

wait_ready() {
  local t0=$(date +%s%N) r
  for i in $(seq 1 6000); do
    r=$(curl -s -m 2 -X POST 127.0.0.1:$PORT/filess/login \
      -H "Content-Type: application/json" -d '{"name":"admin","pwd":"admin"}')
    TOKEN=$(echo "$r" | jq -r '.data // empty' 2>/dev/null)
    if [ -n "$TOKEN" ]; then
      READY_MS=$(( ($(date +%s%N) - t0) / 1000000 )); PID=$(pgrep -f "sfsd -c $YAML" | head -1); return 0
    fi
    sleep 0.1
  done
  READY_MS=-1; return 1
}

tot() { curl -s -X POST 127.0.0.1:$PORT/filess/search -H "token: $TOKEN" \
  -H "Content-Type: application/json" -d "{\"key\":[\"$1\"],\"offset\":0,\"limit\":1}" \
  | jq -r '.data.total // "ERR"'; }

firstpage() { curl -s -X POST 127.0.0.1:$PORT/filess/search -H "token: $TOKEN" \
  -H "Content-Type: application/json" -d "{\"key\":[\"$1\"],\"offset\":0,\"limit\":50}" \
  | jq -r '.data.results[]? | "\(.id)\t\(.size)\t\(.path)"'; }

rss() { awk '/VmRSS/{print $2/1024 " MB"}' /proc/$1/status 2>/dev/null; }

stop_srv() { pkill -f "sfsd -c $YAML" 2>/dev/null; sleep 1.5; }

run_round() {
  : > /tmp/snap1m.log
  setsid nohup $BIN -c $YAML >> /tmp/snap1m.log 2>&1 &
  if wait_ready; then echo "[$1] 到首登可用: ${READY_MS}ms   RSS(就绪时): $(rss $PID)"; else echo "[$1] 起不来"; return; fi
  grep -E "快照|索引就绪" /tmp/snap1m.log | head -4 | sed 's/^/    /'
  for k in "${KW[@]}"; do printf "    %-8s %s\n" "$k" "$(tot "$k")"; done
  firstpage 部 > /tmp/$1.page
}

stop_srv
echo "===== A. 1M 冷启动（扫盘 + 写快照） ====="
rm -f $SNAP $SNAP.tmp
run_round cold
ls -l $SNAP 2>/dev/null | awk '{printf "    快照: %.1f MB (%s 字节)\n", $5/1048576, $5}'
stop_srv
echo "===== B. 1M 热启动（加载快照） ====="
run_round hot
stop_srv
echo "===== C. 首屏 50 条对比（部） ====="
if diff -q /tmp/cold.page /tmp/hot.page >/dev/null; then
  echo "    逐行一致（$(wc -l < /tmp/cold.page) 行，含 id/size/path）"
else
  echo "    不一致:"; diff /tmp/cold.page /tmp/hot.page | head -6
fi
echo DONE
