# The last level against main and S7

26 December 2026. `climb/final` was played against main (2d2803fa) and against S7 (6f9e5768), with `differ.py`, `cuts.py` and `paths.py` of `climb/lab`. The client's name was `t3-code`.

Every difference has a known cause. Once the model began an item of its answer, the number of requests is main's in every case, on all 3 routes. No commit message names 1 small effect, the words of 1 error of `write` (row 6 of the second table).

## Broken connections, against main

`cuts.py` breaks the answer at each of 17 places in up to 6 ways (connection reset, closed, closed with a TLS notice, a body that ends without the last event, the provider's own server error, its rate limit), and answers with 17 HTTP codes. Each is played once broken and then well, and broken for good, on a new connection, on a kept one and after a tool call. That is 780 sessions, 260 for each route.

Requests for 1 prompt that stays broken, main / final:

| The answer breaks | chatgpt | openai | anthropic |
|---|---|---|---|
| before the request is read, or before any answer | 4 / 4 | 2 / 2 | 2 / 2 |
| after the head of the answer | 4 / 4 | 2 / 2 | 2 / 2 |
| after `response.created` or `message_start` | 4 / 4 | 2 / 2 | 2 / 2 |
| after the start of a thinking item, a text or a call | 1 / 1 | 1 / 1 | 1 / 1 |
| in thinking, a text, or the arguments of a call | 1 / 1 | 1 / 1 | 1 / 1 |
| in or after thinking that shows nothing, and in a call after it | 1 / 1 | 1 / 1 | 1 / 1 |
| after a finished thinking item, text or call, before the end | 1 / 1 | 1 / 1 | 1 / 1 |
| HTTP 429, 500, 502, 503, 504, 529 | 4 / 4 | 4 / 4 | 4 / 4 |
| HTTP 408, 501, 505, 507, 520, 522, 599 | 1 / 4 | 1 / 4 | 1 / 4 |
| HTTP 400, 404, 409, 425 | 1 / 1 | 1 / 1 | 1 / 1 |

When only the first try breaks, the counts are equal too, except for the 7 codes that differ here. For those main sends 1 request and fails, and final sends 2 and gets the answer.

The class, `retryable`, `kept` and the shown text of a failed turn are main's for all but these 7 codes. There main says `internal`, `retryable: false`, "The provider refused the request (HTTP 408)", and final says `overloaded`, `retryable: true`, "The provider failed (HTTP 408)", after its retries (#152).

A cut connection now has its reason in the text, as in "The stream broke off (error decoding response body: Connection reset by peer (os error 104))". On main the part after the colon is missing (#152).

260 more sessions broke the requests of a summary and of the Auto reviewer, on `chatgpt`. Only the same 7 codes differ. `/compact` then works after a retry, and the reviewer is asked again where main asks the user at once. When a reviewer stays broken before its answer, both versions send 4 or 8 requests by chance, because the clock decides.

## All scenes of `differ.py`, against main

718 of 2,040 sessions differ. A session can have several causes, and the number is how many sessions show it.

| # | Sessions | What the model gets | What the client or the disk gets | Why |
|---|---|---|---|---|
| 1 | 368 | the same | No empty folder for tool output with every thread. Only a cut result makes it. In 16 more, no empty output file of a short command. | #154 |
| 2 | 158 | the same | The error of a connection says why it failed. | #152 |
| 3 | 119 | the same | The sign-in command in an error starts with `CIELR_HOME=…` when that folder was moved. | #160 |
| 4 | 49 | Nothing. The model is not asked. | A prompt fails with "The thread's folder … is missing", `kept: false`. Main ran the turn, and a `write` made the folder again. | #160 |
| 5 | 18 | When someone other than the user answered the question about a project's MCP server, the tool result says "the user has not approved it. They can also add it to the mcp.json in cielR's own folder", and the next use asks again. An unanswered question gives this longer text too. Main never asked again after a "yes" from someone else. | The question once more. | #160 |
| 6 | 2, in `paths.py` only | `write` to a file on a read-only mount that also belongs to someone else says "Permission denied (os error 13)", not "Read-only file system (os error 30)". Neither writes. | the same words | Final opens the file without emptying it first, so that a full disk takes nothing (#160, #168). Linux then checks the owner first. |
| 7 | 10 | It is asked again after a 408 or another 5xx. | The answer, or `overloaded` with `retryable: true`. | #152 |
| 8 | 36 | the same | Another text when the system has no certificates at all. | #175, #152 |
| 9 | 34 | the same | 1 more connection after a refused certificate, or 1 to the provider while the token is still refreshed. No more requests. | #175, #159 |
| 10 | 11 | the same | A warning for a proxy variable that cielR can't read. | #152 |
| 11 | 7 in `stream`, more next to others | the same | The log has the end of a turn that failed before any answer, so the client can fork from it. | #160 |
| 12 | 4 | the same images in the same order | 2 images read at the same time can swap their file numbers. | #166 |

3 sessions differ by chance in both versions: which of 2 pipes of a command is read first, and whether a request finds a connection free.

Rows 4 and 5 change what happens later in a session, so those scenes were played again without the cause. With the folder kept, 0 of 150 sessions differ. When only the user answers, 14 of 75 differ, and only in the longer text.

`differ.py` joins text that arrives in pieces, so it does not count that final sends fewer and larger pieces (#148). It does not compare times either.

## All scenes of `differ.py`, against S7

- 658 sessions on GitHub: 36 differ, all in `broken` and `unseen`. Each has 1 or 2 requests fewer and as many failed turns more, because #178 is taken back and a turn fails once the model began an item. 2 more sessions swapped image numbers.
- 680 other sessions on homeserver: 34 differ, for the same reason. 3 `auth` sessions changed the order of 2 connections, which S7 does too.

## `paths.py`, against main

- 200 sessions on GitHub: 0 differ.
- 300 more on homeserver with other seeds: 2 differ, both row 6. 1 more differed because the script picks a name out of a folder where main has 1 more entry. Without that entry it is the same.

The empty folder of row 1 is left out here.

## Runs

| Run | What it played |
|---|---|
| 51977567453 | `differ.py`, main and 2dc7f707, which is 45d8ee81 without a test |
| 51980709224 | `cuts.py` and `paths.py`, main and 45d8ee81 |
| 51982618303 | `differ.py`, S7 and daed2b29, which is 45d8ee81 with a newer list of functions |
