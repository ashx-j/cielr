"""shared.py <sym binary> <pages.json>: the program's pages in memory by crate and kind, in KiB, and of those the listed part."""
import json, re, subprocess, sys
from bisect import bisect_right
from collections import defaultdict
b, pj = sys.argv[1:3]
secs=[]
for l in subprocess.run(["readelf","-SW",b],capture_output=True,text=True).stdout.splitlines():
    m=re.match(r"\s*\[\s*\d+\]\s+(\S+)\s+\S+\s+(\w+)\s+(\w+)\s+(\w+)\s+\w+\s+(\S*A\S*)",l)
    if m and m[1]!=".tbss": secs.append((int(m[2],16),int(m[4],16),m[1]))
syms=sorted({(int(f[1],16),int(f[2],0),f[7],f[3]) for f in (l.split(None,7) for l in subprocess.run(["readelf","-sW",b],capture_output=True,text=True).stdout.splitlines()) if len(f)>7 and f[3] in("FUNC","OBJECT") and f[6].isdigit() and int(f[2],0)})
st=[s[0] for s in syms]
G=[("regex and globs",r"^(regex|regex_automata|regex_syntax|aho_corasick|globset|ignore|bstr|walkdir)$"),("TLS (rustls, webpki, ring)",r"^(rustls|webpki|ring|rustls_pki_types|rustls_platform_verifier|untrusted|openssl_probe|subtle|zeroize)$"),("tokio, mio, signal, socket",r"^(tokio|mio|signal_hook_registry|socket2|bytes)$"),("serde and serde_json",r"^(serde|serde_core|serde_json|itoa|zmij|ryu)$"),("addresses (url, idna, ICU)",r"^(url|idna|idna_adapter|icu_.*|form_urlencoded|percent_encoding|utf8_iter|zerovec|smallvec|tinystr)$"),("httparse, base64, memchr",r"^(httparse|base64|memchr)$"),("cielR",r"^cielr$"),("Rust's standard library",r"^(std|core|alloc|hashbrown|std_detect|compiler_builtins|miniz_oxide|gimli|addr2line|object|rustc_demangle)$")]
def crate(n):
    c=re.findall(r"C[s][0-9A-Za-z]*_(\d+)([A-Za-z_0-9]+)",n); c=[x[1][:int(x[0])] for x in c]
    if not c: return "ring" if re.search(r"ring_core|nistz|p256|p384|aes|chacha|25519|sha\d|bn_|gcm|fe_",n) else "C library"
    if "cielr" in c: return "cielr"
    own=[x for x in c if x not in("core","alloc","std")]; return own[0] if own else "std"
def group(n):
    c=crate(n)
    return next((g for g,p in G if re.match(p,c)),"C library" if c=="C library" else "other crates: "+c)
pages=[int(k) for k,v in json.load(open(pj)).items() if v=="file" and int(k)<1<<40]
code,ro=defaultdict(float),defaultdict(float)
for p in pages:
    at=p
    while at<p+4096:
        sec=next(((s,z,n) for s,z,n in secs if s<=at<s+z),None)
        if not sec: at=min([s for s,_,_ in secs if s>at]+[p+4096]); continue
        end=min(p+4096,sec[0]+sec[1]); i=bisect_right(st,at)-1
        if i>=0 and at<syms[i][0]+syms[i][1]: n=syms[i][2]; stop=min(end,syms[i][0]+syms[i][1])
        else: n=None; stop=min(end,st[i+1]) if i+1<len(st) else end
        k=(stop-at)/1024
        if sec[2].startswith(".text"): code[(group(n) if n else "between functions", sec[2])]+=k
        else: ro[sec[2]]+=k
        at=max(stop,at+1)
print(f"program in memory {len(pages)*4} KiB, for each of 5: {len(pages)*4/5:.0f}")
gs=defaultdict(lambda:[0,0])
for (g,s),k in code.items(): gs[g][s!=".text.hot"]+=k
small=[g for g,v in gs.items() if g.startswith("other crates") and sum(v)<12]
for g in small: v=gs.pop(g); gs["other crates"][0]+=v[0]; gs["other crates"][1]+=v[1]
for g,(h,c) in sorted(gs.items(),key=lambda x:-sum(x[1])): print(f"  {g:34} listed {h:7.0f}  other {c:6.0f}")
for s,k in sorted(ro.items(),key=lambda x:-x[1]): print(f"  constants {s:24} {k:7.0f}")
