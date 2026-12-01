//! Network value types: the one CIDR type and the MAC address.

use std::fmt;
use std::net::{IpAddr, Ipv4Addr};
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::ParseError;

/// Why a string is not an IPv4 CIDR range.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PrefixError {
    #[error("{0:?} is not a CIDR range")]
    NotCidr(String),
    #[error("{0:?} is not an IP address")]
    BadAddress(String),
    #[error("{0:?} is not a prefix length")]
    BadLength(String),
    /// SPEC 7.1 leaves IPv6 out of version 1.
    #[error("must be an IPv4 range, got {0:?}")]
    NotIpv4(String),
    #[error("prefix length /{0} exceeds /32")]
    TooLong(u8),
}

/// An IPv4 network in CIDR form, as `private_range` and a user's subnet
/// carry it. This is the one CIDR parser in the workspace (SPEC 6.2).
/// An address with host bits set is allowed, because a guest address is
/// written as `10.100.0.5/24`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Ipv4Prefix {
    pub addr: Ipv4Addr,
    pub bits: u8,
}

impl Ipv4Prefix {
    /// Whether the prefix covers `address`.
    pub fn contains(self, address: Ipv4Addr) -> bool {
        let mask: u32 = match self.bits {
            0 => 0,
            bits @ 1..=32 => u32::MAX << (32 - bits),
            _ => return false,
        };
        (u32::from(address) & mask) == (u32::from(self.addr) & mask)
    }
}

impl fmt::Display for Ipv4Prefix {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.addr, self.bits)
    }
}

impl FromStr for Ipv4Prefix {
    type Err = PrefixError;

    fn from_str(s: &str) -> Result<Self, PrefixError> {
        let (addr_part, bits_part) = s
            .split_once('/')
            .ok_or_else(|| PrefixError::NotCidr(s.to_string()))?;
        let addr: IpAddr = addr_part
            .parse()
            .map_err(|_| PrefixError::BadAddress(addr_part.to_string()))?;
        let bits: u8 = bits_part
            .parse()
            .map_err(|_| PrefixError::BadLength(bits_part.to_string()))?;
        let IpAddr::V4(addr) = addr else {
            return Err(PrefixError::NotIpv4(s.to_string()));
        };
        if bits > 32 {
            return Err(PrefixError::TooLong(bits));
        }
        Ok(Ipv4Prefix { addr, bits })
    }
}

impl<'de> Deserialize<'de> for Ipv4Prefix {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        text.parse().map_err(serde::de::Error::custom)
    }
}

impl Serialize for Ipv4Prefix {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

#[cfg(feature = "sqlite")]
impl rusqlite::types::ToSql for Ipv4Prefix {
    fn to_sql(&self) -> rusqlite::Result<rusqlite::types::ToSqlOutput<'_>> {
        Ok(self.to_string().into())
    }
}

#[cfg(feature = "sqlite")]
impl rusqlite::types::FromSql for Ipv4Prefix {
    fn column_result(value: rusqlite::types::ValueRef<'_>) -> rusqlite::types::FromSqlResult<Self> {
        value
            .as_str()?
            .parse()
            .map_err(|error| rusqlite::types::FromSqlError::Other(Box::new(error)))
    }
}

/// A MAC address, six octets. Text is lower-case and colon-separated.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct MacAddr([u8; 6]);

impl MacAddr {
    pub const fn from_octets(octets: [u8; 6]) -> Self {
        Self(octets)
    }

    pub const fn octets(self) -> [u8; 6] {
        self.0
    }
}

impl fmt::Display for MacAddr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let [a, b, c, d, e, g] = self.0;
        write!(f, "{a:02x}:{b:02x}:{c:02x}:{d:02x}:{e:02x}:{g:02x}")
    }
}

impl FromStr for MacAddr {
    type Err = ParseError;

    /// Six colon-separated hex pairs, either case.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let bad = || ParseError::new("MAC address", s);
        let mut octets = [0u8; 6];
        let mut parts = s.split(':');
        for octet in &mut octets {
            let part = parts.next().ok_or_else(bad)?;
            if part.len() != 2 || !part.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                return Err(bad());
            }
            *octet = u8::from_str_radix(part, 16).map_err(|_| bad())?;
        }
        if parts.next().is_some() {
            return Err(bad());
        }
        Ok(Self(octets))
    }
}

impl Serialize for MacAddr {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for MacAddr {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        text.parse().map_err(serde::de::Error::custom)
    }
}

#[cfg(feature = "sqlite")]
impl rusqlite::types::ToSql for MacAddr {
    fn to_sql(&self) -> rusqlite::Result<rusqlite::types::ToSqlOutput<'_>> {
        Ok(self.to_string().into())
    }
}

#[cfg(feature = "sqlite")]
impl rusqlite::types::FromSql for MacAddr {
    fn column_result(value: rusqlite::types::ValueRef<'_>) -> rusqlite::types::FromSqlResult<Self> {
        value
            .as_str()?
            .parse()
            .map_err(|error| rusqlite::types::FromSqlError::Other(Box::new(error)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefix_parses_and_prints() {
        let prefix: Ipv4Prefix = "10.100.0.0/16".parse().unwrap();
        assert_eq!(prefix.to_string(), "10.100.0.0/16");
        assert!(prefix.contains(Ipv4Addr::new(10, 100, 3, 4)));
        assert!(!prefix.contains(Ipv4Addr::new(10, 101, 0, 1)));
    }

    #[test]
    fn prefix_refusals_are_typed() {
        assert_eq!(
            "10.0.0.0".parse::<Ipv4Prefix>(),
            Err(PrefixError::NotCidr("10.0.0.0".into()))
        );
        assert!(matches!(
            "x/16".parse::<Ipv4Prefix>(),
            Err(PrefixError::BadAddress(_))
        ));
        assert!(matches!(
            "10.0.0.0/x".parse::<Ipv4Prefix>(),
            Err(PrefixError::BadLength(_))
        ));
        assert!(matches!(
            "fd00::/8".parse::<Ipv4Prefix>(),
            Err(PrefixError::NotIpv4(_))
        ));
        assert_eq!(
            "10.0.0.0/33".parse::<Ipv4Prefix>(),
            Err(PrefixError::TooLong(33))
        );
    }

    #[test]
    fn mac_round_trips_and_normalises_case() {
        let mac: MacAddr = "BA:c9:e6:f9:7c:2b".parse().unwrap();
        assert_eq!(mac.to_string(), "ba:c9:e6:f9:7c:2b");
        assert_eq!(mac.octets(), [0xba, 0xc9, 0xe6, 0xf9, 0x7c, 0x2b]);
        assert_eq!(
            serde_json::to_string(&mac).unwrap(),
            "\"ba:c9:e6:f9:7c:2b\""
        );
    }

    #[test]
    fn mac_refuses_other_shapes() {
        for text in [
            "",
            "ba:c9:e6:f9:7c",
            "ba:c9:e6:f9:7c:2b:00",
            "ba-c9-e6-f9-7c-2b",
            "ba:c9:e6:f9:7c:zz",
            "a:c9:e6:f9:7c:2b",
        ] {
            assert!(text.parse::<MacAddr>().is_err(), "{text}");
        }
    }
}
