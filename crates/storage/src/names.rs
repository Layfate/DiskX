//! Validated names for the objects Diskora owns.
//!
//! The helper only ever touches LVM volumes and LIO objects whose names start
//! with [`OWNED_PREFIX`]. Every name crossing the helper socket is parsed into
//! one of these types first, so a malformed or foreign name is rejected before
//! any command line or configfs path is built from it.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// Prefix of every Diskora-owned LVM volume and LIO storage object.
pub const OWNED_PREFIX: &str = "dsk-";
const MAX_OWNED_NAME: usize = 64;
/// RFC 3720: an iSCSI name is at most 223 bytes.
const MAX_IQN: usize = 223;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum NameError {
    #[error("{0:?} is not a Diskora-owned name (dsk- followed by up to 60 of a-z, 0-9, '-')")]
    NotOwned(String),
    #[error("{0:?} is not an iSCSI qualified name (iqn.YYYY-MM.<reversed domain>[:<id>])")]
    Iqn(String),
    #[error("CHAP user names are 1-64 of A-Z, a-z, 0-9, '.', '-', '_', ':'")]
    ChapUser,
    #[error("CHAP secrets are 12-16 letters and digits")]
    ChapSecret,
}

fn owned_name_ok(s: &str) -> bool {
    let Some(rest) = s.strip_prefix(OWNED_PREFIX) else {
        return false;
    };
    s.len() <= MAX_OWNED_NAME
        && !rest.is_empty()
        && rest
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        && !rest.ends_with('-')
        && rest
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

macro_rules! owned_name {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        #[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub struct $name(String);

        impl $name {
            pub fn parse(s: &str) -> Result<Self, NameError> {
                if owned_name_ok(s) {
                    Ok(Self(s.to_owned()))
                } else {
                    Err(NameError::NotOwned(s.to_owned()))
                }
            }

            /// Builds `dsk-<kind>-<id>`; `id` is typically a UUID's simple
            /// (hyphenless) form.
            pub fn derived(kind: &str, id: &str) -> Result<Self, NameError> {
                Self::parse(&format!("{OWNED_PREFIX}{kind}-{id}"))
            }

            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }

        impl FromStr for $name {
            type Err = NameError;
            fn from_str(s: &str) -> Result<Self, Self::Err> {
                Self::parse(s)
            }
        }

        impl Serialize for $name {
            fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                s.serialize_str(&self.0)
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                let s = String::deserialize(d)?;
                Self::parse(&s).map_err(serde::de::Error::custom)
            }
        }
    };
}

owned_name!(
    /// A thin volume in the approved pool: `dsk-...`.
    VolumeName
);
owned_name!(
    /// An LIO export (backstore and target IQN suffix): `dsk-...`.
    TargetName
);

/// An iSCSI qualified name, normalized to lowercase.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Iqn(String);

impl Iqn {
    pub fn parse(s: &str) -> Result<Self, NameError> {
        let lower = s.to_ascii_lowercase();
        if iqn_ok(&lower) {
            Ok(Self(lower))
        } else {
            Err(NameError::Iqn(s.to_owned()))
        }
    }

