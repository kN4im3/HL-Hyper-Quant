//! Byte-for-byte compatibility with the official Python SDK.
//!
//! `tests/vectors/signing.json` is produced by `tools/gen_signing_vectors.py`. Each case is
//! rebuilt here from the Rust types, then the JSON wire form, msgpack bytes, action hash
//! (connectionId) and signature must all match. A mismatch means the exchange would reject
//! our signatures.

#![allow(clippy::unwrap_used)]

use std::str::FromStr;

use hl_client::signing::{Eip712Value, action_hash, sign_l1_action, sign_user_signed_action};
use hl_client::types::exchange::{
    Action, BatchModify, BuilderInfo, BulkCancel, BulkCancelByCloid, BulkOrder, CancelByCloidWire, CancelWire,
    Grouping, ModifyWire, OidOrCloid, OrderRequest, OrderType, ScheduleCancel, Tif, Tpsl, UpdateLeverage,
};
use hl_client::wire::decimal_to_wire;
use hl_client::{Address, Cloid, Decimal, PrivateKeySigner};
use serde_json::Value;

const CLOID_A: &str = "0x1234567890abcdef1234567890abcdef";
const CLOID_B: &str = "0x00000000000000000000000000000001";

fn vectors() -> Value {
    serde_json::from_str(include_str!("vectors/signing.json")).unwrap()
}

fn d(s: &str) -> Decimal {
    Decimal::from_str(s).unwrap()
}

fn cloid(s: &str) -> Cloid {
    s.parse().unwrap()
}

fn limit(asset: u32, is_buy: bool, px: &str, sz: &str, tif: Tif) -> OrderRequest {
    OrderRequest::limit(asset, is_buy, d(px), d(sz), tif)
}

fn trigger(
    asset: u32,
    is_buy: bool,
    px: &str,
    sz: &str,
    trigger_px: &str,
    is_market: bool,
    tpsl: Tpsl,
) -> OrderRequest {
    OrderRequest {
        asset,
        is_buy,
        limit_px: d(px),
        sz: d(sz),
        reduce_only: true,
        order_type: OrderType::Trigger { trigger_px: d(trigger_px), is_market, tpsl },
        cloid: None,
    }
}

fn orders(reqs: &[OrderRequest], grouping: Grouping, builder: Option<BuilderInfo>) -> Action {
    Action::Order(BulkOrder { orders: reqs.iter().map(|o| o.to_wire().unwrap()).collect(), grouping, builder })
}

/// The Rust-side construction of every L1 case in the vector file.
fn build_l1(name: &str) -> Action {
    match name {
        "order_limit_gtc_testnet" => orders(&[limit(0, true, "97000.5", "0.001", Tif::Gtc)], Grouping::Na, None),
        "order_hip3_alo_cloid_reduce_only_mainnet" => orders(
            &[limit(110003, false, "181.25", "2.5", Tif::Alo).reduce_only(true).with_cloid(cloid(CLOID_A))],
            Grouping::Na,
            None,
        ),
        "order_tpsl_group_vault_expires_testnet" => orders(
            &[
                limit(1, true, "3000", "0.5", Tif::Ioc),
                trigger(1, false, "2890", "0.5", "2900", true, Tpsl::Sl),
                trigger(1, false, "3300", "0.5", "3290.5", false, Tpsl::Tp).with_cloid(cloid(CLOID_B)),
            ],
            Grouping::NormalTpsl,
            None,
        ),
        "order_spot_small_price_mainnet" => {
            orders(&[limit(10107, true, "0.00012345", "1000", Tif::Gtc)], Grouping::Na, None)
        }
        "order_with_builder_testnet" => orders(
            &[limit(4, true, "150", "1", Tif::Gtc)],
            Grouping::Na,
            Some(BuilderInfo { b: "0x8c967e73e7b15087c42a10d344cff4c96d877f1d".into(), f: 10 }),
        ),
        "cancel_mainnet" => Action::Cancel(BulkCancel {
            cancels: vec![CancelWire { a: 0, o: 123456789 }, CancelWire { a: 110003, o: 42 }],
        }),
        "cancel_by_cloid_vault_testnet" => Action::CancelByCloid(BulkCancelByCloid {
            cancels: vec![CancelByCloidWire { asset: 5, cloid: cloid(CLOID_A) }],
        }),
        "batch_modify_mainnet" => Action::BatchModify(BatchModify {
            modifies: vec![
                ModifyWire {
                    oid: OidOrCloid::Oid(77738308),
                    order: limit(0, true, "96000", "0.002", Tif::Alo).to_wire().unwrap(),
                },
                ModifyWire {
                    oid: OidOrCloid::Cloid(cloid(CLOID_B)),
                    order: limit(110003, false, "182", "1", Tif::Gtc).with_cloid(cloid(CLOID_B)).to_wire().unwrap(),
                },
            ],
        }),
        "schedule_cancel_set_testnet" => Action::ScheduleCancel(ScheduleCancel { time: Some(1700000010000) }),
        "schedule_cancel_clear_mainnet" => Action::ScheduleCancel(ScheduleCancel { time: None }),
        "update_leverage_isolated_mainnet" => {
            Action::UpdateLeverage(UpdateLeverage { asset: 110003, is_cross: false, leverage: 5 })
        }
        other => panic!("no Rust construction for vector case {other}"),
    }
}

