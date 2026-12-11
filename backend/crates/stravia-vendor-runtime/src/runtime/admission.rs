//! Disposable admission hints and deterministic rejections, scoped to the exact host executable.
//!
//! Successful records never authorize installation: restored components still verify their
//! imports and reported descriptor on first use. Rejections only avoid redundant preparation.

use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use stravia_vendor_sdk::VendorDescriptor;

use crate::error::LoadError;

const MAX_RECORD_BYTES: u64 = 1024 * 1024;
const MAX_REJECTIONS: usize = 1024;

#[derive(Serialize, Deserialize)]
struct Record {
    host: String,
    descriptor: VendorDescriptor,
}

#[derive(Serialize, Deserialize)]
struct RejectionRecord {
    host: String,
    rejection: Rejection,
}

/// Only errors established without guest execution or external services belong here.
/// Descriptor JSON/validation results are also deterministic contract failures; traps,
/// scheduling deadlines, cache I/O, and cancellation deliberately have no representation.
#[derive(Clone, Serialize, Deserialize)]
pub(super) enum Rejection {
    InvalidComponent(String),
    ForbiddenImport(String),
    IncompatibleComponent(String),
    IncompatibleAbi {
        interface: String,
        required: String,
        available: String,
    },
    RequiresNewerHost {
        interface: String,
        required: String,
        available: String,
    },
    DescriptorJson(String),
    DescriptorInvalid(String),
    CanonicalFormat {
        actual: u32,
        expected: u32,
    },
}

impl Rejection {
    pub(super) fn from_error(error: &LoadError) -> Option<Self> {
        Some(match error {
            LoadError::InvalidComponent(message) => Self::InvalidComponent(message.clone()),
            LoadError::ForbiddenImport(name) => Self::ForbiddenImport(name.clone()),
            LoadError::IncompatibleComponent(message) => {
                Self::IncompatibleComponent(message.clone())
            }
            LoadError::IncompatibleAbi {
                interface,
                required,
                available,
            } => Self::IncompatibleAbi {
                interface: interface.clone(),
                required: required.clone(),
                available: (*available).into(),
            },
            LoadError::RequiresNewerHost {
                interface,
                required,
                available,
            } => Self::RequiresNewerHost {
                interface: interface.clone(),
                required: required.clone(),
                available: (*available).into(),
            },
            LoadError::DescriptorJson(error) => Self::DescriptorJson(error.to_string()),
            LoadError::DescriptorInvalid(message) => Self::DescriptorInvalid(message.clone()),
            LoadError::CanonicalFormat { actual, expected } => Self::CanonicalFormat {
                actual: *actual,
                expected: *expected,
            },
            LoadError::DescriptorExecution(_) | LoadError::CompilationCache(_) => return None,
        })
    }

    pub(super) fn into_error(self) -> Option<LoadError> {
        fn available(value: &str) -> Option<&'static str> {
            match value {
                "1.0.0" => Some("1.0.0"),
                "1.1.0" => Some("1.1.0"),
                "2.0.0" => Some("2.0.0"),
                "unavailable" => Some("unavailable"),
                _ => None,
            }
        }
        Some(match self {
            Self::InvalidComponent(message) => LoadError::InvalidComponent(message),
            Self::ForbiddenImport(name) => LoadError::ForbiddenImport(name),
            Self::IncompatibleComponent(message) => LoadError::IncompatibleComponent(message),
            Self::IncompatibleAbi {
                interface,
                required,
                available: abi,
            } => LoadError::IncompatibleAbi {
                interface,
                required,
                available: available(&abi)?,
            },
            Self::RequiresNewerHost {
                interface,
                required,
                available: abi,
            } => LoadError::RequiresNewerHost {
                interface,
                required,
                available: available(&abi)?,
            },
            Self::DescriptorJson(message) => {
                LoadError::DescriptorJson(<serde_json::Error as serde::de::Error>::custom(message))
            }
            Self::DescriptorInvalid(message) => LoadError::DescriptorInvalid(message),
            Self::CanonicalFormat { actual, expected } => {
                LoadError::CanonicalFormat { actual, expected }
            }
        })
    }
}

/// Bounded, runtime-local cache also works without a persistent cache directory.
#[derive(Default)]
pub(super) struct Rejections(Mutex<VecDeque<([u8; 32], Rejection)>>);

impl Rejections {
    pub(super) fn read(&self, digest: &[u8; 32]) -> Option<LoadError> {
        let entries = self.0.lock().ok()?;
        entries
            .iter()
            .find(|(key, _)| key == digest)?
            .1
            .clone()
            .into_error()
    }

    pub(super) fn insert(&self, digest: [u8; 32], rejection: Rejection) {
        let mut entries = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(index) = entries.iter().position(|(key, _)| *key == digest) {
            entries.remove(index);
        }
        if entries.len() == MAX_REJECTIONS {
            entries.pop_front();
        }
        entries.push_back((digest, rejection));
    }

