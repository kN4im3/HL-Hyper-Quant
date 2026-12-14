"""Generate signing test vectors from the official hyperliquid-python-sdk.

The Rust client must produce byte-identical msgpack, action hashes and signatures.
Regenerate after upgrading the SDK or adding cases:

    python -m venv .venv && .venv/bin/pip install -r tools/requirements.txt
    .venv/bin/python tools/gen_signing_vectors.py > crates/hl-client/tests/vectors/signing.json

Uses a throwaway, publicly known test key. No network access is needed.
"""

import json

import eth_account
import msgpack
from hyperliquid.utils.signing import (
    action_hash,
    float_to_wire,
    order_request_to_order_wire,
    order_wires_to_order_action,
    sign_agent,
    sign_l1_action,
)
from hyperliquid.utils.types import Cloid

PRIVATE_KEY = "0x0123456789012345678901234567890123456789012345678901234567890123"
WALLET = eth_account.Account.from_key(PRIVATE_KEY)
NONCE = 1700000000000
VAULT = "0x1719884eb866cb12b2287399b15f7db5e7d775ea"
CLOID_A = "0x1234567890abcdef1234567890abcdef"
CLOID_B = "0x00000000000000000000000000000001"


def order(asset, is_buy, px, sz, order_type, reduce_only=False, cloid=None):
    req = {"is_buy": is_buy, "limit_px": px, "sz": sz, "reduce_only": reduce_only, "order_type": order_type}
    if cloid:
        req["cloid"] = Cloid(cloid)
    return order_request_to_order_wire(req, asset)


def l1_case(name, action, vault=None, expires_after=None, mainnet=False):
    sig = sign_l1_action(WALLET, action, vault, NONCE, expires_after, mainnet)
    return {
        "name": name,
        "kind": "l1",
        "action": action,
        "nonce": NONCE,
        "vault_address": vault,
        "expires_after": expires_after,
        "mainnet": mainnet,
        "msgpack_hex": msgpack.packb(action).hex(),
        "connection_id": "0x" + action_hash(action, vault, NONCE, expires_after).hex(),
        "signature": sig,
    }


def cases():
    yield l1_case(
        "order_limit_gtc_testnet",
        order_wires_to_order_action([order(0, True, 97000.5, 0.001, {"limit": {"tif": "Gtc"}})]),
    )
    yield l1_case(
        "order_hip3_alo_cloid_reduce_only_mainnet",
        order_wires_to_order_action(
            [order(110003, False, 181.25, 2.5, {"limit": {"tif": "Alo"}}, reduce_only=True, cloid=CLOID_A)]
        ),
        mainnet=True,
    )
    yield l1_case(
        "order_tpsl_group_vault_expires_testnet",
        order_wires_to_order_action(
            [
                order(1, True, 3000, 0.5, {"limit": {"tif": "Ioc"}}),
                order(1, False, 2890, 0.5, {"trigger": {"triggerPx": 2900, "isMarket": True, "tpsl": "sl"}},
                      reduce_only=True),
                order(1, False, 3300, 0.5, {"trigger": {"triggerPx": 3290.5, "isMarket": False, "tpsl": "tp"}},
                      reduce_only=True, cloid=CLOID_B),
            ],
            grouping="normalTpsl",
        ),
        vault=VAULT,
        expires_after=1700000060000,
    )
    yield l1_case(
        "order_spot_small_price_mainnet",
        order_wires_to_order_action([order(10107, True, 0.00012345, 1000, {"limit": {"tif": "Gtc"}})]),
        mainnet=True,
    )
    yield l1_case(
        "order_with_builder_testnet",
        order_wires_to_order_action(
            [order(4, True, 150, 1, {"limit": {"tif": "Gtc"}})],
            builder={"b": "0x8c967e73e7b15087c42a10d344cff4c96d877f1d", "f": 10},
        ),
    )
    yield l1_case(
        "cancel_mainnet",
        {"type": "cancel", "cancels": [{"a": 0, "o": 123456789}, {"a": 110003, "o": 42}]},
        mainnet=True,
    )
    yield l1_case(
        "cancel_by_cloid_vault_testnet",
        {"type": "cancelByCloid", "cancels": [{"asset": 5, "cloid": CLOID_A}]},
        vault=VAULT,
    )
    yield l1_case(
        "batch_modify_mainnet",
        {
            "type": "batchModify",
            "modifies": [
                {"oid": 77738308, "order": order(0, True, 96000, 0.002, {"limit": {"tif": "Alo"}})},
                {"oid": CLOID_B, "order": order(110003, False, 182, 1, {"limit": {"tif": "Gtc"}}, cloid=CLOID_B)},
            ],
        },
        mainnet=True,
    )
    yield l1_case("schedule_cancel_set_testnet", {"type": "scheduleCancel", "time": 1700000010000})
    yield l1_case("schedule_cancel_clear_mainnet", {"type": "scheduleCancel"}, mainnet=True)
    yield l1_case(
        "update_leverage_isolated_mainnet",
        {"type": "updateLeverage", "asset": 110003, "isCross": False, "leverage": 5},
        mainnet=True,
    )

    for name, agent_name, mainnet in [
        ("approve_agent_named_testnet", "hl-quant", False),
        ("approve_agent_unnamed_mainnet", None, True),
    ]:
        action = {
            "type": "approveAgent",
            "agentAddress": "0x8c967e73e7b15087c42a10d344cff4c96d877f1d",
            "agentName": agent_name or "",
            "nonce": NONCE,
        }
        sig = sign_agent(WALLET, action, mainnet)
        yield {
            "name": name,
            "kind": "approve_agent",
            "agent_address": action["agentAddress"],
            "agent_name": agent_name,
            "nonce": NONCE,
            "mainnet": mainnet,
            "signature": sig,
        }


def main():
    wire_inputs = ["1", "1.0", "0.1", "97000.5", "0.00012345", "123456.789", "0.00000001", "1e-05", "2.5e3"]
    out = {
        "private_key": PRIVATE_KEY,
        "address": WALLET.address.lower(),
        "float_to_wire": [{"input": s, "wire": float_to_wire(float(s))} for s in wire_inputs],
        "cases": list(cases()),
    }
    print(json.dumps(out, indent=2))


if __name__ == "__main__":
    main()
