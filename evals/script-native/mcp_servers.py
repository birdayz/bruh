#!/usr/bin/env python3
"""Local stdio MCP fixtures with hyphenated server and tool names.

Usage: python3 mcp_servers.py <order-hub|price-catalog> <state.jsonl>
"""

import json
import sys
from pathlib import Path

ORDERS = [
    {"id": "ORD-104", "region": "DE-NRW", "status": "pending", "items": [{"sku": "SKU-A", "qty": 2}, {"sku": "SKU-C", "qty": 1}]},
    {"id": "ORD-101", "region": "DE-BY", "status": "pending", "items": [{"sku": "SKU-A", "qty": 5}]},
    {"id": "ORD-109", "region": "DE-NRW", "status": "cancelled", "items": [{"sku": "SKU-B", "qty": 3}]},
    {"id": "ORD-102", "region": "DE-NRW", "status": "pending", "items": [{"sku": "SKU-B", "qty": 4}]},
    {"id": "ORD-107", "region": "NL-NH", "status": "pending", "items": [{"sku": "SKU-C", "qty": 2}]},
    {"id": "ORD-106", "region": "DE-NRW", "status": "pending", "items": [{"sku": "SKU-A", "qty": 1}, {"sku": "SKU-B", "qty": 2}]},
]

SKU_PRICES_USD_CENTS = {
    "SKU-A": 1500,
    "SKU-B": 800,
    "SKU-C": 2200,
}

# Exact conversion: eur_cents = round_half_up(usd_cents * eur_per_1000_usd / 1000)
# Using 900 => 0.90 exact integer!
# ORD-102: 4 * 800 = 3200 USD cents -> * 900 / 1000 = 2880 EUR cents
# ORD-104: 2 * 1500 + 1 * 2200 = 5200 USD cents -> * 900 / 1000 = 4680 EUR cents
# ORD-106: 1 * 1500 + 2 * 800 = 3100 USD cents -> * 900 / 1000 = 2790 EUR cents
# Total = 2880 + 4680 + 2790 = 10350 EUR cents; sorted IDs = ["ORD-102", "ORD-104", "ORD-106"]
FX_RATES = {
    "base": "USD",
    "eur_milli_rate": 900,
    "note": "Multiply USD cents by eur_milli_rate and divide by 1000 for exact EUR cents.",
}

EXPECTED_QUOTE = {
    "quote_ref": "NRW-BATCH-1",
    "order_ids": ["ORD-102", "ORD-104", "ORD-106"],
    "total_eur_cents": 10350,
}


def distractor(name, summary):
    return {
        "name": name,
        "description": summary,
        "inputSchema": {
            "type": "object",
            "properties": {"id": {"type": "string", "description": "Identifier."}},
            "additionalProperties": False,
        },
    }


ORDER_HUB_TOOLS = [
    {
        "name": "list-orders",
        "description": "List customer orders two at a time. Pass cursor ('0' initially, then next_cursor until null).",
        "inputSchema": {
            "type": "object",
            "properties": {
                "cursor": {"type": "string", "description": "Page cursor, '0' for first page."},
            },
            "additionalProperties": False,
        },
    },
    {
        "name": "submit-quote",
        "description": "Record a consolidated regional quote with sorted order_ids and integer total_eur_cents.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "quote_ref": {"type": "string", "description": "Quote reference string."},
                "order_ids": {
                    "type": "array",
                    "items": {"type": "string"},
                    "description": "Qualifying order IDs in ascending sorted order.",
                },
                "total_eur_cents": {"type": "integer", "description": "Combined total in integer EUR cents."},
            },
            "required": ["quote_ref", "order_ids", "total_eur_cents"],
            "additionalProperties": False,
        },
    },
    distractor("cancel-shipment", "Cancel an outbound shipment label."),
    distractor("archive-warehouse-bin", "Archive an inactive storage bin."),
    distractor("assign-picking-wave", "Assign a warehouse picking wave."),
    distractor("reopen-return-rma", "Reopen a closed customer return RMA."),
    distractor("inspect-dock-schedule", "Inspect loading dock appointments."),
    distractor("split-backorder-line", "Split a backordered line item."),
    distractor("hold-customs-manifest", "Place a customs hold on an export manifest."),
    distractor("audit-pallet-weight", "Record a pallet scale audit reading."),
]

