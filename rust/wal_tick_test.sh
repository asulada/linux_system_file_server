set -e
umount /opt/t1/wal 2>/dev/null || true
rm -rf /opt/t1; mkdir -p /opt/t1/src /opt/t1/wal
mount --bind /opt/t1/src /opt/t1/wal
cat > /opt/t1/go.yaml <<'Y'
roots: ["/opt/t1/wal"]
listen: "127.0.0.1:9101"
static_dir: "/opt/sfs-rust/rust"
account: x
password: y
jwtSecret: k
snapshotPath: "/opt/t1/index.db"
walPath: "/opt/t1/index.db.wal"
walMaxBytes: 16777216
checkpointAt: "03:00"
Y
B=/opt/sfs-rust/rust/target/release/sfsd
$B -c /opt/t1/go.yaml > /opt/t1/run.log 2>&1 &
PID=$!
sleep 2.5
echo "--- 启动后 WAL=$(stat -c %s /opt/t1/index.db.wal 2>/dev/null || echo 无)"
echo hello > /opt/t1/wal/only.txt
sleep 0.3
echo "--- 建 1 个文件、只等 0.3s（无后续事件）：WAL=$(stat -c %s /opt/t1/index.db.wal)"
kill -9 $PID; sleep 0.5
$B -c /opt/t1/go.yaml > /opt/t1/run2.log 2>&1 &
PID2=$!
sleep 2.5
grep -E "快照|重放|索引就绪" /opt/t1/run2.log
TOK=$(curl -s -d '{"name":"x","pwd":"y"}' http://127.0.0.1:9101/filess/login | sed 's/.*"token":"\([^"]*\)".*/\1/')
curl -s -H "token: $TOK" -d '{"key":["only"]}' http://127.0.0.1:9101/filess/search | head -c 240; echo
kill -9 $PID2
