set -e
rm -rf /opt/sfs-run/t9; mkdir -p /opt/sfs-run/t9/src/r1 /opt/sfs-run/t9/root
mount --bind /opt/sfs-run/t9/src /opt/sfs-run/t9/root
echo a > /opt/sfs-run/t9/root/r1/seed.txt
cat > /opt/sfs-run/go9.yaml <<'Y'
roots: ["/opt/sfs-run/t9/root"]
listen: "127.0.0.1:9189"
static_dir: "/opt/sfs-rust/rust"
account: admin
password: admin
jwtSecret: s
snapshotPath: "/opt/sfs-run/t9.db"
walPath: "/opt/sfs-run/t9.db.wal"
walMaxBytes: 16777216
checkpointAt: "04:00"
Y
cp /opt/sfs-rust/rust/target/release/sfsd /opt/sfs-run/sfsd9
cd /opt/sfs-run
rm -f t9.db t9.db.*
./sfsd9 -c go9.yaml > t9.out 2>&1 &
echo $! > t9.pid
sleep 3
for i in 1 2 3 4 5; do echo x > /opt/sfs-run/t9/root/r1/kill9_$i.txt; done
sleep 2
echo "== wal size after burst: $(stat -c%s t9.db.wal)"
kill -9 $(cat t9.pid); sleep 1
./sfsd9 -c go9.yaml > t9b.out 2>&1 &
echo $! > t9b.pid
sleep 3
echo "== restart:"
grep -E "WAL 重放|索引就绪" t9b.out | tail -3
kill -9 $(cat t9b.pid)
echo "== wal size after replay+checkpoint: $(stat -c%s t9.db.wal)"
