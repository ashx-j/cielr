//! Sign-ins for the routes cielR connects to itself: `chatgpt`, and the key routes `openai`
//! and `anthropic`.
//!
//! - `store`: `<cielR home>/auth.json` and its lock.
//! - `chatgpt`: sign-in, refresh and sign-out on OpenAI's documented route, and the
//!   `ThreadCredentials` the Responses client asks for tokens.
//! - `key`: a key route's API key, from the environment or the store.
//! - `route`: the sign-in of the route a process serves.
//! - `login`: `cielr login <route>` and `cielr logout <route>` in a terminal, `key_login` for the
//!   key routes.

pub mod chatgpt;
mod jwt;
pub mod key;
mod key_login;
pub mod login;
pub mod route;
pub mod store;
#[cfg(test)]
pub(crate) mod testkit;
#[cfg(test)]
mod tests;
