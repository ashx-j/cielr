"""stk.py <unstripped fp binary> <inv out> <state>: the chain of saved frame pointers left in the main thread's stack, deepest first."""
import struct,sys,json
from pathlib import Path
import heap
b,out,st=sys.argv[1:4]; d=Path(out)/st
raw=(d/"mem").read_bytes(); mem={struct.unpack_from("<Q",raw,i)[0]:raw[i+8:i+4104] for i in range(0,len(raw),4104)}
l=next(l for l in (d/"maps").read_text().splitlines() if "[stack]" in l); s,e=(int(v,16) for v in l.split()[0].split("-"))
ps=sorted(p for p in mem if s<=p<e); lo=ps[0]; data=b"".join(mem[p] for p in ps)
def w(a): return struct.unpack_from("<Q",data,a-lo)[0]
fr={}
for a in range(lo,e-16,8):
    v,r=w(a),w(a+8)
    if a<v<e and v%16==0 and 0x1100000<r<0x2000000: fr[a]=(v,r)
sy=heap.symbols(b,{r for v,r in fr.values()})
# longest chains from the deepest leftovers
seen=set()
n=0
for a in sorted(fr):
    if a in seen: continue
    chain=[];x=a
    while x in fr and x not in seen: chain.append(x); seen.add(x); x=fr[x][0]
    if len(chain)<3: continue
    n+=1
    if n>int(sys.argv[4] if len(sys.argv)>4 else 3): break
    print("--- chain")
    for x in chain:
        v,r=fr[x]; f=[y for y in sy.get(r,[])]
        size=v-x
        if size>400: print(f"  at {(e-x)/1024:6.1f} KiB from the top, caller frame {size:6} bytes: {heap.short(f[-1][0])[:140] if f else hex(r)}")
