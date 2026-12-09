import json, urllib.request, sys
GO="http://127.0.0.1:9102/filess"
RS="http://127.0.0.1:19102/filess"

def post(base, path, body, token=None):
    data=json.dumps(body).encode()
    req=urllib.request.Request(base+path, data=data, headers={"Content-Type":"application/json", **({"token":token} if token else {})})
    with urllib.request.urlopen(req, timeout=60) as r:
        return r.status, json.loads(r.read().decode())

def login(base):
    st, j = post(base, "/login", {"name":"admin","pwd":"admin"})
    return j["data"]

def search(base, tok, body):
    st, j = post(base, "/search", body, tok)
    d = j["data"]
    return d["total"], [r["path"] for r in d["results"]], d["offset"], len(d["results"])

tgo=login(GO); trs=login(RS)
# 交叉验签：Go 的 token 拿到 Rust 用，Rust 的拿到 Go 用
print("cross-token go->rs:", post(RS,"/search",{"key":["x"],"limit":1},tgo)[0],
      " rs->go:", post(GO,"/search",{"key":["x"],"limit":1},trs)[0])

queries=[["合同"],["报告"],["台账"],["部门"],["会议"],["2021"],["xlsx"],["Q2023"],
         ["合同","报告"],["部"],["清单"],["不存在xyz"]]
bad=0
for q in queries:
    for ft in (0,1,2):
        for sb,so in ((0,0),(1,0),(2,1)):
            body={"key":q,"fileType":ft,"sortBy":sb,"sortOrder":so,"offset":0,"limit":1000000}
            tg,sg,og,ng=search(GO,tgo,body); tr,sr,orr,nr=search(RS,trs,body)
            same = (tg==tr) and (sorted(sg)==sorted(sr))
            if not same:
                bad+=1
                extra=set(sr)-set(sg); miss=set(sg)-set(sr)
                print("DIFF q=%s ft=%d sb=%d so=%d total go=%d rs=%d 多%d 漏%d"%("|".join(q),ft,sb,so,tg,tr,len(extra),len(miss)))
                for x in list(extra)[:2]: print("   多:",x)
                for x in list(miss)[:2]: print("   漏:",x)
print("集合比对完成，差异组数:",bad)

# 分页拼接：limit=7 逐页取直到空，拼起来应等于全集且无重复
q=["部","合同"]; body={"key":q,"limit":7,"offset":0}
tg,full,_,_=search(GO,tgo,{**body,"limit":1000000})
seen=[]
for base,tok,label in ((GO,tgo,"go"),(RS,trs,"rs")):
    got=[]; off=0
    while True:
        t,names,o,n=search(base,tok,{**body,"offset":off})
        if not names: break
        got+=names; off+=len(names)
        if off>1000000: break
    print("分页 %s: total=%d 拼出=%d 去重后=%d 与全集一致=%s"%(label,t,len(got),len(set(got)),sorted(set(got))==sorted(full)))

# 空页怪癖
for base,tok,label in ((GO,tgo,"go"),(RS,trs,"rs")):
    t,names,o,n=search(base,tok,{"key":["部门"],"offset":999999,"limit":10})
    print("空页 %s: total=%d offset=%d 条数=%d"%(label,t,o,n))

# 鉴权
import urllib.error
try:
    post(RS,"/search",{},None); print("无 token: 没拦住")
except urllib.error.HTTPError as e: print("无 token http=",e.code)
