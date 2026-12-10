#!/bin/bash
# 快照冷启动 / 热启动对拍：时长、总量、首屏一致性、异常回退
cd /opt/sfs-run || exit 1
BIN=/opt/sfs-rust/rust/target/release/sfsd
YAML=/opt/sfs-run/rs-snap.yaml
SNAP=/opt/sfs-run/rs-snap/index.db
TOKEN=""; READY_MS=0
KW=(合同 报告 台账 xlsx 部 部门000)

wait_ready() {   # 设全局 TOKEN / READY_MS（别用 $(...) 调它，会吃掉赋值）
  local t0=$(date +%s%N) r
  for i in $(seq 1 4000); do
    r=$(curl -s -m 2 -X POST 127.0.0.1:19107/filess/login \
      -H "Content-Type: application/json" -d '{"name":"admin","pwd":"admin"}')
    TOKEN=$(echo "$r" | jq -r '.data // empty' 2>/dev/null)
    if [ -n "$TOKEN" ]; then
      READY_MS=$(( ($(date +%s%N) - t0) / 1000000 )); return 0
    fi
    sleep 0.05
  done
  READY_MS=-1; return 1
}

tot() { curl -s -X POST 127.0.0.1:19107/filess/search -H "token: $TOKEN" \
  -H "Content-Type: application/json" -d "{\"key\":[\"$1\"],\"offset\":0,\"limit\":1}" \
  | jq -r '.data.total // "ERR"'; }

firstpage() { curl -s -X POST 127.0.0.1:19107/filess/search -H "token: $TOKEN" \
  -H "Content-Type: application/json" -d "{\"key\":[\"$1\"],\"offset\":0,\"limit\":20}" \
  | jq -r '.data.results[]? | "\(.id)\t\(.name)"'; }

stop_srv() { pkill -f "sfsd -c $YAML" 2>/dev/null; sleep 0.8; }

run_round() {   # $1 = 标签
  : > /tmp/snap.log
  setsid nohup $BIN -c $YAML >> /tmp/snap.log 2>&1 &
  if wait_ready; then echo "[$1] 到首登可用: ${READY_MS}ms"; else echo "[$1] 起不来"; fi
  grep -E "快照|索引就绪" /tmp/snap.log | head -4 | sed 's/^/    /'
  for k in "${KW[@]}"; do printf "    %-8s %s\n" "$k" "$(tot "$k")"; done
  firstpage 部门000 > /tmp/$1.page
  ls -l $SNAP 2>/dev/null | awk '{print "    快照:", $5, "字节"}'
}

stop_srv
echo "===== A. 冷启动（无快照，全量扫盘） ====="
rm -f $SNAP $SNAP.tmp
run_round cold
stop_srv
echo "===== B. 热启动（有快照，跳过扫盘） ====="
run_round hot
stop_srv
echo "===== C. 首屏 20 条对比（部门000） ====="
if diff -q /tmp/cold.page /tmp/hot.page >/dev/null; then
  echo "    逐行一致（$(wc -l < /tmp/cold.page) 行）"
else
  echo "    不一致:"; diff /tmp/cold.page /tmp/hot.page | head
fi
echo "===== D. 快照损坏 → 必须退回扫盘 ====="
head -c 1000000 $SNAP > $SNAP.cut && mv $SNAP.cut $SNAP
run_round corrupt
stop_srv
echo "===== E. 根目录不一致 → 必须退回扫盘 ====="
sed -i 's|^  - .*soak/root$|  - /opt/sfs-run/soak/rootX|' $YAML
run_round rootsmismatch
sed -i 's|^  - .*soak/rootX$|  - /opt/sfs-run/soak/root|' $YAML
stop_srv
grep '^  -' $YAML
echo DONE
