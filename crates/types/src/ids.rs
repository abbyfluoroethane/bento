//! Typed identifiers. Each parses at the edge and keeps its type inside.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::ParseError;

/// The key of an instance: a UUID, written hyphenated and lower case. The
/// name is a label that can change (SPEC 10.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct InstanceId(uuid::Uuid);

impl InstanceId {
    /// A fresh random id.
    pub fn random() -> Self {
        Self(uuid::Uuid::new_v4())
    }

    /// An id from its 16 raw bytes, as libvirt reports a domain UUID.
    pub const fn from_bytes(bytes: [u8; 16]) -> Self {
        Self(uuid::Uuid::from_bytes(bytes))
    }

    /// An id from a number, for fixtures.
    pub const fn from_u128(value: u128) -> Self {
        Self(uuid::Uuid::from_u128(value))
    }
}

impl fmt::Display for InstanceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0.hyphenated(), f)
    }
}

impl FromStr for InstanceId {
    type Err = ParseError;

    /// Only the 36-character hyphenated form; the other spellings a UUID
    /// library takes never reach SQLite or the wire.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if s.len() != 36 {
            return Err(ParseError::new("instance id", s));
        }
        uuid::Uuid::parse_str(s)
            .map(Self)
            .map_err(|_| ParseError::new("instance id", s))
    }
}

impl Serialize for InstanceId {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for InstanceId {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        text.parse().map_err(serde::de::Error::custom)
    }
}

#[cfg(feature = "sqlite")]
impl rusqlite::types::ToSql for InstanceId {
    fn to_sql(&self) -> rusqlite::Result<rusqlite::types::ToSqlOutput<'_>> {
        Ok(self.to_string().into())
    }
}

#[cfg(feature = "sqlite")]
impl rusqlite::types::FromSql for InstanceId {
    fn column_result(value: rusqlite::types::ValueRef<'_>) -> rusqlite::types::FromSqlResult<Self> {
        value
            .as_str()?
            .parse()
            .map_err(|error| rusqlite::types::FromSqlError::Other(Box::new(error)))
    }
}

macro_rules! integer_id {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
        #[serde(transparent)]
        pub struct $name(pub i64);

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                fmt::Display::fmt(&self.0, f)
            }
        }

        impl FromStr for $name {
            type Err = ParseError;

            fn from_str(s: &str) -> Result<Self, Self::Err> {
                s.parse()
                    .map(Self)
                    .map_err(|_| ParseError::new(stringify!($name), s))
            }
        }

        impl From<i64> for $name {
            fn from(value: i64) -> Self {
                Self(value)
            }
        }

        #[cfg(feature = "sqlite")]
        impl rusqlite::types::ToSql for $name {
            fn to_sql(&self) -> rusqlite::Result<rusqlite::types::ToSqlOutput<'_>> {
                self.0.to_sql()
            }
        }

        #[cfg(feature = "sqlite")]
        impl rusqlite::types::FromSql for $name {
            fn column_result(
                value: rusqlite::types::ValueRef<'_>,
            ) -> rusqlite::types::FromSqlResult<Self> {
                i64::column_result(value).map(Self)
            }
        }
    };
}

integer_id!(
    /// The key of a host (SPEC 16.1).
    HostId
);
integer_id!(
    /// The key of a user (SPEC 16.1).
    UserId
);

/// One runner slot: a subprefix of every user `/24`, numbered from 0
/// (SPEC 9.2). At most 8 exist, so it is a small integer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SlotNumber(pub u32);

impl SlotNumber {
    pub const fn get(self) -> u32 {
        self.0
    }
}

impl fmt::Display for SlotNumber {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, f)
    }
}

impl FromStr for SlotNumber {
    type Err = ParseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        s.parse()
            .map(Self)
            .map_err(|_| ParseError::new("slot number", s))
    }
}

impl From<u32> for SlotNumber {
    fn from(value: u32) -> Self {
        Self(value)
    }
}

#[cfg(feature = "sqlite")]
impl rusqlite::types::ToSql for SlotNumber {
    fn to_sql(&self) -> rusqlite::Result<rusqlite::types::ToSqlOutput<'_>> {
        Ok(i64::from(self.0).into())
    }
}

#[cfg(feature = "sqlite")]
impl rusqlite::types::FromSql for SlotNumber {
    fn column_result(value: rusqlite::types::ValueRef<'_>) -> rusqlite::types::FromSqlResult<Self> {
        let number = i64::column_result(value)?;
        u32::try_from(number)
            .map(Self)
            .map_err(|_| rusqlite::types::FromSqlError::OutOfRange(number))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slot_number_is_a_plain_integer_on_the_wire() {
        assert_eq!(serde_json::to_string(&SlotNumber(3)).unwrap(), "3");
        assert_eq!("3".parse::<SlotNumber>().unwrap(), SlotNumber(3));
        assert!("-1".parse::<SlotNumber>().is_err());
    }

    #[test]
    fn instance_id_is_hyphenated_lower_case_text() {
        let text = "8f9c3a1e-2b4d-4e6f-8a9b-0c1d2e3f4a5b";
        let id: InstanceId = text.parse().unwrap();
        assert_eq!(id.to_string(), text);
        assert_eq!(serde_json::to_string(&id).unwrap(), format!("\"{text}\""));
        assert_eq!(
            serde_json::from_str::<InstanceId>(&format!("\"{text}\"")).unwrap(),
            id
        );
        assert_eq!(InstanceId::random().to_string().len(), 36);
    }

    #[test]
    fn instance_id_from_bytes_is_the_canonical_form() {
        let id = InstanceId::from_bytes([
            0x6d, 0x1e, 0x0f, 0x1c, 0x9a, 0x3b, 0x4f, 0x6e, 0x8a, 0x2d, 0x3c, 0x5b, 0x7e, 0x9f,
            0x1a, 0x2b,
        ]);
        assert_eq!(id.to_string(), "6d1e0f1c-9a3b-4f6e-8a2d-3c5b7e9f1a2b");
    }

    #[test]
    fn instance_id_refuses_other_shapes() {
        for text in [
            "",
            "u",
            "8f9c3a1e2b4d4e6f8a9b0c1d2e3f4a5b",
            "{8f9c3a1e-2b4d-4e6f-8a9b-0c1d2e3f4a5b}",
            "urn:uuid:8f9c3a1e-2b4d-4e6f-8a9b-0c1d2e3f4a5b",
        ] {
            assert_eq!(text.parse::<InstanceId>().unwrap_err().kind, "instance id");
        }
    }

    #[test]
    fn integer_ids_keep_their_number_on_the_wire() {
        assert_eq!(serde_json::to_string(&HostId(7)).unwrap(), "7");
        assert_eq!(serde_json::from_str::<UserId>("3").unwrap(), UserId(3));
        assert_eq!("12".parse::<UserId>().unwrap(), UserId(12));
        assert!("x".parse::<HostId>().is_err());
    }
}
