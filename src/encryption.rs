//! Encrypted fields: values stored encrypted, each bound to its table, column and row.
//!
//! A stored value reads `enc:v1:<key id>:<nonce and ciphertext, base64>`. It is sealed with
//! XChaCha20-Poly1305 under one of the app's encryption keys, and the table, column and
//! primary key go in as associated data: a value copied into another row or column does not
//! decrypt. Keys rotate: the first encrypts, every key decrypts, and the `reencrypt` command
//! moves what older keys sealed to the first.

use std::fmt::Display;
use std::sync::{Arc, RwLock};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chacha20poly1305::XChaCha20Poly1305;
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use hmac::{Hmac, Mac};
use sea_orm::ColumnTrait;
use sha2::{Digest, Sha256};

use crate::error::AdminError;

const PREFIX: &str = "enc:v1:";
const MIN_KEY_BYTES: usize = 32;
const NONCE_BYTES: usize = 24;

/// One key, as derived from the text given in the settings.
#[derive(Clone)]
struct Key {
    /// Short and not secret: names the key a value was sealed with.
    id: String,
    cipher: XChaCha20Poly1305,
}

/// Encrypts and decrypts the values of encrypted fields
/// ([`crate::ModelOptions::encrypted_fields`]).
///
/// The admin and the REST API use it on their own; your code needs it to read a value, or to
/// write one without them. Get it with [`crate::App::field_cipher`] (for jobs and commands)
/// or as an extractor in routes given to [`crate::App::routes`]:
///
/// ```ignore
/// async fn call_provider(cipher: FieldCipher, ...) -> ApiResult<...> {
///     let provider = provider::Entity::find_by_id(id).one(&db).await?.unwrap();
///     let secret = cipher.decrypt(provider::Column::ApiSecret, provider.id, &provider.api_secret)?;
///     ...
/// }
/// ```
#[derive(Clone)]
pub struct FieldCipher {
    keys: Arc<Vec<Key>>,
}

impl std::fmt::Debug for FieldCipher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FieldCipher")
            .field("keys", &self.keys.iter().map(|k| &k.id).collect::<Vec<_>>())
            .finish()
    }
}

impl FieldCipher {
    /// A cipher over `keys`: the first encrypts, and every one decrypts. Each is text of at
    /// least 32 bytes (`cadmus secret` prints one).
    ///
    /// # Errors
    /// Returns [`AdminError::Config`] if there are no keys, one is shorter than 32 bytes, or
    /// one is given twice.
    pub fn new<S: AsRef<[u8]>>(keys: impl IntoIterator<Item = S>) -> Result<Self, AdminError> {
        let mut derived: Vec<Key> = Vec::new();
        for text in keys {
            let text = text.as_ref();
            if text.len() < MIN_KEY_BYTES {
                return Err(AdminError::Config(format!(
                    "each encryption key must be at least {MIN_KEY_BYTES} bytes"
                )));
            }
            // Whatever the text, the cipher gets 32 uniform bytes.
            let mut mac =
                Hmac::<Sha256>::new_from_slice(text).expect("HMAC accepts keys of any length");
            mac.update(b"cadmus field encryption");
            let key = mac.finalize().into_bytes();
            let id: String = Sha256::digest([b"cadmus field key id:".as_slice(), &key].concat())
                .iter()
                .take(4)
                .map(|b| format!("{b:02x}"))
                .collect();
            if derived.iter().any(|k| k.id == id) {
                return Err(AdminError::Config(
                    "an encryption key is listed twice".into(),
                ));
            }
            let cipher = XChaCha20Poly1305::new_from_slice(&key)
                .expect("XChaCha20-Poly1305 takes a 32-byte key");
            derived.push(Key { id, cipher });
        }
        if derived.is_empty() {
            return Err(AdminError::Config("no encryption keys given".into()));
        }
        Ok(Self {
            keys: Arc::new(derived),
        })
    }

