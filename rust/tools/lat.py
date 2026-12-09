import json, urllib.request, time, random, statistics, os
def post(base, path, body, token=None):
    req=urllib.request.Request(base+path, data=json.dumps(body).encode(),
        headers={"Content-Type":"application/json", **({"token":token} if token else {})})
    with urllib.request.urlopen(req, timeout=60) as r: return json.loads(r.read().decode())
GO="http://127.0.0.1:9102/filess"; RS="http://127.0.0.1:19102/filess"
tg=post(GO,"/login",{"name":"admin","pwd":"admin"})["data"]

names=[]
for d in os.listdir("/tmp/cmp/root"):
    p=os.path.join("/tmp/cmp/root",d)
    if os.path.isdir(p):
        for f in os.listdir(p)[:6]:
            names.append(f)
random.seed(1)
keys=[n[:3] for n in random.sample(names, 200)]

def bench(base, tok, label):
    # 冷：200 个不同关键词
    t=[]
    for k in keys:
        s=time.perf_counter(); post(base,"/search",{"key":[k],"limit":20},tok); t.append((time.perf_counter()-s)*1000)
    t.sort()
    print("%-4s 冷查询 200 次: 均值 %.2fms p50 %.2fms p95 %.2fms" % (label, statistics.mean(t), t[100], t[190]))
    # 热：同一个关键词 200 次（命中结果缓存）
    h=[]
    for _ in range(200):
        s=time.perf_counter(); post(base,"/search",{"key":["合同"],"limit":20},tok); h.append((time.perf_counter()-s)*1000)
    h.sort()
    print("%-4s 热查询 200 次: 均值 %.2fms p50 %.2fms p95 %.2fms" % (label, statistics.mean(h), h[100], h[190]))
    # 深翻页
    d=[]
    for off in (0,100,1000,4000):
        s=time.perf_counter(); post(base,"/search",{"key":["部"],"limit":20,"offset":off},tok); d.append((time.perf_counter()-s)*1000)
    print("%-4s 翻页 offset 0/100/1000/4000: %s" % (label, " ".join("%.2f"%x for x in d)))

bench(GO,tg,"go"); bench(RS,tg,"rs")
