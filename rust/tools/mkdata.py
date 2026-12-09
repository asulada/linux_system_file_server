import os, random
random.seed(7)
base="/tmp/cmp/root"
kw=["合同","报告","台账","部门","会议","纪要","清单","制度","方案","预算","供应商","截图"]
exts=[".xlsx",".docx",".pdf",".png",".txt",".doc"]
dirs=[]
for d in range(40):
    p=os.path.join(base,"d%02d"%d)
    os.makedirs(p,exist_ok=True)
    dirs.append(p)
    sub=os.path.join(p,"子目录%d"%(d%5))
    os.makedirs(sub,exist_ok=True)
    dirs.append(sub)
n=0
for i in range(20000):
    d=random.choice(dirs)
    a=random.choice(kw); b=random.choice(kw); c=random.choice(kw)
    name="%s%s%d_%s%s"%(a,b,random.randint(1,999),c,random.choice(exts))
    if random.random()<0.3:
        name="Q%d_%s"%(random.randint(2019,2024),name)
    p=os.path.join(d,name)
    try:
        with open(p,"w") as f: f.write("x"*random.randint(1,50))
        n+=1
    except Exception as e:
        pass
print("created",n)
