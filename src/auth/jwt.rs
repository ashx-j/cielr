//! ID token checks for the ChatGPT sign-in: an RS256 signature against the provider's JWKS,
//! then issuer, audience, expiry and nonce. Error messages name the check that failed and
//! never quote the token.

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ring::signature::{RSA_PKCS1_2048_8192_SHA256, RsaPublicKeyComponents};
use serde_json::Value;

/// What cielR keeps from a valid ID token.
#[derive(Debug, Clone, PartialEq)]
pub struct IdClaims {
    pub subject: String,
    pub email: Option<String>,
}

/// What a valid ID token must say.
pub struct Expected<'a> {
    pub issuer: &'a str,
    /// The issued client id, which must be the token's audience.
    pub client_id: &'a str,
    pub nonce: &'a str,
    /// Unix seconds.
    pub now: u64,
}

/// Checks `token` against the keys in `jwks` (the document at the discovery's `jwks_uri`)
/// and returns its subject and email.
pub fn verify_id_token(token: &str, jwks: &Value, expected: &Expected) -> Result<IdClaims, String> {
    let mut parts = token.split('.');
    let (Some(header), Some(payload), Some(signature), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err("the ID token is not a JWT".into());
    };
    let header = decode_json(header, "header")?;
    if header["alg"] != "RS256" {
        return Err("the ID token is not signed with RS256".into());
    }
    let key = find_key(jwks, header["kid"].as_str())?;
    let n = decode(key["n"].as_str().unwrap_or_default(), "key modulus")?;
    let e = decode(key["e"].as_str().unwrap_or_default(), "key exponent")?;
    let signature = decode(signature, "signature")?;
    let signed = &token[..header_and_payload_len(token)];
    RsaPublicKeyComponents { n, e }
        .verify(&RSA_PKCS1_2048_8192_SHA256, signed.as_bytes(), &signature)
        .map_err(|_| "the ID token's signature does not match the provider's keys".to_owned())?;

    let claims = decode_json(payload, "payload")?;
    if claims["iss"] != expected.issuer {
        return Err("the ID token comes from another issuer".into());
    }
    let audience_ok = match &claims["aud"] {
        Value::String(aud) => aud == expected.client_id,
        Value::Array(auds) => auds.iter().any(|aud| aud == expected.client_id),
        _ => false,
    };
    if !audience_ok {
        return Err("the ID token is for another client".into());
    }
    if claims["exp"].as_u64().is_none_or(|exp| exp <= expected.now) {
        return Err("the ID token has expired".into());
    }
    if claims["nonce"] != expected.nonce {
        return Err("the ID token's nonce does not match this sign-in".into());
    }
    let subject = match claims["sub"].as_str() {
        Some(sub) if !sub.is_empty() => sub.to_owned(),
        _ => return Err("the ID token names no subject".into()),
    };
    Ok(IdClaims {
        subject,
        email: claims["email"].as_str().map(str::to_owned),
    })
}

/// The JWK `kid` names, or the only RSA key when the token names none.
fn find_key<'a>(jwks: &'a Value, kid: Option<&str>) -> Result<&'a Value, String> {
    let mut rsa = jwks["keys"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|key| key["kty"] == "RSA" && key.get("use").is_none_or(|u| u == "sig"));
    let found = match kid {
        Some(kid) => rsa.find(|key| key["kid"] == kid),
        None => rsa.next().filter(|_| rsa.next().is_none()),
    };
    found.ok_or_else(|| "the provider publishes no key for the ID token".to_owned())
}

/// The length of `<header>.<payload>`, the bytes the signature covers.
fn header_and_payload_len(token: &str) -> usize {
    token.rfind('.').unwrap_or(0)
}

fn decode(part: &str, what: &str) -> Result<Vec<u8>, String> {
    URL_SAFE_NO_PAD
        .decode(part)
        .map_err(|_| format!("the ID token's {what} is not base64url"))
}

fn decode_json(part: &str, what: &str) -> Result<Value, String> {
    serde_json::from_slice(&decode(part, what)?)
        .map_err(|_| format!("the ID token's {what} is not JSON"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::testkit::{Signer, b64};
    use serde_json::json;

    fn expected() -> Expected<'static> {
        Expected {
            issuer: "https://issuer.test",
            client_id: "oaiapp_1",
            nonce: "n-1",
            now: 1_000,
        }
    }

    fn claims() -> Value {
        json!({"iss": "https://issuer.test", "aud": "oaiapp_1", "exp": 2_000, "nonce": "n-1", "sub": "user-1", "email": "a@test"})
    }

    #[test]
    fn a_valid_token_gives_subject_and_email() {
        let signer = Signer::new();
        let token = signer.sign(&claims());
        let got = verify_id_token(&token, &signer.jwks(), &expected()).unwrap();
        assert_eq!(got.subject, "user-1");
        assert_eq!(got.email.as_deref(), Some("a@test"));
    }

    #[test]
    fn each_failed_check_rejects_the_token() {
        let signer = Signer::new();
        let jwks = signer.jwks();
        let changed = |key: &str, value: Value| {
            let mut claims = claims();
            claims[key] = value;
            signer.sign(&claims)
        };
        let cases = [
            changed("iss", json!("https://other.test")),
            changed("aud", json!("oaiapp_2")),
            changed("exp", json!(999)),
            changed("nonce", json!("n-2")),
            changed("sub", json!("")),
        ];
        for token in cases {
            let error = verify_id_token(&token, &jwks, &expected()).unwrap_err();
            assert!(!error.contains(&token));
        }
        // A payload swapped under a valid signature.
        let token = signer.sign(&claims());
        let mut parts: Vec<&str> = token.split('.').collect();
        let forged = b64(&serde_json::to_vec(&json!({"sub": "user-2"})).unwrap());
        parts[1] = &forged;
        let error = verify_id_token(&parts.join("."), &jwks, &expected()).unwrap_err();
        assert!(error.contains("signature"));
    }
}
