"""Fuzzes Message-ID and References parsing: idfuzz.py REF OURS WORKDIR SEED"""
import json,os,random,subprocess,sys,shutil,re
ref,ours,work,seed=sys.argv[1:5]; rnd=random.Random(int(seed))
assert os.path.basename(work).startswith("idfuzz")
shutil.rmtree(work,ignore_errors=True); os.makedirs(work+"/mail")
open(work+"/.notmuch-config","w").write("[database]\npath=%s/mail\n[new]\ntags=n\n"%work)
A=["a","b","1",".","-","@","<",">","(",")",'"'," ","\t","\n ",",",";",":","\\","[","]","é","ab","cd@x","<a@b>","<a","@b>"]
vals={}
def rv():
    k=rnd.random()
    if k<.4: v="<"+"".join(rnd.choice(A) for _ in range(rnd.randint(0,6)))+">"
    else: v="".join(rnd.choice(A) for _ in range(rnd.randint(1,7)))
    return v
seen=set(); i=0
while i<3000:
    v=rv()
    if v in seen: continue
    seen.add(v); i+=1
    open(work+"/mail/%05d"%i,"w").write("From: a@b\nSubject: m%d\nMessage-ID: %s\n\nx\n"%(i,v)); vals["m%d"%i]=v
for j in range(3000):
    v=rv(); vals["r%d"%j]=v
    open(work+"/mail/r%05d"%j,"w").write("From: a@b\nSubject: r%d\nMessage-ID: <uniq%d@q>\nReferences: %s\n\nx\n"%(j,j,v))
env=dict(os.environ,HOME=work); out=[]
for b in (ref,ours):
    subprocess.run([b,"new"],env=env,capture_output=True,cwd=work,check=True)
    # file -> id
    ids={}; th={}
    for l in subprocess.run([b,"dump"],env=env,capture_output=True,cwd=work).stdout.splitlines()[1:]: pass
    p=subprocess.run([b,"search","--format=json","--output=messages","*"],env=env,capture_output=True,cwd=work)
    allids=json.loads(p.stdout)
    files={}
    # match id -> files through one search per thread is slow; use order-preserving outputs
    s=subprocess.run([b,"search","--format=json","*"],env=env,capture_output=True,cwd=work)
    for t in json.loads(s.stdout): th[t["thread"]]=frozenset(re.findall(r"uniq\d+@q",t["query"][0]))
    out.append((set(allids),{m:s for s in th.values() for m in s}))
(a,ta),(b,tb)=out
print("ids: %d common, only ref %d, only ours %d"%(len(a&b),len(a-b),len(b-a)))
print(" ref ",sorted(a-b)[:40]); print(" ours",sorted(b-a)[:40])
bad=[m for m in ta if ta[m]!=tb.get(m)]
print("threads of references: %d of %d differ"%(len(bad),len(ta)))
for m in bad[:14]: print("  ",repr(vals["r"+m[4:-2]]),len(ta[m]),len(tb.get(m,())))
# reproduce per-value id for differing ones
json.dump(vals,open(work+"/vals.json","w"))
if a!=b and "-v" in sys.argv:
    for b_ in (ref,ours): pass
    lone=[]
    for k,v in list(vals.items()):
        if k[0]!="m": continue
        f="%05d"%int(k[1:]); got=[]
        for x in (ref,ours):
            r=subprocess.run([x,"search","--format=json","--","subject:"+k],env=env,capture_output=True,cwd=work)
            q=[t["query"][0] for t in json.loads(r.stdout or b"[]")]; got.append(q)
        if got[0]!=got[1]: lone.append((v,got))
    for v,g in lone[:45]: print(repr(v),g[0],"|",g[1])
    print(len(lone),"files get another id")
sys.exit(a!=b or bool(bad))
