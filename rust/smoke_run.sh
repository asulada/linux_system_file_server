set -e
cd /opt/sfs-run
rm -rf smk; mkdir -p smk/src/d1 smk/root
mount --bind /opt/sfs-run/smk/src /opt/sfs-run/smk/root
# 语料：smoke.py 期望根目录下能搜到 2 份「报表」
mkdir -p smk/root/d1 "smk/root/甲部门"
# 名字里带「报表」的正好两份：smoke 断言 total==2、不传 limit 时 offset==2
echo 1 > "smk/root/d1/报表_2021.xlsx"
echo 3 > "smk/root/d1/合同_a.docx"
echo 4 > "smk/root/甲部门/季度报表.xlsx"
echo 5 > "smk/root/甲部门/台账_2025.xlsx"
# 静态目录：有 index.html 才不会 404（smoke 要求响应体 > 200 字节）
rm -rf smk-static; mkdir -p smk-static
{
  echo '<!doctype html><html><head><meta charset="utf-8"><title>sfs</title></head><body>'
  echo '<div id="app">system file server 前端占位页，仅用于冒烟测试静态托管（内容需超过 200 字节）。'
  echo '占位文本重复若干次以凑长度：aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa'
  echo 'bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb'
  echo '</div></body></html>'
} > smk-static/index.html
echo 'console.log("static ok");' > smk-static/app.js
cat > gosmk.yaml <<'Y'
roots: ["/opt/sfs-run/smk/root"]
listen: "127.0.0.1:9191"
static_dir: "/opt/sfs-run/smk-static"
account: admin
password: admin
jwtSecret: s
snapshotPath: "/opt/sfs-run/smk.db"
walPath: "/opt/sfs-run/smk.db.wal"
historyEnabled: true
historyPath: "/opt/sfs-run/smk-hist.db"
checkpointAt: "04:00"
Y
rm -f smk.db smk.db.* smk-hist.db
cp /opt/sfs-rust/rust/target/release/sfsd ./sfs_smk
./sfs_smk -c gosmk.yaml > smk.out 2>&1 &
echo $! > smk.pid
sleep 3
python3 smoke.py http://127.0.0.1:9191 /opt/sfs-run/smk/root 2>&1 | tail -22
kill -9 $(cat smk.pid)
