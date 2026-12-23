//! The signed text that says what a release is.
//!
//! ```text
//! moose-update-1
//! bundle SYNTH
//! version 1.2.0
//! linux <sha256> <bytes> <key>
//! windows <sha256> <bytes> <key>
//! macos <sha256> <bytes> <key>
//! ```
//!
//! The signature covers these exact bytes and is checked before anything is read from them. The
//! bundle name ties a record to one plugin, so one plugin's release can't be offered to another.

use std::io::Read as _;
use std::path::Path;

use ed25519_dalek::{Signature, VerifyingKey};
use sha2::{Digest as _, Sha256};

const HEADER: &str = "moose-update-1";
const PLATFORM: &str = if cfg!(windows) {
    "windows"
} else if cfg!(target_os = "macos") {
    "macos"
} else {
    "linux"
};

#[derive(Debug, PartialEq, Eq)]
pub struct Record {
    pub bundle: String,
    pub version: String,
    asset: Option<Asset>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Asset {
    pub sha256: [u8; 32],
    pub bytes: u64,
    /// Appended to the feed's download address.
    pub key: String,
}

impl Record {
    pub fn verify(text: &str, signature: &str, keys: &[[u8; 32]]) -> Result<Self, String> {
        let signature = decode_hex::<64>(signature).ok_or("the signature is malformed")?;
        let signature = Signature::from_bytes(&signature);
        let trusted = keys.iter().any(|key| {
            VerifyingKey::from_bytes(key)
                .is_ok_and(|key| key.verify_strict(text.as_bytes(), &signature).is_ok())
        });
        if !trusted {
            return Err("the release is not signed by a trusted key".into());
        }
        Self::parse(text).ok_or_else(|| "the signed record is malformed".into())
    }

    fn parse(text: &str) -> Option<Self> {
        let mut lines = text.lines();
        if lines.next()? != HEADER {
            return None;
        }
        let bundle = lines.next()?.strip_prefix("bundle ")?;
        let version = lines.next()?.strip_prefix("version ")?;
        let plain_name = !bundle.is_empty() && !bundle.contains(['/', '\\', ':']) && bundle != "..";
        if !plain_name || version.is_empty() {
            return None;
        }
        let mut asset = None;
        // A platform this build doesn't know is not an error.
        for line in lines {
            if let Some(rest) = line
                .strip_prefix(PLATFORM)
                .and_then(|rest| rest.strip_prefix(' '))
            {
                asset = Some(Asset::parse(rest)?);
            }
        }
        Some(Self {
            bundle: bundle.into(),
            version: version.into(),
            asset,
        })
    }

    pub fn asset(&self) -> Result<&Asset, String> {
        self.asset
            .as_ref()
            .ok_or_else(|| "the release has no archive for this system".into())
    }
}

impl Asset {
    fn parse(text: &str) -> Option<Self> {
        let mut fields = text.split(' ');
        let asset = Self {
            sha256: decode_hex(fields.next()?)?,
            bytes: fields.next()?.parse().ok()?,
            key: fields.next()?.into(),
        };
        let safe = |b: u8| b.is_ascii_alphanumeric() || b"/._-".contains(&b);
        (fields.next().is_none() && !asset.key.is_empty() && asset.key.bytes().all(safe))
            .then_some(asset)
    }

    /// `Ok` only for exactly the file the record describes.
    pub fn check(&self, file: &Path) -> Result<(), String> {
        let found = sha256(file).ok_or("the download can't be read")?;
        if found == (self.bytes, self.sha256) {
            Ok(())
        } else {
            Err("the download does not match the signed record".into())
        }
    }
}

/// The size and SHA-256 of a file.
pub fn sha256(file: &Path) -> Option<(u64, [u8; 32])> {
    let mut file = std::fs::File::open(file).ok()?;
    let mut hasher = Sha256::new();
    let mut chunk = vec![0; 256 * 1024];
    let mut total = 0;
    loop {
        let read = file.read(&mut chunk).ok()?;
        if read == 0 {
            return Some((total, hasher.finalize().into()));
        }
        total += read as u64;
        hasher.update(&chunk[..read]);
    }
}

/// Lowercase only, so one digest has one spelling.
pub fn decode_hex<const N: usize>(text: &str) -> Option<[u8; N]> {
    let digit = |c: u8| match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        _ => None,
    };
    if text.len() != N * 2 {
        return None;
    }
    let mut out = [0; N];
    for (byte, [high, low]) in out.iter_mut().zip(text.as_bytes().as_chunks::<2>().0) {
        *byte = digit(*high)? << 4 | digit(*low)?;
    }
    Some(out)
}

pub fn encode_hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::new(), |mut out, byte| {
        let _ = write!(out, "{byte:02x}");
        out
    })
}
