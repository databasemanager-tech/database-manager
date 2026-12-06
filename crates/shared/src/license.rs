//! License keys for self-hosted editions: `dbm1.<payload>.<signature>`, both base64url. The
//! payload is JSON and the signature is Ed25519 over the text `dbm1.<payload>`. Keys are
//! checked offline against a public key built into the server, so an installation never has
//! to reach the vendor, and a key cannot be revoked before it ends.

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use ring::signature::{ED25519, Ed25519KeyPair, KeyPair, UnparsedPublicKey};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::plan::Edition;

const PREFIX: &str = "dbm1.";
const DAY: i64 = 86_400;
/// Warned about this long before the end.
pub const WARN_DAYS: i64 = 30;
/// Still honoured this long after the end, so a late renewal does not stop backups.
pub const GRACE_DAYS: i64 = 14;
/// Far more than any real key; refuses junk before decoding it.
const MAX_LEN: usize = 4096;

/// The vendor's public key that production keys are signed with (raw Ed25519, base64url).
pub const PUBLIC_KEY: &str = "t5rCXjLAJgoPrK-M9QwzJ_CN568bTnF2gg1WfcKEhIs";

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct License {
    pub id: Uuid,
    /// Who the key was sold to, shown in Settings.
    pub customer: String,
    pub edition: Edition,
    /// Unix seconds.
    pub issued_at: i64,
    pub expires_at: i64,
}

#[derive(Serialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Active,
    /// Ends within `WARN_DAYS`.
    Expiring,
    /// Ended less than `GRACE_DAYS` ago: still honoured.
    Grace,
    /// The installation is back to Community.
    Expired,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Invalid {
    /// Not a key at all, or a key for another format.
    Malformed,
    /// Not signed by the vendor, or changed after signing.
    Signature,
    /// A Community key makes no sense: Community needs none.
    Edition,
}

impl License {
    pub fn status(&self, now: i64) -> Status {
        match self.expires_at - now {
            left if left > WARN_DAYS * DAY => Status::Active,
            left if left > 0 => Status::Expiring,
            left if left > -GRACE_DAYS * DAY => Status::Grace,
            _ => Status::Expired,
        }
    }

    /// The edition in force now: Community once the grace period is over.
    pub fn edition_at(&self, now: i64) -> Edition {
        if self.status(now) == Status::Expired {
            Edition::Community
        } else {
            self.edition
        }
    }
}

/// Checks the signature and reads the key. Expiry is not checked here: an ended key is still
/// a valid key, and `License::status` says what it is worth.
pub fn verify(public_key: &[u8], text: &str) -> Result<License, Invalid> {
    let text = text.trim();
    if text.len() > MAX_LEN {
        return Err(Invalid::Malformed);
    }
    let body = text.strip_prefix(PREFIX).ok_or(Invalid::Malformed)?;
    let (payload, signature) = body.split_once('.').ok_or(Invalid::Malformed)?;
    let signature = URL_SAFE_NO_PAD
        .decode(signature)
        .map_err(|_| Invalid::Malformed)?;
    UnparsedPublicKey::new(&ED25519, public_key)
        .verify(&text.as_bytes()[..PREFIX.len() + payload.len()], &signature)
        .map_err(|_| Invalid::Signature)?;
    let json = URL_SAFE_NO_PAD
        .decode(payload)
        .map_err(|_| Invalid::Malformed)?;
    let license: License = serde_json::from_slice(&json).map_err(|_| Invalid::Malformed)?;
    if license.edition == Edition::Community {
        return Err(Invalid::Edition);
    }
    Ok(license)
}

/// Signs a key with the vendor's private key (PKCS#8 document, v1 or v2). Used only where keys are
/// issued, never on a customer's installation.
pub fn sign(pkcs8: &[u8], license: &License) -> Result<String, Invalid> {
    // `openssl genpkey -algorithm ed25519` writes PKCS#8 v1, without the public key.
    let pair = Ed25519KeyPair::from_pkcs8_maybe_unchecked(pkcs8).map_err(|_| Invalid::Signature)?;
    let json = serde_json::to_vec(license).map_err(|_| Invalid::Malformed)?;
    let head = format!("{PREFIX}{}", URL_SAFE_NO_PAD.encode(json));
    let signature = pair.sign(head.as_bytes());
    Ok(format!("{head}.{}", URL_SAFE_NO_PAD.encode(signature)))
}

