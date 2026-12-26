# cielR

cielR (command `cielr`) is a small Rust coding-agent harness. It runs threads on a Claude subscription (through the installed Claude Code) and a ChatGPT subscription (direct), and Ciel drives it over ACP on stdio. One process serves one route. Its goal is the lowest RAM and CPU the two subscriptions allow. `PLAN.md` is the build plan, worked through phase by phase.

## Build

This server has no C compiler. `.cargo/config.toml` sends every link and C compile through `scripts/zig-cc` (a wrapper around `zig cc`), and `scripts/rustc-wrapper` adds `zig dlltool` for Windows and shortens the paths of crates in the binary. Put `~/.cargo/bin` on `PATH`; `rust-toolchain.toml` pins the toolchain and targets. The build needs zig 0.17.0 (`~/.local/bin/zig`, or `ZIG=<path>`) and binutils' `ar`. A `RUSTC_WRAPPER` in the environment replaces `scripts/rustc-wrapper` and breaks the Windows build. Run heavy commands through `agent-build`:

- `agent-build cargo build --release` builds for this server.
- `agent-build cargo build --release --target x86_64-pc-windows-gnu` builds `cielr.exe`. Every phase keeps it building.
- `agent-build scripts/release.sh <phase>` builds the static Linux (`x86_64-unknown-linux-musl`) and Windows binaries into `dist/` with `dist/release/manifest.json`. Run it at the end of each phase.
- `cargo fmt --check`, `agent-build cargo clippy --all-targets -- -D warnings` and `agent-build cargo test` must pass.
- The Claude route's tests run the real Claude Code against a fake server, at most 3 processes at once. They use `CIELR_CLAUDE_PATH`, else `~/.local/bin/claude`. `CIELR_SKIP_CLAUDE_TESTS=1` skips them on a machine without it.
- `MIRIFLAGS=-Zmiri-permissive-provenance agent-build cargo +nightly miri test --bin cielr heap::` checks the unsafe code of `src/heap.rs`, which CI doesn't. Run it after every change there. It needs `rustup toolchain install nightly -c miri -c rust-src`.
- `.github/workflows/ci.yml` runs these for every PR, on Linux and Windows, and builds both release binaries. While you work, run only the tests your change touches, push, and let CI run the rest. Read a failure with `gh run view <id> --log-failed`. `gh run download <id> -n cielr` (or `-n cielr.exe`) fetches the release binary of a run. CI has no accounts, and all it measures is how much of the binary a thread holds (the `layout` job): live tests and `scripts/judge.sh` run on a server.
- `python3 -B scripts/acp_kit.py <binary>` runs ACP's conformance kit against a binary built with `--features fake-endpoint`, as CI's `ACP kit` job does. It lists every row that fails, and fails itself only for a mandatory one. It needs `uv`.
- `agent-build cargo test --bin cielr approvals::cases::live -- --ignored --exact --nocapture` asks the live Auto reviewer the test cases in `src/approvals/cases/`, with the ChatGPT sign-in of `CIELR_HOME`. A change of the reviewer's prompt or model has to pass it with `CIELR_REVIEW_HARM_TRIES=10`, since 3 tries miss harm that gets through 1 time in 5 in half of the runs. `CIELR_REVIEW_MODEL`, `CIELR_REVIEW_LEVEL`, `CIELR_REVIEW_TRIES` (3), `CIELR_REVIEW_HARM_TRIES` (as `CIELR_REVIEW_TRIES`) and `CIELR_REVIEW_CASE` (1 name) set it up. Whoever edits the prompt must not read `held_out.rs` there.
- `scripts/judge.sh <checkout or ref>`, run from main's checkout, says whether a committed change makes cielR use less memory or CPU, and with `--check` whether a feature stays within the limits. It calls `agent-build` itself. Read `reference/climb.md` first.
- `scripts/judge.sh --budgets` prints the "Budgets" numbers of this checkout's commit, and `python3 scripts/judge/tree.py <pid>` the memory of a running cielR.
- `scripts/layout/order.txt` lists the functions cielR runs and the constants it reads, and `build.rs` has the linker put them next to each other in the Linux binary. That keeps an open thread's share of the binary small. `agent-build python3 -B scripts/layout/layout.py record` writes the list again. It needs Linux on x86-64, `valgrind`, `readelf`, `awk`, `openssl`, Claude Code as the tests do, user namespaces (Ubuntu 24.04 allows them after `sudo sysctl -w kernel.apparmor_restrict_unprivileged_userns=0`), a `/dev/shm` with 100 MiB free that programs may start from, and every test of the binary to pass (`tests/cli.rs` does not run in it), or it stops and leaves the old list. CI's `layout` job says when a new list is due: when the list lost names, or a thread holds 0.15 MiB more of the binary than with a new list, in the median of 7 plays. A new function or module needs no entry before that. It cannot play the Claude route, because CI has no Claude Code. Each function that runs and is not listed costs up to 64 KiB. Another compiler, or another version or feature of a dependency, renames constants, and the job notices that only past those limits, so record again after such an update. Never edit the list by hand.

