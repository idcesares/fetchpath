//! Protection for the device identity key at rest.

#[cfg(any(test, target_os = "linux"))]
use aes_gcm::aead::{Aead, KeyInit, Nonce, Payload};
#[cfg(any(test, target_os = "linux"))]
use aes_gcm::{Aes256Gcm, Key};
use std::io;
#[cfg(any(test, target_os = "linux"))]
use zeroize::Zeroizing;

/// Seals a secret so that only this user on this machine can read it back.
pub trait SecretProtector {
    fn protect(&self, plaintext: &[u8]) -> io::Result<Vec<u8>>;
    fn unprotect(&self, protected: &[u8]) -> io::Result<Vec<u8>>;
}

/// Windows DPAPI, scoped to the current user, with an entropy label distinct
/// from the browser inbox so neither blob can be unsealed as the other.
pub struct Dpapi;

const ENTROPY: &[u8] = b"fetchpath-lan-identity-v1";

impl SecretProtector for Dpapi {
    fn protect(&self, plaintext: &[u8]) -> io::Result<Vec<u8>> {
        dpapi::protect(plaintext, ENTROPY)
    }

    fn unprotect(&self, protected: &[u8]) -> io::Result<Vec<u8>> {
        dpapi::unprotect(protected, ENTROPY)
    }
}

/// This platform's protector: DPAPI on Windows, the Secret Service on Linux.
/// Elsewhere it refuses; there is no cleartext fallback anywhere.
pub struct OsProtector;

impl SecretProtector for OsProtector {
    fn protect(&self, plaintext: &[u8]) -> io::Result<Vec<u8>> {
        #[cfg(windows)]
        return Dpapi.protect(plaintext);
        #[cfg(target_os = "linux")]
        return KeyringSealed(secret_service::SecretServiceStore).protect(plaintext);
        #[cfg(not(any(windows, target_os = "linux")))]
        return Err(unsupported(plaintext));
    }

    fn unprotect(&self, protected: &[u8]) -> io::Result<Vec<u8>> {
        #[cfg(windows)]
        return Dpapi.unprotect(protected);
        #[cfg(target_os = "linux")]
        return KeyringSealed(secret_service::SecretServiceStore).unprotect(protected);
        #[cfg(not(any(windows, target_os = "linux")))]
        return Err(unsupported(protected));
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
fn unsupported(_: &[u8]) -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        "no secret store is supported on this platform",
    )
}

#[cfg(any(test, target_os = "linux"))]
/// Holds the 256-bit wrapping key in an OS keyring. The sealed file never
/// carries the key, so copying the file off the machine reveals nothing.
pub(crate) trait WrappingKeyStore {
    /// Every stored key, in the keyring's order. When there is none and
    /// `create` is set, a fresh random key is stored and the keyring read
    /// again. Two first runs racing can leave two keys, so callers seal with
    /// the first and unseal by trying each. Fails when no keyring is reachable.
    fn wrapping_keys(&self, create: bool) -> io::Result<Vec<Zeroizing<[u8; 32]>>>;
}

#[cfg(any(test, target_os = "linux"))]
/// AES-256-GCM under a keyring-held key: `MAGIC || nonce || ciphertext`,
/// authenticated with the purpose label.
pub(crate) struct KeyringSealed<S>(pub(crate) S);

#[cfg(any(test, target_os = "linux"))]
const SEALED_MAGIC: &[u8] = b"fpks1:";
#[cfg(any(test, target_os = "linux"))]
const NONCE_BYTES: usize = 12;

