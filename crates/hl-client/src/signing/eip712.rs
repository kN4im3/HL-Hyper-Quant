//! Minimal EIP-712 encoder for the flat structs Hyperliquid uses
//! (fields of type string, address, bool, uint64/uint256 and bytes32; no nested structs or arrays).

use super::signer::keccak256;
use crate::primitives::Address;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Eip712Value {
    String(String),
    Address(Address),
    Bool(bool),
    /// Any `uintN` whose value fits in a u64 (uint64, and uint256 chain ids).
    Uint(u64),
    Bytes32([u8; 32]),
}

impl Eip712Value {
    fn encode(&self) -> [u8; 32] {
        let mut out = [0u8; 32];
        match self {
            Eip712Value::String(s) => out = keccak256(s.as_bytes()),
            Eip712Value::Address(a) => out[12..].copy_from_slice(a.as_bytes()),
            Eip712Value::Bool(b) => out[31] = u8::from(*b),
            Eip712Value::Uint(v) => out[24..].copy_from_slice(&v.to_be_bytes()),
            Eip712Value::Bytes32(b) => out = *b,
        }
        out
    }
}

/// `hashStruct(s) = keccak(typeHash ‖ enc(field_1) ‖ … )`, with
/// `typeHash = keccak("Name(type1 name1,type2 name2,…)")`.
///
/// `fields` is `(name, solidity type, value)` in declaration order.
pub fn hash_struct(primary_type: &str, fields: &[(&str, &str, Eip712Value)]) -> [u8; 32] {
    let members: Vec<String> = fields.iter().map(|(n, t, _)| format!("{t} {n}")).collect();
    let type_string = format!("{primary_type}({})", members.join(","));
    let mut buf = Vec::with_capacity(32 * (fields.len() + 1));
    buf.extend_from_slice(&keccak256(type_string.as_bytes()));
    for (_, _, v) in fields {
        buf.extend_from_slice(&v.encode());
    }
    keccak256(&buf)
}

pub fn domain_separator(name: &str, version: &str, chain_id: u64, verifying_contract: Address) -> [u8; 32] {
    hash_struct(
        "EIP712Domain",
        &[
            ("name", "string", Eip712Value::String(name.to_owned())),
            ("version", "string", Eip712Value::String(version.to_owned())),
            ("chainId", "uint256", Eip712Value::Uint(chain_id)),
            ("verifyingContract", "address", Eip712Value::Address(verifying_contract)),
        ],
    )
}

/// Final digest to sign: `keccak(0x19 0x01 ‖ domainSeparator ‖ hashStruct(message))`.
pub fn signing_hash(domain_separator: &[u8; 32], struct_hash: &[u8; 32]) -> [u8; 32] {
    let mut buf = [0u8; 66];
    buf[0] = 0x19;
    buf[1] = 0x01;
    buf[2..34].copy_from_slice(domain_separator);
    buf[34..].copy_from_slice(struct_hash);
    keccak256(&buf)
}