fn opt_address(v: &Value) -> Option<Address> {
    v.as_str().map(|s| s.parse().unwrap())
}

#[test]
fn signer_address_matches() {
    let v = vectors();
    let signer = PrivateKeySigner::from_hex(v["private_key"].as_str().unwrap()).unwrap();
    assert_eq!(signer.address().to_string(), v["address"].as_str().unwrap());
}

#[test]
fn float_to_wire_matches() {
    for case in vectors()["float_to_wire"].as_array().unwrap() {
        let input = case["input"].as_str().unwrap();
        // Python parses scientific notation via float(); Decimal needs from_scientific.
        let x = Decimal::from_str(input).or_else(|_| Decimal::from_scientific(input)).unwrap();
        assert_eq!(decimal_to_wire(x).unwrap(), case["wire"].as_str().unwrap(), "input {input}");
    }
}

#[test]
fn l1_actions_match_python_sdk() {
    let v = vectors();
    let signer = PrivateKeySigner::from_hex(v["private_key"].as_str().unwrap()).unwrap();
    let mut checked = 0;

    for case in v["cases"].as_array().unwrap().iter().filter(|c| c["kind"] == "l1") {
        let name = case["name"].as_str().unwrap();
        let action = build_l1(name);
        let nonce = case["nonce"].as_u64().unwrap();
        let vault = opt_address(&case["vault_address"]);
        let expires = case["expires_after"].as_u64();
        let mainnet = case["mainnet"].as_bool().unwrap();

        assert_eq!(serde_json::to_value(&action).unwrap(), case["action"], "{name}: JSON wire form");
        assert_eq!(
            hex::encode(rmp_serde::to_vec_named(&action).unwrap()),
            case["msgpack_hex"].as_str().unwrap(),
            "{name}: msgpack bytes"
        );
        let hash = action_hash(&action, vault, nonce, expires).unwrap();
        assert_eq!(format!("0x{}", hex::encode(hash)), case["connection_id"].as_str().unwrap(), "{name}: hash");

        let sig = sign_l1_action(&signer, &action, vault, nonce, expires, mainnet).unwrap();
        assert_eq!(serde_json::to_value(&sig).unwrap(), case["signature"], "{name}: signature");
        checked += 1;
    }
    assert_eq!(checked, 11, "every L1 vector must be checked");
}

#[test]
fn approve_agent_matches_python_sdk() {
    let v = vectors();
    let signer = PrivateKeySigner::from_hex(v["private_key"].as_str().unwrap()).unwrap();
    let mut checked = 0;

    for case in v["cases"].as_array().unwrap().iter().filter(|c| c["kind"] == "approve_agent") {
        let mainnet = case["mainnet"].as_bool().unwrap();
        let sig = sign_user_signed_action(
            &signer,
            "HyperliquidTransaction:ApproveAgent",
            &[
                ("hyperliquidChain", "string", Eip712Value::String(if mainnet { "Mainnet" } else { "Testnet" }.into())),
                (
                    "agentAddress",
                    "address",
                    Eip712Value::Address(case["agent_address"].as_str().unwrap().parse().unwrap()),
                ),
                ("agentName", "string", Eip712Value::String(case["agent_name"].as_str().unwrap_or("").into())),
                ("nonce", "uint64", Eip712Value::Uint(case["nonce"].as_u64().unwrap())),
            ],
        )
        .unwrap();
        assert_eq!(serde_json::to_value(&sig).unwrap(), case["signature"], "{}", case["name"]);
        checked += 1;
    }
    assert_eq!(checked, 2);
}
