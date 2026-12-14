//! Client-side field encryption, blind indexes and crypto-shredding.
//!
//! `#[rooq(encrypted(key = "pii"))]` stores the field as `bytea` holding
//! `version ‖ key id ‖ nonce ‖ AES-256-GCM ciphertext`. Values are encrypted
//! in Rust before they're bound and decrypted after they're fetched: neither
//! keys nor plaintext reach SQL. `searchable` adds `<column>_bidx`, an
//! HMAC-SHA256 of the value, so `USERS.email.eq(x)` can be answered by an
//! index; equal values have equal blind indexes, which reveals that two rows
//! share a value.
//!
//! Keys come from a [`KeyProvider`] installed with [`set_key_provider`].
//! [`EnvKeys`] reads them from the environment; [`StaticKeys`] holds them in
//! memory (tests, and as a template for KMS or Vault providers);
//! [`TableKeys`] keeps per-subject keys in the database, wrapped by a master
//! key of another provider.
//!
//! `encrypted(key = per_subject(User::id))` encrypts with a key of its own per
//! subject: `DslContext::erase_subject` asks the provider to forget it, which
//! makes every copy unreadable (live rows, history, replicas and backups).
//!
//! # Examples
//!
//! ```
//! use rooq::crypto::{self, StaticKeys};
//!
//! crypto::set_key_provider(StaticKeys::new().with_key("pii", 1, [1; 32]).with_key("pii", 2, [2; 32]));
//!
//! let sealed = crypto::encrypt_bytes("pii", None, b"ann@example.com")?;
//! assert_eq!(crypto::key_id_of(&sealed), Some(2)); // the highest id encrypts
//! assert_eq!(crypto::decrypt_bytes("pii", &sealed)?, b"ann@example.com");
//! # Ok::<(), rooq::BoxError>(())
//! ```

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock, RwLock};

use aes_gcm::Aes256Gcm;
use aes_gcm::aead::{Aead, KeyInit, Payload};
use hmac::{Hmac, Mac};
use sha2_hmac::Sha256;

use crate::convert::BoxError;
use crate::dsl::{Column, Condition, ExprOps, TableSource};
use crate::error::{Error, Result};
use crate::types::PgType;

const V_KEY: u8 = 1;
const V_SUBJECT: u8 = 2;
const NONCE: usize = 12;

/// Supplies encryption keys. Implement it over a KMS or Vault; the crate
/// ships [`EnvKeys`], [`StaticKeys`] and [`TableKeys`].
///
/// Keys are 256-bit (`[u8; 32]`) and grouped by name: the `key = "…"` of an
/// `encrypted(…)` field. Each name has numbered versions, so keys can be
/// rotated: new values are encrypted with [`current`](KeyProvider::current),
/// and older values name the key id they were written with.
///
/// # Examples
///
/// A provider that reads keys from a map, as a template for a KMS client:
///
/// ```
/// use std::collections::HashMap;
/// use rooq::BoxError;
/// use rooq::crypto::{self, KeyProvider};
///
/// struct MapKeys(HashMap<(String, u32), [u8; 32]>);
///
/// impl KeyProvider for MapKeys {
///     fn current(&self, name: &str) -> Result<(u32, [u8; 32]), BoxError> {
///         Ok((1, self.key(name, 1)?))
///     }
///     fn key(&self, name: &str, id: u32) -> Result<[u8; 32], BoxError> {
///         self.0.get(&(name.to_string(), id)).copied().ok_or_else(|| format!("no key {name}#{id}").into())
///     }
/// }
///
/// let keys = MapKeys(HashMap::from([(("pii".to_string(), 1), [1; 32])]));
/// assert_eq!(keys.current("pii")?.0, 1);
/// assert!(keys.subject_key("pii", "42", true).is_err()); // no per-subject keys
/// # Ok::<(), BoxError>(())
/// ```
pub trait KeyProvider: Send + Sync + 'static {
    /// The key that encrypts new values under `name`, with its id.
    ///
    /// # Errors
    ///
    /// Returns an error when the provider has no key named `name`.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::crypto::{KeyProvider, StaticKeys};
    ///
    /// let keys = StaticKeys::new().with_key("pii", 1, [1; 32]).with_key("pii", 2, [2; 32]);
    /// assert_eq!(keys.current("pii")?, (2, [2; 32]));
    /// # Ok::<(), rooq::BoxError>(())
    /// ```
    fn current(&self, name: &str) -> std::result::Result<(u32, [u8; 32]), BoxError>;
    /// Key `id` of `name`, to decrypt values written before a rotation.
    ///
    /// # Errors
    ///
    /// Returns an error when the provider has no such key.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::crypto::{KeyProvider, StaticKeys};
    ///
    /// let keys = StaticKeys::new().with_key("pii", 1, [1; 32]).with_key("pii", 2, [2; 32]);
    /// assert_eq!(keys.key("pii", 1)?, [1; 32]);
    /// assert!(keys.key("pii", 3).is_err());
    /// # Ok::<(), rooq::BoxError>(())
    /// ```
    fn key(&self, name: &str, id: u32) -> std::result::Result<[u8; 32], BoxError>;
    /// The HMAC key of blind indexes under `name`. It must not change when
    /// the encryption key rotates, or existing blind indexes stop matching.
    /// The default derives it from key 1.
    ///
    /// # Errors
    ///
    /// Returns an error when the key it derives from is missing.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::crypto::{KeyProvider, StaticKeys};
    ///
    /// let before = StaticKeys::new().with_key("pii", 1, [1; 32]);
    /// let after = StaticKeys::new().with_key("pii", 1, [1; 32]).with_key("pii", 2, [2; 32]);
    /// assert_eq!(before.index_key("pii")?, after.index_key("pii")?); // stable across rotation
    /// # Ok::<(), rooq::BoxError>(())
    /// ```
    fn index_key(&self, name: &str) -> std::result::Result<[u8; 32], BoxError> {
        let base = self.key(name, 1)?;
        Ok(hmac(&base, b"rooq blind index key"))
    }
    /// The data key of one subject (`per_subject`), created when `create` is
    /// set and none exists. `None` once the subject was forgotten, or when
    /// none exists and `create` is not set.
    ///
    /// # Errors
    ///
    /// The default implementation always fails: the provider has no
    /// per-subject keys. Implementations fail when their key store does.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::crypto::{KeyProvider, StaticKeys};
    ///
    /// let keys = StaticKeys::new();
    /// assert_eq!(keys.subject_key("pii", "user-42", false)?, None);
    /// let created = keys.subject_key("pii", "user-42", true)?;
    /// assert_eq!(keys.subject_key("pii", "user-42", false)?, created);
    /// # Ok::<(), rooq::BoxError>(())
    /// ```
    fn subject_key(
        &self,
        name: &str,
        subject: &str,
        create: bool,
    ) -> std::result::Result<Option<[u8; 32]>, BoxError> {
        let _ = (name, subject, create);
        Err("this KeyProvider has no per-subject keys".into())
    }
    /// Deletes a subject's data key (crypto-shredding): every value
    /// encrypted under it becomes unreadable, and the subject never gets a
    /// new key.
    ///
    /// # Errors
    ///
    /// The default implementation always fails: the provider has no
    /// per-subject keys. Implementations fail when their key store does.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::crypto::{KeyProvider, StaticKeys};
    ///
    /// let keys = StaticKeys::new();
    /// keys.subject_key("pii", "user-42", true)?;
    /// keys.forget_subject("pii", "user-42")?;
    /// assert_eq!(keys.subject_key("pii", "user-42", true)?, None);
    /// # Ok::<(), rooq::BoxError>(())
    /// ```
    fn forget_subject(&self, name: &str, subject: &str) -> std::result::Result<(), BoxError> {
        let _ = (name, subject);
        Err("this KeyProvider has no per-subject keys".into())
    }
}

