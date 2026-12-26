"""owners.py <log binary> <inv out> <state>...: the pages of the heap by owner. Each page is shared out among the owners of its live
blocks by their size, so the free blocks beside them count to the same owners in a column of their own. Means of all states given."""
import gzip, json, re, sys
from collections import defaultdict
from pathlib import Path
import heap
binary, out, *states = sys.argv[1:]
GROUPS = [
 ("root certificates", r"roots::"), ("signal table", r"signal"), ("TLS sessions kept", r"tls::sessions|Sessions"), ("TLS configuration", r"tls::|TLS config|Tls as core|WebPkiServer|CryptoProvider"),
 ("connection (HTTP and TLS)", r"http::|rustls"), ("MCP", r"mcp::"), ("prompt and tools (JSON)", r"PrefixBody|bodies::"), ("log of the thread", r"session::|History|LogItem|engine::log"),
 ("stdin and stdout", r"stdio|unread|JoinInner|std::io"), ("sign-in, models, catalog", r"auth::|catalog|models|status"), ("thread and session state", r"engine::|acp::(session|server|agent|peer)|approvals|tools::"), ("tokio", r"tokio|mio"), ]
def group(names):
    text = " ".join(names)
    if "acp::serve" in text and re.search(r"tokio::sync::watch::channel::<\(\)>|OsStorage", text) or "signal_hook" in text or "tokio::signal" in text: return "signal table"
    if "roots::" in text: return "root certificates"
    inner = [n for n in names if re.match(r"<?(cielr|rustls|tokio|mio)", n) and "heaplog" not in n and "cielr::main" not in n and "acp::serve" not in n and "tokio::runtime::task" not in n and "tokio::task::local" not in n and "block_on" not in n and "Coop" not in n]
    text = " ".join(inner[:6])
    if "acp::serve::<" in " ".join(names) and re.search(r"mio::event|wheel::Wheel|CurrentThread|BlockingPool|LocalSet|ShardedList|runtime::builder", " ".join(names[:12])): return "tokio"
    for name, pattern in GROUPS:
        if re.search(pattern, text): return name
    return "other"
total = defaultdict(lambda: [0.0] * 4); free = heads = 0.0; rest = defaultdict(float); cut = []
for state in states:
    path = Path(f"{out}/{state}.heaplog")
    if not path.exists(): path.write_bytes(gzip.open(f"{path}.gz").read())
    now, _, _ = heap.live(str(path), int(Path(f"{out}/{state}/logged").read_text()))
    pages = {int(k) for k, v in json.loads(Path(f"{out}/{state}/pages.json").read_text()).items() if v == "anon"}
    sy = heap.symbols(binary, {a for o in now.values() for a in o[2]}); on = defaultdict(list); chunks = set()
    for b, (size, al, st) in now.items():
        c = heap.cls(size, al); real = heap.CL[c][0] if c is not None else (size + 4095) & ~4095; names = [heap.short(f[0]) for a in st for f in sy.get(a, [])]; g = group(names); total[g][0] += size / 1024; total[g][3] += 1
        if g == "other": rest[" < ".join(names[2:9])[:260]] += real / 1024
        if real <= 64 * 4096: chunks.add(b >> 20)
        a = b
        while a < b + real: n = min(b + real, (a | 4095) + 1); on[a & ~4095].append((g, n - a, max(0, min(n, b + size) - a))); a = n
    for p in pages:
        if p >> 20 not in chunks: continue
        if p % (1 << 20) < 4 * 4096: heads += 4; continue
        if p not in on: free += 4; continue
        full = sum(n for _, n, _ in on[p])
        for g, n, asked in on[p]: total[g][1] += n / 1024; total[g][2] += 4096 * n / full / 1024
k = len(states); print(f"{'KiB for 1 thread':28}{'asked for':>10}{'in memory':>10}{'with free blocks beside':>25}{'blocks':>8}")
for g, (asked, held, whole, n) in sorted(total.items(), key=lambda x: -x[1][2]): print(f"{g:28}{asked/k:10.1f}{held/k:10.1f}{whole/k:25.1f}{n/k:8.0f}")
print(f"{'free pages kept':28}{'':20}{free/k:25.1f}\n{'heads of chunks':28}{'':20}{heads/k:25.1f}\n{'sum':28}{sum(v[0] for v in total.values())/k:10.1f}{sum(v[1] for v in total.values())/k:10.1f}{(sum(v[2] for v in total.values())+free+heads)/k:25.1f}")
for n, v in sorted(rest.items(), key=lambda x: -x[1])[:14]: print(f"   other {v/k:6.2f} {n}")
