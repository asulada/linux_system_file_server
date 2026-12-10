set -u
B=http://127.0.0.1:19110
pkill -9 -f "release/sfsd" 2>/dev/null; sleep 1
R=/opt/sfs-run/soak/root
D=/opt/sfs-run/rs-wal
BIN=/opt/sfs-rust/rust/target/release/sfsd
CFG=/opt/sfs-run/rs-wal.yaml
PAT='release/sfsd -c /opt/sfs-run/rs-wal.yaml'
log(){ printf '%s\n' "$*"; }
tot(){ local k=$1; local b=$2; curl -s -m 10 -X POST "$B/filess/search" -H "token: $TOK" -H 'Content-Type: application/json' -d "{\"key\":[\"$k\"],\"limit\":1}" | sed -n 's/.*"total":\([0-9]*\).*/\1/p' | head -1; }
wbytes(){ stat -c %s $D/index.db.wal 2>/dev/null || echo 0; }

rm -rf $D; rm -rf $R/WAL改名 $R/WAL探针
$BIN -c $CFG > /opt/sfs-run/wal-a.log 2>&1 &
sleep 12
TOK=$(curl -s -X POST $B/filess/login -d '{"name":"admin","pwd":"admin"}' | sed -n 's/.*"data":"\([^"]*\)".*/\1/p')
log "== A 冷启动：留下=$(tot 留下 soak) 探针=$(tot 探针 soak) 改名=$(tot 改名 soak)  快照=$(stat -c %s $D/index.db 2>/dev/null)B WAL=$(wbytes)B"

mkdir -p $R/WAL探针; printf a > $R/WAL探针/留下.txt; printf b > $R/WAL探针/要去世.txt
sleep 4
log "== B 建完：探针=$(tot 探针 soak) 留下=$(tot 留下 soak) 要去世=$(tot 要去世 soak) WAL=$(wbytes)B"
rm -f $R/WAL探针/要去世.txt; sleep 4
log "== B 删一个：要去世=$(tot 要去世 soak) 留下=$(tot 留下 soak) WAL=$(wbytes)B"
mv $R/WAL探针 $R/WAL改名; sleep 4
log "== B 改名：探针=$(tot 探针 soak) 改名=$(tot 改名 soak) 留下=$(tot 留下 soak) WAL=$(wbytes)B"
pkill -9 -f "$PAT"; sleep 1
log "== A 已 kill -9，WAL=$(wbytes)B"

$BIN -c $CFG > /opt/sfs-run/wal-c.log 2>&1 &
sleep 8
TOK=$(curl -s -X POST $B/filess/login -d '{"name":"admin","pwd":"admin"}' | sed -n 's/.*"data":"\([^"]*\)".*/\1/p')
grep -E 'snapshot 加载|WAL 重放|全量扫描' /opt/sfs-run/wal-c.log | head -3
log "== C 恢复后：探针=$(tot 探针 soak) 改名=$(tot 改名 soak) 留下=$(tot 留下 soak) 要去世=$(tot 要去世 soak) WAL=$(wbytes)B"
pkill -9 -f "$PAT"; true