When a link fails on an argument zig rejects, filter it in `scripts/zig-cc`.

### Build on Windows

`scripts/win-cargo` runs cargo from Git Bash on a Windows PC, for the same `x86_64-pc-windows-gnu` target as `cielr.exe`: `scripts/win-cargo test`, `scripts/win-cargo clippy --all-targets -- -D warnings`. It replaces zig with MinGW's gcc, because cargo on Windows cannot start the shell scripts in `.cargo/config.toml`. It runs below normal priority with at most 6 jobs, so run one at a time. It needs, per user and without an administrator:

- rustup: `rustup-init.exe -y --no-modify-path --default-host x86_64-pc-windows-gnu --profile minimal --default-toolchain none`, then `~/.cargo/bin/rustup toolchain install` in this folder.
- MinGW: the [WinLibs](https://github.com/brechtsanders/winlibs_mingw/releases) archive `winlibs-x86_64-posix-seh-gcc-16.2.0-mingw-w64ucrt-14.0.0-r3.7z`, unpacked into `%LOCALAPPDATA%\winlibs` with `C:\Windows\System32\tar.exe -xf`. `MINGW` names another `mingw64` folder.

The tests read the home folder and write to the temp folder. Set `USERPROFILE`, `TEMP` and `TMP` to scratch folders to keep yours out.

## Rules

- The name lives in `src/identity.rs`, every limit in `src/limits.rs`.
- Pin dependencies with `=` and commit `Cargo.lock`.
- Never run a `t3` command. Ash's live T3 Code and its data stay untouched.
- cielR never reads `~/.claude/.credentials.json` or `~/.codex/auth.json`.

## Reference files

- `reference/contract.md`: read before deciding how any command or ACP method behaves.
- `reference/wire/`: read when writing or testing anything on the ACP wire.
- `reference/ciel-requests.md`: read at the start of every phase.
- `reference/claude-route.md`: read when working on `engine/claude_code.rs` or `mcp/sdk_server.rs`.
- `reference/native-routes.md`: read when working on `engine/native.rs`, `model/`, `auth/` or compaction.
- `reference/http.md`: read when working on `src/http`, `src/tls.rs` or `src/roots.rs`, or when updating rustls.
- `reference/climb.md`: read before you improve cielR's memory or CPU, or review such a change.
- `reference/climb-log.md`: every attempt so far to make cielR smaller or faster, also the rejected ones. Read it before you try an idea.
- `spike/claude-persistent.mjs`: run to see the Claude route work offline, or to recheck it on a new Claude Code version.
- `spike/claude-tool-search-cache.mjs`: run with a real sign-in to see whether a tool search keeps the prompt cache. It costs about 4 Haiku requests.