#[cfg(any(test, target_os = "linux"))]
impl<S: WrappingKeyStore> SecretProtector for KeyringSealed<S> {
    fn protect(&self, plaintext: &[u8]) -> io::Result<Vec<u8>> {
        let keys = self.0.wrapping_keys(true)?;
        let key = keys
            .first()
            .ok_or_else(|| io::Error::other("the keyring did not keep the Fetchpath key"))?;
        let mut nonce = [0_u8; NONCE_BYTES];
        getrandom::fill(&mut nonce).map_err(|error| io::Error::other(error.to_string()))?;
        let ciphertext = Aes256Gcm::new(&Key::<Aes256Gcm>::from(**key))
            .encrypt(
                &Nonce::<Aes256Gcm>::from(nonce),
                Payload {
                    msg: plaintext,
                    aad: ENTROPY,
                },
            )
            .map_err(|_| io::Error::other("sealing failed"))?;
        let mut sealed = Vec::with_capacity(SEALED_MAGIC.len() + NONCE_BYTES + ciphertext.len());
        sealed.extend_from_slice(SEALED_MAGIC);
        sealed.extend_from_slice(&nonce);
        sealed.extend_from_slice(&ciphertext);
        Ok(sealed)
    }

    fn unprotect(&self, protected: &[u8]) -> io::Result<Vec<u8>> {
        let invalid =
            || io::Error::new(io::ErrorKind::InvalidData, "not a sealed Fetchpath secret");
        let body = protected.strip_prefix(SEALED_MAGIC).ok_or_else(invalid)?;
        if body.len() < NONCE_BYTES {
            return Err(invalid());
        }
        let (nonce, ciphertext) = body.split_at(NONCE_BYTES);
        let nonce: [u8; NONCE_BYTES] = nonce.try_into().map_err(|_| invalid())?;
        let keys = self.0.wrapping_keys(false)?;
        if keys.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "the keyring no longer holds the Fetchpath key",
            ));
        }
        keys.iter()
            .find_map(|key| {
                Aes256Gcm::new(&Key::<Aes256Gcm>::from(**key))
                    .decrypt(
                        &Nonce::<Aes256Gcm>::from(nonce),
                        Payload {
                            msg: ciphertext,
                            aad: ENTROPY,
                        },
                    )
                    .ok()
            })
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "sealed secret failed authentication",
                )
            })
    }
}

#[cfg(target_os = "linux")]
mod secret_service {
    use super::{ENTROPY, WrappingKeyStore};
    use secret_service::{EncryptionType, blocking::SecretService};
    use std::collections::HashMap;
    use std::io;
    use zeroize::Zeroizing;

    /// The login keyring over D-Bus (GNOME Keyring, KWallet, KeePassXC).
    pub(crate) struct SecretServiceStore;

    fn attributes() -> HashMap<&'static str, &'static str> {
        HashMap::from([
            ("application", "fetchpath"),
            (
                "purpose",
                std::str::from_utf8(ENTROPY).unwrap_or("fetchpath"),
            ),
        ])
    }

    fn unavailable(error: secret_service::Error) -> io::Error {
        io::Error::other(format!(
            "no Secret Service keyring is available ({error}); Fetchpath will not store the key in clear"
        ))
    }

    fn locked() -> io::Error {
        io::Error::new(
            io::ErrorKind::PermissionDenied,
            "the keyring holding the Fetchpath key is locked; unlock it and retry",
        )
    }

    /// Unlocked keys only: unlocking would open a prompt that a headless
    /// engine may never see answered, so a locked keyring is an error.
    fn stored_keys(service: &SecretService) -> io::Result<Vec<Zeroizing<[u8; 32]>>> {
        let found = service.search_items(attributes()).map_err(unavailable)?;
        if found.unlocked.is_empty() && !found.locked.is_empty() {
            return Err(locked());
        }
        let mut keys = Vec::with_capacity(found.unlocked.len());
        for item in &found.unlocked {
            let secret = Zeroizing::new(item.get_secret().map_err(unavailable)?);
            // A damaged entry is skipped, never overwritten.
            if let Ok(key) = <[u8; 32]>::try_from(secret.as_slice()) {
                keys.push(Zeroizing::new(key));
            }
        }
        Ok(keys)
    }