fn provider_slot() -> &'static RwLock<Option<Arc<dyn KeyProvider>>> {
    static SLOT: OnceLock<RwLock<Option<Arc<dyn KeyProvider>>>> = OnceLock::new();
    SLOT.get_or_init(|| RwLock::new(None))
}

/// Installs the process-wide key provider used by `encrypted` fields.
///
/// Call it once at startup, before the first query that reads or writes an
/// encrypted field; a later call replaces the provider.
///
/// # Examples
///
/// ```
/// use rooq::crypto::{self, StaticKeys};
///
/// crypto::set_key_provider(StaticKeys::new().with_key("pii", 1, [1; 32]).with_key("pii", 2, [2; 32]));
/// assert!(crypto::key_provider().is_ok());
/// ```
pub fn set_key_provider(p: impl KeyProvider) {
    *provider_slot().write().expect("key provider lock") = Some(Arc::new(p));
}

/// The installed key provider.
///
/// # Errors
///
/// Returns an error when [`set_key_provider`] hasn't been called.
///
/// # Examples
///
/// ```
/// use rooq::crypto::{self, StaticKeys};
///
/// crypto::set_key_provider(StaticKeys::new().with_key("pii", 1, [1; 32]).with_key("pii", 2, [2; 32]));
/// let provider = crypto::key_provider()?;
/// assert_eq!(provider.current("pii")?.0, 2);
/// # Ok::<(), rooq::BoxError>(())
/// ```
pub fn key_provider() -> std::result::Result<Arc<dyn KeyProvider>, BoxError> {
    provider_slot()
        .read()
        .expect("key provider lock")
        .clone()
        .ok_or_else(|| "no KeyProvider installed: call rooq::crypto::set_key_provider".into())
}

fn hmac(key: &[u8; 32], data: &[u8]) -> [u8; 32] {
    let mut m = <Hmac<Sha256> as hmac::KeyInit>::new_from_slice(key).expect("any key length");
    m.update(data);
    m.finalize().into_bytes().into()
}

fn random<const N: usize>() -> [u8; N] {
    let mut b = [0u8; N];
    getrandom::fill(&mut b).expect("OS random numbers");
    b
}

fn seal(key: &[u8; 32], aad: &[u8], plain: &[u8]) -> std::result::Result<([u8; NONCE], Vec<u8>), BoxError> {
    let cipher = Aes256Gcm::new_from_slice(key).map_err(|e| e.to_string())?;
    let nonce = random::<NONCE>();
    let ct = cipher
        .encrypt(&nonce.into(), Payload { msg: plain, aad })
        .map_err(|_| "encryption failed")?;
    Ok((nonce, ct))
}

fn open(key: &[u8; 32], aad: &[u8], nonce: &[u8], ct: &[u8]) -> std::result::Result<Vec<u8>, BoxError> {
    let cipher = Aes256Gcm::new_from_slice(key).map_err(|e| e.to_string())?;
    let nonce: [u8; NONCE] = nonce.try_into().map_err(|_| "bad nonce")?;
    cipher
        .decrypt(&nonce.into(), Payload { msg: ct, aad })
        .map_err(|_| "decryption failed: wrong key or tampered value".into())
}

/// Encrypts `plain` under key `name`, or under the subject's own key when
/// `subject` is set (creating it on first use).
///
/// Each call uses a fresh random nonce, so equal values encrypt to
/// different bytes.
///
/// # Errors
///
/// Returns an error when no provider is installed, the key is missing, or
/// the subject's key was erased.
///
/// # Examples
///
/// ```
/// use rooq::crypto::{self, StaticKeys};
///
/// crypto::set_key_provider(StaticKeys::new().with_key("pii", 1, [1; 32]).with_key("pii", 2, [2; 32]));
/// let a = crypto::encrypt_bytes("pii", None, b"secret")?;
/// let b = crypto::encrypt_bytes("pii", None, b"secret")?;
/// assert_ne!(a, b);
/// # Ok::<(), rooq::BoxError>(())
/// ```
pub fn encrypt_bytes(name: &str, subject: Option<&str>, plain: &[u8]) -> std::result::Result<Vec<u8>, BoxError> {
    let p = key_provider()?;
    let mut out = Vec::with_capacity(plain.len() + 40);
    match subject {
        None => {
            let (id, key) = p.current(name)?;
            let (nonce, ct) = seal(&key, name.as_bytes(), plain)?;
            out.push(V_KEY);
            out.extend_from_slice(&id.to_be_bytes());
            out.extend_from_slice(&nonce);
            out.extend_from_slice(&ct);
        }
        Some(s) => {
            let key = p
                .subject_key(name, s, true)?
                .ok_or_else(|| format!("the key of subject {s} was erased"))?;
            let (nonce, ct) = seal(&key, name.as_bytes(), plain)?;
            let sb = s.as_bytes();
            out.push(V_SUBJECT);
            out.extend_from_slice(&(sb.len() as u16).to_be_bytes());
            out.extend_from_slice(sb);
            out.extend_from_slice(&nonce);
            out.extend_from_slice(&ct);
        }
    }
    Ok(out)
}

