# Native routes

The 3 routes where cielR runs the model loop itself: the ChatGPT subscription (`chatgpt`), an OpenAI API key (`openai`) and an Anthropic API key (`anthropic`). Read before working on `engine/native.rs`, `model/` or `auth/`.

lunR paths are relative to `/home/server/projects/lunR`. Its checkout is 81 commits behind, so read with `git show 4b03013b:<path>` (that is `origin/master` on 2026-12-01). Line numbers below are from the local checkout and can be off by a few lines.

## ChatGPT subscription: which sign-in

There are 2 ways to reach the plan. Build the documented one first.

| | Documented route | lunR's route |
|---|---|---|
| What it is | OpenAI's "Sign in with ChatGPT" with ChatGPT plan usage, a preview for open-source and locally run apps | The Codex CLI's OAuth client id and ChatGPT's private backend, as pi and lunR use |
| Client id | Issued to cielR for this user on first sign-in | `app_EMoamEEZ73f0CkXaXp7hrann`, borrowed from the Codex CLI |
| Inference | `POST https://api.openai.com/v1/responses` | `POST https://chatgpt.com/backend-api/codex/responses` |
| Standing | Documented by OpenAI, in preview, eligibility per user and workspace | Works today in lunR. Nobody has checked OpenAI's terms on it. |
| Headless sign-in | No device code. The callback must reach cielR. | Device-code flow |

The documented route removes the borrowed client id and the private endpoint, and it shares most of its request code with the OpenAI key route. It has 2 risks. Ash's account may not be eligible (`subscription_sharing_user_not_eligible`). And OpenAI describes the route for open-source and locally hosted apps, while cielR is private for now. Both are Ash's to weigh, see `PLAN.md`.

If the sign-in or the first live request fails because the account is not eligible, stop and ask Ash whether to build lunR's route. A `subscription_sharing_route_not_supported` or `subscription_sharing_unsupported_capability` answer is different: it means cielR sent the wrong endpoint or a field the route rejects, which is cielR's to fix.

## Documented route

Source: <https://developers.openai.com/siwc/token-sharing-open-source> and its pages `sign-in`, `models-and-inference`, `preview-limitations`, `self-hosted-vms`, `profiles-and-sessions`, `token-reference` and `errors-and-recovery`. They were read on 2026-12-01 through a fetch that cut 2 pages short, so read `sign-in` and `models-and-inference` in full before writing code. Where a page disagrees with this file, the page wins.

**Sign-in**

