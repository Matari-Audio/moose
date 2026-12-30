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

use crate::error::{InstallError, InstallStage, path_shape};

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
    pub fn verify(text: &str, signature: &str, keys: &[[u8; 32]]) -> Result<Self, InstallError> {
        let signature = decode_hex::<64>(signature)
            .ok_or_else(|| InstallError::message(InstallStage::Verify, "signature_malformed"))?;
        let signature = Signature::from_bytes(&signature);
        let trusted = keys.iter().any(|key| {
            VerifyingKey::from_bytes(key)
                .is_ok_and(|key| key.verify_strict(text.as_bytes(), &signature).is_ok())
        });
        if !trusted {
            return Err(InstallError::message(
                InstallStage::Verify,
                "untrusted_signature",
            ));
        }
        Self::parse(text)
            .ok_or_else(|| InstallError::message(InstallStage::Verify, "record_malformed"))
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

    pub fn asset(&self) -> Result<&Asset, InstallError> {
        self.asset
            .as_ref()
            .ok_or_else(|| InstallError::message(InstallStage::Verify, "no_archive_for_platform"))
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
    pub fn check(&self, file: &Path) -> Result<(), InstallError> {
        let found = try_sha256(file).map_err(|(op, error)| {
            InstallError::io(InstallStage::Verify, op, &error, path_shape(file))
        })?;
        if found == (self.bytes, self.sha256) {
            Ok(())
        } else {
            Err(InstallError::message(
                InstallStage::Verify,
                "download_hash_mismatch",
            ))
        }
    }
}

/// The size and SHA-256 of a file, preserving the exact I/O operation and OS error on failure.
pub fn try_sha256(file: &Path) -> Result<(u64, [u8; 32]), (&'static str, std::io::Error)> {
    let mut file = std::fs::File::open(file).map_err(|error| ("open_download", error))?;
    let mut hasher = Sha256::new();
    let mut chunk = vec![0; 256 * 1024];
    let mut total = 0;
    loop {
        let read = file
            .read(&mut chunk)
            .map_err(|error| ("read_download", error))?;
        if read == 0 {
            return Ok((total, hasher.finalize().into()));
        }
        total += read as u64;
        hasher.update(&chunk[..read]);
    }
}

/// The size and SHA-256 of a file.
pub fn sha256(file: &Path) -> Option<(u64, [u8; 32])> {
    try_sha256(file).ok()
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