/// Decrypts a value written by [`encrypt_bytes`].
///
/// # Errors
///
/// Returns an error when no provider is installed, the key is missing,
/// the value isn't a Rooq-encrypted value, or authentication fails (wrong
/// key or tampered value). A value whose subject key was erased gives a
/// [`Shredded`] error.
///
/// # Examples
///
/// ```
/// use rooq::crypto::{self, Shredded, StaticKeys};
///
/// crypto::set_key_provider(StaticKeys::new().with_key("pii", 1, [1; 32]).with_key("pii", 2, [2; 32]));
/// let sealed = crypto::encrypt_bytes("pii", Some("user-42"), b"ann@example.com")?;
///
/// crypto::key_provider()?.forget_subject("pii", "user-42")?;
/// let err = crypto::decrypt_bytes("pii", &sealed).unwrap_err();
/// assert!(err.is::<Shredded>());
/// # Ok::<(), rooq::BoxError>(())
/// ```
pub fn decrypt_bytes(name: &str, data: &[u8]) -> std::result::Result<Vec<u8>, BoxError> {
    let p = key_provider()?;
    match data.first() {
        Some(&V_KEY) if data.len() > 5 + NONCE => {
            let id = u32::from_be_bytes(data[1..5].try_into().expect("4 bytes"));
            let key = p.key(name, id)?;
            open(&key, name.as_bytes(), &data[5..5 + NONCE], &data[5 + NONCE..])
        }
        Some(&V_SUBJECT) if data.len() > 3 => {
            let n = u16::from_be_bytes([data[1], data[2]]) as usize;
            let rest = data.get(3..).ok_or("truncated value")?;
            if rest.len() < n + NONCE {
                return Err("truncated value".into());
            }
            let subject = std::str::from_utf8(&rest[..n])?;
            let Some(key) = p.subject_key(name, subject, false)? else {
                return Err(Box::new(Shredded));
            };
            open(&key, name.as_bytes(), &rest[n..n + NONCE], &rest[n + NONCE..])
        }
        _ => Err("not a rooq-encrypted value".into()),
    }
}

/// The key id a value was encrypted with (`None` for per-subject values).
///
/// Use it to find values still encrypted with an old key after a rotation.
///
/// # Examples
///
/// ```
/// use rooq::crypto::{self, StaticKeys};
///
/// crypto::set_key_provider(StaticKeys::new().with_key("pii", 1, [1; 32]).with_key("pii", 2, [2; 32]));
/// let sealed = crypto::encrypt_bytes("pii", None, b"x")?;
/// assert_eq!(crypto::key_id_of(&sealed), Some(2));
/// assert_eq!(crypto::key_id_of(b""), None);
/// # Ok::<(), rooq::BoxError>(())
/// ```
pub fn key_id_of(data: &[u8]) -> Option<u32> {
    (data.first() == Some(&V_KEY) && data.len() >= 5)
        .then(|| u32::from_be_bytes(data[1..5].try_into().expect("4 bytes")))
}

/// The error of decrypting a value whose subject key was erased.
///
/// Returned (boxed) by [`decrypt_bytes`]; when a row is fetched it surfaces
/// as a conversion error of the column.
///
/// # Examples
///
/// ```
/// use rooq::crypto::Shredded;
///
/// assert_eq!(Shredded.to_string(), "the subject's key was erased (crypto-shredded)");
/// ```
#[derive(Debug)]
pub struct Shredded;
impl std::fmt::Display for Shredded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the subject's key was erased (crypto-shredded)")
    }
}
impl std::error::Error for Shredded {}

/// The blind index of `plain` under key `name`. `name` may carry a
/// normalization after `|` (`pii|lowercase,trim`), from
/// `searchable(normalize = …)`; the HMAC key is that of the part before it.
///
/// # Errors
///
/// Returns an error when no provider is installed or the index key is
/// missing.
///
/// # Examples
///
/// ```
/// use rooq::crypto::{self, StaticKeys};
///
/// crypto::set_key_provider(StaticKeys::new().with_key("pii", 1, [1; 32]).with_key("pii", 2, [2; 32]));
/// let a = crypto::blind_index_bytes("pii|lowercase,trim", b" Ann@Example.com")?;
/// let b = crypto::blind_index_bytes("pii|lowercase,trim", b"ann@example.com")?;
/// assert_eq!(a, b);
/// assert_eq!(a.len(), 32);
/// # Ok::<(), rooq::BoxError>(())
/// ```
pub fn blind_index_bytes(name: &str, plain: &[u8]) -> std::result::Result<Vec<u8>, BoxError> {
    let (name, norm) = name.split_once('|').unwrap_or((name, ""));
    let key = key_provider()?.index_key(name)?;
    Ok(hmac(&key, &normalize(norm, plain)).to_vec())
}

/// Blind-index normalization of UTF-8 text: comma-separated steps of
/// `lowercase`, `uppercase`, `trim`, `digits` (keep only digits),
/// `alphanumeric` (keep letters and digits) and `collapse_spaces`, applied
/// in order. Unknown steps are ignored. Bytes that aren't UTF-8 are left as
/// they are.
///
/// # Examples
///
/// ```
/// use rooq::crypto::normalize;
///
/// assert_eq!(normalize("lowercase,trim", b"  Ann@Example.COM "), b"ann@example.com");
/// assert_eq!(normalize("digits", b"+1 (555) 010-9999"), b"15550109999");
/// assert_eq!(normalize("collapse_spaces", b"a   b"), b"a b");
/// ```
pub fn normalize(steps: &str, plain: &[u8]) -> Vec<u8> {
    if steps.is_empty() {
        return plain.to_vec();
    }
    let Ok(text) = std::str::from_utf8(plain) else {
        return plain.to_vec();
    };
    let mut s = text.to_string();
    for step in steps.split(',').map(str::trim) {
        s = match step {
            "lowercase" => s.to_lowercase(),
            "uppercase" => s.to_uppercase(),
            "trim" => s.trim().to_string(),
            "digits" => s.chars().filter(char::is_ascii_digit).collect(),
            "alphanumeric" => s.chars().filter(|c| c.is_alphanumeric()).collect(),
            "collapse_spaces" => s.split_whitespace().collect::<Vec<_>>().join(" "),
            _ => s,
        };
    }
    s.into_bytes()
}

