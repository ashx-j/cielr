#!/bin/bash
# Prepares a Boat sandbox for cielR: zig 0.17.0, the pinned Rust toolchain, valgrind, hardware counters, 1 clone of the public repo.
set -euo pipefail
sudo sysctl -qw kernel.perf_event_paranoid=-1 kernel.kptr_restrict=0 kernel.yama.ptrace_scope=0 || true
mkdir -p ~/.local/bin ~/.local/opt
[ -x ~/.local/bin/zig ] || { curl -fsSL https://ziglang.org/download/0.17.0/zig-x86_64-linux-0.17.0.tar.xz | tar xJ -C ~/.local/opt; ln -sf ~/.local/opt/zig-x86_64-linux-0.17.0/zig ~/.local/bin/zig; }
sudo DEBIAN_FRONTEND=noninteractive NEEDRESTART_MODE=a apt-get install -y -qq valgrind linux-tools-generic >/dev/null 2>&1
ln -sf "$(ls /usr/lib/linux-tools-*/perf | head -1)" ~/.local/bin/perf  # Ubuntu's own wrapper refuses the host's newer kernel.
cat > ~/.local/bin/agent-build <<'X'
#!/bin/bash
# Runs a heavy command when one of the sandbox's places is free. The builders have 2 (BUILD_PLACES), a machine for measuring has 1.
places=$(cat ~/.build-places 2>/dev/null || echo 2)
while :; do
  for n in $(seq "$places"); do
    exec 9> "/tmp/build.$n.lock"
    flock -n 9 && exec "$@"
  done
  sleep 1
done
X
echo "${BUILD_PLACES:-2}" > ~/.build-places
chmod +x ~/.local/bin/agent-build
[ -d ~/cielr ] || git clone -q https://github.com/ashx-j/cielr ~/cielr
cd ~/cielr && export PATH=$HOME/.local/bin:/usr/local/cargo/bin:$PATH && (rustup toolchain install >/dev/null 2>&1 || true); rustup show active-toolchain; zig version