    /// The value to store for `plain` in `column` of the row whose primary key is `id`.
    #[must_use]
    pub fn encrypt<C: ColumnTrait>(&self, column: C, id: impl Display, plain: &str) -> String {
        self.seal(
            &column.entity_name().to_string(),
            column.as_str(),
            &id.to_string(),
            plain,
        )
    }

    /// The plain text of `stored`, the value of `column` in the row whose primary key is
    /// `id`.
    ///
    /// # Errors
    /// Returns [`AdminError::Config`] if it was not sealed for that row and column, or with
    /// none of the keys: a key was removed too soon, or the value was copied from elsewhere.
    pub fn decrypt<C: ColumnTrait>(
        &self,
        column: C,
        id: impl Display,
        stored: &str,
    ) -> Result<String, AdminError> {
        self.open(
            &column.entity_name().to_string(),
            column.as_str(),
            &id.to_string(),
            stored,
        )
    }

    /// Whether `stored` is sealed with a key other than the first, or not sealed at all, so
    /// `reencrypt` would rewrite it.
    #[must_use]
    pub fn is_outdated(&self, stored: &str) -> bool {
        match split(stored) {
            Some((id, _)) => id != self.keys[0].id,
            None => !stored.is_empty(),
        }
    }

    pub(crate) fn seal(&self, table: &str, column: &str, id: &str, plain: &str) -> String {
        let key = &self.keys[0];
        let nonce: [u8; NONCE_BYTES] = rand::random();
        let aad = associated(table, column, id);
        let sealed = key
            .cipher
            .encrypt(
                &nonce.into(),
                Payload {
                    msg: plain.as_bytes(),
                    aad: &aad,
                },
            )
            .expect("encrypting into memory does not fail");
        let mut bytes = nonce.to_vec();
        bytes.extend_from_slice(&sealed);
        format!("{PREFIX}{}:{}", key.id, URL_SAFE_NO_PAD.encode(bytes))
    }

    pub(crate) fn open(
        &self,
        table: &str,
        column: &str,
        id: &str,
        stored: &str,
    ) -> Result<String, AdminError> {
        let refused = |why: &str| {
            AdminError::Config(format!(
                "`{table}.{column}` of row `{id}` cannot be decrypted: {why}"
            ))
        };
        let (key_id, data) = split(stored).ok_or_else(|| refused("it is not encrypted"))?;
        let key = self
            .keys
            .iter()
            .find(|k| k.id == key_id)
            .ok_or_else(|| refused("it was encrypted with a key that is no longer listed"))?;
        let bytes = URL_SAFE_NO_PAD
            .decode(data)
            .map_err(|_| refused("it is damaged"))?;
        if bytes.len() < NONCE_BYTES {
            return Err(refused("it is damaged"));
        }
        let (nonce, sealed) = bytes.split_at(NONCE_BYTES);
        let nonce: [u8; NONCE_BYTES] = nonce.try_into().expect("split at the nonce's length");
        let aad = associated(table, column, id);
        let plain = key
            .cipher
            .decrypt(
                &nonce.into(),
                Payload {
                    msg: sealed,
                    aad: &aad,
                },
            )
            .map_err(|_| refused("it was encrypted for another row or column, or changed"))?;
        String::from_utf8(plain).map_err(|_| refused("it is not text"))
    }
}

impl<S: Send + Sync> axum::extract::FromRequestParts<S> for FieldCipher {
    type Rejection = crate::error::ApiError;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        _state: &S,
    ) -> Result<Self, Self::Rejection> {
        let state = parts
            .extensions
            .get::<crate::auth::Identify>()
            .map(|crate::auth::Identify(state)| state)
            .ok_or_else(|| {
                AdminError::Config(
                    "FieldCipher only works in routes given to App::routes (or passed through \
                     Admin::identify)"
                        .into(),
                )
            })?;
        Ok(state.cipher.get().ok_or_else(|| {
            AdminError::Config("the app has no encryption keys (`encryption_keys`)".into())
        })?)
    }
}