/// A value an `encrypted` field may hold.
///
/// Implemented for `String`, `Vec<u8>`, `i16`, `i32`, `i64`, `Uuid`,
/// `NaiveDate`, `Decimal` and `serde_json::Value`, and for `Option` of each
/// (a `NULL` stays `NULL`, unencrypted).
///
/// # Examples
///
/// ```
/// use rooq::crypto::{self, Plaintext, StaticKeys};
///
/// crypto::set_key_provider(StaticKeys::new().with_key("pii", 1, [1; 32]).with_key("pii", 2, [2; 32]));
/// let sealed: Vec<u8> = 1985_i32.encrypt("pii", None)?;
/// assert_eq!(i32::decrypt(sealed, "pii")?, 1985);
///
/// let none: Option<Vec<u8>> = None::<String>.encrypt("pii", None)?;
/// assert!(none.is_none());
/// # Ok::<(), rooq::BoxError>(())
/// ```
pub trait Plaintext: Sized + Send + Sync + 'static {
    /// `bytea`: `Vec<u8>`, or `Option<Vec<u8>>` for `Option<…>` fields.
    type Cipher: PgType;
    /// Encrypts the value under key `name` (or the subject's key).
    ///
    /// # Errors
    ///
    /// Fails like [`encrypt_bytes`].
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::crypto::{self, Plaintext, StaticKeys};
    ///
    /// crypto::set_key_provider(StaticKeys::new().with_key("pii", 1, [1; 32]).with_key("pii", 2, [2; 32]));
    /// let sealed = "ann@example.com".to_string().encrypt("pii", None)?;
    /// assert!(sealed.len() > "ann@example.com".len());
    /// # Ok::<(), rooq::BoxError>(())
    /// ```
    fn encrypt(&self, name: &str, subject: Option<&str>) -> std::result::Result<Self::Cipher, BoxError>;
    /// Decrypts a value written by [`encrypt`](Plaintext::encrypt).
    ///
    /// # Errors
    ///
    /// Fails like [`decrypt_bytes`], or when the plaintext doesn't parse as
    /// `Self`.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::crypto::{self, Plaintext, StaticKeys};
    ///
    /// crypto::set_key_provider(StaticKeys::new().with_key("pii", 1, [1; 32]).with_key("pii", 2, [2; 32]));
    /// let sealed = "ann@example.com".to_string().encrypt("pii", None)?;
    /// assert_eq!(String::decrypt(sealed, "pii")?, "ann@example.com");
    /// # Ok::<(), rooq::BoxError>(())
    /// ```
    fn decrypt(c: Self::Cipher, name: &str) -> std::result::Result<Self, BoxError>;
    /// The blind index of the value under key `name`.
    ///
    /// # Errors
    ///
    /// Fails like [`blind_index_bytes`].
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::crypto::{self, Plaintext, StaticKeys};
    ///
    /// crypto::set_key_provider(StaticKeys::new().with_key("pii", 1, [1; 32]).with_key("pii", 2, [2; 32]));
    /// let a = "ann@example.com".to_string().blind_index("pii")?;
    /// let b = "ann@example.com".to_string().blind_index("pii")?;
    /// assert_eq!(a, b); // deterministic, unlike encrypt
    /// # Ok::<(), rooq::BoxError>(())
    /// ```
    fn blind_index(&self, name: &str) -> std::result::Result<Self::Cipher, BoxError>;
}

/// Byte encoding of plaintext values, before encryption and blind indexing.
///
/// Text is UTF-8; numbers, UUIDs, dates and decimals use their text form;
/// JSON values are serialized.
///
/// # Examples
///
/// ```
/// use rooq::crypto::PlainBytes;
///
/// assert_eq!(42_i64.to_plain(), b"42");
/// assert_eq!(i64::from_plain(b"42".to_vec()).unwrap(), 42);
/// ```
pub trait PlainBytes: Sized + Send + Sync + 'static {
    /// The value's bytes.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::crypto::PlainBytes;
    ///
    /// assert_eq!("Ann".to_string().to_plain(), b"Ann");
    /// ```
    fn to_plain(&self) -> Vec<u8>;
    /// Parses the bytes written by [`to_plain`](PlainBytes::to_plain).
    ///
    /// # Errors
    ///
    /// Returns an error when the bytes aren't valid for `Self` (not UTF-8,
    /// not a number, …).
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::crypto::PlainBytes;
    ///
    /// assert!(i32::from_plain(b"not a number".to_vec()).is_err());
    /// ```
    fn from_plain(b: Vec<u8>) -> std::result::Result<Self, BoxError>;
}

impl PlainBytes for String {
    fn to_plain(&self) -> Vec<u8> {
        self.as_bytes().to_vec()
    }
    fn from_plain(b: Vec<u8>) -> std::result::Result<Self, BoxError> {
        Ok(String::from_utf8(b)?)
    }
}
impl PlainBytes for Vec<u8> {
    fn to_plain(&self) -> Vec<u8> {
        self.clone()
    }
    fn from_plain(b: Vec<u8>) -> std::result::Result<Self, BoxError> {
        Ok(b)
    }
}
macro_rules! plain_via_string {
    ($($t:ty),*) => {$(
        impl PlainBytes for $t {
            fn to_plain(&self) -> Vec<u8> { self.to_string().into_bytes() }
            fn from_plain(b: Vec<u8>) -> std::result::Result<Self, BoxError> {
                Ok(String::from_utf8(b)?.parse::<$t>()?)
            }
        }
    )*};
}
plain_via_string!(i16, i32, i64, uuid::Uuid, chrono::NaiveDate, rust_decimal::Decimal);
impl PlainBytes for serde_json::Value {
    fn to_plain(&self) -> Vec<u8> {
        serde_json::to_vec(self).expect("JSON value")
    }
    fn from_plain(b: Vec<u8>) -> std::result::Result<Self, BoxError> {
        Ok(serde_json::from_slice(&b)?)
    }
}

macro_rules! plaintext {
    ($($t:ty),*) => {$(
        impl Plaintext for $t {
            type Cipher = Vec<u8>;
            fn encrypt(&self, name: &str, subject: Option<&str>) -> std::result::Result<Vec<u8>, BoxError> {
                encrypt_bytes(name, subject, &self.to_plain())
            }
            fn decrypt(c: Vec<u8>, name: &str) -> std::result::Result<Self, BoxError> {
                <$t as PlainBytes>::from_plain(decrypt_bytes(name, &c)?)
            }
            fn blind_index(&self, name: &str) -> std::result::Result<Vec<u8>, BoxError> {
                blind_index_bytes(name, &self.to_plain())
            }
        }
        impl Plaintext for Option<$t> {
            type Cipher = Option<Vec<u8>>;
            fn encrypt(&self, name: &str, subject: Option<&str>) -> std::result::Result<Option<Vec<u8>>, BoxError> {
                self.as_ref().map(|v| v.encrypt(name, subject)).transpose()
            }
            fn decrypt(c: Option<Vec<u8>>, name: &str) -> std::result::Result<Self, BoxError> {
                c.map(|c| <$t as Plaintext>::decrypt(c, name)).transpose()
            }
            fn blind_index(&self, name: &str) -> std::result::Result<Option<Vec<u8>>, BoxError> {
                self.as_ref().map(|v| v.blind_index(name)).transpose()
            }
        }
    )*};
}
plaintext!(String, Vec<u8>, i16, i32, i64, uuid::Uuid, chrono::NaiveDate, rust_decimal::Decimal, serde_json::Value);

/// Decodes and decrypts column `idx` of `row` with key `name`. Generated
/// `from_row` code calls it for `encrypted` fields.
///
/// # Errors
///
/// Returns a decode error when the column isn't `bytea`, and
/// `Error::Convert` naming the column when decryption fails.
///
/// # Examples
///
/// ```
/// fn email_of(row: &tokio_postgres::Row) -> rooq::Result<String> {
///     rooq::crypto::get_decrypted::<String>(row, 1, "pii")
/// }
/// ```
pub fn get_decrypted<T: Plaintext>(row: &tokio_postgres::Row, idx: usize, name: &str) -> Result<T> {
    let c: T::Cipher = crate::convert::decode_owned(row, idx)?;
    T::decrypt(c, name).map_err(|e| Error::Convert {
        column: row.columns()[idx].name().to_string(),
        message: e.to_string(),
    })
}

