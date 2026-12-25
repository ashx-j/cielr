from rev import *
begin()
good, bad = (C / "bundle.pem").read_text(), Path("/etc/ssl/certs/ca-certificates.crt").read_text()
for name, first, then in (("trusted, then removed", good, bad), ("missing, then added", bad, good), ("trusted, then empty", good, "")):
    for when in ("before new", "after new", "after a turn, new connection"):
        for b in ("release", "base", "head"):
            h = Home(b); f = h.dir / "roots.pem"; f.write_text(first); p = Provider(idle=.1); x = h.start(SSL_CERT_FILE=str(f))
            if when == "before new": f.write_text(then)
            x.new()
            if when == "after new": f.write_text(then)
            if when.startswith("after a turn") and first == good: x.ask(); f.write_text(then); time.sleep(.3)
            k = len(p.ev); x.write(x.prompt()); time.sleep(.3); got_ = [w for *_, w, q in p.ev[k:] if w in ("request", "error")]; x.write(x.cancel()); x.end(); p.close(); h.drop(); print(f"{name:24} {when:30} {b:8}", got_[:1])
