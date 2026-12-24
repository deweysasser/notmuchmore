import subprocess,time,os,statistics as st,sys,re
S='SCRATCH'; B=S+'/spike/target/release/spike'; D=S+'/db/full1.db'
nm=dict(os.environ,LD_LIBRARY_PATH=S+'/deb/x/usr/lib/x86_64-linux-gnu',HOME=S+'/full',TZ='UTC',LC_ALL='C.UTF-8')
for k in ('NOTMUCH_CONFIG','NOTMUCH_DATABASE','NOTMUCH_PROFILE','MAILDIR','XDG_CONFIG_HOME','XDG_DATA_HOME'): nm.pop(k,None)
N=S+'/deb/x/usr/bin/notmuch'
def run(l,cmds,env):
    ts=[];err=''
    for c,e in cmds:
        t=time.perf_counter(); p=subprocess.run(c,env={**env,**e},stdin=subprocess.DEVNULL,capture_output=True,text=True,timeout=100); ts.append((time.perf_counter()-t)*1e3)
        assert p.returncode==0,(c,p.stderr[-300:]); err=p.stderr.strip()[-60:]
    print(f'{l:28} median {st.median(ts):9.1f}  max {max(ts):9.1f} ms  n={len(ts)} {err}',flush=True)
def cnt(q): return subprocess.run([N,'count',q],env=nm,capture_output=True,text=True).stdout.strip()
def mk(base,tag,r):
    d=f'{base}/{tag}{r}'; os.makedirs(d)
    for i in range(100): open(f'{d}/{i}','w').write(f'From: a{i}@example.org\nTo: b@example.org\nSubject: added {i} {r}\nMessage-ID: <{tag}-{i}-{r}@example.org>\nDate: Tue, 01 Dec 2026 10:00:00 +0000\n\n'+open(src[(r*100+i)%len(src)]).read().partition('\n\n')[2][:20000])
    return d
src=[S+'/corpus/notmuch-email-corpus/mail/'+l.strip()[2:] for l in open(S+'/sub.txt') if 'enron' in l]
_o=open; open=lambda p,m='r':_o(p,m,encoding='latin-1')
R=40
b0=cnt('*'); ts=[]
for r in range(R):
    mk(S+'/full/mail','nmadd',r); t=time.perf_counter(); subprocess.run([N,'new','--quiet'],env=nm,check=True,capture_output=True); ts.append((time.perf_counter()-t)*1e3)
print(f'notmuch  new +100            median {st.median(ts):9.1f}  max {max(ts):9.1f} ms  n={R} total {b0}->{cnt("*")}')
os.makedirs(S+'/addsrc',exist_ok=True); dirs=[mk(S+'/addsrc','spadd',r) for r in range(R)]
run('spike    new +100',[([B,d,D],{'OPEN':'1','THREADS':'4'}) for d in dirs],os.environ)
run('spike    mkdirs (setup)',[([B,'x',D],{'OP':'mkdirs'})],os.environ)
run('notmuch  new, no change',[([N,'new','--quiet'],{})]*20,nm); run('spike    new, no change',[([B,'x',D],{'OP':'nochange'})]*20,os.environ)
one=S+'/one.txt'; _o(one,'w').write('id:nmadd-1-1@example.org\n'); one2=S+'/one2.txt'; _o(one2,'w').write('id:spadd-1-1@example.org\n')
run('notmuch  tag 1',[([N,'tag',f'+t{i}','id:nmadd-1-1@example.org'],{}) for i in range(20)],nm); run('spike    tag 1',[([B,one2,D],{'OP':'tag','TAG':f't{i}'}) for i in range(20)],os.environ)
run('spike    tag 10000',[([B,S+'/ids.txt',D],{'OP':'tag','TAG':f'bulk{i}'}) for i in range(3)],os.environ)
run('notmuch  count tag:inbox',[([N,'count','tag:inbox'],{})]*20,nm); run('spike    count tag:inbox',[([B,'x',D],{'OP':'count'})]*20,os.environ)
run('notmuch  search 50 threads',[([N,'search','--limit=50','tag:inbox'],{})]*20,nm); run('spike    search 50 threads',[([B,'x',D],{'OP':'search'})]*20,os.environ)
