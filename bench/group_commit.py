# single-row durable commits on real SQLite: one sync each, versus a writer that groups waiting requests
# usage: python3 group_commit.py DIR   (DIR must be on a real disk, not tmpfs)
import sqlite3,threading,queue,time,sys,os
d=sys.argv[1]; SEC=4
def fresh(n):
    p=f"{d}/{n}.db"
    for s in ("","-wal","-shm"):
        if os.path.exists(p+s): os.remove(p+s)
    c=sqlite3.connect(p,isolation_level=None); c.execute("pragma journal_mode=wal"); c.execute("create table t(id integer primary key,x)"); c.close(); return p
def conn(p):
    c=sqlite3.connect(p,isolation_level=None,timeout=30,check_same_thread=False); c.execute("pragma synchronous=full"); return c
def separate(nt,hold):
    p=fresh("sep"); n=[0]*nt; end=time.time()+SEC
    def w(i):
        c=conn(p)
        while time.time()<end:
            c.execute("begin immediate"); c.execute("insert into t(x) values(1)")
            if hold: time.sleep(hold)
            c.execute("commit"); n[i]+=1
    T=[threading.Thread(target=w,args=(i,)) for i in range(nt)]; [t.start() for t in T]; [t.join() for t in T]; return sum(n)/SEC
def grouped(nt):
    p=fresh("grp"); q=queue.Queue(); n=[0]*nt; end=time.time()+SEC; stop=object()
    def writer():
        c=conn(p)
        while True:
            b=[q.get()]
            while True:
                try: b.append(q.get_nowait())
                except queue.Empty: break
            if stop in b: return
            c.execute("begin immediate")
            for e in b: c.execute("insert into t(x) values(1)")
            c.execute("commit")
            for e in b: e.set()
    W=threading.Thread(target=writer); W.start()
    def w(i):
        while time.time()<end:
            e=threading.Event(); q.put(e); e.wait(); n[i]+=1
    T=[threading.Thread(target=w,args=(i,)) for i in range(nt)]; [t.start() for t in T]; [t.join() for t in T]; q.put(stop); W.join(); return sum(n)/SEC
for nt in (1,8,32): print(nt,"clients  separate %6.0f/s   grouped %6.0f/s"%(separate(nt,0),grouped(nt)),flush=True)
print("8 clients, transaction held open 5 ms by the app: %.0f/s"%separate(8,.005))
