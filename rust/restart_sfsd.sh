#!/bin/bash
# 重启 VM 上的 sfsd（先按端口杀，避免 pkill 误杀 ssh 自身）
fuser -k 19102/tcp 2>/dev/null
sleep 1
cd /tmp/cmp
nohup setsid /opt/sfs-rust/rust/target/release/sfsd -c /tmp/cmp/go.yaml -l 0.0.0.0:19102 > /tmp/cmp/rust2.log 2>&1 < /dev/null &
sleep 4
tail -3 /tmp/cmp/rust2.log
