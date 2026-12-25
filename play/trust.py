from rev import *
from concurrent.futures import ThreadPoolExecutor
import itertools
begin(); T = R / "trust"; shutil.rmtree(T, ignore_errors=True); T.mkdir()
def o(*a): r = subprocess.run(["openssl", *a], cwd=T, capture_output=True, text=True); assert r.returncode == 0, (a, r.stderr[-400:])
for k in ("k1", "k2", "k3", "ks"): o("ecparam", "-name", "prime256v1", "-genkey", "-noout", "-out", k)
o("genrsa", "-out", "rsa1024", "1024"); o("genrsa", "-out", "rsa2048", "2048")
CNF = "[ca]\ndefault_ca=d\n[d]\ndatabase=index\nnew_certs_dir=.\ndefault_md=sha256\npolicy=p\nrand_serial=yes\nunique_subject=no\nemail_in_dn=no\ncopy_extensions=none\n[p]\ncommonName=supplied\n[req]\ndistinguished_name=n\n[n]\n"
(T / "index").touch(); (T / "index.attr").write_text("unique_subject = no\n")
def cert(name, key, subj, ca=None, cakey=None, ext="basicConstraints=critical,CA:TRUE\nkeyUsage=critical,keyCertSign\n", start="20240101000000Z", end="20400101000000Z", v1=False):
    (T / f"{name}.cnf").write_text(CNF + ("" if v1 else "[x]\n" + ext)); o("req", "-new", "-key", key, "-subj", subj, "-out", f"{name}.csr", "-config", f"{name}.cnf")
    o("ca", "-batch", "-config", f"{name}.cnf", "-in", f"{name}.csr", "-out", name, "-notext", "-startdate", start, "-enddate", end, *(() if v1 else ("-extensions", "x")), *(("-selfsign", "-keyfile", key) if not ca else ("-cert", ca, "-keyfile", cakey)))
    return (T / name).read_text()
A = cert("A", "k1", "/CN=Root A"); old = cert("Aold", "k1", "/CN=Root A", start="20100101000000Z", end="20110101000000Z"); B2 = cert("A2", "k2", "/CN=Root A"); C3 = cert("C", "k3", "/CN=Root C"); V1 = cert("V1", "k1", "/CN=Root A", v1=True)
NOCA = cert("NOCA", "k1", "/CN=Root A", ext="basicConstraints=critical,CA:FALSE\n"); NAMES = cert("NAMES", "k1", "/CN=Root A", ext="basicConstraints=critical,CA:TRUE\nnameConstraints=critical,permitted;DNS:example.com\n"); NAMESOK = cert("NAMESOK", "k1", "/CN=Root A", ext="basicConstraints=critical,CA:TRUE\nnameConstraints=critical,permitted;DNS:openai.com\n")
WEIRD = cert("WEIRD", "k1", "/CN=Root A", ext="basicConstraints=critical,CA:TRUE\n1.2.3.4=critical,DER:0500\n"); R1 = cert("R1", "rsa1024", "/CN=Root R"); R2 = cert("R2", "rsa2048", "/CN=Root R2")
I = cert("I", "k3", "/CN=Middle", "A", "k1")
S0 = f"subjectAltName=DNS:{HOST}\nbasicConstraints=CA:FALSE\n"; EKU = "extendedKeyUsage=serverAuth\n"; h1 = "/CN=" + HOST
leaf = {"ok": cert("ok", "ks", h1, "A", "k1", S0 + EKU), "over": cert("over", "ks", h1, "A", "k1", S0 + EKU, "20200101000000Z", "20210101000000Z"), "not yet": cert("notyet", "ks", h1, "A", "k1", S0 + EKU, "20380101000000Z", "20390101000000Z"),
        "other host": cert("other", "ks", h1, "A", "k1", "subjectAltName=DNS:example.com\n" + EKU), "for clients": cert("clients", "ks", h1, "A", "k1", S0 + "extendedKeyUsage=clientAuth\n"), "no usage": cert("nousage", "ks", h1, "A", "k1", S0), "critical": cert("critical", "ks", h1, "A", "k1", S0 + EKU + "1.2.3.4=critical,DER:0500\n"),
        "by A2": cert("byA2", "ks", h1, "A2", "k2", S0 + EKU), "self": cert("self", "ks", h1, ext=S0 + EKU), "middle": cert("mid", "ks", h1, "I", "k3", S0 + EKU), "by weak": cert("weak", "ks", h1, "R1", "rsa1024", S0 + EKU), "by rsa": cert("rsa", "ks", h1, "R2", "rsa2048", S0 + EKU)}
leaf["middle+"] = leaf["middle"] + I
SYS = Path("/etc/ssl/certs/ca-certificates.crt").read_text()
def crlf(t): return t.replace("\n", "\r\n")
def wide(t): ls = t.split("\n"); return "\n".join([ls[0], "".join(ls[1:-2]), ls[-2], ""])
files = {"system+A": SYS + A, "A": A, "A,A": A + A, "expired A": old, "A+expired A": A + old, "expired A+A": old + A, "A+A2": A + B2, "A2+A": B2 + A, "only A2": B2, "A,A2,A2": A + B2 + B2, "system+A2+A": SYS + B2 + A, "v1 A": V1, "A+v1": A + V1, "not CA": NOCA, "names": NAMES, "names ok": NAMESOK, "A+names": A + NAMES, "names+A": NAMES + A, "strange critical": WEIRD, "system": SYS, "C": C3, "system+C": SYS + C3,
         "crlf": crlf(SYS + A), "1 line": wide(A), "no end line": A.rstrip("\n"), "cut": A[:-60], "broken+A": A.replace("MII", "M!I", 1) + A, "broken C+A": C3[:300] + "\n" + A, "comment": "# x\n" + A + "junk", "bom": "﻿" + A, "trusted": A.replace("CERTIFICATE", "TRUSTED CERTIFICATE"), "x509": A.replace("CERTIFICATE", "X509 CERTIFICATE"), "spaces": A.replace("\n", " \n"), "leaf": leaf["ok"], "self": leaf["self"], "middle root": I, "R1": R1, "R2": R2, "empty": "", "junk": "hello\n" * 9000, "long line+A": "x" * 70000 + "\n" + A, "system,system,A": SYS + SYS + A}
