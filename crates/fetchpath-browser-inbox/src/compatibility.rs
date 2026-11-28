use crate::{protect_with_entropy, unprotect_with_entropy};
use serde::Serialize;
use std::fmt;
use std::io::{self, Write};
use std::path::Path;

const ENTROPY: &[u8] = b"fetchpath-compat-credential-ipc-v1";
pub const MAX_COMPATIBILITY_CREDENTIAL_BYTES: usize = 512 * 1024;
const MAX_BASE64_BYTES: usize = 4 * (MAX_COMPATIBILITY_CREDENTIAL_BYTES + 4096).div_ceil(3);

#[derive(Serialize)]
pub enum CompatibilityAuthentication<'a> {
    Password {
        username: &'a str,
        password: &'a str,
    },
    SshKey {
        username: &'a str,
        private_key: &'a Path,
        passphrase: Option<&'a str>,
    },
}

impl fmt::Debug for CompatibilityAuthentication<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("CompatibilityAuthentication(..)")
    }
}

#[derive(Serialize)]
struct Envelope<'a> {
    url: &'a str,
    auth: Option<CompatibilityAuthentication<'a>>,
    tls_ca_pem: Option<&'a [u8]>,
    ssh_known_hosts: Option<&'a Path>,
}

// The bounded writer never reallocates a buffer containing plaintext.
struct Plaintext(Vec<u8>);

impl Write for Plaintext {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.0.len() + bytes.len() > MAX_COMPATIBILITY_CREDENTIAL_BYTES {
            return Err(invalid());
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Drop for Plaintext {
    fn drop(&mut self) {
        self.0.fill(0);
        std::hint::black_box(&mut self.0);
    }
}

/// Produces the base64 payload for Protocol v1 compatibility registration.
/// The engine validates the address and trust settings after unsealing.
pub fn seal_compatibility_credential(
    url: &str,
    authentication: Option<CompatibilityAuthentication<'_>>,
    tls_ca_pem: Option<&[u8]>,
    ssh_known_hosts: Option<&Path>,
) -> io::Result<String> {
    let mut plaintext = Plaintext(Vec::with_capacity(MAX_COMPATIBILITY_CREDENTIAL_BYTES));
    serde_json::to_writer(
        &mut plaintext,
        &Envelope {
            url,
            auth: authentication,
            tls_ca_pem,
            ssh_known_hosts,
        },
    )
    .map_err(|_| invalid())?;
    encode_base64(&protect_with_entropy(&plaintext.0, ENTROPY)?)
}

/// Engine-side counterpart. The caller must wipe the returned plaintext.
pub fn unseal_compatibility_credential(sealed: &str) -> io::Result<Vec<u8>> {
    if sealed.is_empty()
        || sealed.len() > MAX_BASE64_BYTES
        || !sealed
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/' | b'='))
    {
        return Err(invalid());
    }
    unprotect_with_entropy(&decode_base64(sealed)?, ENTROPY)
}

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "invalid compatibility credential",
    )
}

#[cfg(windows)]
fn encode_base64(bytes: &[u8]) -> io::Result<String> {
    use windows_sys::Win32::Security::Cryptography::{
        CRYPT_STRING_BASE64, CRYPT_STRING_NOCRLF, CryptBinaryToStringA,
    };
    let input_len = u32::try_from(bytes.len()).map_err(|_| invalid())?;
    let mut output = vec![0; MAX_BASE64_BYTES + 1];
    let mut len = output.len() as u32;
    // SAFETY: both buffers are valid for their declared lengths.
    let ok = unsafe {
        CryptBinaryToStringA(
            bytes.as_ptr(),
            input_len,
            CRYPT_STRING_BASE64 | CRYPT_STRING_NOCRLF,
            output.as_mut_ptr(),
            &mut len,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    output.truncate(len as usize);
    String::from_utf8(output).map_err(|_| invalid())
}

#[cfg(windows)]
fn decode_base64(text: &str) -> io::Result<Vec<u8>> {
    use std::ptr::null_mut;
    use windows_sys::Win32::Security::Cryptography::{
        CRYPT_STRING_BASE64, CRYPT_STRING_STRICT, CryptStringToBinaryA,
    };
    let mut bytes = vec![0; text.len()];
    let mut len = bytes.len() as u32;
    // SAFETY: both buffers are valid for their declared lengths.
    let ok = unsafe {
        CryptStringToBinaryA(
            text.as_ptr(),
            text.len() as u32,
            CRYPT_STRING_BASE64 | CRYPT_STRING_STRICT,
            bytes.as_mut_ptr(),
            &mut len,
            null_mut(),
            null_mut(),
        )
    };
    if ok == 0 {
        return Err(invalid());
    }
    bytes.truncate(len as usize);
    Ok(bytes)
}

#[cfg(not(windows))]
fn encode_base64(_: &[u8]) -> io::Result<String> {
    Err(io::ErrorKind::Unsupported.into())
}

#[cfg(not(windows))]
fn decode_base64(_: &str) -> io::Result<Vec<u8>> {
    Err(io::ErrorKind::Unsupported.into())
}
