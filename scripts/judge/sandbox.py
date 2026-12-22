"""Where everything of a candidate runs: its build scripts, its tests and its binary."""

from pathlib import Path

HOME = Path.home()


def sandbox(readable=(), writable=None, network=False, env=None):
    """The `bwrap` command to put before another. Inside, the disk is read-only, the home folder,
    /tmp, /run and /dev/shm are empty but for `readable` and the folders of `writable`, each at
    the path it names, and no process, socket, bus or environment variable of the user exists. It
    ends with the process that started it."""
    command = ["bwrap", "--die-with-parent", "--new-session", "--unshare-user", "--unshare-ipc", "--unshare-pid",
               "--unshare-uts", *([] if network else ["--unshare-net"]), "--ro-bind", "/", "/", "--proc", "/proc",
               "--dev", "/dev", "--tmpfs", "/tmp", "--tmpfs", "/run", "--tmpfs", HOME, "--clearenv"]
    if network:
        # /etc/resolv.conf points here.
        command += ["--ro-bind-try", "/run/systemd/resolve", "/run/systemd/resolve"]
    for path in readable:
        command += ["--ro-bind", path, path]
    for path, inside in (writable or {}).items():
        command += ["--bind", path, inside]
    for name, value in {"HOME": HOME, "PATH": "/usr/bin:/bin", "LANG": "C.UTF-8", **(env or {})}.items():
        command += ["--setenv", name, value]
    return [*map(str, command)]
