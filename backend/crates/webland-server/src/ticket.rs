//! A signed cookie standing in for the proxy's token, for a front door that
//! cannot add headers of its own but can let a page through to us.
//!
//! The site that logs people in issues the cookie itself:
//! `v1.<payload>.<signature>`, where the payload is unpadded base64url of
//! `{"u": key, "n": name, "exp": unix seconds, "sid": its session}` and the
//! signature is unpadded base64url of HMAC-SHA256 over `v1.<payload>`, keyed
//! with the proxy's token. So nothing new has to be shared: whoever holds the
//! token can vouch for someone, for as long as `exp` says. It is checked when a
//! request arrives, a socket included, and not again for that socket's life.

use std::fmt::Write as _;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use sha2::{Digest as _, Sha256};

/// What a valid cookie vouches for.
#[derive(Debug, PartialEq, Eq)]
pub struct Ticket {
    pub key: String,
    pub name: String,
}

#[derive(serde::Deserialize)]
struct Claims {
    u: String,
    n: String,
    exp: u64,
}

/// The ticket in `value`, if `key` signed it and it has not run out by `now`
/// (unix seconds).
pub fn verify(value: &str, key: &[u8], now: u64) -> Option<Ticket> {
    let mut parts = value.split('.');
    let (version, payload, signature) = (parts.next()?, parts.next()?, parts.next()?);
    if version != "v1" || parts.next().is_some() {
        return None;
    }
    let given = URL_SAFE_NO_PAD.decode(signature).ok()?;
    let expected = hmac_sha256(key, format!("v1.{payload}").as_bytes());
    if !same(&given, &expected) {
        return None;
    }
    let claims: Claims = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(payload).ok()?).ok()?;
    (claims.exp > now).then_some(Ticket {
        key: claims.u,
        name: claims.n,
    })
}

/// Whether two byte strings are equal, in time that depends only on their
/// lengths.
fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// HMAC-SHA256 (RFC 2104): a key longer than a block is hashed first, then
/// padded to one, and the message is hashed inside the inner pad and that
/// inside the outer.
fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; 32] {
    const BLOCK: usize = 64;
    let mut padded = [0u8; BLOCK];
    if key.len() > BLOCK {
        padded[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        padded[..key.len()].copy_from_slice(key);
    }
    let pad = |byte: u8| padded.map(|k| k ^ byte);
    let inner = Sha256::new()
        .chain_update(pad(0x36))
        .chain_update(message)
        .finalize();
    Sha256::new()
        .chain_update(pad(0x5c))
        .chain_update(inner)
        .finalize()
        .into()
}

/// A path and query made safe to carry as one query parameter.
pub fn encode_component(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(byte));
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().fold(String::new(), |mut out, b| {
            let _ = write!(out, "{b:02x}");
            out
        })
    }

    /// RFC 4231, test cases 1 and 6 (a key longer than a block).
    #[test]
    fn hmac_matches_the_rfc() {
        assert_eq!(
            hex(&hmac_sha256(&[0x0b; 20], b"Hi There")),
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
        );
        assert_eq!(
            hex(&hmac_sha256(
                &[0xaa; 131],
                b"Test Using Larger Than Block-Size Key - Hash Key First"
            )),
            "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54"
        );
    }

    fn sign(claims: &str, key: &[u8]) -> String {
        let payload = URL_SAFE_NO_PAD.encode(claims);
        let signature =
            URL_SAFE_NO_PAD.encode(hmac_sha256(key, format!("v1.{payload}").as_bytes()));
        format!("v1.{payload}.{signature}")
    }

    #[test]
    fn a_ticket_holds_while_signed_and_in_date() {
        let claims = r#"{"u":"zoe.n","n":"Zoë N","exp":2000,"sid":"s1"}"#;
        let cookie = sign(claims, b"token");
        assert_eq!(
            verify(&cookie, b"token", 1999),
            Some(Ticket {
                key: String::from("zoe.n"),
                name: String::from("Zoë N"),
            })
        );
        // Run out, signed with another key, or tampered with: nothing.
        assert_eq!(verify(&cookie, b"token", 2000), None);
        assert_eq!(verify(&cookie, b"other", 1999), None);
        let forged = cookie.replacen(
            &URL_SAFE_NO_PAD.encode(claims),
            &URL_SAFE_NO_PAD.encode(r#"{"u":"boss","n":"B","exp":2000,"sid":"s1"}"#),
            1,
        );
        assert_eq!(verify(&forged, b"token", 1999), None);
        assert_eq!(verify(&format!("v2{}", &cookie[2..]), b"token", 1999), None);
        assert_eq!(verify("garbage", b"token", 1999), None);
    }

    #[test]
    fn a_return_address_survives_as_one_parameter() {
        assert_eq!(
            encode_component("/?window=3&viewer=agent"),
            "%2F%3Fwindow%3D3%26viewer%3Dagent"
        );
    }
}
