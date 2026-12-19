#!/bin/bash
# 合并验证：maxDeltaFiles=3 时，第 3 份增量后应触发全量合并、删掉所有 delta
set -u
cd /opt/sfs-run/mig2 || exit 1
ps -ef | grep '[s]fsd' | awk '{print $2}' | xargs -r kill
sleep 1
rm -f index.rust.wal* index.rust.db.*.delta
cat > mg.yaml <<'EOF'
roots:
  - /opt/sfs-run/mig2/root
account: admin
password: admin
jwtSecret: dsh-test-secret
listen: 0.0.0.0:19123
static_dir: /opt/sfs-run/static
watch: true
watch_debounce_ms: 200
snapshotPath: ./index.rust.db
walPath: ./index.rust.wal
snapshotInterval: 2
deltaMergeRatio: 4
maxDeltaFiles: 3
EOF
setsid /opt/sfs-rust/rust/target/release/sfsd -c mg.yaml > mg.log 2>&1 &
sleep 2
for i in 1 2 3 4 5 6; do
  echo x > "root/合并$i.txt"
  sleep 3
done
echo "=== files"
ls -l index.rust.db index.rust.db.*.delta 2>/dev/null | awk '{print $5, $9}'
echo "=== log"
grep -E 'checkpoint|合并|全量|增量段' mg.log | tail -8