/// A new signing key: (PKCS#8 private key, raw public key).
pub fn generate() -> Result<(Vec<u8>, Vec<u8>), Invalid> {
    let rng = ring::rand::SystemRandom::new();
    let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).map_err(|_| Invalid::Signature)?;
    let pair = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).map_err(|_| Invalid::Signature)?;
    Ok((pkcs8.as_ref().to_vec(), pair.public_key().as_ref().to_vec()))
}

pub fn encode(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

pub fn decode(text: &str) -> Option<Vec<u8>> {
    URL_SAFE_NO_PAD.decode(text.trim()).ok()
}

/// Standard base64, as `base64` and `openssl base64` print it, line breaks allowed.
pub fn decode_standard(text: &str) -> Option<Vec<u8>> {
    let text: String = text.split_whitespace().collect();
    base64::engine::general_purpose::STANDARD.decode(text).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn license(edition: Edition, expires_at: i64) -> License {
        License {
            id: Uuid::nil(),
            customer: "PT Contoh".into(),
            edition,
            issued_at: 0,
            expires_at,
        }
    }

    #[test]
    fn a_signed_key_reads_back_and_a_changed_one_does_not() {
        let (private, public) = generate().unwrap();
        let wanted = license(Edition::Starter, 1_000 * DAY);
        let key = sign(&private, &wanted).unwrap();
        assert_eq!(verify(&public, &key), Ok(wanted.clone()));
        assert_eq!(verify(&public, &format!("  {key}\n")), Ok(wanted));

        // Another vendor's key, an edited payload, a cut signature, junk.
        let (_, other) = generate().unwrap();
        assert_eq!(verify(&other, &key), Err(Invalid::Signature));
        let (head, sig) = key.rsplit_once('.').unwrap();
        let forged = license(Edition::Enterprise, 1_000 * DAY);
        let forged = format!(
            "{PREFIX}{}.{sig}",
            encode(&serde_json::to_vec(&forged).unwrap())
        );
        assert_eq!(verify(&public, &forged), Err(Invalid::Signature));
        assert_eq!(
            verify(&public, &format!("{head}.{}", &sig[4..])),
            Err(Invalid::Signature)
        );
        assert_eq!(verify(&public, "dbm2.abc.def"), Err(Invalid::Malformed));
        assert_eq!(
            verify(&public, &"x".repeat(MAX_LEN + 1)),
            Err(Invalid::Malformed)
        );

        let community = sign(&private, &license(Edition::Community, DAY)).unwrap();
        assert_eq!(verify(&public, &community), Err(Invalid::Edition));
    }

    #[test]
    fn the_vendor_key_is_a_real_ed25519_key() {
        assert_eq!(decode(PUBLIC_KEY).unwrap().len(), 32);
    }

    #[test]
    fn a_pkcs8_v1_key_from_openssl_signs_too() {
        let seed = [7u8; 32];
        // What `openssl genpkey -algorithm ed25519 -outform DER` writes: v1, seed only.
        let mut v1 = vec![
            0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22,
            0x04, 0x20,
        ];
        v1.extend_from_slice(&seed);
        let public = Ed25519KeyPair::from_seed_unchecked(&seed).unwrap();
        let wanted = license(Edition::Enterprise, DAY);
        let key = sign(&v1, &wanted).unwrap();
        assert_eq!(verify(public.public_key().as_ref(), &key), Ok(wanted));
    }

    #[test]
    fn a_key_warns_then_is_honoured_for_a_grace_period_then_ends() {
        let end = 100 * DAY;
        let key = license(Edition::Enterprise, end);
        assert_eq!(key.status(end - 31 * DAY), Status::Active);
        assert_eq!(key.status(end - DAY), Status::Expiring);
        assert_eq!(key.status(end + 13 * DAY), Status::Grace);
        assert_eq!(key.edition_at(end + 13 * DAY), Edition::Enterprise);
        assert_eq!(key.status(end + 14 * DAY), Status::Expired);
        assert_eq!(key.edition_at(end + 14 * DAY), Edition::Community);
    }
}
