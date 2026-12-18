//! Extension protocol version and compatibility rules.

use std::fmt;

use serde::{Deserialize, Serialize};

/// Major API generation. Incompatible wire or semantic changes increment this.
pub const API_MAJOR: u16 = 1;
/// Minor API revision. Only backwards-compatible additive changes increment this.
pub const API_MINOR: u16 = 0;

/// Version of the host/extension messaging interface.
///
/// Compatibility is intentionally one-way: an extension declares the interface
/// version it was written against, and a host accepts it when:
///
/// 1. the major versions are equal, and
/// 2. the extension's minor version is not newer than the host's minor version.
///
/// A newer host minor may add optional fields, capabilities and commands. Older
/// extensions ignore unknown fields, and unknown capabilities remain rejected
/// at declaration time rather than silently downgraded.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct ProtocolVersion {
    pub major: u16,
    pub minor: u16,
}

impl ProtocolVersion {
    /// Version implemented by this crate.
    pub const CURRENT: Self = Self {
        major: API_MAJOR,
        minor: API_MINOR,
    };

    pub const fn new(major: u16, minor: u16) -> Self {
        Self { major, minor }
    }

    /// Check an extension version against the host version.
    pub fn ensure_compatible(self, host: Self) -> Result<(), ProtocolIncompatibility> {
        if self.major != host.major {
            return Err(ProtocolIncompatibility::Major {
                extension: self.major,
                host: host.major,
            });
        }
        if self.minor > host.minor {
            return Err(ProtocolIncompatibility::Minor {
                extension: self.minor,
                host: host.minor,
            });
        }
        Ok(())
    }

    pub fn is_compatible_with(self, host: Self) -> bool {
        self.ensure_compatible(host).is_ok()
    }
}

impl fmt::Display for ProtocolVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}", self.major, self.minor)
    }
}

/// Why an extension protocol version cannot be used by a host.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProtocolIncompatibility {
    /// Major versions must match exactly.
    Major { extension: u16, host: u16 },
    /// The extension requires semantics added after the host's minor version.
    Minor { extension: u16, host: u16 },
}

impl fmt::Display for ProtocolIncompatibility {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ProtocolIncompatibility::Major { extension, host } => write!(
                f,
                "protocol major version mismatch: extension requires {extension}, host implements {host}"
            ),
            ProtocolIncompatibility::Minor { extension, host } => write!(
                f,
                "extension requires protocol minor version {extension}, but host implements only {host}"
            ),
        }
    }
}

impl std::error::Error for ProtocolIncompatibility {}
