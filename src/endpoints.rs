//! Where cielR reaches OpenAI. In tests and `fake-endpoint` builds nothing here is OpenAI's.
//!
//! `scripts/judge.sh` measures a `fake-endpoint` build in place of the shipped one, so the 2 may
//! differ only here: it rejects a change to this file, and a `cfg` on a feature anywhere else.

use crate::auth::chatgpt::Endpoints;
use crate::model::catalog::CHATGPT_MODELS_URL;

/// The Responses endpoint of tests and `fake-endpoint` builds, a fake server.
/// `scripts/check-endpoint.sh` refuses a binary that contains this name.
#[cfg(any(test, feature = "fake-endpoint"))]
pub const TEST_RESPONSES_URL_ENV: &str = "CIELR_TEST_RESPONSES_URL";

/// What replaces OpenAI's other endpoints: a local port nothing can listen on.
const CLOSED: Option<&str> = match cfg!(any(test, feature = "fake-endpoint")) {
    true => Some("http://127.0.0.1:0/"),
    false => None,
};

/// The Responses endpoint `cielr acp` and `cielr run` send to. Tests and `fake-endpoint` builds
/// read it from `TEST_RESPONSES_URL_ENV` and have no default. Fails only there, with a message
/// that names the variable.
pub fn responses_url() -> Result<String, String> {
    #[cfg(any(test, feature = "fake-endpoint"))]
    {
        let name = TEST_RESPONSES_URL_ENV;
        std::env::var(name).map_err(|_| format!("{name} is not set"))
    }
    #[cfg(not(any(test, feature = "fake-endpoint")))]
    Ok(crate::model::responses::URL.to_owned())
}

/// The ChatGPT route's model list.
pub fn models_url() -> String {
    CLOSED.unwrap_or(CHATGPT_MODELS_URL).to_owned()
}

impl Endpoints {
    /// The sign-in server of this build.
    pub fn of_build() -> Endpoints {
        match CLOSED {
            Some(closed) => Endpoints {
                authorize: closed.to_owned(),
                token: closed.to_owned(),
                discovery: closed.to_owned(),
            },
            None => Endpoints::default(),
        }
    }
}
