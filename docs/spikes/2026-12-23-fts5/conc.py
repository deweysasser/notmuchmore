import subprocess,time,os,shutil,statistics as st,threading
S='SCRATCH'; B=S+'/spike/target/release/spike'; D=S+'/db/conc.db'; H=S+'/conc'; N=S+'/deb/x/usr/bin/notmuch'
shutil.rmtree(H,ignore_errors=True); os.makedirs(H+'/mail/a'); 
for x in ('','-wal','-shm'):
    if os.path.exists(D+x): os.remove(D+x)
fs=sorted(os.path.join(d,f) for d,_,ff in os.walk(S+'/b10/mail') if '.notmuch' not in d for f in ff)
for i,f in enumerate(fs[::10]): os.link(f,f'{H}/mail/a/{i}')
open(H+'/.notmuch-config','w').write(f'[database]\npath={H}/mail\n[new]\ntags=unread;inbox;\n[maildir]\nsynchronize_flags=false\n')
nm=dict(os.environ,LD_LIBRARY_PATH=S+'/deb/x/usr/lib/x86_64-linux-gnu',HOME=H,TZ='UTC',LC_ALL='C.UTF-8')
for k in ('NOTMUCH_CONFIG','NOTMUCH_DATABASE','NOTMUCH_PROFILE','MAILDIR','XDG_CONFIG_HOME','XDG_DATA_HOME'): nm.pop(k,None)
subprocess.run([N,'new','--quiet'],env=nm,capture_output=True,check=True); subprocess.run([B,H+'/mail/a',D],check=True,capture_output=True)
ident=[l for l in subprocess.run([N,'search','--output=messages','--limit=1','tag:inbox'],env=nm,capture_output=True,text=True).stdout.splitlines()][0]
open(S+'/c1.txt','w').write(ident+'\n')
os.makedirs(H+'/mail/b')
for i,f in enumerate(fs): 
    if i%10 in (1,2,3,4,5): os.link(f,f'{H}/mail/b/{i}')
def go(name,writer,wenv,count,tag):
    w=subprocess.Popen(writer,env=wenv,stdout=subprocess.DEVNULL,stderr=subprocess.PIPE,text=True); t0=time.time(); res={'read':[],'tag':[]}; bad=[]; seen=[]
    def loop(k,f):
        i=0
        while w.poll() is None and time.time()-t0<90:
            c,e=f(i); i+=1; t=time.perf_counter(); p=subprocess.run(c,env=e,capture_output=True,text=True,stdin=subprocess.DEVNULL); res[k].append((time.perf_counter()-t)*1e3)
            if p.returncode: bad.append((k,(p.stderr.strip().splitlines() or ['?'])[-1][-160:]))
            elif k=='read': seen.append(int(p.stdout))
            time.sleep(.05)
    th=[threading.Thread(target=loop,args=a) for a in (('read',count),('tag',tag))]; [x.start() for x in th]; err=w.communicate()[1]; el=time.time()-t0; [x.join() for x in th]
    print(f'== {name}: indexer {el:.1f}s rc={w.returncode} {[l for l in err.splitlines() if "Ignoring" not in l][-1:]}')
    for k,v in res.items(): print(f'  {k:5} n={len(v)} median {st.median(v):.0f} max {max(v):.0f} ms')
    print('  failures',len(bad),sorted(set(bad))[:4],'| counts seen',seen[:1],seen[-1:],'distinct',len(set(seen)),'| final',count(0)[0][-1],subprocess.run(count(0)[0],env=count(0)[1],capture_output=True,text=True).stdout.strip())
go('notmuch',[N,'new','--quiet'],nm,lambda i:([N,'count','tag:inbox'],nm),lambda i:([N,'tag',f'+c{i}',ident],nm))
go('spike',[B,H+'/mail/b',D],dict(os.environ,OPEN='1',THREADS='4'),lambda i:([B,'x',D],dict(os.environ,OP='count')),lambda i:([B,S+'/c1.txt',D],dict(os.environ,OP='tag',TAG=f'c{i}')))