    impl WrappingKeyStore for SecretServiceStore {
        fn wrapping_keys(&self, create: bool) -> io::Result<Vec<Zeroizing<[u8; 32]>>> {
            let service = SecretService::connect(EncryptionType::Dh).map_err(unavailable)?;
            let keys = stored_keys(&service)?;
            if !keys.is_empty() || !create {
                return Ok(keys);
            }
            let mut key = Zeroizing::new([0_u8; 32]);
            getrandom::fill(key.as_mut_slice())
                .map_err(|error| io::Error::other(error.to_string()))?;
            let collection = service.get_default_collection().map_err(unavailable)?;
            collection.ensure_unlocked().map_err(|_| locked())?;
            collection
                .create_item(
                    "Fetchpath device key",
                    attributes(),
                    key.as_slice(),
                    false,
                    "application/octet-stream",
                )
                .map_err(unavailable)?;
            // Read back: a racing first run may have stored its key too, and
            // sealing with the first one read keeps both runs consistent.
            stored_keys(&service)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// Stands in for a keyring; `reachable: false` means no keyring runs.
    struct MemoryStore {
        reachable: bool,
        keys: Mutex<Vec<[u8; 32]>>,
    }

    impl WrappingKeyStore for MemoryStore {
        fn wrapping_keys(&self, create: bool) -> io::Result<Vec<Zeroizing<[u8; 32]>>> {
            if !self.reachable {
                return Err(io::Error::other("no keyring"));
            }
            let mut keys = self.keys.lock().unwrap();
            if keys.is_empty() && create {
                keys.push([7; 32]);
            }
            Ok(keys.iter().copied().map(Zeroizing::new).collect())
        }
    }

    fn store(reachable: bool) -> KeyringSealed<MemoryStore> {
        KeyringSealed(MemoryStore {
            reachable,
            keys: Mutex::new(Vec::new()),
        })
    }

    #[test]
    fn opens_blobs_sealed_under_any_racing_first_run_key() {
        let sealed_a = store(true).protect(b"identity").unwrap();
        let second = store(true);
        second.0.keys.lock().unwrap().push([9; 32]);
        let sealed_b = second.protect(b"relay").unwrap();
        // Both keys ended up in one keyring, in either order.
        for order in [[[7; 32], [9; 32]], [[9; 32], [7; 32]]] {
            let merged = store(true);
            merged.0.keys.lock().unwrap().extend(order);
            assert_eq!(merged.unprotect(&sealed_a).unwrap(), b"identity");
            assert_eq!(merged.unprotect(&sealed_b).unwrap(), b"relay");
        }
    }

    #[test]
    fn round_trips_and_never_holds_the_plaintext() {
        let protector = store(true);
        let secret = b"0123456789abcdef0123456789abcdef";
        let sealed = protector.protect(secret).unwrap();
        assert!(!sealed.windows(secret.len()).any(|w| w == secret));
        assert_eq!(protector.unprotect(&sealed).unwrap(), secret);
        assert_ne!(
            protector.protect(secret).unwrap(),
            sealed,
            "fresh nonce each time"
        );
    }

    #[test]
    fn refuses_without_a_keyring_and_without_its_key() {
        assert!(store(false).protect(b"secret").is_err());
        let sealed = store(true).protect(b"secret").unwrap();
        assert!(store(false).unprotect(&sealed).is_err());
        let other_machine = store(true);
        assert_eq!(
            other_machine.unprotect(&sealed).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
    }

    /// Run on Linux inside `dbus-run-session` with an unlocked gnome-keyring
    /// and `FETCHPATH_EXPECT_KEYRING=1`, again after locking it with `=locked`,
    /// and with no session bus and `=0`.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "needs a Secret Service session (or its absence) set up by hand"]
    fn live_secret_service() {
        let dir = std::env::temp_dir().join(format!("fp-ss-{}", std::process::id()));
        let identity = dir.join("identity");
        let expect = std::env::var("FETCHPATH_EXPECT_KEYRING").unwrap_or_default();
        if expect == "locked" {
            // An existing key in a locked keyring: refuse at once, no prompt.
            let error = OsProtector.protect(b"secret").unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::PermissionDenied, "{error}");
            return;
        }
        let result = crate::DeviceIdentity::load_or_create(&identity, &OsProtector);
        if expect == "1" {
            let first = result.expect("sealed with the keyring");
            let sealed = std::fs::read(&identity).unwrap();
            assert!(sealed.starts_with(SEALED_MAGIC));
            let again = crate::DeviceIdentity::load_or_create(&identity, &OsProtector).unwrap();
            assert_eq!(first.fingerprint(), again.fingerprint());
            let secret = b"relay-key-plaintext";
            let blob = OsProtector.protect(secret).unwrap();
            assert!(!blob.windows(secret.len()).any(|w| w == secret));
            assert_eq!(OsProtector.unprotect(&blob).unwrap(), secret);
        } else {
            assert!(result.is_err(), "must refuse without a keyring");
            assert!(!identity.exists(), "nothing may be written");
            assert!(!dir.exists() || std::fs::read_dir(&dir).unwrap().next().is_none());
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn rejects_tampered_or_foreign_blobs() {
        let protector = store(true);
        let mut sealed = protector.protect(b"secret").unwrap();
        let last = sealed.len() - 1;
        sealed[last] ^= 1;
        assert!(protector.unprotect(&sealed).is_err());
        assert!(protector.unprotect(b"plaintext").is_err());
        assert!(protector.unprotect(SEALED_MAGIC).is_err());
    }
}

#[cfg(windows)]
mod dpapi {
    use std::io;
    use std::ptr;
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::{
        CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
    };

    fn blob(bytes: &[u8]) -> io::Result<CRYPT_INTEGER_BLOB> {
        Ok(CRYPT_INTEGER_BLOB {
            cbData: bytes
                .len()
                .try_into()
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "secret too large"))?,
            pbData: bytes.as_ptr().cast_mut(),
        })
    }

    /// Copies the system-allocated output, wipes it, and frees it exactly once.
    ///
    /// # Safety
    /// `output` must have been filled by a successful DPAPI call.
    unsafe fn take(output: CRYPT_INTEGER_BLOB) -> Vec<u8> {
        // An empty result may come back without a buffer, and a slice may not
        // be built from a null pointer even at length zero.
        if output.pbData.is_null() {
            return Vec::new();
        }
        let len = output.cbData as usize;
        let bytes = unsafe { std::slice::from_raw_parts(output.pbData, len) }.to_vec();
        unsafe {
            ptr::write_bytes(output.pbData, 0, len);
            LocalFree(output.pbData.cast());
        }
        bytes
    }

    pub fn protect(plaintext: &[u8], entropy: &[u8]) -> io::Result<Vec<u8>> {
        let input = blob(plaintext)?;
        let entropy = blob(entropy)?;
        let mut output = CRYPT_INTEGER_BLOB::default();
        // SAFETY: every pointer refers to a live local for the whole call; the
        // input buffers are only read. Output is freed by `take`.
        let success = unsafe {
            CryptProtectData(
                &input,
                ptr::null(),
                &entropy,
                ptr::null(),
                ptr::null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        };
        if success == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(unsafe { take(output) })
    }

    pub fn unprotect(protected: &[u8], entropy: &[u8]) -> io::Result<Vec<u8>> {
        let input = blob(protected)?;
        let entropy = blob(entropy)?;
        let mut output = CRYPT_INTEGER_BLOB::default();
        // SAFETY: as in `protect`.
        let success = unsafe {
            CryptUnprotectData(
                &input,
                ptr::null_mut(),
                &entropy,
                ptr::null(),
                ptr::null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        };
        if success == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(unsafe { take(output) })
    }
}

#[cfg(not(windows))]
mod dpapi {
    use std::io;

    pub fn protect(_: &[u8], _: &[u8]) -> io::Result<Vec<u8>> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "DPAPI requires Windows",
        ))
    }

    pub fn unprotect(_: &[u8], _: &[u8]) -> io::Result<Vec<u8>> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "DPAPI requires Windows",
        ))
    }
}
