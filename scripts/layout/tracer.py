"""Notes which functions of a program run, with a breakpoint at the start of each. A function's split
part, `<function>.cold`, has one at every instruction, because the function jumps into the middle.

Every function keeps its breakpoint until it first runs, so a traced program is almost as fast as
an untraced one. Linux on x86-64 only.
"""

import ctypes
import os
import re
import signal
import subprocess
from pathlib import Path

LIBC = ctypes.CDLL(None, use_errno=True)
LIBC.ptrace.argtypes = [ctypes.c_long, ctypes.c_long, ctypes.c_void_p, ctypes.c_void_p]
LIBC.ptrace.restype = ctypes.c_long
TRACEME, PEEKUSER, POKEUSER, CONT, DETACH, SETOPTIONS, GETEVENTMSG = 0, 3, 6, 7, 17, 0x4200, 0x4201
FORK, VFORK, CLONE, EXEC = 1, 2, 3, 4
FOLLOW = sum(1 << event for event in (FORK, VFORK, CLONE, EXEC)) | 1 << 20  # PTRACE_O_EXITKILL
RIP = 16 * 8
WALL = 0x40000000
INT3 = 0xCC


class Program:
    """A static binary that still has its symbols."""

    def __init__(self, path):
        self.path = Path(path).resolve()
        self.image = self.path.read_bytes()
        # The names at each address. A symbol of size 0 is a label in assembly.
        self.functions, self.sizes = {}, {}
        for line in self.readelf("-s"):
            field = line.split()
            if len(field) > 7 and (field[3] == "FUNC" or field[7].endswith(".cold")) and field[6].isdigit():
                address = int(field[1], 16)
                self.functions.setdefault(address, []).append(field[7])
                self.sizes[address] = max(int(field[2], 0), self.sizes.get(address, 0))
        for address, part in self.split():
            self.functions.setdefault(address, []).append(part)
        # Of each code section: its address, its bytes, and those with the breakpoints.
        self.code = []
        for line in self.readelf("-S"):
            if found := re.match(r"\s*\[\s*\d+\] \.text\S*\s+\S+\s+(\w+)\s+(\w+)\s+(\w+)", line):
                address, offset, size = (int(text, 16) for text in found.groups())
                plain = self.image[offset:offset + size]
                marked = bytearray(plain)
                for function in self.functions:
                    if address <= function < address + size:
                        marked[function - address] = INT3
                self.code.append((address, plain, bytes(marked)))
        if not self.functions:
            raise SystemExit(f"{path} has no symbols")

    def lines(self, *command):
        return subprocess.run([*command, self.path], check=True, capture_output=True, text=True).stdout.splitlines()

    def readelf(self, what):
        return self.lines("readelf", "-W", what)

    def split(self):
        """The address of each instruction of the split parts, with the name of its part."""
        part = None
        for line in self.lines("objdump", "-dw", "--no-show-raw-insn"):
            if header := re.match(r"[0-9a-f]+ <(.+)>:$", line):
                part = header[1] if header[1].endswith(".cold") else None
            elif part and (found := re.match(r"\s*([0-9a-f]+):\t", line)):
                yield int(found[1], 16), part

    def runs_in(self, pid):
        try:
            with open(f"/proc/{pid}/exe", "rb") as file:
                return os.fstat(file.fileno()).st_size == len(self.image) and file.read() == self.image
        except OSError:
            return False

    def original(self, address):
        """The byte a breakpoint at this address replaced, or None when it has none."""
        for start, plain, marked in self.code:
            if start <= address < start + len(plain) and marked[address - start] != plain[address - start]:
                return plain[address - start]


def poke(pid, address, data):
    with open(f"/proc/{pid}/mem", "r+b", buffering=0) as memory:
        memory.seek(address)
        memory.write(data)


def ptrace(request, tid, address=0, data=0):
    return LIBC.ptrace(request, tid, address, data)


def trace(program, command, **options):
    """Runs the command to its end. Returns the addresses of the functions of `program` that it and
    its children ran, in order, and its exit code. What `program` starts runs untraced, because a
    traced process does not stay stopped, and a test stops Claude Code."""
    root = os.fork()
    if root == 0:
        ptrace(TRACEME, 0)
        os.kill(os.getpid(), signal.SIGSTOP)
        os.chdir(options.get("cwd", "."))
        if "log" in options:
            log = os.open(options["log"], os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
            os.dup2(log, 1)
            os.dup2(log, 2)
        os.execvpe(command[0], [str(part) for part in command], options.get("env", os.environ))
    os.waitpid(root, 0)
    ptrace(SETOPTIONS, root, 0, FOLLOW)
    ptrace(CONT, root)
    # Of each thread, whether it runs `program`.
    ours, ran, code = {root: False}, {}, None
    # A new thread starts with a SIGSTOP of ptrace's own. It can come before the parent's event, and
    # then the thread waits in `early`, because nobody knows yet whose code it runs.
    early, expected = set(), set()
    child = ctypes.c_ulong()
    while True:
        try:
            tid, status = os.waitpid(-1, WALL)
        except ChildProcessError:
            return list(ran), code
        if os.WIFEXITED(status) or os.WIFSIGNALED(status):
            ours.pop(tid, None)
            if tid == root:
                code = os.waitstatus_to_exitcode(status)
            continue
        if tid not in ours:
            early.add(tid)
            continue
        stopped, event = os.WSTOPSIG(status), status >> 16
        if event in (FORK, VFORK, CLONE):
            ptrace(GETEVENTMSG, tid, 0, ctypes.addressof(child))
            ours[child.value] = ours[tid]
            if child.value in early:
                early.discard(child.value)
                ptrace(CONT, child.value)
            else:
                expected.add(child.value)
        elif event == EXEC:
            started = ours[tid]
            ours[tid] = program.runs_in(tid)
            if started and not ours[tid]:
                del ours[tid]
                ptrace(DETACH, tid)
                continue
            if ours[tid]:
                for address, _, marked in program.code:
                    poke(tid, address, marked)
        elif stopped == signal.SIGSTOP and tid in expected:
            expected.discard(tid)
        elif stopped == signal.SIGTRAP and ours[tid]:
            address = ptrace(PEEKUSER, tid, RIP) - 1
            byte = program.original(address)
            if byte is not None:
                ran.setdefault(address)
                poke(tid, address, bytes([byte]))
                ptrace(POKEUSER, tid, RIP, address)
        elif not event:
            ptrace(CONT, tid, 0, stopped)
            continue
        ptrace(CONT, tid)