/// A value that identifies the subject of a `per_subject` key: the field
/// named in `per_subject(User::id)`.
///
/// Implemented for `i16`, `i32`, `i64`, `String` and `Uuid` (their text
/// form), and for `Option` of each (`None` has no subject).
///
/// # Examples
///
/// ```
/// use rooq::crypto::SubjectKey;
///
/// assert_eq!(42_i64.subject(), Some("42".to_string()));
/// assert_eq!(None::<i64>.subject(), None);
/// ```
pub trait SubjectKey {
    /// The subject id, as text; `None` when there is no subject.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::crypto::SubjectKey;
    ///
    /// assert_eq!(Some("u-1".to_string()).subject(), Some("u-1".to_string()));
    /// ```
    fn subject(&self) -> Option<String>;
}
macro_rules! subject_display {
    ($($t:ty),*) => {$(
        impl SubjectKey for $t {
            fn subject(&self) -> Option<String> { Some(self.to_string()) }
        }
    )*};
}
subject_display!(i16, i32, i64, String, uuid::Uuid);
impl<T: SubjectKey> SubjectKey for Option<T> {
    fn subject(&self) -> Option<String> {
        self.as_ref().and_then(T::subject)
    }
}

/// The subject id of a `per_subject` key, as text. Used by generated code.
///
/// # Errors
///
/// Returns an error when the subject value is `NULL`.
///
/// # Examples
///
/// ```
/// use rooq::crypto::subject_key;
///
/// assert_eq!(subject_key(&7_i64).unwrap(), "7");
/// assert!(subject_key(&None::<i64>).is_err());
/// ```
pub fn subject_key<T: SubjectKey>(v: &T) -> std::result::Result<String, BoxError> {
    v.subject()
        .ok_or_else(|| "the subject of a per_subject key is NULL".into())
}

/// `USERS.email` for an `encrypted(…, searchable)` field: equality through the
/// blind index. Ordering, ranges and `LIKE` aren't available.
///
/// The comparisons hash the value with the installed [`KeyProvider`] (and
/// the field's `normalize` steps) and compare the `<column>_bidx` column.
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
///
/// #[derive(Entity, Debug, Clone)]
/// #[rooq(table = "users")]
/// pub struct User {
///     #[rooq(primary_key, identity = "always")]
///     pub id: i64,
///     #[rooq(encrypted(key = "pii", searchable(normalize = "lowercase,trim")))]
///     pub email: String,
/// }
/// # rooq::schema! { pub struct Users; pg_version = 18; entities = [User]; }
///
/// # fn main() {
/// # rooq::crypto::set_key_provider(rooq::crypto::StaticKeys::new().with_key("pii", 1, [1; 32]).with_key("pii", 2, [2; 32]));
/// let (sql, binds) = rooq::dsl::select(USER.id)
///     .from(USER)
///     .where_(USER.email.eq("Ann@Example.com".to_string()))
///     .render();
/// assert_eq!(sql, "SELECT users.id FROM public.users WHERE users.email_bidx = $1");
/// assert_eq!(binds.len(), 1);
/// # }
/// ```
pub struct SearchableColumn {
    bidx: Column<Vec<u8>>,
    key: &'static str,
}

impl Clone for SearchableColumn {
    fn clone(&self) -> Self {
        *self
    }
}
impl Copy for SearchableColumn {}

impl SearchableColumn {
    #[doc(hidden)]
    pub const fn new(source: TableSource, bidx_column: &'static str, key: &'static str) -> Self {
        SearchableColumn {
            bidx: Column::new(source, bidx_column),
            key,
        }
    }
    fn digest<V: PlainBytes>(&self, v: &V) -> Vec<u8> {
        blind_index_bytes(self.key, &v.to_plain()).unwrap_or_else(|e| panic!("blind index: {e}"))
    }
    /// `<column>_bidx = hmac(value)`.
    ///
    /// # Panics
    ///
    /// Panics if no key provider is installed or the index key is missing.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// # #[derive(Entity, Debug, Clone)]
    /// # #[rooq(table = "users")]
    /// # pub struct User {
    /// #     #[rooq(primary_key, identity = "always")]
    /// #     pub id: i64,
    /// #     #[rooq(encrypted(key = "pii", searchable))]
    /// #     pub email: String,
    /// # }
    /// # rooq::schema! { pub struct Users; pg_version = 18; entities = [User]; }
    ///
    /// # fn main() {
    /// # rooq::crypto::set_key_provider(rooq::crypto::StaticKeys::new().with_key("pii", 1, [1; 32]).with_key("pii", 2, [2; 32]));
    /// let (sql, _) = rooq::dsl::select(USER.id).from(USER).where_(USER.email.eq("ann@example.com".to_string())).render();
    /// assert_eq!(sql, "SELECT users.id FROM public.users WHERE users.email_bidx = $1");
    /// # }
    /// ```
    pub fn eq<V: PlainBytes>(&self, v: V) -> Condition {
        self.bidx.eq(self.digest(&v))
    }
    /// `<column>_bidx <> hmac(value)`.
    ///
    /// # Panics
    ///
    /// Panics if no key provider is installed or the index key is missing.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// # #[derive(Entity, Debug, Clone)]
    /// # #[rooq(table = "users")]
    /// # pub struct User {
    /// #     #[rooq(primary_key, identity = "always")]
    /// #     pub id: i64,
    /// #     #[rooq(encrypted(key = "pii", searchable))]
    /// #     pub email: String,
    /// # }
    /// # rooq::schema! { pub struct Users; pg_version = 18; entities = [User]; }
    ///
    /// # fn main() {
    /// # rooq::crypto::set_key_provider(rooq::crypto::StaticKeys::new().with_key("pii", 1, [1; 32]).with_key("pii", 2, [2; 32]));
    /// let (sql, _) = rooq::dsl::select(USER.id).from(USER).where_(USER.email.ne("ann@example.com".to_string())).render();
    /// assert_eq!(sql, "SELECT users.id FROM public.users WHERE users.email_bidx <> $1");
    /// # }
    /// ```
    pub fn ne<V: PlainBytes>(&self, v: V) -> Condition {
        self.bidx.ne(self.digest(&v))
    }
    /// `<column>_bidx IN (hmac(v1), hmac(v2), …)`.
    ///
    /// # Panics
    ///
    /// Panics if no key provider is installed or the index key is missing.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// # #[derive(Entity, Debug, Clone)]
    /// # #[rooq(table = "users")]
    /// # pub struct User {
    /// #     #[rooq(primary_key, identity = "always")]
    /// #     pub id: i64,
    /// #     #[rooq(encrypted(key = "pii", searchable))]
    /// #     pub email: String,
    /// # }
    /// # rooq::schema! { pub struct Users; pg_version = 18; entities = [User]; }
    ///
    /// # fn main() {
    /// # rooq::crypto::set_key_provider(rooq::crypto::StaticKeys::new().with_key("pii", 1, [1; 32]).with_key("pii", 2, [2; 32]));
    /// let emails = ["ann@example.com".to_string(), "bob@example.com".to_string()];
    /// let (sql, _) = rooq::dsl::select(USER.id).from(USER).where_(USER.email.in_(emails)).render();
    /// assert_eq!(sql, "SELECT users.id FROM public.users WHERE users.email_bidx = ANY($1)");
    /// # }
    /// ```
    pub fn in_<V: PlainBytes>(&self, vs: impl IntoIterator<Item = V>) -> Condition {
        let ds: Vec<Vec<u8>> = vs.into_iter().map(|v| self.digest(&v)).collect();
        self.bidx.in_(ds)
    }
    /// `<column>_bidx IS NULL`: the encrypted value is `NULL`.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::prelude::*;
    /// # #[derive(Entity, Debug, Clone)]
    /// # #[rooq(table = "users")]
    /// # pub struct User {
    /// #     #[rooq(primary_key, identity = "always")]
    /// #     pub id: i64,
    /// #     #[rooq(encrypted(key = "pii", searchable))]
    /// #     pub email: Option<String>,
    /// # }
    /// # rooq::schema! { pub struct Users; pg_version = 18; entities = [User]; }
    ///
    /// # fn main() {
    /// let (sql, _) = rooq::dsl::select(USER.id).from(USER).where_(USER.email.is_null()).render();
    /// assert_eq!(sql, "SELECT users.id FROM public.users WHERE users.email_bidx IS NULL");
    /// # }
    /// ```
    pub fn is_null(&self) -> Condition {
        self.bidx.is_null()
    }
}

