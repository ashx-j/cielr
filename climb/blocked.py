"""paths.py under a filter that fails openat2 with an errno: blocked.py <errno> <paths.py arguments>"""
import ctypes, struct, sys
e = int(sys.argv.pop(1)); libc = ctypes.CDLL(None, use_errno=True)
f = b"".join(struct.pack("HBBI", *x) for x in [(0x20, 0, 0, 0), (0x15, 0, 1, 437), (6, 0, 0, 0x50000 | e), (6, 0, 0, 0x7fff0000)]); b = ctypes.create_string_buffer(f)
p = ctypes.create_string_buffer(struct.pack("HxxxxxxQ", 4, ctypes.addressof(b))); assert libc.prctl(38, 1, 0, 0, 0) == 0 and libc.prctl(22, 2, p) == 0
import paths, differ as d
for n in [n for n in vars(d) if n.startswith("case_")]: delattr(d, n)
d.case_paths, d.case_asks = paths.case_paths, paths.case_asks
sys.exit(d.main())
