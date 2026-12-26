"""certs.py <pem chain, leaf first> [root.der]: how long Windows takes to check a chain as rustls-platform-verifier asks it to, 1st to 4th time in a new process. Loads no ssl module, which would read the stores first."""
import base64, ctypes, ctypes.wintypes as w, re, sys, time
c = ctypes.WinDLL("crypt32", use_last_error=True); P = ctypes.c_void_p
for n in ("CertOpenStore", "CertCreateCertificateContext"): getattr(c, n).restype = P
c.CertOpenStore.argtypes = [P, w.DWORD, P, w.DWORD, P]; c.CertAddEncodedCertificateToStore.argtypes = [P, w.DWORD, ctypes.c_char_p, w.DWORD, w.DWORD, P]
ders = [base64.b64decode(re.sub(r"\s", "", b)) for b in re.findall(r"BEGIN CERTIFICATE-----(.*?)-----END", open(sys.argv[1]).read(), re.S)]
class Ids(ctypes.Structure): _fields_ = [("n", w.DWORD), ("ids", P)]
class Usage(ctypes.Structure): _fields_ = [("type", w.DWORD), ("ids", Ids)]
class Para(ctypes.Structure): _fields_ = [("cb", w.DWORD), ("usage", Usage), ("policy", Usage), ("timeout", w.DWORD), ("fresh", w.BOOL), ("seconds", w.DWORD), ("p", P), ("strong", P), ("flags", w.DWORD)]
class Config(ctypes.Structure): _fields_ = [("cb", w.DWORD), ("a", P * 3), ("n", w.DWORD), ("stores", P), ("flags", w.DWORD), ("timeout", w.DWORD), ("max", w.DWORD), ("cycle", w.DWORD), ("root", P), ("people", P), ("xflags", w.DWORD)]
c.CertGetCertificateChain.argtypes = [P, P, P, P, P, w.DWORD, P, P]; c.CertCreateCertificateChainEngine.argtypes = [P, P]; ids = (ctypes.c_char_p * 1)(b"1.3.6.1.5.5.7.3.1")
def store(items):
    s = c.CertOpenStore(2, 0, None, 4, None); out = []
    for d in items: x = P(); assert c.CertAddEncodedCertificateToStore(s, 1, d, len(d), 4, ctypes.byref(x)); out.append(x)
    return s, out
def engine(**k):
    g = Config(**k); g.cb = ctypes.sizeof(g); e = P(); assert c.CertCreateCertificateChainEngine(ctypes.byref(g), ctypes.byref(e)), ctypes.get_last_error(); return e
def check(e, flags):
    t = time.perf_counter(); s, x = store(ders); p = Para(cb=ctypes.sizeof(Para), timeout=10000); p.usage = Usage(0, Ids(1, ctypes.cast(ids, P))); got = P()
    assert c.CertGetCertificateChain(e, x[0], None, s, ctypes.byref(p), flags, None, ctypes.byref(got)); error, = ctypes.cast(got.value + 4 + 4 - 4, ctypes.POINTER(w.DWORD))[0:1]; return (time.perf_counter() - t) * 1e3, error
t = time.perf_counter(); e = engine(root=store([open(sys.argv[2], "rb").read()])[0], cb=0) if len(sys.argv) > 2 else None; made = (time.perf_counter() - t) * 1e3
FLAGS = 0x10000000 | 0x08000000 | 1
print(f"engine {made:.2f} ms;", "default engine:", ", ".join("%.2f ms (status %#x)" % check(None, FLAGS) for _ in range(4)), "" if not e else "; extra root: " + ", ".join("%.2f ms (status %#x)" % check(e, FLAGS) for _ in range(4)))
