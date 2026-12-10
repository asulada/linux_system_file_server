#!/bin/bash
# 202k 语料：Go 退出时写增量段（脏节点少），再用 sfs_migrate 读「基线 + 增量」
set -u
cd /opt/sfs-run/mig || exit 1
rm -f index.db.*.delta index.rust.db*
setsid /opt/sfs-run/sfs-final > go2.log 2>&1 &
sleep 12
echo x > /opt/sfs-run/soak/root/部门000/迁移增量探针1.txt
echo y > /opt/sfs-run/soak/root/部门001/迁移增量探针2.txt
sleep 3
ps -ef | grep '[s]fs-final' | awk '{print $2}' | xargs -r kill -TERM
sleep 6
echo "=== Go 产物"
ls -l index.db index.db.*.delta index.wal 2>/dev/null | awk '{print $5, $9}'
grep -E '增量|全量|Checkpoint' go2.log | tail -3
echo "=== 迁移"
/opt/sfs-rust/rust/target/release/sfs_migrate --go ./index.db --root /opt/sfs-run/soak/root --out ./index.rust.db 2>&1 | tail -4
echo "=== 迁移后搜索（探针应=1）"
ps -ef | grep '[s]fsd' | awk '{print $2}' | xargs -r kill
sleep 1
setsid /opt/sfs-rust/rust/target/release/sfsd -c rs.yaml > rs2.log 2>&1 &
sleep 3
head -2 rs2.log
T=$(curl -s http://127.0.0.1:19121/filess/login -d '{"name":"admin","pwd":"admin"}' | sed -n 's/.*"data":"\([^"]*\)".*/\1/p')
for k in 迁移增量探针1 迁移增量探针2 部 台账; do
  r=$(curl -s http://127.0.0.1:19121/filess/search -H "token: $T" -H 'Content-Type: application/json' -d "{\"key\":[\"$k\"],\"limit\":1}" | sed -n 's/.*"total":\([0-9]*\).*/\1/p')
  echo "rs $k=$r"
done
