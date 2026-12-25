# Second opinions on what the climb merged

On 25 December 18,000 lines went to main in 1 step (`git diff dd32056b 66a5aa18`): the thread's history now stays in its log, cielR has its own HTTP client, tools and stdio changed, and it has its own heap. Many agents read parts of it while it was built. You read it as someone who has seen none of that and who has to answer for it when it goes out to users.

Read whole files, their callers and their tests, and follow real paths from end to end. Doubt the comments, the pull request's text and `reference/`. Look for:

- **Faults:** a lost turn, a lost line of the log, a wrong tool result, a hang, a panic, a race, an answer taken for good that is not, an approval that does not ask. For each: the exact steps to it, and why no test sees it. Play it on paper with concrete values before you report it, and drop what does not hold.
- **Regret:** what will be hard to change, understand or debug in half a year, and the smallest change that prevents it.
- **Too much:** code that could go away without anybody noticing.
- **Speed that was left behind**, tool calls above all, with the count behind it.

Rank by what it costs a user. For each finding: file and line, how sure you are in percent, and the smallest repair. Say what you read and what you did not. No limit on findings, but no filler and no style remarks.

Limits: read only, no builds, no tests, no pushes. Never start a cielR binary without a fake provider, never use an account, never read a sign-in file, `~/.codex`, `~/.claude`, `live/tasks/` or a run folder of `cielr-bench`. Have a full report ready within 30 minutes and send it as your final answer.

## Areas

- **P1** `src/session/` with compaction, fork and the log's format
- **P2** `src/http/`, TLS, the root certificates, proxies, `build.rs`'s certificates
- **P3** `src/tools/`
- **P4** `src/acp/`, `src/unread.rs`
- **P5** `src/heap*`, stacks, `src/cached.rs`, every `unsafe`
- **P6** `src/engine/`, `src/approvals/`, `src/mcp/`
- **P7** `src/model/`

## The contract, sentence by sentence

Take `reference/contract.md` in your part and hold every sentence against the code of main. Report only sentences that are wrong, that the code breaks in a case you can name, or that a client's author needs and does not find. For each: the sentence, the code with file and line, and the right wording.

- **K1** turns, steering, kept prompts, cancel, errors
- **K2** sessions, resume, fork, the log, compaction
- **K3** tools, approvals, updates to the client, background commands
- **K4** commands, settings, models, usage, sign-in, MCP
