# cielR's HTTP client

`src/http` sends every HTTP request of cielR: to the model providers, for the sign-in and the status document, and to MCP servers. It replaced reqwest and hyper (PR #81), which bring a megabyte of code and lose a refusal that comes before a large request is out.

## What it does

- HTTP/1.1 over TCP and TLS 1.2 or 1.3, direct or through a proxy.
- It reads the answer while the request still goes out. The model's request body is written while it is sent, at most 4 pieces of 16 KiB ahead of the socket.
- It keeps idle connections until their server closes them, and opens one ahead of a turn's first request.
- It turns a connection into a WebSocket (`socket.rs`), whose messages go out while they are written, like the body of a request.
- It sends each request once. Retries, deadlines and what an error means belong to the caller.

It has no HTTP/2, no redirects, no cookies, no compressed answers and no SOCKS. It bounds what it reads from a server, for example the head of an answer at 408 KiB. The limits are the `HTTP_*` constants in `src/limits.rs`.

## Where it differs from reqwest

The bytes of a request and the texts of errors are the same, except here.

**Early answers.** A server can answer before it has the whole request.

- A refusal ends the upload, and its words are read. The upload pauses for them (`MODEL_REFUSAL_PAUSE`, see "A refusal pauses the upload" in `native-routes.md`).
- After a good answer the upload goes on. cielR keeps up to 256 KiB of that answer meanwhile, and at more it leaves the rest of the request unsent. When the rest cannot be read, such as an image that is gone, the turn fails with that reason.
- A server that starts a good answer, then reads no more and leaves the connection open, holds a request of 8 MB or more until the deadline. nginx with `proxy_request_buffering off` does this when its origin answers early. reqwest failed at once.
- On Windows some refusals still get lost when the server closes at once, because Windows drops bytes that nobody read yet. With requests of 4 MB cielR named the reason in 84 of 100 turns, with reqwest in none.
- Of an error answer cielR waits for 64 KiB, then takes what is here already, up to 128 KiB.

**Proxies.**

- A password in a proxy's address may contain a raw `@`, `[` or `]`.
- What follows the port of a proxy's address counts for nothing. reqwest took an address with a space there for no proxy, and the requests went direct.
- `https://[::1]/` works through a proxy.

**Connections and addresses.**

- A connection to a server that speaks HTTP/1.0 is not used again.
- A `Content-Length` or `Transfer-Encoding` that a user sets for an MCP server is left out.
- A name or password in an address that is not UTF-8 once decoded goes out with replacement characters. reqwest left out the name.
- An MCP server whose address is neither `http` nor `https` is left out with a warning when the thread starts. With reqwest its first request failed.
- The head of an answer is refused at a slightly different size, right at its limit.

## How to test it

- `agent-build cargo test --bin cielr http::` runs its tests. `src/http/golden.rs` holds the bytes of every kind of request, recorded from reqwest. A provider may count a change there as another client, so change them only on purpose.
- Test a change of `upload.rs` with a server that refuses, closes or stops reading at every point of the request, with and without TLS, and on Windows too.
- `src/http/recorder.rs` is a server that keeps what cielR sends, for a new kind of request.

## A new major version of rustls

These files use it:

- `src/http/link.rs` moves the bytes through a `ClientConnection`. It switches off rustls' buffer limit with `set_buffer_limit(None)`, and `Link::queue` relies on that: with a limit, rustls takes only a part of the bytes and gives no error.
- `src/tls/sessions.rs` is cielR's own store of TLS sessions, after rustls' `ClientSessionStore`.
- `src/roots.rs` checks certificates on Linux, and answers in the words and alerts of `rustls-platform-verifier`. Its tests compare it with that crate and with `rustls-native-certs`.
- `src/tls.rs` builds the settings.

`rustls-platform-verifier` has to go to a version for the same rustls.
