//! Streaming AES-256-GCM for archived media ("CAG1" files).
//!
//! Layout: `"CAG1" | file_id (8 random bytes) | records...`, each record is
//! `u32 BE ciphertext length | ciphertext`; record `i` uses the nonce
//! `file_id || u32 BE i`. Byte-compatible with the Python implementation.

use std::io::{Read, Write};

use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes256Gcm, Nonce};
use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;

pub const MAGIC: &[u8; 4] = b"CAG1";
pub const KEY_ENV: &str = "ARCHIVE_MEDIA_KEY";
pub const HEADER_LEN: u64 = 12;
pub const TAG_LEN: u64 = 16;

pub type Key = [u8; 32];

/// The media key from `ARCHIVE_MEDIA_KEY`, or `None` when unset.
pub fn load_key() -> Result<Option<Key>> {
    match std::env::var(KEY_ENV) {
        Ok(raw) if !raw.is_empty() => Ok(Some(parse_key(&raw)?)),
        _ => Ok(None),
    }
}

pub fn parse_key(raw: &str) -> Result<Key> {
    let bytes = B64
        .decode(raw.trim())
        .context("ARCHIVE_MEDIA_KEY is not valid base64")?;
    bytes
        .try_into()
        .map_err(|_| anyhow!("{KEY_ENV} must be 32 bytes, base64-encoded"))
}

pub fn generate_key() -> String {
    let key: [u8; 32] = rand::random();
    B64.encode(key)
}

fn nonce(file_id: &[u8; 8], counter: u32) -> [u8; 12] {
    let mut n = [0u8; 12];
    n[..8].copy_from_slice(file_id);
    n[8..].copy_from_slice(&counter.to_be_bytes());
    n
}

/// Encrypts plaintext chunks into a CAG1 stream.
pub struct Encryptor {
    aes: Aes256Gcm,
    file_id: [u8; 8],
    counter: u32,
}

impl Encryptor {
    /// Returns the encryptor and the 12-byte file header to write first.
    pub fn new(key: &Key) -> (Self, Vec<u8>) {
        let file_id: [u8; 8] = rand::random();
        let mut header = MAGIC.to_vec();
        header.extend_from_slice(&file_id);
        (
            Self {
                aes: Aes256Gcm::new(key.into()),
                file_id,
                counter: 0,
            },
            header,
        )
    }

    /// One record (length prefix + ciphertext) for a plaintext chunk.
    pub fn record(&mut self, chunk: &[u8]) -> Result<Vec<u8>> {
        let n = nonce(&self.file_id, self.counter);
        let ct = self
            .aes
            .encrypt(Nonce::from_slice(&n), chunk)
            .map_err(|_| anyhow!("encryption failed"))?;
        self.counter += 1;
        let mut out = Vec::with_capacity(4 + ct.len());
        out.extend_from_slice(&(ct.len() as u32).to_be_bytes());
        out.extend_from_slice(&ct);
        Ok(out)
    }
}

/// Decrypts CAG1 records one at a time.
pub struct Decryptor {
    aes: Aes256Gcm,
    file_id: [u8; 8],
}

impl Decryptor {
    pub fn from_header(key: &Key, header: &[u8]) -> Result<Self> {
        if header.len() < 12 || &header[..4] != MAGIC {
            bail!("not a CAG1 encrypted file");
        }
        let mut file_id = [0u8; 8];
        file_id.copy_from_slice(&header[4..12]);
        Ok(Self {
            aes: Aes256Gcm::new(key.into()),
            file_id,
        })
    }

    pub fn open(&self, counter: u32, ciphertext: &[u8]) -> Result<Vec<u8>> {
        self.aes
            .decrypt(
                Nonce::from_slice(&nonce(&self.file_id, counter)),
                ciphertext,
            )
            .map_err(|_| anyhow!("decryption failed (wrong key or corrupt file)"))
    }
}

/// Decrypt a whole CAG1 stream (CLI use).
pub fn decrypt_stream(mut src: impl Read, mut dst: impl Write, key: &Key) -> Result<()> {
    let mut header = [0u8; 12];
    src.read_exact(&mut header).context("file too short")?;
    let dec = Decryptor::from_header(key, &header)?;
    let mut counter = 0u32;
    loop {
        let mut len = [0u8; 4];
        match src.read_exact(&mut len) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(e) => return Err(e.into()),
        }
        let mut ct = vec![0u8; u32::from_be_bytes(len) as usize];
        src.read_exact(&mut ct)?;
        dst.write_all(&dec.open(counter, &ct)?)?;
        counter += 1;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let key: Key = [7u8; 32];
        let (mut enc, mut out) = Encryptor::new(&key);
        let data: Vec<u8> = (0..10_000u32).map(|i| (i % 251) as u8).collect();
        for chunk in data.chunks(4096) {
            out.extend(enc.record(chunk).unwrap());
        }
        let mut plain = Vec::new();
        decrypt_stream(&out[..], &mut plain, &key).unwrap();
        assert_eq!(plain, data);
        assert!(decrypt_stream(&out[..], &mut Vec::new(), &[8u8; 32]).is_err());
    }

    #[test]
    fn key_parsing() {
        let k = generate_key();
        assert!(parse_key(&k).is_ok());
        assert!(parse_key("c2hvcnQ=").is_err());
    }

    /// A file written by the Python implementation (cryptography AESGCM).
    #[test]
    fn decrypts_python_output() {
        let key = parse_key("AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=").unwrap();
        let file = B64.decode(PY_SAMPLE).unwrap();
        let mut plain = Vec::new();
        decrypt_stream(&file[..], &mut plain, &key).unwrap();
        assert_eq!(plain, b"hello cortana, chunked".to_vec());
    }

    const PY_SAMPLE: &str = include_str!("../tests/fixtures/cag1_sample.b64");
}
