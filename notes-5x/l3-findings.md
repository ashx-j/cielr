# Findings of the readers of level 3 (6ea06f0e), to send to the L3 integrator (hs ac699eade) IN ONE MESSAGE
## Mine
- RULE 5 BROKEN: src/engine/claude_code/turn.rs:1451 (2 lines, `unread::CLIENT.before_call`) is Claude-route code. REMOVE both lines, the wait stays native only. (Also settles client finding 3.)
## Client, tools, edits (hs 49ed7387, done 11:55)
1. src/acp/client.rs:373 `uncut` quadratic in number of images on a faulty prompt line (1M tiny images = half an hour). Rebuild in 1 pass.
2. src/approvals/file_hash.rs:17 FileHash grows with the file (32 B per 16 KiB, 10 GB file = 20 MB, held up to 3x). Feed the tags into 1 running SHA-256, keep 32 bytes.
4. src/acp/json.rs:4 + file_hash.rs:29 build only on x86-64, others of the level have a cfg fallback: cfg + scalar.
5. src/acp/tests.rs:1412 750 ms margin, can fail on a loaded runner.
6. PLAN.md limits table: UNREAD_MAX_BYTES, UNREAD_WAIT missing; contract.md does not say a write/edit can start up to 1 s late.
7. two types named Unread (approvals/files.rs:79, src/unread.rs): rename one.
## Heap L2+L3 (tp d84fa00a, done 11:58): no memory-safety fault
- #110 (94bd6f27) must be rebuilt on level 2's final heap (known, planned). [L3 integrator / hs 41df4bce]
- Say in reference/climb.md that the cached read path (`never_waits`, cached.rs:12) is not measured on /dev/shm (tmpfs gives errno 95) and give the +disk numbers. (joined reads author hs d884d232)
- `size 0, align >= 4096` -> `pages.max(1)` in heap.rs:268/525 (L2 heap author, 1 word).
- c.rs:65 realloc(p,0) keeps 32 B, main frees + null; c.rs:115 posix_memalign accepts align 1/2/4 (main EINVAL) and sets errno: make both as main if 1-2 lines (#110 author).
- heap.rs:575 `locked` set by ANY failed madvise: only EINVAL (L2 heap author) [from the c6 reader].
- acp/json.rs no cfg (same as client 4).
## HTTP connections (hs 6ac45f8e, done) -> own-http author (hs 26c513af), only if #81 stays
1. roots.rs: map InvalidPurpose / InvalidPurposeContext as rustls-platform-verifier's others.rs does (error words + alert). [also start reader]
2. http/connection.rs:125: a read error during an early good answer is dropped (reset -> wrong words; broken TLS record -> waits for the deadline). Keep the error in Connection, return it from the next poll_fill.
3. http/connection.rs:172: idle TLS connection reads without a budget; endless session tickets hold the thread. Count reads, unusable after a few.
5. No test uses a TLS connection opened ahead: 1 test.
(4 is meant: a link slower than 200 ms opens 2 connections. Say it in native-routes.md.)
## Start, certificates, documents (hs c09ca6d2, done) -> L3 integrator
- mcp/client.rs:292 `error.cause()` instead of `{error}` (HTTPS MCP server without CA certificates).
- mcp cached reads: name preadv2/cachestat in contract.md; `never_waits` F_SETFL replaces flags: comment in 1 line or keep the flags (fcntl F_GETFL | O_NOATIME). homeserver's kernel 5.15 has no cachestat (ENOSYS -> pool path), thinkpad2 (exam) 7.0 but /dev/shm -> pool path too; CI covers the fast path.
- engine/log.rs:48: second session/resume of an open thread costs 1 full log read: check whether cheap to avoid.
- cfg for acp/json.rs + approvals/file_hash.rs (x86 only).
- limits outside limits.rs: TEXT (roots.rs:25), TAKE_IMAGES_FROM_BYTES (client.rs:31), PIECE_BYTES (file_hash.rs:10) -> limits.rs.
- order list stale: known, recorded last.
- DOCS: native-routes.md:102 + responses.rs:1411 "created at the first request" untrue; PLAN.md:181 page cache only from Linux 6.5; PLAN.md:191 DNS on pool threads untrue; PLAN file list lacks tls/roots/cached/unread/image; limits table lacks HTTP + unread limits; contract.md:179 sentence; name in the docs: root reader + SSL_CERT_*, connection ahead + 200 ms, the 1 s wait, early answers (paragraph was deleted), proxy variables.
## Requests and images (tp 524cab3d, done): bodies equal main's on all routes -> L3 integrator
1. IMPORTANT responses.rs:1819-1830: error body that pauses > 500 ms after the head is classified by status alone (usage limit -> 3 more uploads; 413 -> no compaction). Apply MODEL_REFUSAL_PAUSE only until the first body byte, then wait as main (c6 does it right: it falls through to next_chunk under the answer deadline).
2. engine/native.rs:683 logged_offers(history)? bare io error: map with read_failure (also fork_records:599).
3. responses.rs:1635: deadline during a file read blames the disk, no retry; main retries 3x. Give the abandoned read 1 s grace, or prefer the deadline's words + retry.
4. image.rs:95 cut-short image: use s3-simple's version (as main).
5. review.rs:275/386 count only after parsing; compact.rs:358 stop during the tail read drops a paid summary (main wrote it); anthropic.rs:339 content+output ok to leave.
## HTTP parsing + callers (hs aacd864a, done)
- MERGE s3-simple ONTO L3, never take its tree: it lacks 74a3d928 (deadline with endless comments) and ad2024f1. Keep `Reply::Endless` + `keep_alives_without_a_pause_do_not_hold_the_deadline_up`. Keep the CGI rule (REQUEST_METHOD set -> no proxy, 4 lines, http/proxy.rs:54).
- own-http author, with #81: (1) url of another scheme: MCP server left out with a warning instead of failing at its first request (config.rs:320), sign-in callback words (chatgpt.rs:723, map BadUrl::Scheme) -> make as main where <= 3 lines, else name it in the PR; (2) chatgpt.rs:651 stalled body after the head says "could not be reached"; ALL_PROXY in upper-case scheme ignored on main (proxy.rs:110); 2 authorization headers (mod.rs:380); url.rs:219 non-UTF-8 names; the rest of the small ones is fixed by s3-simple or stays.
## History in the log (hs d7200f63, done; on climb/log-on-pool 7d5d16be) -> log author hs d884d232
- fast parser: 300,000 mutated logs agree, loader/lock/append/sync/fork/checksum as main.
- history.rs:115 read_ahead calls cached::read_now also when a syscall filter is active: skip when never_waits is false (kill-filter on preadv2).
- history.rs:525 changed mtime alone (touch, a second cielR resuming) -> 1 more whole read: fine, or compare size + last bytes first if 3 lines.
- engine/log.rs:48 read_again drops the lock before it takes it again: keep it if simple.
- comment history.rs:35 untrue for a second process; PLAN.md:184 page cache only Linux 6.5+; climb.md: say that the page cache path needs kernel >= 6.5 and a real disk, give the +disk numbers.
- FOR ASH's report (known): log edited in place by something else fails turns until resume (contract.md:179); main went on from memory.