/// `USERS.national_id` for an `encrypted` field that isn't searchable: no
/// comparisons compile.
///
/// The field can still be selected as part of the whole entity (and is
/// decrypted when fetched), but it can't be filtered on.
///
/// # Examples
///
/// ```
/// use rooq::prelude::*;
///
/// #[derive(Entity, Debug, Clone)]
/// #[rooq(table = "patients")]
/// pub struct Patient {
///     #[rooq(primary_key, identity = "always")]
///     pub id: i64,
///     #[rooq(encrypted(key = "pii"))]
///     pub national_id: String,
/// }
/// # rooq::schema! { pub struct Clinic; pg_version = 18; entities = [Patient]; }
///
/// # fn main() {
/// let _column: rooq::crypto::EncryptedColumn = PATIENT.national_id;
/// # }
/// ```
#[derive(Clone, Copy)]
pub struct EncryptedColumn {
    _private: (),
}

impl EncryptedColumn {
    #[doc(hidden)]
    pub const fn new() -> Self {
        EncryptedColumn { _private: () }
    }
}

/// Keys from the environment:
/// - `ROOQ_KEY_<NAME>_<ID>`: 64 hex characters (a 256-bit key), one per id;
/// - `ROOQ_KEY_<NAME>_CURRENT`: the id that encrypts new values (default: the highest);
/// - `ROOQ_INDEX_KEY_<NAME>`: the blind-index key (default: derived from key 1).
///
/// `<NAME>` is the key name in upper case, with `-`, `.` and `:` replaced by
/// `_`. Variables are read on every call, so a rotation takes effect without
/// a restart. `EnvKeys` has no per-subject keys.
///
/// # Examples
///
/// ```no_run
/// // With ROOQ_KEY_PII_1=<64 hex characters> in the environment:
/// rooq::crypto::set_key_provider(rooq::crypto::EnvKeys);
/// ```
#[derive(Default)]
pub struct EnvKeys;

fn env_name(name: &str) -> String {
    name.to_ascii_uppercase().replace(['-', '.', ':'], "_")
}

fn parse_hex_key(s: &str) -> std::result::Result<[u8; 32], BoxError> {
    let s = s.trim();
    if s.len() != 64 {
        return Err("a key is 64 hex characters".into());
    }
    let mut k = [0u8; 32];
    for (i, b) in k.iter_mut().enumerate() {
        *b = u8::from_str_radix(&s[2 * i..2 * i + 2], 16)?;
    }
    Ok(k)
}

impl KeyProvider for EnvKeys {
    fn current(&self, name: &str) -> std::result::Result<(u32, [u8; 32]), BoxError> {
        let n = env_name(name);
        let id = match std::env::var(format!("ROOQ_KEY_{n}_CURRENT")) {
            Ok(v) => v.trim().parse::<u32>()?,
            Err(_) => std::env::vars()
                .filter_map(|(k, _)| k.strip_prefix(&format!("ROOQ_KEY_{n}_"))?.parse::<u32>().ok())
                .max()
                .ok_or_else(|| format!("no ROOQ_KEY_{n}_<id> variable"))?,
        };
        Ok((id, self.key(name, id)?))
    }
    fn key(&self, name: &str, id: u32) -> std::result::Result<[u8; 32], BoxError> {
        let var = format!("ROOQ_KEY_{}_{id}", env_name(name));
        parse_hex_key(&std::env::var(&var).map_err(|_| format!("{var} is not set"))?)
    }
    fn index_key(&self, name: &str) -> std::result::Result<[u8; 32], BoxError> {
        match std::env::var(format!("ROOQ_INDEX_KEY_{}", env_name(name))) {
            Ok(v) => parse_hex_key(&v),
            Err(_) => Ok(hmac(&self.key(name, 1)?, b"rooq blind index key")),
        }
    }
}

// `(key name, subject)` → the subject's key; `None` once shredded.
type SubjectKeys = HashMap<(String, String), Option<[u8; 32]>>;

/// Keys held in memory: named keys with ids, and random per-subject keys.
///
/// Per-subject keys are lost when the process exits, so production
/// crypto-shredding needs a provider that stores them ([`TableKeys`], a KMS,
/// Vault). The blind-index key of a name is derived from its lowest key id.
///
/// # Examples
///
/// ```
/// use rooq::crypto::{self, StaticKeys};
///
/// let keys = StaticKeys::new().with_key("pii", 1, [1; 32]).with_key("pii", 2, [2; 32]);
/// crypto::set_key_provider(keys);
/// ```
#[derive(Default)]
pub struct StaticKeys {
    keys: HashMap<String, (u32, HashMap<u32, [u8; 32]>)>,
    subjects: Mutex<SubjectKeys>,
}

