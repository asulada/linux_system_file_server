#!/bin/bash
# 挂载三分支测试：同盘恢复只重挂监听 / 换盘清空重扫 / 卸载冻结索引
# 需要 root，用 loop 上的 ext4 镜像，源路径固定成 /dev/loop0、/dev/loop1 以便判定「换盘」
set -u
BIN=/opt/sfs-rust/rust/target/release/sfsd
MT=/opt/mt
MNT=$MT/root
LOG=$MT/logs/sfsd.log
BASE=http://127.0.0.1:19110

cleanup() {
  [ -f $MT/pid ] && kill $(cat $MT/pid) 2>/dev/null
  umount $MNT 2>/dev/null
  losetup -d /dev/loop0 2>/dev/null
  losetup -d /dev/loop1 2>/dev/null
}
cleanup
rm -rf $MT
mkdir -p $MNT $MT/logs

cat > $MT/sfs.yaml <<'YAML'
roots: ["/opt/mt/root"]
account: admin
password: admin
jwtSecret: dsh-test-secret
listen: 0.0.0.0:19110
snapshotPath: /opt/mt/idx.snap
walPath: /opt/mt/idx.wal
watch: true
mountCheckInterval: 3
historyEnabled: false
YAML

mkimg() { # $1=img $2=关键字 $3=个数
  truncate -s 200M "$1"; mkfs.ext4 -qF "$1"
}

fill() { # $1=关键字 $2=个数   （在 $MNT 里造文件）
  for i in $(seq 1 $2); do echo x > "$MNT/${1}_文档_$i.txt"; done
  mkdir -p "$MNT/${1}子目录"; echo y > "$MNT/${1}子目录/说明.txt"
}

q() { # $1=关键词 → 打印 total
  curl -s -X POST "$BASE/filess/search" -H "token: $TOKEN" -H 'Content-Type: application/json' \
    -d "{\"key\":[\"$1\"],\"page\":1,\"limit\":1}" |
    python3 -c 'import sys,json;print(json.load(sys.stdin)["data"]["total"])' 2>/dev/null
}

logtail() { tail -n "$1" $LOG | sed 's/^/    | /'; }

mkimg $MT/a.img
losetup /dev/loop0 $MT/a.img
mount /dev/loop0 $MNT
fill 红旗 500

$BIN -c $MT/sfs.yaml > $LOG 2>&1 &
echo $! > $MT/pid
sleep 3
TOKEN=$(curl -s -X POST "$BASE/filess/login" -H 'Content-Type: application/json' \
  -d '{"name":"admin","pwd":"admin"}' | python3 -c 'import sys,json;print(json.load(sys.stdin)["data"])' 2>/dev/null)
echo "== 1) 首建：红旗=$(q 红旗)（预期 501：500 文件 + 子目录 + 说明.txt）"

echo "== 2) 卸载 → 索引应冻结（查询照旧，日志有 IN_UNMOUNT）"
umount $MNT
sleep 2
logtail 2
echo "   红旗=$(q 红旗)（预期仍是 501）"

echo "== 3) 同盘重挂 → 只重挂监听，不读盘"
mount /dev/loop0 $MNT
sleep 7
logtail 2
echo x > "$MNT/红旗新文件.txt"
sleep 2
echo "   红旗=$(q 红旗)（预期 502：重挂监听生效，新文件被收进来）"

echo "== 4) 换盘（loop1，另一块盘、另一个关键字）→ 清空重扫"
umount $MNT
losetup -d /dev/loop0
mkimg $MT/b.img
losetup /dev/loop1 $MT/b.img
mount /dev/loop1 $MNT
fill 绿卡 300
sleep 8
logtail 3
echo "   红旗=$(q 红旗)（预期 0：旧盘内容已清）；绿卡=$(q 绿卡)（预期 301）"

cleanup
echo "== OK"
