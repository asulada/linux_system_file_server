set -e
rm -rf /opt/sfs-run/t10; mkdir -p /opt/sfs-run/t10/src/c /opt/sfs-run/t10/root
mount --bind /opt/sfs-run/t10/src /opt/sfs-run/t10/root
cat > /opt/sfs-run/go10.yaml <<'Y'
roots: ["/opt/sfs-run/t10/root"]
listen: "127.0.0.1:9190"
static_dir: "/opt/sfs-rust/rust"
account: admin
password: admin
jwtSecret: s
snapshotPath: "/opt/sfs-run/t10.db"
walPath: "/opt/sfs-run/t10.db.wal"
walMaxBytes: 16777216
checkpointAt: "04:00"
Y
cp /opt/sfs-rust/rust/target/release/sfsd /opt/sfs-run/sfsd10
cd /opt/sfs-run
rm -f t10.db t10.db.*
./sfsd10 -c go10.yaml > t10.out 2>&1 &
echo $! > t10.pid
sleep 3
python3 /opt/sfs-run/churn_wal_test.py /opt/sfs-run/t10.pid
echo "== tail log"
tail -3 t10.out
kill -9 $(cat t10.pid)
