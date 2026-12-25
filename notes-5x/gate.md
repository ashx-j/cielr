# Gate: every finding, my verdict, Fable's verdict, where it gets built
Legend: Y accept, N crossed out, M measure first. F = Fable. Build only Y+Y.

| id | finding | lead | F | build |
|---|---|---|---|---|
| P6-1 | mcp/client.rs:898 `asked` true before the first byte: a kept connection the server closed gives "outcome unknown" where hyper resent | Y (checked in code) | Y (its own) | after-3b |
| P6-2 | native.rs:1491 cancel during the 1st prompt waits for the instruction files (hung mount) | Y | Y | after-3b |
| P6-3 | history.rs:607 slice/ahead panic when log not open | N, no path reaches it | - | - |
| P6-4 | compact.rs:382 replace_history trusts cut/read indexes | Y, 1 cheap seq check | Y | after-3b |
| P6-5 | history.rs:405 append during a read_log copies the index twice | Y, build once | Y | after-3b |
| P6-6 | bodies.rs:56 per request Vec + Box<str> per id (anthropic route) | M, only if the profile shows it | - | - |
| P6-7 | changed.rs:148 each bash call clones line hashes of every changed file under the lock | Y, clone paths only | Y | tool step |
| K2-1 | history.rs:1163 `fill`: a passing read error (Windows backup lock) = session_missing at once; contract promises 2 s wait | Y | ? | after-3b + contract |
| K2-2 | 30-day prune + `sessions delete` not in the contract | Y doc | ? | contract |
| K2-3 | `session/resume` ignores its cwd silently | Y doc now; behavior waits for A1/A2 (ACP) | ? | contract |
| K2-4 | append never compares the length with `committed` | DONE by #145 in s5 (has_place + cut before the write) | - | merged with s5; contract sentence stays true |
| K2-5 | missing cwd: native route runs on, `write` makes the folder again | Y, 1 stat per turn | ? | after-3b |
| K2-6,8,9,10,11,12,14 | wrong/missing sentences: /compact during a turn, session_missing on a prompt, fork settings, fork after compaction, how /compact fails, close, repeats | Y doc | ? | contract |
| K2-7 | turn ids the client saw without turn_end (wake turn that failed, exit shown then failed): fork fails | Y native; Claude part doc only (rule 5) | ? | after-3b |
| K2-13 | Stop does nothing while lock_log reads on a hung disk | Y, with P6-2 | ? | after-3b |
| K2-15 | ["/compact", "Then fix the parser."] drops the 2nd text | Y | ? | after-3b |
| P7-1 | responses.rs:1087 a break during silent thinking fails the turn although the client saw nothing (ItemAdded counts as output) | Y, own PR: the rule changes (native-routes.md:97) | Y | providers PR |
| P7-2 | responses.rs:1302 408 and 5xx outside 500/502/503/504/529 are final, not retryable | Y | Y | providers PR |
| P7-3 | responses.rs:1870/666/686/688 rely on unchecked rules, panic=abort | Y only: comma after the checksum check, checked_sub -> Stop::Io | Y | providers PR |
| P7-4 | sse.rs:15 final event without its blank line | N: SSE standard drops it, 15% sure | Y | - |
| P7-5 | 200 with HTML read to the end and resent | N: a content-type check can break a working proxy | Y | - |
| P7-6 | mod.rs:7 `expect(dead_code)` on the whole module hides dead code | Y | Y | providers PR |
| P7-7 | 2 wrong comments (mod.rs:34, responses.rs:1441) | Y | Y | providers PR |
| K1-1,12,16 | same as K2-6, K2-11, K2-15 | | | |
| K1-2 | limits a client meets are not in the contract (32 MiB line answered with id null, 16 waiting messages / 8 MiB, 5 MiB image, 4 types) | Y doc | ? | contract |
| K1-3 | native: the early answer comes only when the model's first answer ENDS, not when it begins | Y doc | ? | contract |
| K1-4 | Stop during the wait for the session lock answered session_busy | Y native (with K2-13); Claude line -> claude list | ? | after-3b |
| K1-5,6,9,10,11,13,14,15 | session_missing on a prompt, kept on Claude, error codes, joining a turn, tokens of failed turns, never-kept prompts, retries, auth words | Y doc | ? | contract |
| K1-7 | claude_unavailable always retryable, also when claude is missing/too old: client loops | Y but Claude-only code -> claude list (Fable decides like #138) | ? | claude list |
| K1-8 | rapid_refill_breaker on Claude = `internal`, should be context_overflow | same | ? | claude list |
| K1-17 | native.rs:1341/1293 a refused first prompt drops the environment item too | Y | ? | after-3b |
| P4-1 | stdio.rs:168 a line over 32 MiB is answered with id null, so the prompt hangs for ever (= K1-2) | Y: keep 256 bytes, read the id | Y | acp PR |
| P4-2 | stdout breaks while stdin stays open: turns go on unseen | Y, small signal to serve | Y | acp PR |
| P4-3 | requests right before stdin ends: answered on a socket, not on a pipe/Windows | Y, yield in serve | Y | acp PR |
| P4-4 | integration tests run on pipes; real clients (Node) use sockets | Y, launch on socket pairs, a few named tests on pipes | Y | acp PR (tests) |
| P4-5 | tests share unread::CLIENT | N for now: no known red run from it | Y | - |
| P4-6 | LongText through another serializer writes numbers | N, 1 comment line at most | - | - |
| P4-8 | agent.rs:456 image results: 16 reallocations + copy of 6.7 MiB for a 5 MiB image | M then Y | Y | tool step |
| P4-c | contract 258/259: "goes out once handed to the pipe", waits only delay, line limit, end of stdin | Y doc | Y | contract |
| P5-1a | cached.rs:43 on kernels before 6.5 each read pays fstat + failing cachestat for the life of the process | Y, ask once in never_waits | Y | after-3b |
| P5-1b | cached reads off under any seccomp filter (containers) | no cheap repair; note in the docs/report | - | - |
| P5-2 | a block over 256 KiB next to a stack can get a huge page (heap/system.rs:87) | M: check smaps with THP always on GitHub runner (Ubuntu there = madvise?) | Y | heap step |
| P5-3 | heap not fork-safe; a grep test for pre_exec sites | N as a test (a text-grep test is slop); the comment at the site is enough | Y | - |
| P5-4 | debug builds: underflow panics under the lock = silent hang | Y small, checked_sub/abort on 4 counters | Y | heap step |
| P5-5 | chunk head may dirty 2 pages; repr(C) slabs last | M: offset_of first; -4 KiB per chunk | Y | heap step |
| P5-6 | parts mechanism (~80 lines): does any turn reach it? | M: count MOVED once | Y | heap step |
| K3-1 | contract promises web_search on chatgpt/openai; no request offers it | Y doc now; building it = Ash's list (feature, changes the model's bytes) | ? | contract + Ash |
| K3-2 | Claude: a web fetch the user REJECTED runs without a question after a switch to `ask` (turn.rs:1426) | Y, approval that fails to ask; Claude-only code -> claude list, first place | ? | claude list |
| K3-3 | Claude: from=user without text gets "[The user did not type this message...]" (prompt.rs:124) | Y -> claude list (changes the model's bytes in that case only) | ? | claude list |
| K3-4 | Claude: text shown twice after a broken connection | Y doc | ? | contract |
| K3-5 | web fetches never ask in ask/plan, contract silent | Y doc; asking in `ask` = Ash's list | ? | contract + Ash |
| K3-6 | native review.rs:90/223: a file outside the project that changes during its review is not noticed | Y code: compare for every reviewed write/edit | ? | after-3b |
| K3-7 | "Allow for this session" for bash_stop, fetch, MCP in auto allows 1 call | Y doc; other option name? | ? | contract |
| K3-8,9,10,11,12,13,14,15 | auto requests, config_option_update never sent, ToolSearch row, bash 0 + failed, diff not always whole, lists of changed files, bash_output after close, limits | Y doc | ? | contract |
| P3-1 | background.rs:528 the last output of a background command can be dropped when the pool is busy (200 ms grace incl. saves) | Y | Y | after-3b |
| P3-2,3 | grep: "lines truncated" for a line never shown; binary file matches depend on where the search stops | N: other bytes for the model than the release; park | Y | parked |
| P3-4 | SpansLines::of by substring; use regex-syntax look_set | N code, 1 line in the update note | Y | - |
| P3-5 | walk.rs test: add symlinks + relative gitdir | Y, test only | Y | tool step |
| P3-6 | const assert GREP_LINE_MAX >= READ_BYTES | Y | Y | tool step |
| P3-7 | expect(dead_code) in tools/mod.rs; 2nd read_dir in ls.rs:31 | Y | Y | tool step |
| P3-8 | is_ignored builds real_path per entry below a repo root; Private resolved per call; ls stats each entry | M with T1/T2 reports | Y | tool step |
| P3-9 | read counts the rest of the file (16,384 reads for 1 GiB) | N: the text would change; ask Ash later | - | parked |