    /// `prefix:suffix`, where `prefix` is a bare `iqn.YYYY-MM.domain`.
    pub fn with_suffix(prefix: &IqnPrefix, suffix: &str) -> Result<Self, NameError> {
        Self::parse(&format!("{}:{suffix}", prefix.0))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// `iqn.YYYY-MM.<reversed domain>` with no `:<id>` part.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IqnPrefix(String);

impl IqnPrefix {
    pub fn parse(s: &str) -> Result<Self, NameError> {
        let lower = s.to_ascii_lowercase();
        if iqn_ok(&lower) && !lower.contains(':') && lower.len() <= 128 {
            Ok(Self(lower))
        } else {
            Err(NameError::Iqn(s.to_owned()))
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

fn iqn_ok(s: &str) -> bool {
    if s.len() > MAX_IQN {
        return false;
    }
    let Some(rest) = s.strip_prefix("iqn.") else {
        return false;
    };
    let b = rest.as_bytes();
    // YYYY-MM.
    if b.len() < 9
        || !b[..4].iter().all(u8::is_ascii_digit)
        || b[4] != b'-'
        || !b[5..7].iter().all(u8::is_ascii_digit)
        || b[7] != b'.'
    {
        return false;
    }
    let (authority, id) = match rest[8..].split_once(':') {
        Some((a, i)) => (a, Some(i)),
        None => (&rest[8..], None),
    };
    let authority_ok = !authority.is_empty()
        && !authority.starts_with('.')
        && !authority.ends_with('.')
        && authority
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'.' || c == b'-');
    let id_ok = id.is_none_or(|i| {
        !i.is_empty()
            && i.bytes().all(|c| {
                c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'.' | b'-' | b':')
            })
    });
    authority_ok && id_ok
}

impl fmt::Display for Iqn {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl fmt::Display for IqnPrefix {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for Iqn {
    type Err = NameError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl Serialize for Iqn {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for Iqn {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        Self::parse(&s).map_err(serde::de::Error::custom)
    }
}

impl<'de> Deserialize<'de> for IqnPrefix {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        Self::parse(&s).map_err(serde::de::Error::custom)
    }
}

/// One-way CHAP credentials for a single initiator. The secret is printable
/// only through [`ChapCredentials::secret`]; `Debug` redacts it.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "RawChap")]
pub struct ChapCredentials {
    user: String,
    secret: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawChap {
    user: String,
    secret: String,
}

impl TryFrom<RawChap> for ChapCredentials {
    type Error = NameError;
    fn try_from(raw: RawChap) -> Result<Self, Self::Error> {
        Self::new(raw.user, raw.secret)
    }
}

impl ChapCredentials {
    pub fn new(user: impl Into<String>, secret: impl Into<String>) -> Result<Self, NameError> {
        let (user, secret) = (user.into(), secret.into());
        let user_ok = (1..=64).contains(&user.len())
            && user
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b':'));
        if !user_ok {
            return Err(NameError::ChapUser);
        }
        if !(12..=16).contains(&secret.len()) || !secret.bytes().all(|b| b.is_ascii_alphanumeric())
        {
            return Err(NameError::ChapSecret);
        }
        Ok(Self { user, secret })
    }

    pub fn user(&self) -> &str {
        &self.user
    }

    pub fn secret(&self) -> &str {
        &self.secret
    }
}

impl fmt::Debug for ChapCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ChapCredentials")
            .field("user", &self.user)
            .field("secret", &"<redacted>")
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owned_names() {
        for ok in ["dsk-a", "dsk-i-0123abcd", "dsk-s-9f-2"] {
            assert!(VolumeName::parse(ok).is_ok(), "{ok}");
        }
        for bad in [
            "",
            "dsk-",
            "dsk--a",
            "dsk-a-",
            "DSK-a",
            "dsk-A",
            "root",
            "dsk-a/../b",
            "dsk-a b",
            "dsk-a_b",
            &format!("dsk-{}", "a".repeat(61)),
        ] {
            assert!(VolumeName::parse(bad).is_err(), "{bad:?}");
        }
        assert_eq!(
            TargetName::derived("s", "abc").unwrap().as_str(),
            "dsk-s-abc"
        );
    }

    #[test]
    fn iqns() {
        let prefix = IqnPrefix::parse("iqn.2026-11.invalid.diskora").unwrap();
        let iqn = Iqn::with_suffix(&prefix, "client-1234").unwrap();
        assert_eq!(iqn.as_str(), "iqn.2026-11.invalid.diskora:client-1234");
        assert_eq!(
            Iqn::parse("IQN.1991-05.COM.Microsoft:Host")
                .unwrap()
                .as_str(),
            "iqn.1991-05.com.microsoft:host"
        );
        for bad in [
            "iqn.2026-11.",
            "iqn.26-11.x",
            "iqn.2026-11.x:",
            "iqn.2026-11.x:a b",
            "eui.0123",
            "iqn.2026-11.x:a\nset",
        ] {
            assert!(Iqn::parse(bad).is_err(), "{bad:?}");
        }
        assert!(IqnPrefix::parse("iqn.2026-11.x:y").is_err());
    }

    #[test]
    fn chap() {
        assert!(ChapCredentials::new("dsk-1", "abcdefghijkl").is_ok());
        assert!(ChapCredentials::new("dsk-1", "short").is_err());
        assert!(ChapCredentials::new("dsk-1", "abcdefghijk\nl").is_err());
        assert!(ChapCredentials::new("", "abcdefghijkl").is_err());
        let c = ChapCredentials::new("u", "abcdefghijklmnop").unwrap();
        assert!(!format!("{c:?}").contains("abcdef"));
        let parsed: Result<ChapCredentials, _> =
            serde_json::from_str(r#"{"user":"u","secret":"x"}"#);
        assert!(parsed.is_err());
    }
}
