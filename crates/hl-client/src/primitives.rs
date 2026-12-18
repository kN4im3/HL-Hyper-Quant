use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::error::Error;

/// 20-byte EVM address. Displays and serializes as lowercase `0x…` hex.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
pub struct Address(pub [u8; 20]);

impl Address {
    pub const ZERO: Address = Address([0u8; 20]);

    pub fn as_bytes(&self) -> &[u8; 20] {
        &self.0
    }
}

impl fmt::Display for Address {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "0x{}", hex::encode(self.0))
    }
}

impl fmt::Debug for Address {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl FromStr for Address {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let bytes = decode_hex_fixed::<20>(s).ok_or_else(|| Error::InvalidInput(format!("invalid address: {s}")))?;
        Ok(Address(bytes))
    }
}

impl Serialize for Address {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Address {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        s.parse().map_err(serde::de::Error::custom)
    }
}

/// Client order id: 16 bytes, sent as `0x` + 32 hex chars.
///
/// The OMS uses it as the idempotency key: it is chosen before the order is sent, so a
/// timed-out request can be reconciled by cloid without knowing the exchange `oid`.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Cloid(pub [u8; 16]);

impl Cloid {
    pub fn from_u128(v: u128) -> Self {
        Cloid(v.to_be_bytes())
    }

    pub fn as_u128(&self) -> u128 {
        u128::from_be_bytes(self.0)
    }

    pub fn random() -> Self {
        Cloid(rand::random())
    }

    pub fn to_raw(&self) -> String {
        format!("0x{}", hex::encode(self.0))
    }
}

impl fmt::Display for Cloid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_raw())
    }
}

impl fmt::Debug for Cloid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl FromStr for Cloid {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let bytes = decode_hex_fixed::<16>(s)
            .ok_or_else(|| Error::InvalidInput(format!("invalid cloid (need 0x + 32 hex): {s}")))?;
        Ok(Cloid(bytes))
    }
}

impl Serialize for Cloid {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.to_raw())
    }
}

impl<'de> Deserialize<'de> for Cloid {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        s.parse().map_err(serde::de::Error::custom)
    }
}

pub(crate) fn decode_hex_fixed<const N: usize>(s: &str) -> Option<[u8; N]> {
    let s = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")).unwrap_or(s);
    if s.len() != N * 2 {
        return None;
    }
    let mut out = [0u8; N];
    hex::decode_to_slice(s, &mut out).ok()?;
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn address_roundtrip_lowercases() {
        let a: Address = "0x14DC79964DA2C08B23698B3D3CC7CA32193D9955".parse().unwrap();
        assert_eq!(a.to_string(), "0x14dc79964da2c08b23698b3d3cc7ca32193d9955");
        assert!("0x1234".parse::<Address>().is_err());
    }

    #[test]
    fn cloid_format() {
        let c = Cloid::from_u128(1);
        assert_eq!(c.to_raw(), "0x00000000000000000000000000000001");
        assert_eq!(c.to_raw().parse::<Cloid>().unwrap(), c);
        assert!("0x01".parse::<Cloid>().is_err());
    }
}
