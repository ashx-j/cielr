<img src="assets/icon.svg" width="64" height="64" alt="">

# cielR

A small coding-agent harness in Rust. It runs threads on a ChatGPT or a Claude subscription, and [Ciel](https://github.com/ashx-j/ciel) drives it over ACP on stdio. One process serves one route.

| Route | How it runs | Sign-in |
|---|---|---|
| `chatgpt` | cielR runs the agent loop itself | `cielr login chatgpt` |
| `claude` | cielR drives the installed Claude Code, 2.1.306 or later | `cielr login claude`, or the sign-in Claude Code already has |
| `openai` | cielR runs the agent loop itself | An API key, `cielr login openai` |
| `anthropic` | cielR runs the agent loop itself | An API key, `cielr login anthropic` |

It is an experiment, for the author's own machines. Expect it to change without notice.

## Try it without Ciel

```sh
cielr login chatgpt
cielr status --json --route chatgpt --refresh
echo "What does this project do?" | cielr run --print --route chatgpt --model <model id> --read-only
```

`cielr status --json` lists the model ids of a route. `--print` prints only the answer and keeps no session. Without it, cielR prints each event and the session id. Sessions, settings and sign-ins are in `~/.cielr`, or in the folder that `CIELR_HOME` names.

## Build and docs

- `AGENTS.md`: how to build and test it on Linux and Windows.
- `reference/contract.md`: how every command and ACP method behaves.
- `reference/climb.md`: how a change that should make cielR smaller or faster is judged.

Created in [T3 Code](https://t3.codes).
