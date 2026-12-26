"""play.py <binary> <state>: one of session.py's sessions, or its part up to `turn` (after a turn), `first`, `empty`, `long`, killed there."""
import os, sys
from pathlib import Path
sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "scripts/layout"))
import session
b, what = sys.argv[1:]
cut = {"at_turn": "everyday", "at_first": "answered", "at_empty": "empty", "at_long": "resumed"}
if what in cut:
    def show(self, _): self.kill(); raise SystemExit(0)
    session.Ciel.show = show
try: session.main(os.path.abspath(b), cut.get(what, what)); code = 0
except SystemExit as e: code = e.code or 0
print(code); sys.stdout.flush(); os._exit(0 if not code else 1)