- Authorize `https://auth.openai.com/api/accounts/authorize`. Token `https://auth.openai.com/api/accounts/oauth/token`. Discovery `https://auth.openai.com/.well-known/openid-configuration`.
- First sign-in: `client_id=dynamic_agent_client`, `ext_agent_host_id`, `agent_name_hint` (cielR's name, the same on every install), `response_type=code`, `redirect_uri=http://127.0.0.1:1455/auth/callback`, `scope=openid profile email offline_access resource.invoke chatgpt.tokens.use.direct`, `resource=https://api.openai.com/v1`, `state`, `nonce`, `code_challenge`, `code_challenge_method=S256`. The callback returns the issued `client_id`. Save it and use it from then on.
- Use `127.0.0.1` in the redirect, not `localhost`. Later sign-ins may use another port.
- The host id is `urn:uuid:<uuid v4>`, created and saved before the first sign-in, one per machine. It is an identifier, not a secret.
- PKCE: 32 random bytes as a base64url verifier. The challenge is the base64url of its SHA-256. lunR's `packages/ai/src/auth/oauth/pkce.ts` does the same.
- Exchange the code with the issued `client_id`, not `dynamic_agent_client`. On a later sign-in the callback may leave the id out. A callback that returns a different id than the saved one is rejected. The exchange repeats the same `redirect_uri` and `resource` the authorize request used.
- Validate `state` on the callback. Validate the ID token: its signature against the keys the discovery document points to (`ring` can do this), issuer, audience, expiry and `nonce`.
- Check that the granted scopes include `chatgpt.tokens.use.direct`. A valid sign-in without it is kept, and the route's state is `unavailable` with a `detail` that says plan use is off for this account and that `cielr login chatgpt` asks for it again.
- **Registrations.** `auth.json` holds a list of registrations for the route and names one as current. A registration is: the issued client id, host id, the ID token itself, its subject, tokens, expiry, `earliest_refresh_at` from the token answer, and the granted scopes. A new thread uses the current registration and records its id. A thread keeps using the registration it was made under for as long as that one is signed in, also after the user made another one current, so a thread's history never goes to a different account. If its registration is signed out, the prompt fails with class `auth` and a message that names the account.
- On a later sign-in, send the current registration's saved ID token as `id_token_hint`. A sign-in whose issued client id matches a saved registration renews it. One whose client id is new adds a registration and makes it current after the user confirms in the terminal. `cielr login chatgpt --list` shows them and `--use <n>` picks one.
- OpenAI binds each issued client id to the user and the workspace chosen at registration, and keeps registrations apart even when 2 have the same email. The subject names a user, not a workspace (the `profiles-and-sessions` page). So registrations match on the client id, never the subject: the same user in another workspace is another registration. `cielr login chatgpt` renews the current registration with its own client id and hint, and fails without saving if the browser signs in another subject. `cielr login chatgpt --add` signs in through `dynamic_agent_client` with no hint: a client id that is saved renews that registration, a new one is added after the confirm. A thread records the registration's own number.
- Refresh when the token expires within 60 s, but never before `earliest_refresh_at`. A 401 before that time is class `auth` once the file, read again under the lock, still holds the token that failed.
- Refresh: form POST with `grant_type=refresh_token`, the issued `client_id`, the saved `refresh_token` and `resource=https://api.openai.com/v1`, without `scope`. Every refresh returns a new refresh token. Access tokens last 1 hour and refresh tokens 30 days.
- Refresh errors `invalid_grant`, `invalid_refresh_token`, `token_expired`, `refresh_token_expired`, `refresh_token_invalidated` and `refresh_token_reused` mean the sign-in is gone. Clear that registration's tokens, keep its issued client id and host id for the next sign-in, and report class `auth`. On `invalid_client`, keep everything and report class `auth` with the provider's message, because it can be a configuration fault. An `invalid_grant` on the first code exchange is a failed sign-in: `cielr login` reports it and changes nothing saved.
- `cielr login chatgpt --sign-out` revokes the tokens at the revocation endpoint from the discovery document, then clears them.

**Signing in on a server without a browser.** The callback goes to `127.0.0.1:1455` on the machine that runs the browser. `cielr login chatgpt` therefore offers 2 ways, and prints both:

1. Forward the port: while `cielr login chatgpt` waits on the server, run `ssh -o ExitOnForwardFailure=yes -N -L 1455:127.0.0.1:1455 <server>` on the laptop, then open the printed URL in the laptop's browser. The callback reaches cielR on the server through the tunnel. If port 1455 is taken on the server, cielR listens on another and prints that port.
2. Paste: open the URL anywhere, let the browser fail to load the `127.0.0.1` page, and paste that page's full address into cielR. cielR checks the address's origin, path and `state`, and never logs it. lunR accepts a pasted redirect the same way (`packages/ai/src/auth/oauth/openai-codex.ts:459-493`).

For the port forward, cielR binds the listener before it prints the URL, and the printed command includes `-o ExitOnForwardFailure=yes`.

Each machine signs in for itself and owns its own refresh. Never copy a signed-in `auth.json` from one machine to another that keeps using it: 2 machines refreshing one rotating token sign each other out, and no local lock can prevent that. OpenAI documents a one-way transfer to a server that then becomes the only owner (the `self-hosted-vms` page). Build it as `cielr login chatgpt --import <file>` only if both ways above fail on Ash's server.

**Requests**

- `POST https://api.openai.com/v1/responses` with `Authorization: Bearer <access token>`.
- Required over HTTP: `store: false`, `stream: true`, `input` as an array. The system prompt goes in a `developer` message, see below.
- Rejected: `max_output_tokens`, `max_tool_calls`, `temperature`, `top_p`, `top_logprobs`, `truncation`, `metadata`, `user`, `safety_identifier`, `moderation`, `multi_agent`, `prompt`, `prompt_cache_retention`, `background`, `conversation`, and `previous_response_id` over HTTP. An unsupported `service_tier` is rejected too.
- An input item with role `system` is rejected. The environment item uses role `developer`.
- **Tools.** Function tools must sit in a namespace or arrive in an `additional_tools` input item. The shapes below are assembled from the Responses API reference (<https://developers.openai.com/api/reference/resources/responses/methods/create>), which has the schema and no worked example, so the first fixture and the first live check exist to prove them.
  - In `tools`: `{"type": "namespace", "name": "cielr", "description": "...", "tools": [{"type": "function", "name": "read", "description": "...", "parameters": {...}}]}`. cielR uses 2 namespaces: `cielr` for its own tools and `ciel` for Ciel's. Function names match `^[a-zA-Z0-9_-]+$`, at most 128 characters. Namespaces do not nest.
  - The API refuses the whole request over 1 schema it does not take, and a found tool stays in every later request. So cielR rewrites each MCP tool's schema (`src/model/schema.rs`): an object at the top with `properties`, no `anyOf`, `oneOf`, `allOf`, `enum` or `not` there, `items` on every array, and only the keywords the API documents. A short dropped keyword, such as `pattern` or `default`, goes into the property's description. A `$ref` that does not name a definition gets one in `$defs`. This follows Codex (`codex-rs/tools/src/mcp_tool.rs`, `json_schema.rs`) and Ciel's own check for plugin tools (`apps/server/src/plugins/api/mcp.ts`). A tool whose top level is not an object is left out, and so is one whose schema is over 256 KiB or takes more than 1,000 `$ref`s and union branches to follow.
  - A call comes back as a `function_call` item with a separate `namespace` field next to `name`. Dispatch on both. The `function_call_output` cielR sends back carries the same `call_id`, and the same `namespace` and `name`. The stored item keeps all of them for replay.
  - Tools found later go in as an input item at the point they were found: `{"type": "additional_tools", "role": "developer", "tools": [{"type": "namespace", "name": "ciel", ...}]}`. The `tools` array at the front of the request never changes during a thread, so the cached prefix survives a discovery. The cache reads past the item: in the live check of 2026-12-22 with `gpt-6-luna`, the turn after a discovery read 99.8% of its input from the cache, the found tools included. A tool the thread has already is never offered again, since the API does not say what 2 definitions of one name do. When Ciel changes a definition, the model sees the new one after the next compaction, unless cielR leaves its schema out: then the old one stays.
- **Web search.** OpenAI's preview page says web search is supported on this route, subject to the model and the account's policy. Phase 1's live check sends the `web_search` tool. If the route accepts it, cielR offers it, and stores its `web_search_call` items like any other finished item.
- OpenAI's built-in `tool_search` tool is rejected on this route. Ciel's tool of the same name is an ordinary function that cielR runs, so it is allowed. Leave out lunR's `tool_search_call` and `tool_search_output` items (`openai-responses-shared.ts:266-290`).
- The pages do not mention `include`, `reasoning`, `text` or `prompt_cache_key`. Phase 1's first live check sends them. On `subscription_sharing_unsupported_capability`, read `error.param` and decide for that one field. Never drop `include: ["reasoning.encrypted_content"]` silently: without it a resumed thread loses what the model reasoned, so stop and tell Ash.
- Models: cielR reads the list on `--refresh` and when `cielr login` changes the saved accounts, never while answering an activation. `GET https://api.openai.com/v1/models` with the same token returns `models[]`. Keep the rows whose `visibility` is `list`, in the server's order. Show `display_name` and send `slug`. Fields the row lacks (context window, image input, effort levels) come from a small table in cielR, and a model missing from the table has them left out of the status document. A row's own `context_window`, `input_modalities`, `supported_reasoning_levels` and `default_reasoning_level`, the Codex catalog's names, win over the table. The first listed row is the default. `model/catalog.rs` holds the reader and the table.
- Errors:
  - `subscription_sharing_usage_limit_exceeded` is class `usage_limit`. It can come as a 429 before the stream, or inside the stream in a `response.failed` event. OpenAI says not to work out a reset time from it, so cielR sends none, and its message points to <https://chatgpt.com/settings/usage>.
  - 403 `subscription_sharing_user_not_eligible` is the eligibility failure that sends the question to Ash.
  - 401 `subscription_sharing_invalid_user` is class `auth`.
  - `subscription_sharing_usage_unavailable` and `subscription_sharing_user_unavailable` (503, or inside the stream) are retryable.
  - 403 `chatpass_v2_scope_not_authorized` and `chatpass_v2_invalid_authorization_context` are class `auth` and are never retried.
  - Before the stream starts, 401, 403 and 503 may carry `{"detail": "..."}` in place of the usual error object.
  - Keep the response's request id in the error message for every failure.

## Request and stream rules for every Responses route

The documented route, lunR's route and the OpenAI key route share one encoder and one decoder. Port the behavior of `packages/ai/src/api/openai-responses-shared.ts` and the SSE path of `openai-codex-responses.ts`. Leave out lunR's WebSocket path, zstd, debug stats and cost table.

- **Body.** `model`, `store: false`, `stream: true`, `input`, `text: {verbosity: "low"}`, `include: ["reasoning.encrypted_content"]`, `tool_choice: "auto"`, `parallel_tool_calls: true`. Send `tools` only when there are tools and `reasoning: {effort, summary: "auto"}` only when the model has effort levels (`openai-codex-responses.ts:483-533`).
- **The system prompt is the first input item, with role `developer`, not the `instructions` field.** OpenAI's caching guide says models from GPT-6.2 on append `instructions` after `input`, outside the cache, and bill those tokens uncached on every request (<https://developers.openai.com/api/docs/guides/prompt-caching>). cielR sends no `instructions`.
- **`prompt_cache_key`** is the session id on models before GPT-5.6. From 5.6 on the guide says routing is automatic, so cielR leaves it out there.
- **`session-id`** is a request header with the thread's session id, on every request of the thread, its reviews included, and its compactions once they are built. OpenAI finds the machine that holds the thread's cached prompt by it. Measured live on 2026-12-22 with `gpt-6-luna`, over a thread of 18 requests that grew to 34,000 tokens: without it 24% of the input came from the cache and 1 of 17 requests read the whole earlier history. With it 90% did, and all 17. A fork sends the id of the first session in its line of forks, which the log's header keeps in `cacheSession`, because that machine holds the prefix it copied. A fork into another folder sends it too, although its prefix is only the same when neither folder has instructions or skills of its own.
- **A change of thinking level** is an input item, `{"type": "configuration_update", "reasoning": {"effort": "<level>"}}`, appended where the change happened. The top-level `reasoning.effort` keeps the thread's first value, because changing it rewrites hidden instructions at the front and misses the cache. If the plan route rejects the item, change the top-level value and accept one miss.
- **Input items** (shared file, lines 93-297). User text is `input_text`. An image is `input_image` with a data URL. An assistant text is a `message` item with `output_text`, keeping its id and phase. A tool call is `function_call` with `call_id` and `arguments` as a JSON string. A tool result is `function_call_output`. A reasoning item is replayed whole, with its `encrypted_content`. The session log keeps the provider's finished items for this, not the stream deltas.
- **Stable bytes.** Serialize tools and messages the same way every time, tools in a fixed order. Cache reuse needs the whole rendered prefix to match. A thread's history only grows at its end: anything that changes during a thread (the date, git state, a new tool, a new thinking level) is appended as a new item where it happened, and earlier items are never rewritten.
- **The environment item comes after the first user message**, not before it. Then every thread in every folder shares the same first bytes, the system prompt and tools, and OpenAI's caching guide says to put anything with a timestamp late.
- **Frozen prefix.** The session log stores the exact system prompt and tool list a thread started with. A resume reuses them byte for byte, so the first request after Ciel's 2 minute release still hits the cache. They are rebuilt at a compaction, and for a fork whose cwd differs from its source's. Such a fork also gets an environment item for its own cwd after the copied history, and its own `prompt_cache_key`.
- **A fork keeps its parent's prefix bytes**, and its parent's `prompt_cache_key` where one is sent, until the fork's first compaction, so its first request can read the parent's cached prefix.
- **Images** are stored as files next to the session log and encoded into a request when it is sent. The log and memory hold only their paths.
- **SSE framing.** Handle CRLF, a UTF-8 character split across chunks, several `data:` lines per event, comment lines, and a cap on buffered bytes. lunR's parser (`openai-codex-responses.ts:709-766`) covers less.
- **Events** (shared file, lines 451-595): `response.created`, `response.output_item.added`, `response.output_item.done`, `response.reasoning_summary_text.delta`, `response.reasoning_summary_part.done`, `response.reasoning_text.delta`, `response.output_text.delta`, `response.refusal.delta`, `response.function_call_arguments.delta`, `response.function_call_arguments.done`, `response.completed`, `response.incomplete`, `response.failed`, `error`. Treat `response.done` as `response.completed` and keep its status and incomplete reason. A stream that ends without a terminal event is an error.
- **Usage.** Keep uncached input, cached input, output and reasoning tokens apart. `uncached = input_tokens - cached_tokens`.
- **Retries.** Retry only before the first output event of a request, at most 3 times, with `1 s * 2^attempt` plus jitter, honoring `retry-after-ms` and `retry-after` up to 60 s, and stop at once on an interrupt. Retry 500, 502, 503, 504, a plain 429, and a connection that was refused, reset, timed out or failed its TLS handshake. An error answer with `x-should-retry: false` is final.
- **Deadlines.** 10 s to connect, 120 s to the first event, and 300 s without any event after that. Each fails the request as a connection error.
- **Usage limits are never retried.** A failure is a usage limit when its `error.code` or `error.type` is `usage_limit_reached`, `usage_not_included`, `insufficient_quota` or `subscription_sharing_usage_limit_exceeded`, or when the body carries `resets_at`. Check this for an HTTP 429 and for a `response.failed` event. lunR's `isTerminalRateLimitError` (`openai-codex-responses.ts:112-119`) misses these codes, so a straight port would retry them. Fail with class `usage_limit` and the reset time.
- **A 401** on a subscription route triggers 1 token refresh and 1 retry. Under the lock, read the file again first: if the token there differs from the one that failed, another process already refreshed, so use it. A second 401 is class `auth`. A 401 on a key route is class `auth` at once.
- **A stream that breaks off** fails the request. Tool calls that arrived only in part are never run.
- **One HTTP client per process**, created at the first request and kept, with `pool_idle_timeout(None)`. hyper-util starts its idle timer only when a timeout is set (`hyper-util-0.1.20/src/client/legacy/pool.rs:425-460`), so a kept client wakes the process for nothing, and the next request after a pause reuses the open connection in place of a new handshake. A pooled connection the server closed in the meantime fails before its first byte, which the retry rule covers.
- **Prewarm.** `_cielr/prewarm` opens a connection with a `HEAD` of the endpoint that carries no credentials, so the pool holds it. The next request of the thread waits for that `HEAD` to end, then reuses the connection.

## lunR's route, only if Ash chooses it

Port `packages/ai/src/auth/oauth/openai-codex.ts`.

| Item | Value |
|---|---|
| Authorize, token | `https://auth.openai.com/oauth/authorize`, `https://auth.openai.com/oauth/token` |
| Redirect | `http://localhost:1455/auth/callback` |
| Scope | `openid profile email offline_access` |
| Extra authorize params | `id_token_add_organizations=true`, `codex_cli_simplified_flow=true`, `originator` (lines 298-308) |
| Device code | POST `https://auth.openai.com/api/accounts/deviceauth/usercode` with `{client_id}`, poll `.../deviceauth/token` with `{device_auth_id, user_code}`, exchange with redirect `https://auth.openai.com/deviceauth/callback` (lines 190-290). Honor `slow_down`. Give up after 15 minutes. |
| Account id | JWT payload claim `"https://api.openai.com/auth".chatgpt_account_id`. Decode as base64url: lunR's `atob` (line 108) fails on `-` and `_`. |
| Request headers | `chatgpt-account-id`, `originator`, `User-Agent`, `OpenAI-Beta: responses=experimental`, `session-id`, `x-client-request-id` (`openai-codex-responses.ts:1531-1571`) |
| Models | `GET https://chatgpt.com/backend-api/codex/models?client_version=<v>` (`packages/ai/src/catalog/codex.ts`). An old client version answers 200 without new models. |

Identity on this route: send `originator: cielr` and `User-Agent: cielr/<version> (<os> <arch>)`. lunR sends `pi`. If the backend rejects `cielr`, stop and tell Ash.

## Credentials

- `~/.cielr/auth.json` holds, per route, its registrations and which is current. A key route has one entry, the key. Folder mode 0700, file mode 0600. On Windows the file inherits the user profile's access list.
- Write by temp file, flush to disk, then rename. On Windows a rename fails while another process has the file open, so retry it for up to 1 s.
- **Lock a separate file, `~/.cielr/auth.lock`**, with `std::fs::File::lock`. A lock on `auth.json` itself protects nothing, because the rename replaces the file. Every writer takes the lock: refresh, sign-in, sign-out, key changes. Inside the lock, read the file again and act only if it is still stale.
- Refresh when the token expires within 60 s. Two cielR processes that refresh at once lose the sign-in, because the refresh token rotates.
- If cielR dies between the provider's answer and the write, the new refresh token is lost and the old one is spent. No lock closes that gap. The next request then fails with class `auth` and names `cielr login chatgpt`.
- A refresh runs on a task of its own, so a cancelled prompt does not stop it. Before a cielR process exits, it waits up to 60 s (`REFRESH_WAIT_AT_EXIT`) for its running refreshes to finish (`ChatGpt::finish_refreshes`).
- cielR keeps its own sign-in. It never reads or writes `~/.codex/auth.json`.
- Never log a token, an authorization code or a raw OAuth error body.
- A key comes from `ANTHROPIC_API_KEY` or `OPENAI_API_KEY`, or from `cielr login anthropic` and `cielr login openai`. The variable goes first. `cielr login` reads the key from stdin or a prompt that does not show it, and asks the provider for the model list with it before it saves it. A provider's message about a wrong key repeats parts of it, so cielR replaces every word that holds `sk-` in a provider's words.

## OpenAI API key route

The shared encoder and decoder against `POST https://api.openai.com/v1/responses` with the key. Checked against OpenAI's documentation on 2026-12-22. No live check has run.

- **Fields.** The key accepts fields the documented plan route rejects, so `model::Api` lists the extra ones each route takes. A thread's requests are the plan route's, byte for byte.
- **Caching.** From GPT-5.6 on OpenAI charges 1.25 times the input price for tokens it writes to its prompt cache. A compaction's summary request and an Auto review have no later request that starts with the same bytes, so on a key they send `prompt_cache_options: {"mode": "explicit"}` with no breakpoint, which writes nothing (<https://developers.openai.com/api/docs/guides/prompt-caching>).
- **Models.** `GET /v1/models` returns `data[]` with every model of OpenAI and no more than an id for each. cielR offers `gpt-<version>-<tier>` from GPT-6 on, with tier `astra`, `sol`, `terra` or `luna`. An older model does not take `configuration_update`, and any other name is a snapshot, a special-purpose model or no chat model. The newest version comes first, and the newest `sol` is the default. Effort levels `low` to `max`, images and the window come from OpenAI's model pages for GPT-6. A later major version has them left out.
- **Window.** The GPT-6 models take 1,050,000 tokens, but a request with more than 272,000 input tokens costs twice the input price and 1.5 times the output price for all of it. cielR reports 272,000, so a thread compacts before that.
- **Errors.** A 401 is class `auth` at once. `credit_balance_exhausted`, `organization_spend_limit_exceeded`, `project_spend_limit_exceeded`, `api_key_spend_limit_exceeded` and `organization_usage_limit_exceeded` are class `usage_limit` and are never retried. `slow_down` and `server_is_overloaded` are retried.
- **Paid retries.** After the provider had the whole request, a connection that breaks off or goes silent before any output may still have cost tokens. On a key cielR sends such a request again once (`MODEL_PAID_RESENDS`), not 3 times. An HTTP error answer has the usual retries.

## Anthropic API key route

`POST https://api.anthropic.com/v1/messages` with `x-api-key` and `anthropic-version: 2023-06-01`, streamed. lunR's version is `packages/ai/src/api/anthropic-messages.ts` (1343 lines, most of it for other providers). cielR needs:

- `max_tokens` on every request.
- Text, thinking, redacted-thinking and tool-use blocks. Thinking blocks and their signatures are stored and replayed unchanged.
- Adaptive thinking with an effort level.
- `cache_control` on the system prompt and on the last block of the newest message.
- Stop reasons mapped to the contract's 4.
- Retries as above, with 429 and 529 retryable and an `overloaded_error` event inside a stream treated like a 529.
- All tool results of one round go in one user message, in the order of the calls.
- Ciel's tools and the user's MCP tools go in the request in full, marked `defer_loading`, next to the API's tool search tool, so the model loads a schema when it needs one and the tool list at the front never changes. That is why Ciel's flavor lists all its tools on this route. Check <https://platform.claude.com/docs/en/agents-and-tools/tool-use/tool-search-tool> for the exact fields before building it.

## The loop

The behavior of `packages/agent/src/agent-loop.ts:166-279` and `419-562`, with one change to tool order:

1. Move queued steering messages into the history.
2. Send one model request and stream the answer.
3. If the answer has tool calls, run them. Calls of read-only tools run at the same time. Every other call runs alone, in the order the model gave. Results are appended in the model's order. This matches what Claude Code does on the other route, and it stops a write and a shell command from racing. lunR's review recorded such a race (`HARNESS-REVIEW.md:166`).
4. If the answer stopped for length, fail its tool calls without running them.
5. Repeat until an answer has no tool calls and no steering message is queued.

The boundary between "take this steering message" and "the turn is over" is one decision made in one place, so a steer is either in the turn or starts the next one, never lost.

An interrupt aborts the request and every running tool, then ends the turn. Completed tool calls are never run again: a retry resends the request, not the tools.

## The Auto reviewer

In mode `auto` on a native route, cielR asks a model whether a risky tool call may run. Port lunR's reviewer, `packages/coding-agent/src/core/auto-review.ts` at `4b03013b`: `needsAutoReview`, `isOrdinaryProjectFile`, `REVIEW_SYSTEM_PROMPT` and the clipping rules.

- **What is reviewed** is in "Modes and permissions" of the contract. A shell command that starts a segment with `NAME=value` is reviewed like any other, and the reviewer is told about the prefix, because it can make a harmless-looking command run code.
- **What the reviewer sees:** what the user typed in the last 8 prompts, the ones still in the steering queue included, 20 other actions of the turn, the last 10 calls the user rejected in the session, and the whole pending action. An action longer than 6,000 characters gets no review and goes to the user. The other actions are cut to 500 characters each. The 20 are the latest ones before the pending action, then the next ones waiting after it. A rejected action and a waiting one are marked. An `acted` record in the session log says that a call was refused. A compaction in the middle of a turn copies the calls it cuts away into its `start` as `acted` records, with the text the reviewer sees and their state, up to the 20. They are never sent to the thread's model. For a file change outside the project or to a hidden path it also sees the path with its symlinks resolved. A long text keeps its start and its end around a marker that says how much was left out. Text direction marks, Unicode tag characters and the line separators U+2028 and U+2029 are escaped, also in the file names of a permission title.
- **The user's words** are in an `asked` record, which cielR writes to the session log next to each kept prompt: `{"typed": "<what the user typed>", "added": "<other text>"}`, each cut to 1,500 characters and left out when empty. `typed` is a command as the user typed it, such as `/fix the parser`. `added` is the text a command or skill expanded to, or a message from another agent or a scheduled task. The reviewer gets it marked as sent by a feature, and it cannot authorize anything. "What the user typed" in the contract says how cielR tells them apart: by the client's `_meta.cielr.request`, or by the shapes of Ciel's prompts without it. The reviewer never reads a `user` record, which holds the whole prompt as the model gets it. A compaction copies the last 8 `asked` records into its `start`, so its summary is never taken for the user's words. It keeps the `turn_end` records of its tail too, so calls of earlier turns do not count as the turn's.
- **Answers to `ask_user`** are `asked` records too, one per call, written before the next call runs: `{"byUser": true, "answers": [{"question": "<header>: <question>", "answers": [{"typed": "<text>"}]}]}`. The model wrote the question and the options, so the reviewer gets each text marked with who wrote it. A picked option is `{"options": ["<label>"]}` with the label the user saw, never the value, which only the model sees. The client returns the value alone. When it fits several options, or an option and text the user may have typed, the answer holds all of them and the reviewer is told that it is unclear. The reviewer sees the answers to the last 8 calls next to the last 8 prompts, so questions never push a prompt out.
- **Who answered.** `byUser` is there only when the client said so ("ACP: questions" in the contract). Without it, the reviewer gets the answer as one that the user or another agent gave. Such an answer authorizes nothing, but what it forbids still counts.
- **Order.** The reviewer gets prompts and answers in the order the client sent them, by the number in `order`. The log's order can differ: a prompt sent while a form is open is kept after the form's answer. A process counts what the client sends as it arrives. When it takes the session lock and has read the log again, it adds the highest `order` in the log, so prompts that waited for another process come after that process's words, in the order they arrived.
- **Rejected calls** are in a `rejection` record, which cielR writes to the session log when the user rejects a call: `{"subject": {"command": "<text>"}}`, with `{"file": "<resolved path>"}` for a `write` or `edit` and `{"other": "<tool and arguments>"}` for any other tool. When the user later gives that call an `allow_always`, cielR writes the same subject with `"ended": true`. After an `allow_once` it writes `"allowedOnce": true`, and the reviewer no longer sees that rejection, while the same call still asks the user. The latest record about a subject counts. A compaction copies the latest record of every rejection from before the tail that was still in force there into its `start`, in front of its tail, in their order. The tail keeps its own.
- **Files changed without a review** go to the reviewer with the next command, because `bash x.sh`, `make`, `cargo test` or a git hook can run them ("Files changed without a review" in the contract). An allow covers the command and the changes shown with it: the system prompt tells the reviewer to block for harmful code in a file also when this command does not run it. Without that, a harmless `ls` would mark a harmful file as seen.
  - Right before such a `write` or `edit`, cielR writes a `changed` record: `{"path": "<resolved path>", "state": {"unseen": {"before": "<base64>"}}}`. `before` holds a 64-bit hash of each line the file had, in order, 8 bytes a line. It is missing for a new file, and for one over 1 MiB or without text, which counts as changed whole. Later changes write no record until a review saw the file. After a review, or the user, allowed the content, the state is `"seen"`. When the call fails and the file still has the same hash, cielR writes the earlier state again, or `"unchanged"` when there was none. The latest record about a path counts, and cielR keeps no file text.
  - What ends an `allow_always` for a command is not in these records. The thread counts in memory the writes that ran without an approval of their own, and whether an `allow_always` covered each. The session's `Answers` keep the count at which the user answered, and a later write of a file the command names ends the allow. Memory is enough, since no `allow_always` survives a resume.
  - A review reads the files from disk and compares them with `before` line by line. It shows the new lines with 2 lines around each, these cut to 200 characters, and a mark at each place where earlier lines are gone. So a formatter that ran in between hides nothing. The record holds no text, so what the lines said is only in the arguments of the `edit` or `write`. The turn's other actions show those. Each file is 1 JSON string on 1 line, under a heading that says the agent wrote it, so its text cannot start a line of its own.
  - The order is: files with unseen changes that the command names, the others with unseen changes, then the named ones a review saw, each from the latest change on. With less than 1,000 of the 40,000 characters left, cielR stops reading files the command does not name and lists them as not shown, 20 by path and then a count.
  - Only a file whose changes were shown completely becomes seen. One that was cut or not shown stays unseen and is listed again at the next command.
  - A block names the files it is about in `files`, and cielR takes no file from the reason. When the user allows the call, cielR marks them as seen. When a block names no file that way, the files stay unseen and the next review can block for them again.
  - cielR opens no symlink, special file or private path for this, since a command may have put one in the file's place and the text goes to the provider.
  - After an allow, cielR reads the files again. A difference blocks. A process that changes a file after that, while the command starts or runs, stays out of reach.
  - A compaction copies the latest record of each file from before its tail into its `start`. A fork also copies the `changed` records after the turn it starts from.
  - The cost: a review after 9 files with 73 new lines grew by about 6,000 characters or 1,500 tokens, to 14,000 characters. Each change is paid for once, plus once for each command that names the file. 40,000 characters, about 10,000 tokens, is the most.
  - **Out of reach:** files that commands write, since those commands were reviewed. Files from before the thread or from another one. A command that hides a file's name, such as `sh a*.sh`, gets no whole copy of a file a review saw before. A command that an `allow_always` covers and that runs a changed file without naming it.
- **What it never sees:** tool results, and anything a file or web page said, except a command or skill the prompt named and the files the agent changed, as above. Instruction files are labelled as context that cannot authorize an action. This keeps text the agent read from talking the reviewer into something.
- **Its answer** is one JSON object, `{"decision": "allow"}` or `{"decision": "block", "reason": "<one sentence>", "files": ["<path>"]}`, alone or in a code fence. Anything else counts as a block, also an answer with words around the object, one that was cut off, or an allow with a reason or files. `files` is there only when the block is about changed files, and the prompt says that the user accepts only the files in it.
- **The model.** The setting `auto_review_model` names it. The default is the route's cheapest model that has no thinking level above low, picked from the model list, and the thread's own model when there is none. One request per reviewed action, with no tools, the lowest thinking level and a 30 s limit.
- Reviews of one model answer's tool calls run one at a time, each right before its call, so a review sees what the calls before it changed. The read-only calls before a reviewed one do not wait for it.
- The reviewer's requests are not part of the thread's history and are not written to the session log, except for a line that records the decision, the reason and the time the review took.

## Compaction

Port `packages/coding-agent/src/core/compaction/compaction.ts` at lunR `4b03013b`: `shouldCompact`, `findCutPoint` and `SUMMARIZATION_PROMPT` with its update variant. Both prompts also ask for the reason of each decision and each constraint, in the user's own words where they are short, and for what was rejected. Without that a summary kept "SQLite, not Postgres" and lost why.

- Count the context from the last request's reported usage plus an estimate of 1 token per 4 bytes for items added since.
- Compact when the context passes the smaller of `window - reserve` and a soft ceiling of 300,000 tokens. On a 1,000,000 token window the ceiling keeps every later request about 3 times smaller. The ceiling is the constant `COMPACTION_CEILING_TOKENS` in `src/limits.rs` for now.
- The reserve is 16,384 tokens and the kept tail about 20,000, each capped at a share of small windows the way lunR master caps them (`compaction.ts:181`).
- Never split a tool call from its result.
- Also compact when the provider reports a context overflow, then retry the request once. If the summary request itself overflows, summarize the older half first.
- `Turn::make_room` alone decides whether to compact, whether the request goes out and whether to try again. An estimate compacts at most once per request, and the request goes out whatever came of it, also past the window. Only the provider can say that it does not fit. When an overflow leaves no way to make room, the turn fails with class `context_overflow`, and the message names the overflow first and then why the compaction failed.
- What earlier tries did is in `recovery` records, so it survives a failed turn, a crash and a resume. `{"overflow": {"model", "context"}}` is a request the provider refused: until it answers another one, a request of that size on that model compacts first. `{"summary": {"request", "context"}}` is written before each summary request goes out, with a hash of the request and the size of the thread. `{"unpaid": {"request"}}` says that it was turned away before the provider wrote anything, because of the account or its load. `{"refused": {"request"}}` says that the provider read it and gave no summary, and `{"part": {"request", "summary"}}` holds the summary of a part of the history, so a later try pays only for the rest. `"start_over"` is explained below. A compaction that succeeds drops them all.
- A summary request that went out is not sent again as long as another way is left. One that already went out is treated like one that overflows: its older half is summarized first, and an item alone is shortened. An unpaid one may go out again in a later turn. When every way was tried, the requests that failed without the model's answer count as new, once per compaction: the connection broke, the user stopped them, cielR died, or an error such as a proxy's 403 came back. So a bad connection never leaves a thread stuck. Requests whose answer held no summary, or that did not fit, never go out again. When only those are left, the error asks for `/compact` with instructions, which make it another request.
- After a failed summary, an estimate compacts again only once the context grew by 8,192 tokens in the reserve, half of it, or by 20,000 tokens past only the ceiling. A size the provider reported since, when lower, counts as the start of that growth. An overflow does not wait.
- Reasoning items that no message or tool call follows never reach a request, since the provider refuses them. Loading drops the ones a crash left, and an answer that broke off after its reasoning is logged without it.
- A `turn_end` holds the reported context size as `used` and the last record it counts as `usedSeq`. When the log has none, such as after a first turn that was interrupted or a crash right after a compaction, the size is an estimate of the whole request, system prompt and tools included.
- The summary is one request on the thread's model with no tools. In its input, a tool result longer than 2,000 characters is cut to its first and last 1,000.
- After a compaction the history is: the rebuilt system prompt with the tools its old one had, the tools offered since, the summary as a user item, the thread's current thinking level if it was changed, then the kept tail. On the Responses routes the tools offered since are one `additional_tools` item and the thinking level one `configuration_update` item. Reasoning items from before the cut are dropped.
- A tool result in the kept tail larger than 20 KB (`COMPACTION_TAIL_RESULT_MAX_BYTES` in `src/limits.rs`), such as a 50 KB one, is cut to its first and last 1,000 characters there too.
- Instructions (`AGENTS.md`, skills) are read again at a compaction, the same moment Claude Code refreshes its frozen prompt.

The Claude subscription route does not use this. Claude Code compacts its own threads.

## WebSocket inside a turn

A turn with many tool rounds uploads its whole history on every round over HTTP: about 1 MB a request on the 150,000 token fixture, plus 2.8 MB when it holds 2 images. OpenAI's WebSocket mode removes that (<https://developers.openai.com/api/docs/guides/websocket-mode>). cielR uses it for the rounds of one turn, after the SSE path works.

- The client sends a `response.create` event whose payload is the normal request body without `stream`. The server's events are the same as on SSE.
- The first request of a turn sends the full input. Every later request of the turn sends `previous_response_id` and only the new items: the tool outputs and any steering message.
- This works with `store: false`. The server keeps recent responses in a cache that belongs to the connection. On the plan route, "WebSocket continuation can reference only responses from the same authenticated connection".
- **The socket lives for one turn.** cielR opens it at the turn's first request and closes it when the turn ends, so an idle thread holds no connection and wakes for nothing. A connection lasts 60 minutes at most.
- **When a delta is allowed.** cielR sends `previous_response_id` only when the request is the committed history of the last finished response plus new items at its end, with the same model and tools. After a compaction, a rebuilt prefix, a token refresh or a new socket, it sends the full input.
- **Fallback.** On `previous_response_not_found`, or a socket that fails or drops before the first output event of a response, cielR sends the full input again, over a new socket or over SSE, and the turn goes on. A socket that drops after output began fails the request like a broken SSE stream: nothing is replayed, and tool results already written stay in the log.
- One response at a time on the socket.
- The socket's address is the API base with `/responses` over `wss`, with the same bearer token (the official `openai` SDK builds it that way, in `src/resources/responses/internal-base.ts` and `ws-base.ts`). Confirm it against the SDK's source before writing code.
- The guide's warm-up request (`generate: false`) is left out until a measurement shows it helps.
- OpenAI reports up to about 40% faster end to end on runs with 20 or more tool calls. That is their number for their workload. cielR keeps WebSocket turns only if phase 5's measurement shows a gain on the fixture, and SSE stays as the fallback either way.

The OpenAI key route uses the same code. lunR master has a WebSocket variant for its own route (`openai-codex-responses.ts:1333`), which is a reference for the delta logic and not for the wire format.
