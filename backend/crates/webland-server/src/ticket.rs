//! The signed cookie that lets people in on the proxy's listener.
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
use hmac::{Hmac, Mac as _};
use sha2::Sha256;

type HmacSha256 = Hmac<Sha256>;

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
    let mut mac = HmacSha256::new_from_slice(key).ok()?;
    mac.update(format!("v1.{payload}").as_bytes());
    // Compared in constant time by the crate.
    mac.verify_slice(&given).ok()?;
    let claims: Claims = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(payload).ok()?).ok()?;
    (claims.exp > now).then_some(Ticket {
        key: claims.u,
        name: claims.n,
    })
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

/// A ticket as the proxy issues one, for tests elsewhere.
#[cfg(test)]
pub fn sign(claims: &str, key: &[u8]) -> String {
    let payload = URL_SAFE_NO_PAD.encode(claims);
    let mut mac = HmacSha256::new_from_slice(key).unwrap();
    mac.update(format!("v1.{payload}").as_bytes());
    let signature = URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes());
    format!("v1.{payload}.{signature}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hmac_sha256(key: &[u8], message: &[u8]) -> Vec<u8> {
        let mut mac = HmacSha256::new_from_slice(key).unwrap();
        mac.update(message);
        mac.finalize().into_bytes().to_vec()
    }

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