stores = {}
n = 0
for k, t in files.items(): n += 1; f = T / f"f{n}.pem"; f.write_text(t, newline=""); stores["file " + k] = {"SSL_CERT_FILE": str(f)}
def d(name, **fs):
    p = T / name; p.mkdir()
    for k, t in fs.items(): (p / k).write_text(t)
    return p
da, dc, de, d2, dx = d("da", a=A, c=C3), d("dc", c=C3), d("de"), d("d2", a=A, b=B2), d("dx", a=old, v=V1, l=leaf["ok"])
os.symlink("a", da / "0a.0"); os.symlink("gone", da / "0b.0"); (da / "sub").mkdir(); os.symlink("loop", dc / "loop")
fa, fc = T / "f2.pem", T / "fc.pem"; fc.write_text(C3); no = T / "none"
for k, v in {"dir A": {"SSL_CERT_DIR": da}, "dir C": {"SSL_CERT_DIR": dc}, "dir empty": {"SSL_CERT_DIR": de}, "dir gone": {"SSL_CERT_DIR": no}, "dir C:A": {"SSL_CERT_DIR": f"{dc}:{da}"}, "dir :A": {"SSL_CERT_DIR": f":{da}"}, "dir A:gone": {"SSL_CERT_DIR": f"{da}:{no}"}, "dir A,A2": {"SSL_CERT_DIR": d2}, "dir old,v1": {"SSL_CERT_DIR": dx}, "file C dir A": {"SSL_CERT_FILE": fc, "SSL_CERT_DIR": da}, "file A dir C": {"SSL_CERT_FILE": fa, "SSL_CERT_DIR": dc}, "file A dir empty": {"SSL_CERT_FILE": fa, "SSL_CERT_DIR": de}, "file A dir ''": {"SSL_CERT_FILE": fa, "SSL_CERT_DIR": ""}, "file '' dir A": {"SSL_CERT_FILE": "", "SSL_CERT_DIR": da}, "file '' dir ''": {"SSL_CERT_FILE": "", "SSL_CERT_DIR": ""}, "file gone": {"SSL_CERT_FILE": no}, "file gone dir A": {"SSL_CERT_FILE": no, "SSL_CERT_DIR": da}, "file is dir A": {"SSL_CERT_FILE": da}, "dir is file A": {"SSL_CERT_DIR": fa}, "none": {}, "file A dir A2": {"SSL_CERT_FILE": fa, "SSL_CERT_DIR": d2}}.items(): stores[k] = {a: str(b) for a, b in v.items()}
FULL = "full" in sys.argv
def play(b, store, l):
    h = Home(b); p = Provider(proxy=True, port=0); f = T / f"{l}.chain".replace(" ", "_"); p.ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER); p.ctx.load_cert_chain(f, T / "ks")
    env = {k: v for k, v in h.env.items() if k != "SSL_CERT_FILE"}; h.env = env; x = None
    try:
        try: x = h.start(HTTPS_PROXY=f"http://127.0.0.1:{p.port}", **stores[store])
        except Exception as e: time.sleep(.05); return "no start " + repr(e)[:60] + (h.dir / "err").read_text()[-300:].replace(str(T), "")
        try: x.new()
        except BrokenPipeError: x.sid = None; x.made = {"error": {"message": "dead"}}
        if not x.sid: time.sleep(.05); return "no session " + got(x.made) + (h.dir / "err").read_text()[-300:].replace(str(T), "")
        if FULL: r = x.ask()[1]
        else:
            x.write(x.prompt()); t = time.monotonic(); r = None
            while not r and time.monotonic() < t + 20:
                time.sleep(.004)
                for e in list(p.ev):
                    if e[2] == "request": r = "yes"
                    if e[2] in ("error", "cut", "end", "reset"): r = r or "no " + re.sub(r"\(_ssl.*", "", str(e[3].get("e", e[2])))
                if x.over: r = "over " + (h.dir / "err").read_text()[-200:]
        err = (h.dir / "err").read_text()
        return (r or "nothing") + (" ERR " + err[-200:].replace(str(T), "") if err else "")
    finally:
        if x: x.p.kill(); x.p.wait()
        p.close(); h.drop()
for l, t in leaf.items(): (T / f"{l}.chain".replace(" ", "_")).write_text(t)
jobs = list(itertools.product(stores, leaf)); seen = {}; bad = 0
with ThreadPoolExecutor(int(os.environ.get("J", 6))) as e:
    for (s, l), r in zip(jobs, e.map(lambda j: [play(b, *j) for b in ("release", "base", "head")], jobs)):
        r = [q.replace("SSLV3_ALERT_UNSUPPORTED_CERTIFICATE] sslv3 alert unsupported certificate", "SSLV3_ALERT_CERTIFICATE_UNKNOWN] sslv3 alert certificate unknown").strip(" (") for q in r] if l == "for clients" else r
        k = "yes" if r[0] == "yes" else r[0][:60]; seen[k] = seen.get(k, 0) + 1
        if len(set(r)) > 1: bad += 1; print("DIFF", s, "|", l, "|", r, flush=True)
print(len(jobs), "cases,", bad, "differ;", seen)
