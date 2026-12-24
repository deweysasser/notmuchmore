import subprocess,time,os,statistics as st,sqlite3
S='SCRATCH'; B=S+'/spike/target/release/spike'; D=S+'/db/full8.db'; N=S+'/deb/x/usr/bin/notmuch'
nm=dict(os.environ,LD_LIBRARY_PATH=S+'/deb/x/usr/lib/x86_64-linux-gnu',HOME=S+'/full',TZ='UTC',LC_ALL='C.UTF-8')
c=sqlite3.connect(f'file:{D}?mode=ro',uri=True)
have={r[0] for r in c.execute('select mid from message where ghost=0')}
ids=[l.strip()[3:].strip('"').replace('""','"') for l in open(S+'/ids.txt')]
miss=[i for i in ids if i not in have]; print('missing',len(miss),[i for i in miss if not i.startswith('add-')])
allnm={l.strip()[3:].strip('"').replace('""','"') for l in subprocess.run([N,'search','--output=messages','*'],env=nm,capture_output=True,text=True,errors='replace').stdout.splitlines()}
allnm={i for i in allnm if not i.startswith(('add-','nmadd-'))}
print('ids: notmuch',len(allnm),'spike',len(have)); print(' only notmuch',sorted(allnm-have)[:12],len(allnm-have)); print(' only spike',sorted(have-allnm)[:12],len(have-allnm)); c.close()
open(S+'/one3.txt','w').write('id:'+[i for i in ids if i in have][5]+'\n'); q='id:"'+[i for i in ids if i in have][5]+'"'
v={'notmuch':[],'spike close-ckpt':[],'spike keep-wal':[]}
for i in range(60):  # interleaved
    for k,cmd,e in (('notmuch',[N,'tag',f'+u{i}',q],nm),('spike close-ckpt',[B,S+'/one3.txt',D],dict(os.environ,OP='tag',TAG=f'v{i}')),('spike keep-wal',[B,S+'/one3.txt',D],dict(os.environ,OP='tag',TAG=f'w{i}',KEEPWAL='1'))):
        t=time.perf_counter(); p=subprocess.run(cmd,env=e,capture_output=True,stdin=subprocess.DEVNULL); v[k].append((time.perf_counter()-t)*1e3); assert p.returncode==0,p.stderr
for k,x in v.items(): x.sort(); print(f'tag 1 {k:18} median {st.median(x):.1f} p90 {x[53]:.1f} ms')
def cold(paths):
    for p in paths:
        fd=os.open(p,os.O_RDONLY); os.fsync(fd); os.posix_fadvise(fd,0,0,os.POSIX_FADV_DONTNEED); os.close(fd)
xs=[os.path.join(d,f) for d,_,fs in os.walk(S+'/full/mail/.notmuch') for f in fs]
for l,n,o in (('count',[N,'count','tag:inbox'],'count'),('search 50',[N,'search','--limit=50','tag:inbox'],'search')):
    a=[];b=[]
    for i in range(7):
        cold(xs); t=time.perf_counter(); subprocess.run(n,env=nm,capture_output=True,check=True); a.append((time.perf_counter()-t)*1e3)
        cold([D]); t=time.perf_counter(); subprocess.run([B,'x',D],env=dict(os.environ,OP=o),capture_output=True,check=True); b.append((time.perf_counter()-t)*1e3)
    print(f'cold index, {l}: notmuch {st.median(a):.0f} ms, spike {st.median(b):.0f} ms')