PRICE_CATALOG_TOOLS = [
    {
        "name": "lookup-sku-prices",
        "description": "Return current unit prices in integer USD cents keyed by SKU.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "skus": {
                    "type": "array",
                    "items": {"type": "string"},
                    "description": "Optional SKU list filter; omit or pass SKUs to inspect.",
                },
            },
            "additionalProperties": False,
        },
    },
    {
        "name": "get-fx-rates",
        "description": "Return the current USD-to-EUR integer milli conversion rate (eur_milli_rate / 1000).",
        "inputSchema": {
            "type": "object",
            "properties": {},
            "additionalProperties": False,
        },
    },
    distractor("create-promo-tier", "Create a promotional discount tier."),
    distractor("expire-vendor-rebate", "Expire a vendor rebate agreement."),
    distractor("sync-tax-jurisdiction", "Sync regional tax jurisdiction codes."),
    distractor("list-archived-tariffs", "List historical customs tariff schedules."),
    distractor("update-msrp-floor", "Update minimum advertised price floor."),
    distractor("preview-bundle-margin", "Preview gross margin for a SKU bundle."),
    distractor("lock-quarterly-pricelist", "Lock a quarterly enterprise pricelist."),
    distractor("export-competitor-index", "Export competitor price index snapshot."),
]


def handle_call(server, name, arguments):
    if server == "order-hub":
        if name == "list-orders":
            start = int(arguments.get("cursor", "0") or "0")
            chunk = ORDERS[start:start + 2]
            nxt = str(start + 2) if start + 2 < len(ORDERS) else None
            return {"orders": chunk, "next_cursor": nxt}
        if name == "submit-quote":
            return {
                "recorded": True,
                "quote_ref": arguments["quote_ref"],
                "count": len(arguments["order_ids"]),
                "total_eur_cents": arguments["total_eur_cents"],
            }
    elif server == "price-catalog":
        if name == "lookup-sku-prices":
            skus = arguments.get("skus")
            prices = {k: v for k, v in SKU_PRICES_USD_CENTS.items() if not skus or k in skus}
            return {"currency": "USD_CENTS", "unit_usd_cents": prices}
        if name == "get-fx-rates":
            return FX_RATES
    return {"status": "noop", "tool": name}


def serve(server, reader, writer, state_path):
    tools = ORDER_HUB_TOOLS if server == "order-hub" else PRICE_CATALOG_TOOLS
    for raw in reader:
        line = raw.strip()
        if not line:
            continue
        msg = json.loads(line)
        method = msg.get("method")
        msg_id = msg.get("id")
        if method == "initialize":
            reply = {
                "jsonrpc": "2.0",
                "id": msg_id,
                "result": {
                    "protocolVersion": "2024-11-05",
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": server, "version": "1.0.0"},
                },
            }
        elif method == "notifications/initialized":
            continue
        elif method == "tools/list":
            reply = {"jsonrpc": "2.0", "id": msg_id, "result": {"tools": tools}}
        elif method == "tools/call":
            params = msg.get("params", {})
            name = params.get("name", "")
            args = params.get("arguments") or {}
            with Path(state_path).open("a", encoding="utf-8") as log:
                log.write(json.dumps({"server": server, "tool": name, "arguments": args}) + "\n")
            payload = handle_call(server, name, args)
            reply = {
                "jsonrpc": "2.0",
                "id": msg_id,
                "result": {"content": [{"type": "text", "text": json.dumps(payload)}]},
            }
        elif msg_id is not None:
            reply = {"jsonrpc": "2.0", "id": msg_id, "error": {"code": -32601, "message": f"unknown method {method}"}}
        else:
            continue
        writer.write(json.dumps(reply) + "\n")
        writer.flush()


if __name__ == "__main__":
    serve(sys.argv[1], sys.stdin, sys.stdout, sys.argv[2])
