use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use regex::Regex;
use std::sync::LazyLock;

pub const PREFIX: &str = "morrow-message://open/v1/";
const MAX_ENVELOPE_BYTES: usize = 600;
const IV_BYTES: usize = 12;
const TAG_BYTES: usize = 16;

pub struct Envelope {
    bytes: Vec<u8>,
}

impl Envelope {
    pub fn parts(&self) -> (&[u8], &[u8], &[u8]) {
        let (nonce, remainder) = self.bytes.split_at(IV_BYTES);
        let (tag, ciphertext) = remainder.split_at(TAG_BYTES);
        (nonce, tag, ciphertext)
    }
}

pub fn parse(link: &str) -> Option<Envelope> {
    let token = link.strip_prefix(PREFIX)?;
    if token.len() > (MAX_ENVELOPE_BYTES * 4).div_ceil(3) {
        return None;
    }
    let bytes = URL_SAFE_NO_PAD.decode(token).ok()?;
    (bytes.len() > IV_BYTES + TAG_BYTES && bytes.len() <= MAX_ENVELOPE_BYTES)
        .then_some(Envelope { bytes })
}

fn identifier(text: &str) -> bool {
    static PROHIBITED: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[\p{Cc}\p{Cf}]").unwrap());
    !text.is_empty() && text.len() <= 200 && !PROHIBITED.is_match(text)
}

fn valid_proof(proof: &str) -> bool {
    proof.len() == 64
        && proof
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Target {
    pub account_id: String,
    pub message_id: String,
}

/// The host must pass only plaintext authenticated with the profile key and
/// profile-bound AAD. Read the current proof synchronously before returning it.
pub fn resolve_authenticated(
    plaintext: &[u8],
    read_proof: impl FnOnce(&str, &str, bool) -> Option<String>,
) -> Option<Target> {
    if plaintext.len() > MAX_ENVELOPE_BYTES - IV_BYTES - TAG_BYTES {
        return None;
    }
    let fields = serde_json::from_str::<Vec<String>>(&String::from_utf8_lossy(plaintext)).ok()?;
    let (account_id, message_id, proof, metadata) = match fields.as_slice() {
        [account, message, proof] => (account, message, proof, false),
        [account, message, proof, kind] if kind == "metadata" => (account, message, proof, true),
        _ => return None,
    };
    if !identifier(account_id) || !identifier(message_id) || !valid_proof(proof) {
        return None;
    }
    if read_proof(account_id, message_id, metadata).as_deref() != Some(proof.as_str()) {
        return None;
    }
    Some(Target {
        account_id: account_id.clone(),
        message_id: message_id.clone(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_authenticated_identity_does_not_read_current_proof() {
        let value = serde_json::json!(["bad\u{200d}", "message", "a".repeat(64)]);
        let payload = serde_json::to_vec(&value).unwrap();
        assert!(resolve_authenticated(&payload, |_, _, _| panic!("unvalidated lookup")).is_none());
    }
}