/// The key id and data of a stored value, if it is one.
fn split(stored: &str) -> Option<(&str, &str)> {
    stored.strip_prefix(PREFIX)?.split_once(':')
}

/// What binds a value to its place. Lengths first, so no two places give the same bytes.
fn associated(table: &str, column: &str, id: &str) -> Vec<u8> {
    let mut aad = Vec::new();
    for part in [table, column, id] {
        aad.extend_from_slice(&(part.len() as u64).to_be_bytes());
        aad.extend_from_slice(part.as_bytes());
    }
    aad
}

/// The app's cipher, shared with the models it registers, which may come before the keys.
#[derive(Clone, Default)]
pub(crate) struct Shared(Arc<RwLock<Option<FieldCipher>>>);

impl Shared {
    pub(crate) fn set(&self, cipher: FieldCipher) {
        *self
            .0
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(cipher);
    }

    pub(crate) fn get(&self) -> Option<FieldCipher> {
        self.0
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ONE: &str = "0123456789abcdef0123456789abcdef";
    const TWO: &str = "fedcba9876543210fedcba9876543210";

    #[test]
    fn a_value_opens_only_in_its_own_place() {
        let cipher = FieldCipher::new([ONE]).unwrap();
        let stored = cipher.seal("provider", "secret", "7", "hunter2");
        assert!(stored.starts_with("enc:v1:"));
        assert!(!stored.contains("hunter2"));
        assert_eq!(
            cipher.open("provider", "secret", "7", &stored).unwrap(),
            "hunter2"
        );
        // Each seal is different, so equal secrets do not show as equal.
        assert_ne!(stored, cipher.seal("provider", "secret", "7", "hunter2"));
        // Copied to another row, column or table, it does not open.
        assert!(cipher.open("provider", "secret", "8", &stored).is_err());
        assert!(cipher.open("provider", "token", "7", &stored).is_err());
        assert!(cipher.open("tenant", "secret", "7", &stored).is_err());
        // Nor does a changed or foreign value.
        let mut changed = stored.clone();
        changed.pop();
        changed.push(if stored.ends_with('A') { 'B' } else { 'A' });
        assert!(cipher.open("provider", "secret", "7", &changed).is_err());
        assert!(cipher.open("provider", "secret", "7", "hunter2").is_err());
        // Lengths keep the parts apart: ("ab", "c") is not ("a", "bc").
        let joined = cipher.seal("ab", "c", "1", "x");
        assert!(cipher.open("a", "bc", "1", &joined).is_err());
    }

    #[test]
    fn keys_rotate_the_first_encrypts_and_all_decrypt() {
        let old = FieldCipher::new([ONE]).unwrap();
        let stored = old.seal("t", "c", "1", "secret");
        let rotated = FieldCipher::new([TWO, ONE]).unwrap();
        assert_eq!(rotated.open("t", "c", "1", &stored).unwrap(), "secret");
        assert!(rotated.is_outdated(&stored));
        let fresh = rotated.seal("t", "c", "1", "secret");
        assert!(!rotated.is_outdated(&fresh));
        assert!(old.open("t", "c", "1", &fresh).is_err());
        // Without the old key, what it sealed is gone.
        let error = FieldCipher::new([TWO])
            .unwrap()
            .open("t", "c", "1", &stored)
            .unwrap_err();
        assert!(error.to_string().contains("no longer listed"), "{error}");
        assert!(rotated.is_outdated("plain text"));
        assert!(!rotated.is_outdated(""));
    }

    #[test]
    fn keys_must_be_long_distinct_and_present() {
        assert!(FieldCipher::new(["short"]).is_err());
        assert!(FieldCipher::new([ONE, ONE]).is_err());
        assert!(FieldCipher::new(Vec::<String>::new()).is_err());
        assert!(!format!("{:?}", FieldCipher::new([ONE]).unwrap()).contains(ONE));
    }
}
