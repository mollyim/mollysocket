use crate::db::Connection;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use std::fmt;
use url::Url;
use web_push_native::{p256::PublicKey, Auth};

const MAX_PLAINTEXT_BYTES: usize = 3993;

/// Validated destination and optional encryption keys from one committed row.
pub struct PushTarget {
    pub endpoint: Url,
    pub keys: Option<SubscriptionKeys>,
}

impl PushTarget {
    pub fn from_connection(connection: &Connection) -> eyre::Result<Self> {
        if connection.forbidden {
            return Err(eyre::eyre!("connection is forbidden"));
        }
        let keys = match (&connection.p256dh, &connection.auth) {
            (Some(p256dh), Some(auth)) => Some(
                SubscriptionKeys::from_base64url(p256dh, auth)
                    .map_err(|error| eyre::eyre!("invalid stored push keys: {error}"))?,
            ),
            (None, None) => None,
            _ => return Err(eyre::eyre!("incomplete stored push keys")),
        };
        Ok(Self {
            endpoint: Url::parse(&connection.endpoint)?,
            keys,
        })
    }
}

pub fn same_registration(left: &Connection, right: &Connection) -> bool {
    left.uuid == right.uuid
        && left.device_id == right.device_id
        && left.password == right.password
        && left.endpoint == right.endpoint
        && left.p256dh == right.p256dh
        && left.auth == right.auth
}

/// Validated Web Push subscription keys. Debug intentionally hides all key material.
#[derive(Clone)]
pub struct SubscriptionKeys {
    public_key: PublicKey,
    auth: Auth,
}

impl fmt::Debug for SubscriptionKeys {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SubscriptionKeys([REDACTED])")
    }
}

impl SubscriptionKeys {
    pub fn from_base64url(p256dh: &str, auth: &str) -> Result<Self, &'static str> {
        let public_bytes = decode(p256dh, 87, 65)?;
        if public_bytes[0] != 4 {
            return Err("invalid_p256dh");
        }
        let public_key = PublicKey::from_sec1_bytes(&public_bytes).map_err(|_| "invalid_p256dh")?;
        let auth_bytes = decode(auth, 22, 16)?;
        let auth: [u8; 16] = auth_bytes.try_into().map_err(|_| "invalid_auth_length")?;
        Ok(Self {
            public_key,
            auth: Auth::from(auth),
        })
    }

    pub fn encrypt(&self, plaintext: &[u8]) -> Result<Vec<u8>, &'static str> {
        if plaintext.len() > MAX_PLAINTEXT_BYTES {
            return Err("payload_too_large");
        }
        let mut body = web_push_native::encrypt(plaintext.to_vec(), &self.public_key, &self.auth)
            .map_err(|_| "encryption_failed")?;
        // web-push-native 0.5.0 writes rs equal to the record length; RFC 8291
        // requires rs to be strictly greater. rs is not authenticated as AAD.
        if body.len() != plaintext.len() + 103 || body.len() < 86 || body[20] != 65 || body[21] != 4
        {
            return Err("encryption_failed");
        }
        body[16..20].copy_from_slice(&4096_u32.to_be_bytes());
        Ok(body)
    }
}

fn decode(value: &str, encoded_len: usize, decoded_len: usize) -> Result<Vec<u8>, &'static str> {
    if value.len() != encoded_len {
        return Err("invalid_key_length");
    }
    let bytes = URL_SAFE_NO_PAD
        .decode(value)
        .map_err(|_| "invalid_key_encoding")?;
    if bytes.len() != decoded_len || URL_SAFE_NO_PAD.encode(&bytes) != value {
        return Err("invalid_key_encoding");
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    const PUBLIC: &str =
        "BCVxsr7N_eNgVRqvHtD0zTZsEc6-VV-JvLexhqUzORcxaOzi6-AYWXvTBHm4bjyPjs7Vd8pZGH6SRpkNtoIAiw4";
    const AUTH: &str = "BTBZMqHH6r4Tts7J_aSIgg";

    #[test]
    fn rejects_noncanonical_or_invalid_pairs_and_redacts_debug() {
        assert!(SubscriptionKeys::from_base64url(PUBLIC, "").is_err());
        assert!(SubscriptionKeys::from_base64url("bad", AUTH).is_err());
        let keys = SubscriptionKeys::from_base64url(PUBLIC, AUTH).unwrap();
        assert_eq!(format!("{keys:?}"), "SubscriptionKeys([REDACTED])");
    }

    #[test]
    fn native_sender_emits_rfc8291_binary_framing() {
        let receiver = SubscriptionKeys::from_base64url(PUBLIC, AUTH).unwrap();
        let first = receiver
            .encrypt(b"When I grow up, I want to be a watermelon")
            .unwrap();
        assert_eq!(first.len(), 144);
        assert_eq!(&first[16..20], &4096_u32.to_be_bytes());
        assert_eq!(first[20], 65);
        assert_eq!(
            receiver
                .encrypt(&vec![b'x'; MAX_PLAINTEXT_BYTES])
                .unwrap()
                .len(),
            4096
        );
        assert_eq!(
            receiver.encrypt(&vec![b'x'; MAX_PLAINTEXT_BYTES + 1]),
            Err("payload_too_large")
        );
    }
}
