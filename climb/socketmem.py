"""Says what a thread on a WebSocket holds in memory more than one on HTTP, from the page tables.

  socketmem.py report <checkout of cielR> [plays]   builds the binary with and without symbols, about 1 hour
  socketmem.py sizes <checkout> <plays> <label>=<binary>...   only the totals, for binaries that are there

The checkout needs the play `websocket` in scripts/layout/session.py. Both ways play the same turns:
one with 6 tools and one after it. A piece is the 64 KiB in which Linux maps the binary.
"""
import importlib.util, json, os, re, struct, subprocess, sys, threading, time
from collections import Counter, defaultdict
from pathlib import Path
from statistics import median

PAGE, PIECE = 4096, 1 << 16


def real(checkout, name):
    sys.path.insert(0, str(Path(checkout) / "scripts/layout"))
    spec = importlib.util.spec_from_file_location(f"real_{name}", Path(checkout) / f"scripts/layout/{name}.py")
    module = importlib.util.module_from_spec(spec); spec.loader.exec_module(module)
    return module


def sample(pid, binary):
    """The pages of the binary that are there, and the KiB of each other kind of memory."""
    pages, kinds, private = [], Counter(), 0
    with open(f"/proc/{pid}/pagemap", "rb") as table:
        for block in re.split(r"(?m)^(?=[0-9a-f]+-[0-9a-f]+ )", open(f"/proc/{pid}/smaps").read())[1:]:
            head, *rest = block.splitlines(); span, rights, _, _, inode, *path = head.split(None, 5)
            start, end = (int(part, 16) for part in span.split("-"))
            field = {k: int(v) for k, v in re.findall(r"^(\w+): +(\d+) kB", block, re.M)}
            path = path[0] if path else ""
            if path == str(binary):
                table.seek(start // PAGE * 8); entries = table.read((end - start) // PAGE * 8)
                found = [start + at * PAGE for at, (e,) in enumerate(struct.iter_unpack("<Q", entries)) if e >> 63]
                pages += found; kinds["written pages of the binary"] += field["Anonymous"]; kinds["the binary"] += field["Rss"] - field["Anonymous"]
            elif path in ("[heap]", "[stack]"): kinds[path] += field["Rss"]
            elif path.startswith("["): kinds["kernel's own"] += field["Rss"]
            elif path: kinds[path] += field["Rss"]
            else: kinds["heap chunks of 1 MiB" if (end - start) % (1 << 20) == 0 or start % (1 << 20) == 0 else "stacks and other mappings"] += field["Rss"]
    for name, value in re.findall(r"^(Vm\w+|Threads):\s+(\d+)", open(f"/proc/{pid}/status").read(), re.M):
        if name == "VmPTE": kinds["page tables"] = int(value)
    kinds["all but page tables"] = sum(v for k, v in kinds.items() if k != "page tables")
    return {"pages": pages, "kib": kinds}


def play(session, on):
    def both(start, work, write):
        ciel = start("chatgpt", CIELR_WEBSOCKET="on" if on else "off"); provider = ciel.provider
        def show(what):
            time.sleep(0.5)
            print("SAMPLE " + json.dumps({"state": what, **sample(ciel.process.pid, ciel.scratch / "cielr")}), flush=True)
        if not on: provider.opened.set()
        ciel.activate("session/new")
        ciel.turn("Hello.", [write(150), provider.opened], told=write(5000)); show("1 answer")
        ciel.turn("Repair the parser.", [work.grep()], [work.read(8000)], [work.edit()], [work.bash()], [("ciel.tool_search", {"text": "preview"})],
                  [("ciel.open_preview", {"text": "/"})], [write(800)]); show("a turn with 6 tools")
        ciel.turn("And now?", [work.bash()], ["Done."]); show("a turn after it")
        if on and provider.over_websocket != 9: raise SystemExit(f"only {provider.over_websocket} requests came over the socket")
        ciel.end()
    return both


def child(checkout, binary, what):
    session = real(checkout, "session")
    session.PLAYS |= {"memory-off": play(session, False), "memory-on": play(session, True)}
    session.main(os.path.abspath(binary), what)


def played(checkout, binary, what):
    done = subprocess.run([sys.executable, "-B", __file__, "child", checkout, binary, what], check=True, stdout=subprocess.PIPE, text=True)
    return {s["state"]: s for line in done.stdout.splitlines() if line.startswith("SAMPLE ") for s in [json.loads(line[7:])]}


def table(samples):
    """samples: label -> list of plays."""
    labels = list(samples)
    for state in samples[labels[0]][0]:
        print(f"\n{state}, median KiB of {len(samples[labels[0]])} plays: {' | '.join(labels)}")
        for kind in sorted({k for plays in samples.values() for p in plays for k in p[state]["kib"]}, key=lambda k: (k == "all but page tables", k)):
            row = [median(p[state]["kib"].get(kind, 0) for p in samples[label]) for label in labels]
            print(f"  {kind:32} " + " ".join(f"{v:8.0f}" for v in row) + (f"   {row[-1] - row[0]:+.0f}" if len(row) > 1 else ""))


def sizes(checkout, plays, *binaries):
    samples = defaultdict(list)
    for _ in range(int(plays)):
        for named in binaries:
            label, _, path = named.partition("=")
            for way in "off", "on": samples[f"{label} {way}"].append(played(checkout, path, f"memory-{way}"))
    table(samples)
    return samples


def report(checkout, plays=9):
    layout = real(checkout, "layout")
    program, places = layout.traceable()
    os.makedirs("out", exist_ok=True)
    folder = Path(checkout).resolve() / "target/layout/plays"; folder.mkdir(exist_ok=True)
    # `layout` plays what a session.py next to it knows. This one knows the 2 plays above too.
    (folder / "session.py").write_text(f"import sys\nsys.path.insert(0, {str(Path(__file__).parent)!r})\nimport socketmem\nsocketmem.child({str(Path(checkout).resolve())!r}, sys.argv[1], sys.argv[2])\n")
    shipped = layout.shipped(program)
    totals = sizes(checkout, plays, f"shipped={shipped}")
    layout.HERE = folder
    marked = sizes(checkout, plays, f"with symbols={program.path}")
    sections = [(int(a, 16), int(s, 16), n) for n, a, s in re.findall(r"\[ *\d+\] (\S+) +\S+ +(\w+) +\w+ +(\w+)", "\n".join(program.readelf("-S"))) if int(a, 16)]
    ran = {way: set(layout.session(program, f"memory-{way}")) for way in ("off", "on")}
    read = {way: layout.reads(program, places, f"memory-{way}") for way in ("off", "on")}
    json.dump({"ran": {w: sorted(v) for w, v in ran.items()}, "read": {w: [*v] for w, v in read.items()}, "marked": marked, "totals": totals,
               "functions": [(a, program.sizes.get(a, 0), n[0]) for a, n in sorted(program.functions.items())], "places": places, "sections": sections}, open("out/socketmem.json", "w"))
    only = ran["on"] - ran["off"]
    print(f"\n{len(only)} functions of {sum(program.sizes[a] for a in only) / 1024:.0f} KiB run only with the socket, {len(ran['on'] & ran['off'])} of {sum(program.sizes[a] for a in ran['on'] & ran['off']) / 1024:.0f} KiB with both")
    state = "a turn after it"
    often = {way: Counter(p for s in marked[f"with symbols {way}"] for p in s[state]["pages"]) for way in ("off", "on")}
    most = plays // 2 if isinstance(plays, int) else int(plays) // 2
    there = {way: {p for p, n in found.items() if n > most} for way, found in often.items()}
    pieces = defaultdict(list)
    for page in sorted(there["on"] - there["off"]): pieces[page // PIECE * PIECE].append(page)
    listed = set(layout.listed())
    byte = lambda start, size, pages: any(p < start + size and start < p + PAGE for p in pages)
    print(f"\npages only the thread with the socket holds after {state}: {sum(map(len, pieces.values())) * 4} KiB in {len(pieces)} pieces; only the other one: {len(there['off'] - there['on']) * 4} KiB")
    by = Counter()
    for start, pages in pieces.items():
        section = next((n for a, s, n in sections if a < start + PIECE and start < a + s and a <= pages[0] < a + s + PAGE), "?")
        by[section] += len(pages) * 4
        mine = sorted((a, program.sizes[a], program.functions[a][0]) for a in only if start - program.sizes[a] < a < start + PIECE)
        consts = [(a, s, n) for a, s, n in places if a < start + PIECE and start < a + s and n in read["on"] and n not in read["off"]]
        print(f"\n{start:#x} {section}: {len(pages) * 4} KiB. {len(mine)} functions that only the socket runs, {sum(s for _, s, _ in mine)} bytes; {len(consts)} constants only it reads, {sum(s for _, s, _ in consts)} bytes")
        for a, s, n in (mine + consts)[:12]: print(f"    {a:#x} {s:6} {'' if layout.plain(n) in listed or n in listed else '(not listed) '}{demangled(n)}")
    print("\nby section, KiB:", dict(by))
    print("\nall functions only the socket runs, by size:")
    for a in sorted(only, key=lambda a: -program.sizes[a])[:60]: print(f"  {program.sizes[a]:6} {a:#x} {demangled(program.functions[a][0])}")


def demangled(name):
    """The words of a symbol's path."""
    return "::".join(re.findall(r"(?<=\d)(?:[a-z_][a-z_0-9]*|[A-Z][A-Za-z0-9]*)", re.sub(r"Cs[0-9A-Za-z]+_", "", name)))[:150] or name[:150]


if __name__ == "__main__":
    {"child": child, "sizes": sizes, "report": report}[sys.argv[1]](*sys.argv[2:])
