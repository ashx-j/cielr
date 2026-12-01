//! The Engine trait: start a turn, steer, interrupt, compact, fork, prewarm, close.
//! `--route` picks the engine; tools, approvals, MCP, prompt, session log and ACP are shared.

mod claude_code;
mod native;
