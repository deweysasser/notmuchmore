import sqlite3,os,time,subprocess,statistics as st,re
S='SCRATCH'; D=S+'/db/full8.db'; T=S+'/db/tag2.db'; N=S+'/deb/x/usr/bin/notmuch'
nm=dict(os.environ,LD_LIBRARY_PATH=S+'/deb/x/usr/lib/x86_64-linux-gnu',HOME=S+'/full',TZ='UTC',LC_ALL='C.UTF-8')
def cold(p): fd=os.open(p,os.O_RDONLY); os.fsync(fd); os.posix_fadvise(fd,0,0,os.POSIX_FADV_DONTNEED); os.close(fd)
xs=[os.path.join(d,f) for d,_,fs in os.walk(S+'/full/mail/.notmuch') for f in fs]
src=sqlite3.connect(f'file:{D}?mode=ro',uri=True); print('sqlite',sqlite3.sqlite_version)
if os.path.exists(T): os.remove(T)
c=sqlite3.connect(T); c.executescript("pragma page_size=8192; create table tagname(id integer primary key,name text unique,n int); create table tag(tag int,msg int,primary key(tag,msg)) without rowid; create table pad(x blob)")
names={}
for i,(t,m) in enumerate(src.execute("select tag,msg from tag order by msg,tag")):   # arrival order, as an import would insert
    c.execute('insert into tag values(?,?)',(names.setdefault(t,len(names)+1),m))
    if i%8==0: c.execute('insert into pad values(zeroblob(900))')  # interleave other tables' pages
for t,i in names.items(): c.execute('insert into tagname values(?,?,(select count(*) from tag where tag=?))',(i,t,i))
c.commit(); c.close()
def tm(p,q,mm):
    r=[]
    for _ in range(9):
        cold(p); t=time.perf_counter(); d=sqlite3.connect(p); d.execute(f'pragma mmap_size={mm}'); n=d.execute(q).fetchone()[0]; r.append((time.perf_counter()-t)*1e3); d.close()
    return f'{st.median(r):.1f} ms ({n})'
for mm in (0,1<<32):
    print('mmap' if mm else 'read','| text tags',tm(D,"select count(*) from tag where tag='inbox'",mm),'| int tags',tm(T,"select count(*) from tag where tag=(select id from tagname where name='inbox')",mm),'| stored count',tm(T,"select n from tagname where name='inbox'",mm))
r=[]
for _ in range(9):
    for p in xs: cold(p)
    t=time.perf_counter(); subprocess.run([N,'count','tag:inbox'],env=nm,capture_output=True); r.append((time.perf_counter()-t)*1e3)
print('notmuch process',f'{st.median(r):.1f} ms')
def f(q): return {l for l in subprocess.run([N,'search','--output=files',q],env=nm,capture_output=True,text=True,errors='replace').stdout.splitlines()}
for w in ('kernel','driver'):
    a=f('body:'+w); print(w,'files from notmuch',len(a)); globals()[w]=a
import collections
for w in ('driver','drivers','driven','drive'): print(w, subprocess.run([N,'count',f'body:{w}'],env=nm,capture_output=True,text=True).stdout.strip(), subprocess.run([N,'count',f'body:"{w}"'],env=nm,capture_output=True,text=True).stdout.strip())
