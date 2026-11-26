//! Hardware address parsing and normalization.
//!
//! The catalog stores one canonical spelling (lowercase, colon-separated) so
//! that `AA-BB-CC-DD-EE-FF` and `aa:bb:cc:dd:ee:ff` resolve to the same client.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct MacAddress([u8; 6]);

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum MacError {
    #[error("expected six hex octets separated by ':' or '-', or twelve hex digits")]
    Malformed,
    #[error("multicast and all-zero addresses cannot identify a client")]
    NotUnicast,
}

impl MacAddress {
    pub const fn octets(&self) -> [u8; 6] {
        self.0
    }

    /// Accepts colon- or hyphen-separated octets (one separator style per
    /// address) or twelve bare hex digits, in any letter case.
    pub fn parse(input: &str) -> Result<Self, MacError> {
        let bytes = input.as_bytes();
        let mut octets = [0u8; 6];
        match bytes.len() {
            17 => {
                let sep = bytes[2];
                if sep != b':' && sep != b'-' {
                    return Err(MacError::Malformed);
                }
                for (i, octet) in octets.iter_mut().enumerate() {
                    let at = i * 3;
                    if i < 5 && bytes[at + 2] != sep {
                        return Err(MacError::Malformed);
                    }
                    *octet = hex_pair(bytes[at], bytes[at + 1])?;
                }
            }
            12 => {
                for (i, octet) in octets.iter_mut().enumerate() {
                    *octet = hex_pair(bytes[i * 2], bytes[i * 2 + 1])?;
                }
            }
            _ => return Err(MacError::Malformed),
        }
        if octets == [0; 6] || octets[0] & 0x01 == 0x01 {
            return Err(MacError::NotUnicast);
        }
        Ok(Self(octets))
    }
}

fn hex_pair(hi: u8, lo: u8) -> Result<u8, MacError> {
    fn nibble(c: u8) -> Result<u8, MacError> {
        match c {
            b'0'..=b'9' => Ok(c - b'0'),
            b'a'..=b'f' => Ok(c - b'a' + 10),
            b'A'..=b'F' => Ok(c - b'A' + 10),
            _ => Err(MacError::Malformed),
        }
    }
    Ok(nibble(hi)? << 4 | nibble(lo)?)
}

impl FromStr for MacAddress {
    type Err = MacError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl fmt::Display for MacAddress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let [a, b, c, d, e, g] = self.0;
        write!(f, "{a:02x}:{b:02x}:{c:02x}:{d:02x}:{e:02x}:{g:02x}")
    }
}

impl fmt::Debug for MacAddress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "MacAddress({self})")
    }
}

impl Serialize for MacAddress {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for MacAddress {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(d)?;
        Self::parse(&raw).map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_case_and_separators() {
        for input in ["AA:BB:CC:DD:EE:F0", "aa-bb-cc-dd-ee-f0", "AABBCCDDEEF0"] {
            assert_eq!(
                MacAddress::parse(input).unwrap().to_string(),
                "aa:bb:cc:dd:ee:f0"
            );
        }
    }

    #[test]
    fn rejects_malformed() {
        for input in [
            "",
            "aa:bb:cc:dd:ee",
            "aa:bb-cc:dd:ee:f0",
            "aa:bb:cc:dd:ee:fg",
            "aa:bb:cc:dd:ee:f0:",
            "../etc/passwd",
            "aa.bb.cc.dd.ee.f0",
        ] {
            assert_eq!(
                MacAddress::parse(input),
                Err(MacError::Malformed),
                "{input}"
            );
        }
    }

    #[test]
    fn rejects_non_unicast() {
        assert_eq!(
            MacAddress::parse("00:00:00:00:00:00"),
            Err(MacError::NotUnicast)
        );
        assert_eq!(
            MacAddress::parse("ff:ff:ff:ff:ff:ff"),
            Err(MacError::NotUnicast)
        );
        assert_eq!(
            MacAddress::parse("01:00:5e:00:00:01"),
            Err(MacError::NotUnicast)
        );
    }
}
