"""up.py <binary> <route> <case,...>: how uploads go, with a provider that behaves badly."""
import sys, os, json, base64, hashlib, socket, struct, threading, time, re, types, random
from pathlib import Path
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import lab
P=65528
KEY={"openai":"OPENAI_API_KEY","anthropic":"ANTHROPIC_API_KEY"}
MODEL={"chatgpt":"gpt-6-astra","openai":"gpt-6-sol","anthropic":"claude-opus-5-6"}
def anth(text):
    ev=[{"type":"message_start","message":{"id":"m","type":"message","role":"assistant","model":"x","content":[],"stop_reason":None,"usage":{"input_tokens":6,"cache_creation_input_tokens":0,"cache_read_input_tokens":9,"output_tokens":1}}},
     {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}},{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":text}},{"type":"content_block_stop","index":0},
     {"type":"message_delta","delta":{"stop_reason":"end_turn","stop_sequence":None},"usage":{"output_tokens":9}},{"type":"message_stop"}]
    return [f"event: {e['type']}\ndata: {json.dumps(e)}\n\n".encode() for e in ev]
class M(lab.Model):
    """behave(n, c, f, h): called when the head of POST n is read. Returns None to be served well."""
    route="chatgpt"; behave=None
    def good(self, c):
        if self.route=="anthropic": evs=anth("fine")
        else: evs=[f"event: {e['type']}\ndata: {json.dumps(e)}\n\n".encode() for e in lab.events([{"text":"fine"}],1)]
        return [b"%x\r\n%s\r\n"%(len(e),e) for e in evs]+[b"0\r\n\r\n"]
    def body(self, f, keep=True):
        parts=[]; sizes=[]
        while (n:=int(f.readline().split(b";")[0],16)): parts.append(f.read(n)); sizes.append(n); f.readline()
        f.readline(); return b"".join(parts), sizes
    def serve(self,c):
        try: self.serve_(c)
        except (OSError,ValueError) as e: self.log.append(("lost",type(e).__name__))
    def serve_(self,c):
        c.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1); head=b""
        while b"\r\n\r\n" not in head:
            d=c.recv(4096)
            if not d: return
            head+=d
        c.sendall(b"HTTP/1.1 200 Connection established\r\n\r\n"); c=self.ctx.wrap_socket(c,server_side=True)
        f=c.makefile("rb",0); import io; f=io.BufferedReader(f,1<<16)
        while True:
            line=f.readline()
            if not line: return
            h={}
            while (l:=f.readline().strip()): k,_,v=l.decode().partition(":"); h[k.lower()]=v.strip()
            if line.startswith(b"HEAD"): c.sendall(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n"); continue
            n=self.posts; self.posts+=1; self.at.append(time.monotonic())
            if self.behave and self.behave(n,c,f,h)=="gone": 
                try: c.close()
                except OSError: pass
                return
            b,s=self.body(f) if "content-length" not in h else (f.read(int(h["content-length"])),[int(h["content-length"])]); self.bodies.append((b,s))
            if self.behave and getattr(self,"after",None) and self.after(n,c)=="gone": return
            c.sendall(b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n"+b"".join(self.good(c)))
def world(binary, route):
    a=types.SimpleNamespace(binary=binary,real=False,nopin=True,pace=False,seed="1",strace=os.environ.get("ST"),prof=None,socket=False)
    if a.strace: lab.Lab.strace_options=("-y","-e","trace=network,write,writev,readv,read,epoll_pwait,madvise,mmap,munmap")
    old=lab.Model; lab.Model=M; l=lab.Lab(a); lab.Model=old; m=l.model; m.route=route; m.posts=0; m.bodies=[]; m.log=[]; m.at=[]
    st=json.loads((l.dir/"home/status/chatgpt.json").read_text())
    for r,mo in MODEL.items():
        p=l.dir/f"home/status/{r}.json"; p.write_text(json.dumps({**st,"route":r,"models":[{**st["models"][0],"id":mo}]})); p.chmod(0o600)
    real=lab.subprocess.Popen
    def popen(cmd,env=None,**k):
        cmd=[x if x!="chatgpt" else route for x in cmd]; env={**env,**({KEY[route]:"sk-x"} if route in KEY else {})}
        return real(cmd,env=env,**k)
    l.popen=popen; return l
def start(l):
    real=lab.subprocess.Popen; lab.subprocess.Popen=l.popen
    try: x=l.start()
    finally: lab.subprocess.Popen=real
    x.new(); x.call("session/set_config_option",{"sessionId":x.sid,"configId":"model","value":MODEL[l.model.route]}); return x
def prompt(x, blocks):
    t0=time.monotonic(); x.send("session/prompt",{"sessionId":x.sid,"prompt":blocks}); return t0
def result(x):
    """Waits for the answer, also an error."""
    while True:
        line=x.p.stdout.readline()
        if not line: return time.monotonic(),{"ended":(x.lab.dir/"err").read_text()[-300:]}
        j=json.loads(line)
        if j.get("id")==x.id and "method" not in j: return time.monotonic(), j.get("result") or j.get("error")
        x.ups.append((time.monotonic(),j))
def T(s): return {"type":"text","text":s}
def IMG(b): return {"type":"image","mimeType":"image/png","data":base64.b64encode(b).decode()}
def short(r): 
    if "stopReason" in r: return r["stopReason"]
    d=r.get("data") or {}; return (r.get("message") or str(r))[:150]+" | "+json.dumps(d)[:200]
def rst(c): c.setsockopt(socket.SOL_SOCKET, socket.SO_LINGER, struct.pack("ii",1,0)); c.close()
REFUSE=json.dumps({"type":"error","error":{"type":"usage_limit_reached","message":"The limit is reached","resets_at":int(time.time())+3600}}).encode()

def case_sizes(l):
    """Bodies around 1 and 2 pieces, and that they arrive whole."""
    m=l.model; x=start(l); prompt(x,[T("a"*1000)]); _,r=result(x); b0=len(m.bodies[-1][0]); x.end(); out=[]
    for pieces in (1,2):
        for d in (-6,-1,0,1,2):
            x=start(l); t="".join(random.Random(d).choices("abcdefgh",k=1000+pieces*P-b0+d)); prompt(x,[T(t)]); _,r=result(x); b,s=m.bodies[-1]; x.end()
            json.loads(b); assert t.encode() in b; out.append((len(b)-pieces*P,s,short(r)))
    return out
def case_images(l):
    m=l.model; out=[]; rng=random.Random(4)
    for sizes in ([0+70],[49146],[49147],[49145,49146*2,100],[700000]*3):
        x=start(l); im=[b"\x89PNG\r\n\x1a\n"+rng.randbytes(n-8) for n in sizes]; bl=[]
        for i in im: bl+=[T("word "*rng.randrange(1,3000)),IMG(i)]
        bl.append(T("end")); 
        prompt(x,bl); _,r=result(x); b=m.bodies[-1][0] if m.bodies else b""; m.bodies.clear()
        ok=[base64.b64encode(i) in b for i in im]
        if b: json.loads(b)
        out.append((sizes,len(b),ok,short(r))); x.end()
    return out
def early(status, then, gap, size=4_000_000, cl=True, blocks=0):
    def case(l):
        m=l.model; lost=0; res=[]; times=[]
        for k in range(N):
            m.posts=0; m.bodies.clear(); x=start(l)
            def behave(n,c,f,h):
                f.read(5000)
                body=REFUSE if status!=200 else b"".join(m.good(c))
                h=f"HTTP/1.1 {status} X\r\n".encode()+(b"content-type: application/json\r\n"+(b"content-length: %d\r\n"%len(body) if cl else b"connection: close\r\n")+b"\r\n" if status!=200 else b"content-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n")
                c.sendall(h); time.sleep(gap)
                if then=="readfirst":
                    try: m.body(f)
                    except ValueError: pass
                c.sendall(body)
                if then=="close": c.shutdown(socket.SHUT_WR) if False else None; return "gone"
                if then=="stop": time.sleep(20); return "gone"
                c.settimeout(5)
                try:
                    while f.read1(1<<16): pass
                except OSError: pass
                return "gone"
            m.behave=behave; t0=prompt(x,[T("a"*size)] if not blocks else [T("a"*blocks)]*(size//blocks)); t,r=result(x); m.behave=None
            s=short(r); good=("limit is reached" in s or "usage" in s) if status!=200 else r.get("stopReason")=="end_turn"
            lost+=not (good and m.posts==1); times.append(round((t-t0)*1e3)); res.append((s[:60],m.posts)); 
            try: x.end()
            except Exception as e: x.p.kill(); res.append(repr(e))
        return {"lost":lost,"of":N,"ms":sorted(times)[len(times)//2],"max":max(times),"seen":list({str(r):r for r in res}.values())[:4]}
    return case
def case_cut(l):
    """The provider resets the connection after half the body, twice. The third try works."""
    m=l.model; x=start(l); got=[]
    def behave(n,c,f,h):
        if n<2: got.append(len(f.read(2_000_000))); rst(c); return "gone"
    m.behave=behave; rng=random.Random(1); t="".join(rng.choices("abcdef",k=4_000_000)); t0=prompt(x,[T(t)]); t1,r=result(x); b=m.bodies[-1][0] if m.bodies else b""
    x.end(); return {"posts":m.posts,"whole":t.encode() in b,"r":short(r),"s":round(t1-t0,1)}
def case_cutlast(l):
    """The provider resets the connection within a request of 1 piece, always."""
    m=l.model; x=start(l)
    def behave(n,c,f,h): f.read(500); rst(c); return "gone"
    m.behave=behave; t0=prompt(x,[T("a"*300)]); t1,r=result(x); x.end(); return {"posts":m.posts,"r":short(r),"s":round(t1-t0,1)}
def case_cutalways(l):
    m=l.model; x=start(l)
    def behave(n,c,f,h): f.read(500000); rst(c); return "gone"
    m.behave=behave; t0=prompt(x,[T("a"*4_000_000)]); t1,r=result(x); x.end(); return {"posts":m.posts,"r":short(r),"s":round(t1-t0,1)}
def case_cancel(l):
    """The provider stops reading, and the user cancels in the middle of a piece. Then a turn goes well."""
    m=l.model; x=start(l); gone=[]
    def behave(n,c,f,h):
        if n==0:
            f.read(300000); held.set(); time.sleep(1.5); c.settimeout(5); k=0
            try:
                while (d:=c.recv(1<<16)): k+=len(d)
                gone.append(("eof",k))
            except OSError as e: gone.append((repr(e)[:40],k))
            return "gone"
    held=threading.Event(); m.behave=behave; prompt(x,[T("a"*6_000_000)]); held.wait(10); time.sleep(.5); mem=x.mem()["anon"]
    pid=x.id; t0=time.monotonic(); x.p.stdin.write(json.dumps({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":x.sid}}).encode()+b"\n"); x.p.stdin.flush(); t,r=result(x); r1=short(r)
    prompt(x,[T("again")]); _,r2=result(x); time.sleep(3); 
    out={"cancel ms":round((t-t0)*1e3,1),"r":r1,"again":short(r2),"server saw":gone,"anon":round(mem,1)}; x.end(); return out
def case_silent(l):
    """Never reads after the head, never answers."""
    m=l.model; x=start(l)
    def behave(n,c,f,h): time.sleep(200); return "gone"
    m.behave=behave; t0=prompt(x,[T("a"*6_000_000)]); time.sleep(5); c0=x.cpu(); time.sleep(20); c1=x.cpu()
    # one attempt takes 120 s
    x.p.stdin.write(json.dumps({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":x.sid}}).encode()+b"\n"); x.p.stdin.flush(); t,r=result(x); x.p.kill()
    return {"cpu ms in 20 s":round(c1-c0,2),"r":short(r),"s":round(t-t0,1)}
def case_slowread(l):
    """Answers 200 first, streams for 3 s and reads the request slowly meanwhile."""
    m=l.model; x=start(l); seen=[]
    def behave(n,c,f,h):
        evs=m.good(c); c.sendall(b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n"+evs[0]); k=0
        for i in range(30): k+=len(f.read(100_000)); time.sleep(.05); 
        for e in evs[1:]: c.sendall(e); time.sleep(.05)
        seen.append(k); c.settimeout(3)
        try:
            while (d:=f.read1(1<<16)): k+=len(d)
        except OSError as e: seen.append(repr(e)[:40])
        seen.append(k); return "gone"
    m.behave=behave; t0=prompt(x,[T("a"*4_000_000)]); t,r=result(x); m.behave=None; prompt(x,[T("again")]); _,r2=result(x); time.sleep(.5); out={"r":short(r),"s":round(t-t0,2),"posts":m.posts,"server":seen,"again":short(r2)}; x.end(); return out
CASES={k[5:]:v for k,v in globals().items() if k.startswith("case_")}
CASES|={"refuse-close":early(429,"close",0),"refuse-close40":early(429,"close",.04),"refuse-closeimgs":early(429,"close",.001,1_000_000),"refuse-read":early(429,"read",.04),"refuse-readfirst":early(429,"readfirst",0),"refuse-stop":early(429,"stop",.04),"refuse-nolen":early(429,"close",.04,4_000_000,False),"refuse-small":early(429,"close",.0,2000),"blocks-close":early(429,"close",0,4_000_000,True,40_000),"blocks-close5":early(429,"close",.005,4_000_000,True,40_000),"blocks4-close":early(429,"close",0,4_000_000,True,4_000),"ok-read":early(200,"read",.04),"ok-readfirst":early(200,"readfirst",0),"ok-stop":early(200,"stop",0)}
N=int(os.environ.get("N","10"))
if __name__=="__main__":
    binary,route,cases=sys.argv[1:4]
    for c in (cases.split(",") if cases!="all" else CASES):
        l=world(binary,route)
        try: print(f"{Path(binary).name} {route} {c}: {CASES[c](l)}",flush=True)
        except BaseException as e: import traceback; traceback.print_exc(); print(f"{route} {c} FAILED {e!r}",flush=True)
        finally: lab.shutil.rmtree(l.dir,ignore_errors=True)