impl StaticKeys {
    /// A provider without keys.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::crypto::{KeyProvider, StaticKeys};
    ///
    /// assert!(StaticKeys::new().current("pii").is_err());
    /// ```
    pub fn new() -> Self {
        Self::default()
    }
    /// Adds key `id` of `name`; the highest id encrypts new values.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::crypto::{KeyProvider, StaticKeys};
    ///
    /// let keys = StaticKeys::new().with_key("pii", 1, StaticKeys::generate());
    /// assert_eq!(keys.current("pii")?.0, 1);
    /// # Ok::<(), rooq::BoxError>(())
    /// ```
    pub fn with_key(mut self, name: &str, id: u32, key: [u8; 32]) -> Self {
        let e = self.keys.entry(name.to_string()).or_insert((id, HashMap::new()));
        e.0 = e.0.max(id);
        e.1.insert(id, key);
        self
    }
    /// A random 256-bit key from the operating system's generator.
    ///
    /// # Panics
    ///
    /// Panics if the operating system's random number generator fails.
    ///
    /// # Examples
    ///
    /// ```
    /// use rooq::crypto::StaticKeys;
    ///
    /// assert_ne!(StaticKeys::generate(), StaticKeys::generate());
    /// ```
    pub fn generate() -> [u8; 32] {
        random::<32>()
    }
}

