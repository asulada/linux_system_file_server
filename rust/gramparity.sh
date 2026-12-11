#!/bin/bash
set -u
D=/opt/sfs-run/gp
RS=/opt/sfs-rust/rust/target/release/sfsd
GO=/opt/sfs-run/sfs-hist
PORT=9102
rm -rf $D; mkdir -p $D
R=$D/root; mkdir -p $R; mount -t tmpfs -o size=64m tmpfs $R
printf 'x' > "$R/报表A.xlsx"; mkdir -p "$R/d1"; printf 'y' > "$R/d1/合同_b.pdf"

cat > $D/go.yaml <<Y
log: {level: error, filename: $D/golog.log, maxsize: 100, maxbackups: 3, maxage: 30, isstacktrace: false, isstdout: true}
roots: ["$R"]
account: admin
password: admin
jwtSecret: k
innerAddr: 127.0.0.1:19111
dumpPath: $D/go.db
walPath: $D/go.wal
wALThreshold: 100
historyEnabled: false
mountCheckInterval: 60
Y
cat > $D/rs.yaml <<Y
roots: ["$R"]
account: admin
password: admin
jwtSecret: k
innerAddr: 127.0.0.1:19211
listen: "127.0.0.1:$PORT"
static_dir: /opt/sfs-rust/rust/static
watch: true
Y

q() { # $1=label $2=token
  for k in 报表 报表A 表A "A.x" xlsx 合同 合同_b "b.pdf" 报表A.xlsx; do
    printf "%s|%s|" "$1" "$k"
    curl -s -XPOST http://127.0.0.1:$PORT/filess/search -H "token: $2" -d "{\"key\":[\"$k\"],\"limit\":5}" \
      | sed -n 's/.*"total":\([0-9]*\).*/\1/p'
  done
}

run() { # $1=go|rs
  if [ "$1" = go ]; then ( cd $D && exec $GO > $D/go.log 2>&1 </dev/null ) & else ( exec $RS -c $D/rs.yaml > $D/rs.log 2>&1 </dev/null ) & fi
  local PID=$!
  for i in $(seq 1 60); do ss -ltn 2>/dev/null | grep -q ":$PORT " && break; sleep 0.25; done
  sleep 2
  local TOK
  TOK=$(curl -s -XPOST http://127.0.0.1:$PORT/filess/login -d '{"name":"admin","pwd":"admin"}' | sed -n 's/.*"data":"\([^"]*\)".*/\1/p')
  q "$1" "$TOK"
  kill -9 $PID 2>/dev/null
  sleep 1
}
run go > $D/go.txt 2>/dev/null
run rs > $D/rs.txt 2>/dev/null
paste -d' ' <(sed 's/ /_/g' $D/go.txt) <(sed 's/ /_/g' $D/rs.txt) | awk '{ split($1,a,"|"); split($2,b,"|"); printf "%-10s %-12s go=%s rs=%s %s\n", a[1],a[2],a[3],b[3], (a[3]==b[3]?"":"DIFF") }'
