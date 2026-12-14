#!/bin/bash
# 阶段 3 对拍：Go 要求 root 是真实挂载点，两侧各自 mount tmpfs
set -u
pkill -9 -x sfsd 2>/dev/null; pkill -9 -x sfs-hist 2>/dev/null; sleep 1
D=/opt/sfs-run/s3
RS=/opt/sfs-rust/rust/target/release/sfsd
GO=/opt/sfs-run/sfs-hist
PORT=9102
rm -rf $D; mkdir -p $D

fill() {  # 在已挂载的 root 里铺夹具
  local r=$1
  mkdir -p $r/sub $r/deep/e
  printf 'aaa' > $r/a.txt
  printf 'bbb' > $r/b.docx
  printf 'ccc' > $r/sub/c.xlsx
  printf 'ddd' > $r/sub/d.txt
  printf 'eee' > $r/deep/e/f.pdf
}

run_side() {
  local S=$1 R=$2
  local O=$D/$S
  mkdir -p $O $R
  umount $R 2>/dev/null
  mount -t tmpfs -o size=128m tmpfs $R || { echo "[$S] mount failed"; return 1; }
  fill $R
  if [ "$S" = go ]; then
    cat > $D/go.yaml <<EOF
log:
  level: error
  filename: $D/golog.log
  maxsize: 100
  maxbackups: 3
  maxage: 30
  isstacktrace: true
  isstdout: true
roots: [$R]
excludeSuffix: [".log", "4913", "~"]
skip: {replace: "$R/", urls: {internet: "http://127.0.0.1:8080/api/v1/file/add", intranet1: "http://192.168.1.100:8080/api/v1/file/add"}}
dumpPath: $D/go.db
walPath: $D/go.wal
wALThreshold: 100
account: admin
password: admin
jwtSecret: k
innerAddr: 127.0.0.1:19111
historyEnabled: true
historyPath: $D/go_deleted.db
historyRetentionDays: 30
mountCheckInterval: 60
EOF
    ( cd $D && exec $GO > $O/srv.log 2>&1 </dev/null ) &
  else
    cat > $D/rs.yaml <<EOF
roots: [$R]
excludeSuffix: [".log", "4913", "~"]
skip: {replace: "$R/", urls: {internet: "http://127.0.0.1:8080/api/v1/file/add", intranet1: "http://192.168.1.100:8080/api/v1/file/add"}}
account: admin
password: admin
jwtSecret: k
innerAddr: 127.0.0.1:19211
historyEnabled: true
historyPath: $D/rs_deleted.db
historyRetentionDays: 30
listen: 0.0.0.0:$PORT
static_dir: /opt/sfs-rust/rust/static
threads: 4
watch: true
watch_debounce_ms: 500
EOF
    ( exec $RS -c $D/rs.yaml > $O/srv.log 2>&1 </dev/null ) &
  fi
  local PID=$!

  for i in $(seq 1 120); do
    ss -ltn 2>/dev/null | grep -q ":$PORT " && break
    sleep 0.25
  done
  sleep 3

  local TOK
  TOK=$(curl -s -X POST http://127.0.0.1:$PORT/filess/login -H 'Content-Type: application/json' \
        -d '{"name":"admin","pwd":"admin"}' | sed -n 's/.*"data":"\([^"]*\)".*/\1/p')
  echo "[$S] token ${TOK:0:10}"

  his() { curl -s -X POST http://127.0.0.1:$PORT/filess/history -H "token: $TOK" \
            -H 'Content-Type: application/json' -d "$1"; }
  wr()  { curl -s -w '\nHTTP %{http_code}' -X POST http://127.0.0.1:$PORT/filess/$1 -H "token: $TOK" \
            -H 'Content-Type: application/json' -d "$2"; }

  his '{"limit":5}' > $O/c0.json

  rm -f $R/a.txt; sleep 5
  his '{"limit":50,"reason":"deleted"}' > $O/c1.json
  rm -rf $R/sub; sleep 5
  his '{"limit":50}' > $O/c2.json
  mv $R/b.docx /tmp/out_$S.docx; sleep 6
  his '{"limit":50,"reason":"moved_out"}' > $O/c3.json

  BAD='{"names":["!!设备清单<>.mp4","  合同扫描件?.pdf  ","###","合同/2021/台账.xlsx",""]}'
  wr create "$BAD" > $O/c4.txt
  wr create '{"names":[]}' > $O/c5a.txt
  wr create '{"names":["###","///"]}' > $O/c5b.txt

  curl -s -D $O/c6.h -X POST http://127.0.0.1:$PORT/filess/exportInvalid -H "token: $TOK" -o $O/c6.json
  curl -s http://127.0.0.1:$PORT/filess/openUrl -H "token: $TOK" > $O/c8.json

  curl -s -X POST http://127.0.0.1:$PORT/filess/list -H "token: $TOK" \
    -H 'Content-Type: application/json' -d "{\"path\":\"$R\"}" > $O/c7.json
  local IID
  IID=$(grep -o '"id":[0-9]*,"name":"!!设备清单[^"]*"' $O/c7.json | head -1 | sed 's/.*"id":\([0-9]*\).*/\1/')
  echo "[$S] invalid id=$IID"
  [ -n "$IID" ] && wr deleteInvalid "{\"id\":$IID}" > $O/c13.txt

  wr delete "{\"path\":\"$R/nope.txt\"}" > $O/c9.txt
  wr deleteInvalid '{"id":999999}' > $O/c10.txt
  his '{"limit":50,"start":"2030-01-01 00:00:00"}' > $O/c11.json
  his '{"path":"relative/x","limit":5}' > $O/c12.json
  his '{"limit":3,"reason":"deleted","start":"2026-01-01 00:00:00","end":"2030-01-01 00:00:00"}' > $O/c15.json
  his '{"limit":1}' > $O/c14.json
  his '{"reason":"bogus"}' > $O/c16.json

  python3 - "$D/$S" <<'PY'
import sqlite3,sys,os
d=sys.argv[1]
p=os.path.join(sys.argv[1]+"_db","")  # unused
PY
  local DB=$D/${S}_deleted.db
  if [ -f $DB ]; then
    python3 - "$DB" "$O/db.txt" <<'PY'
import sqlite3,sys
db,out=sys.argv[1],sys.argv[2]
c=sqlite3.connect(db)
rows=c.execute("select path,name,parent_path,is_dir,size,reason from deleted_items order by id").fetchall()
with open(out,"w") as f:
    for r in rows:
        f.write("\t".join(str(x) for x in r)+"\n")
print("rows", len(rows))
PY
  else
    echo "[$S] no db at $DB"
  fi

  kill $PID 2>/dev/null
  pkill -9 -x sfs-hist 2>/dev/null
  pkill -9 -x sfsd 2>/dev/null
  sleep 2
  umount $R 2>/dev/null
}

echo "===== GO ====="
run_side go $D/go/root
echo "===== RUST ====="
run_side rs $D/rs/root
echo S3-DONE