impl KeyProvider for StaticKeys {
    fn current(&self, name: &str) -> std::result::Result<(u32, [u8; 32]), BoxError> {
        let (id, _) = self.keys.get(name).ok_or_else(|| format!("no key named {name}"))?;
        Ok((*id, self.key(name, *id)?))
    }
    fn key(&self, name: &str, id: u32) -> std::result::Result<[u8; 32], BoxError> {
        self.keys
            .get(name)
            .and_then(|(_, m)| m.get(&id).copied())
            .ok_or_else(|| format!("no key {name}#{id}").into())
    }
    fn index_key(&self, name: &str) -> std::result::Result<[u8; 32], BoxError> {
        let (_, m) = self.keys.get(name).ok_or_else(|| format!("no key named {name}"))?;
        let first = m.keys().min().copied().ok_or("no keys")?;
        Ok(hmac(&m[&first], b"rooq blind index key"))
    }
    fn subject_key(
        &self,
        name: &str,
        subject: &str,
        create: bool,
    ) -> std::result::Result<Option<[u8; 32]>, BoxError> {
        let mut m = self.subjects.lock().expect("subject keys");
        let k = (name.to_string(), subject.to_string());
        match m.get(&k) {
            Some(v) => Ok(*v),
            None if create => {
                let key = random::<32>();
                m.insert(k, Some(key));
                Ok(Some(key))
            }
            None => Ok(None),
        }
    }
    fn forget_subject(&self, name: &str, subject: &str) -> std::result::Result<(), BoxError> {
        self.subjects
            .lock()
            .expect("subject keys")
            .insert((name.to_string(), subject.to_string()), None);
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Per-subject data keys stored in the database
// ---------------------------------------------------------------------------

/// The table [`TableKeys`] keeps wrapped subject keys in
/// (`schema! { subject_keys = true }` declares it).
///
/// # Examples
///
/// ```
/// assert_eq!(rooq::crypto::SUBJECT_KEYS_TABLE, "rooq_subject_keys");
/// ```
pub const SUBJECT_KEYS_TABLE: &str = "rooq_subject_keys";

type Reply<T> = std::sync::mpsc::Sender<std::result::Result<T, String>>;

enum KeyRequest {
    /// `(master key id, wrapped key)`; `None` wrapped = forgotten.
    Get(String, String, Reply<Option<(i32, Option<Vec<u8>>)>>),
    /// Inserts unless present; returns the stored row.
    Insert(String, String, i32, Vec<u8>, Reply<(i32, Option<Vec<u8>>)>),
    Forget(String, String, Reply<()>),
}

// `(key name, subject)` → the subject key (`None` once forgotten) and when it was read.
type SubjectKeyCache =
    std::collections::HashMap<(String, String), (Option<[u8; 32]>, std::time::Instant)>;

/// A [`KeyProvider`] whose per-subject data keys live in
/// `rooq_subject_keys`, each wrapped (AES-256-GCM) by a master key of
/// another provider: envelope encryption, as with a KMS. Named keys
/// (`current`, `key`, `index_key`) come from the master provider.
///
/// [`KeyProvider`] is synchronous, so the table is read on a connection
/// owned by a background thread. Keys are cached in memory for decryption
/// only, for [`with_cache_ttl`](Self::with_cache_ttl) (30 s by default):
/// encryption always re-reads the row, so once any process forgets a
/// subject no new data is written under its key, and other processes stop
/// decrypting within the TTL. Tombstones are final and cached for good. A key is
/// committed on that connection when first needed, so a write that rolls
/// back leaves an unused key behind. Forgetting a
/// subject replaces its wrapped key with `NULL` (a tombstone, so the subject
/// never gets a fresh key) and makes its ciphertexts unreadable for good,
/// once backups holding the old row expire.
///
/// The table must exist: declare `subject_keys = true` in `rooq::schema!`.
///
/// # Examples
///
/// ```no_run
/// use rooq::crypto::{self, EnvKeys, TableKeys};
///
/// let keys = TableKeys::connect("postgres://app@localhost/app", EnvKeys, "master")?;
/// crypto::set_key_provider(keys);
/// # Ok::<(), rooq::BoxError>(())
/// ```
pub struct TableKeys {
    master: Arc<dyn KeyProvider>,
    master_name: String,
    tx: std::sync::Mutex<std::sync::mpsc::Sender<KeyRequest>>,
    cache: std::sync::Mutex<SubjectKeyCache>,
    ttl: std::time::Duration,
}

impl TableKeys {
    /// How long a subject key read from the table may be reused for
    /// decryption (default 30 s); `Duration::ZERO` reads it every time.
    /// This bounds how long a process that didn't run the forget keeps
    /// decrypting a forgotten subject.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use std::time::Duration;
    /// use rooq::crypto::{EnvKeys, TableKeys};
    ///
    /// let keys = TableKeys::connect("postgres://app@localhost/app", EnvKeys, "master")?
    ///     .with_cache_ttl(Duration::from_secs(5));
    /// # Ok::<(), rooq::BoxError>(())
    /// ```
    pub fn with_cache_ttl(mut self, ttl: std::time::Duration) -> Self {
        self.ttl = ttl;
        self
    }

    /// Connects to `url` (its own connection, on a background thread, without
    /// TLS) and wraps subject keys with `master`'s key `master_name`.
    ///
    /// # Errors
    ///
    /// Returns an error when `url` doesn't parse, the thread can't be
    /// started, or the connection fails.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use rooq::crypto::{self, StaticKeys, TableKeys};
    ///
    /// let master = StaticKeys::new().with_key("master", 1, StaticKeys::generate());
    /// let keys = TableKeys::connect("postgres://app@localhost/app", master, "master")?;
    /// crypto::set_key_provider(keys);
    /// # Ok::<(), rooq::BoxError>(())
    /// ```
    pub fn connect(
        url: &str,
        master: impl KeyProvider,
        master_name: &str,
    ) -> std::result::Result<TableKeys, BoxError> {
        let config: tokio_postgres::Config = url.parse()?;
        let (tx, rx) = std::sync::mpsc::channel::<KeyRequest>();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<std::result::Result<(), String>>();
        std::thread::Builder::new()
            .name("rooq-subject-keys".into())
            .spawn(move || {
                let rt = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                    Ok(rt) => rt,
                    Err(e) => {
                        let _ = ready_tx.send(Err(e.to_string()));
                        return;
                    }
                };
                let client = match rt.block_on(config.connect(tokio_postgres::NoTls)) {
                    Ok((client, conn)) => {
                        rt.spawn(conn);
                        client
                    }
                    Err(e) => {
                        let _ = ready_tx.send(Err(e.to_string()));
                        return;
                    }
                };
                let _ = ready_tx.send(Ok(()));
                let table = format!("public.{SUBJECT_KEYS_TABLE}");
                let row = |r: &tokio_postgres::Row| (r.get::<_, i32>(0), r.get::<_, Option<Vec<u8>>>(1));
                while let Ok(req) = rx.recv() {
                    match req {
                        KeyRequest::Get(name, subject, reply) => {
                            let r = rt.block_on(client.query_opt(
                                &format!("SELECT master_id, wrapped FROM {table} WHERE key_name = $1 AND subject = $2"),
                                &[&name, &subject],
                            ));
                            let _ = reply.send(r.map(|o| o.as_ref().map(row)).map_err(|e| e.to_string()));
                        }
                        KeyRequest::Insert(name, subject, id, wrapped, reply) => {
                            let r = rt.block_on(async {
                                client
                                    .execute(
                                        &format!(
                                            "INSERT INTO {table} (key_name, subject, master_id, wrapped) VALUES ($1, $2, $3, $4)
                                             ON CONFLICT (key_name, subject) DO NOTHING"
                                        ),
                                        &[&name, &subject, &id, &wrapped],
                                    )
                                    .await?;
                                client
                                    .query_one(
                                        &format!("SELECT master_id, wrapped FROM {table} WHERE key_name = $1 AND subject = $2"),
                                        &[&name, &subject],
                                    )
                                    .await
                            });
                            let _ = reply.send(r.map(|r| row(&r)).map_err(|e| e.to_string()));
                        }
                        KeyRequest::Forget(name, subject, reply) => {
                            let r = rt.block_on(client.execute(
                                &format!(
                                    "INSERT INTO {table} (key_name, subject, master_id, wrapped) VALUES ($1, $2, 0, NULL)
                                     ON CONFLICT (key_name, subject) DO UPDATE SET wrapped = NULL, forgotten_at = now()"
                                ),
                                &[&name, &subject],
                            ));
                            let _ = reply.send(r.map(|_| ()).map_err(|e| e.to_string()));
                        }
                    }
                }
            })?;
        ready_rx.recv().map_err(|_| "subject key thread exited")??;
        Ok(TableKeys {
            master: Arc::new(master),
            master_name: master_name.to_string(),
            tx: std::sync::Mutex::new(tx),
            cache: Default::default(),
            ttl: std::time::Duration::from_secs(30),
        })
    }

    fn call<T>(&self, make: impl FnOnce(Reply<T>) -> KeyRequest) -> std::result::Result<T, BoxError> {
        let (reply, rx) = std::sync::mpsc::channel();
        self.tx
            .lock()
            .expect("subject key channel")
            .send(make(reply))
            .map_err(|_| "subject key thread exited")?;
        Ok(rx.recv().map_err(|_| "subject key thread exited")??)
    }

    fn aad(name: &str, subject: &str) -> Vec<u8> {
        let mut a = b"rooq subject key\0".to_vec();
        a.extend(name.as_bytes());
        a.push(0);
        a.extend(subject.as_bytes());
        a
    }

    fn unwrap_key(
        &self,
        name: &str,
        subject: &str,
        id: i32,
        wrapped: &[u8],
    ) -> std::result::Result<[u8; 32], BoxError> {
        let kek = self.master.key(&self.master_name, id as u32)?;
        if wrapped.len() < NONCE {
            return Err("corrupt wrapped subject key".into());
        }
        let plain = open(&kek, &Self::aad(name, subject), &wrapped[..NONCE], &wrapped[NONCE..])?;
        plain
            .try_into()
            .map_err(|_| "corrupt wrapped subject key".into())
    }
}

impl KeyProvider for TableKeys {
    fn current(&self, name: &str) -> std::result::Result<(u32, [u8; 32]), BoxError> {
        self.master.current(name)
    }
    fn key(&self, name: &str, id: u32) -> std::result::Result<[u8; 32], BoxError> {
        self.master.key(name, id)
    }
    fn index_key(&self, name: &str) -> std::result::Result<[u8; 32], BoxError> {
        self.master.index_key(name)
    }
    fn subject_key(
        &self,
        name: &str,
        subject: &str,
        create: bool,
    ) -> std::result::Result<Option<[u8; 32]>, BoxError> {
        let k = (name.to_string(), subject.to_string());
        if let Some((v, at)) = self.cache.lock().expect("subject key cache").get(&k) {
            // A tombstone is final. A live key is reused for decryption
            // within the TTL; encryption always checks the table, so a
            // forget in another process is never written past.
            if v.is_none() || (!create && at.elapsed() < self.ttl) {
                return Ok(*v);
            }
        }
        let stored = self.call(|r| KeyRequest::Get(k.0.clone(), k.1.clone(), r))?;
        let found = match stored {
            Some((_, None)) => None,
            Some((id, Some(w))) => Some(self.unwrap_key(name, subject, id, &w)?),
            None if create => {
                let key = random::<32>();
                let (id, kek) = self.master.current(&self.master_name)?;
                let (nonce, ct) = seal(&kek, &Self::aad(name, subject), &key)?;
                let mut wrapped = nonce.to_vec();
                wrapped.extend(ct);
                // A concurrent writer may have stored one first: use the stored key.
                let (id, w) = self.call(|r| KeyRequest::Insert(k.0.clone(), k.1.clone(), id as i32, wrapped, r))?;
                match w {
                    Some(w) => Some(self.unwrap_key(name, subject, id, &w)?),
                    None => None,
                }
            }
            None => return Ok(None),
        };
        self.cache
            .lock()
            .expect("subject key cache")
            .insert(k, (found, std::time::Instant::now()));
        Ok(found)
    }
    fn forget_subject(&self, name: &str, subject: &str) -> std::result::Result<(), BoxError> {
        self.call(|r| KeyRequest::Forget(name.to_string(), subject.to_string(), r))?;
        self.cache
            .lock()
            .expect("subject key cache")
            .insert((name.to_string(), subject.to_string()), (None, std::time::Instant::now()));
        Ok(())
    }
}