    pub(super) fn forget(&self, digest: &[u8; 32]) {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|(key, _)| key != digest);
    }
}

pub(super) struct AdmissionRecords {
    directory: PathBuf,
    host: String,
}

impl AdmissionRecords {
    /// If the executable cannot be identified, never trust persistent hints.
    pub(super) fn new(directory: PathBuf) -> Option<Self> {
        Some(Self {
            directory,
            host: host_build()?.to_owned(),
        })
    }

    #[cfg(test)]
    pub(super) fn for_host(directory: PathBuf, host: &str) -> Self {
        Self {
            directory,
            host: host.to_owned(),
        }
    }

    fn path(&self, digest: &[u8; 32]) -> PathBuf {
        self.directory.join(format!(
            "{}.json",
            stravia_runtime_contract::protocol::ir::canonical::hash_hex(digest)
        ))
    }

    fn rejection_path(&self, digest: &[u8; 32]) -> PathBuf {
        self.path(digest).with_extension("rejected.json")
    }

    fn read_record<T: serde::de::DeserializeOwned>(&self, path: &Path) -> Option<T> {
        let file = std::fs::File::open(path).ok()?;
        let metadata = file.metadata().ok()?;
        if !metadata.is_file() || metadata.len() > MAX_RECORD_BYTES {
            return None;
        }
        serde_json::from_reader(io::BufReader::new(file)).ok()
    }

    pub(super) fn read(&self, digest: &[u8; 32]) -> Option<VendorDescriptor> {
        let record: Record = self.read_record(&self.path(digest))?;
        (record.host == self.host).then_some(record.descriptor)
    }

    pub(super) fn read_rejection(&self, digest: &[u8; 32]) -> Option<LoadError> {
        let record: RejectionRecord = self.read_record(&self.rejection_path(digest))?;
        (record.host == self.host)
            .then_some(record.rejection)?
            .into_error()
    }

    pub(super) fn write(&self, digest: &[u8; 32], descriptor: &VendorDescriptor) -> io::Result<()> {
        self.write_record(
            &self.path(digest),
            &Record {
                host: self.host.clone(),
                descriptor: descriptor.clone(),
            },
        )
    }

    pub(super) fn write_rejection(
        &self,
        digest: &[u8; 32],
        rejection: Rejection,
    ) -> io::Result<()> {
        self.write_record(
            &self.rejection_path(digest),
            &RejectionRecord {
                host: self.host.clone(),
                rejection,
            },
        )
    }

    fn write_record(&self, destination: &Path, record: &impl Serialize) -> io::Result<()> {
        create_private_directory(&self.directory)?;
        let bytes = serde_json::to_vec(record).map_err(io::Error::other)?;
        let mut temporary = tempfile::Builder::new()
            .prefix(".admission-")
            .tempfile_in(&self.directory)?;
        temporary.write_all(&bytes)?;
        temporary.as_file().sync_all()?;
        temporary
            .persist(destination)
            .map_err(|error| error.error)?;
        Ok(())
    }

    pub(super) fn forget(&self, digest: &[u8; 32]) -> io::Result<()> {
        remove_if_exists(self.path(digest))
    }

    pub(super) fn forget_rejection(&self, digest: &[u8; 32]) -> io::Result<()> {
        remove_if_exists(self.rejection_path(digest))
    }
}

fn remove_if_exists(path: PathBuf) -> io::Result<()> {
    match std::fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// Hash the actual executable once, not its display version, path, size, or mtime.
/// Equal-size builds and copied timestamps cannot revive an obsolete admission rule.
fn host_build() -> Option<&'static str> {
    static BUILD: LazyLock<Option<String>> = LazyLock::new(|| {
        let mut executable = std::fs::File::open(std::env::current_exe().ok()?).ok()?;
        let mut hasher = Sha256::new();
        let mut buffer = [0_u8; 64 * 1024];
        loop {
            let count = executable.read(&mut buffer).ok()?;
            if count == 0 {
                break;
            }
            hasher.update(&buffer[..count]);
        }
        Some(format!(
            "sha256:{}",
            stravia_runtime_contract::protocol::ir::canonical::hash_hex(&hasher.finalize().into())
        ))
    });
    BUILD.as_deref()
}

fn create_private_directory(directory: &Path) -> io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(directory)
}

/// Decode the canonical lowercase hexadecimal artifact identity.
pub(super) fn decode_digest(hex: &str) -> Option<[u8; 32]> {
    if hex.len() != 64 {
        return None;
    }
    let mut digest = [0_u8; 32];
    let (pairs, _) = hex.as_bytes().as_chunks::<2>();
    for (byte, [high, low]) in digest.iter_mut().zip(pairs) {
        *byte = (nibble(*high)? << 4) | nibble(*low)?;
    }
    Some(digest)
}

fn nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        _ => None,
    }
}
