//! Sign-ins for the routes cielR connects to itself. Only `chatgpt` exists so far; the key
//! routes (`openai`, `anthropic`) come in phase 5 and keep their entries in the same file.
//!
//! - `store`: `<cielR home>/auth.json` and its lock.
//! - `chatgpt`: sign-in, refresh and sign-out on OpenAI's documented route, and the
//!   `ThreadCredentials` the Responses client asks for tokens.
//! - `login`: `cielr login <route>` in a terminal.

pub mod chatgpt;
mod jwt;
pub mod login;
pub mod store;
#[cfg(test)]
mod testkit;
#[cfg(test)]
mod tests;
