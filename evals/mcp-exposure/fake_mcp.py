"""A fake stdio MCP server over the deterministic data in data.py.

    python3 fake_mcp.py <crm|billing|tickets|chat|hr|inventory> <state.jsonl>

Writes (comments, messages, ...) are appended to the state file so the grader
can check side effects. Servers answer in different, realistic styles:
crm/billing/hr/inventory declare output schemas and send structuredContent,
tickets returns JSON as text without a schema, chat returns plain text.
"""

import json
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).parent))
import data  # noqa: E402

SERVER, STATE = (sys.argv[1], Path(sys.argv[2])) if __name__ == "__main__" else (None, None)


class ToolError(Exception):
    pass


def record(action, **fields):
    with STATE.open("a") as f:
        f.write(json.dumps({"server": SERVER, "action": action, **fields}) + "\n")


def obj(props, required=()):
    return {"type": "object", "properties": props, "required": list(required), "additionalProperties": False}


S, I, B = {"type": "string"}, {"type": "integer"}, {"type": "boolean"}

# ---- crm ------------------------------------------------------------------------

CUSTOMER_ROW = obj({"id": I, "name": S, "city": S, "plan": S}, ["id", "name", "city", "plan"])


def crm_list_customers(query=None, limit=10, cursor=None):
    rows = [c for c in data.CUSTOMERS if not query or query.lower() in c["name"].lower()]
    start = int(cursor or 0)
    limit = max(1, min(int(limit), 10))
    page = rows[start:start + limit]
    nxt = start + limit if start + limit < len(rows) else None
    return {"customers": [{k: c[k] for k in ("id", "name", "city", "plan")} for c in page],
            "next_cursor": None if nxt is None else str(nxt), "total": len(rows)}


def crm_get_customer(customer_id):
    c = data.customer(int(customer_id))
    if c is None:
        raise ToolError(f"customer {customer_id} not found")
    if c["status"] == "archived":
        raise ToolError(f"customer {customer_id} is archived; archived customers cannot be read")
    return dict(c)


def crm_get_customer_contacts(customer_id):
    crm_get_customer(customer_id)
    return {"customer_id": int(customer_id), "contacts": data.CONTACTS[int(customer_id)]}


def crm_list_account_managers():
    return {"managers": sorted({c["account_manager"] for c in data.CUSTOMERS})}


def crm_update_customer_note(customer_id, note):
    crm_get_customer(customer_id)
    record("customer_note", customer_id=int(customer_id), note=note)
    return {"customer_id": int(customer_id), "saved": True}


# ---- billing ----------------------------------------------------------------------

INVOICE = obj({"id": I, "customer_id": I, "amount": {"type": "number"}, "currency": S, "status": S, "due_date": S},
              ["id", "customer_id", "amount", "currency", "status", "due_date"])


def billing_list_invoices(customer_id, status=None):
    rows = [i for i in data.INVOICES if i["customer_id"] == int(customer_id) and (not status or i["status"] == status)]
    return {"invoices": rows}


def billing_get_invoice(invoice_id):
    i = next((i for i in data.INVOICES if i["id"] == int(invoice_id)), None)
    if i is None:
        raise ToolError(f"invoice {invoice_id} not found")
    return i


def billing_get_exchange_rate(source, target):
    rate = data.RATES.get((source.upper(), target.upper()))
    if rate is None:
        raise ToolError(f"no rate for {source}->{target}")
    return {"source": source.upper(), "target": target.upper(), "rate": rate}


def billing_send_reminder(invoice_id):
    billing_get_invoice(invoice_id)
    record("reminder", invoice_id=int(invoice_id))
    return {"invoice_id": int(invoice_id), "sent": True}


# ---- tickets (JSON as text, no schemas) --------------------------------------------

PAGE = 25


def tickets_search_tickets(query=None, status=None, priority=None, customer_id=None, page=1):
    rows = [t for t in data.TICKETS
            if (not query or query.lower() in (t["subject"] + " " + t["description"]).lower())
            and (not status or t["status"] == status)
            and (not priority or t["priority"] == priority)
            and (customer_id is None or t["customer_id"] == int(customer_id))]
    page = max(1, int(page))
    chunk = rows[(page - 1) * PAGE: page * PAGE]
    return json.dumps({"tickets": chunk, "page": page, "has_more": page * PAGE < len(rows), "total": len(rows)}, indent=2)


def tickets_get_ticket(ticket_id):
    t = next((t for t in data.TICKETS if t["id"] == int(ticket_id)), None)
    if t is None:
        raise ToolError(f"ticket {ticket_id} not found")
    return json.dumps(t, indent=2)


def tickets_add_comment(ticket_id, text):
    tickets_get_ticket(ticket_id)
    record("comment", ticket_id=int(ticket_id), text=text)
    return json.dumps({"ticket_id": int(ticket_id), "comment_added": True})


def tickets_set_status(ticket_id, status):
    tickets_get_ticket(ticket_id)
    record("status", ticket_id=int(ticket_id), status=status)
    return json.dumps({"ticket_id": int(ticket_id), "status": status})


# ---- chat (plain text) -------------------------------------------------------------

def chat_list_channels():
    return "\n".join(f"#{c}" for c in data.CHANNELS)


def chat_post_message(channel, text):
    name = channel.lstrip("#")
    if name not in data.CHANNELS:
        raise ToolError(f"unknown channel #{name}")
    record("message", channel=name, text=text)
    return f"Posted to #{name}."


def chat_read_messages(channel, limit=20):
    return f"#{channel.lstrip('#')} has no recent messages."


# ---- hr / inventory (distractors) --------------------------------------------------

def hr_list_employees(team=None):
    return {"employees": [e for e in data.EMPLOYEES if not team or e["team"] == team]}


def hr_get_employee(employee_id):
    e = next((e for e in data.EMPLOYEES if e["id"] == int(employee_id)), None)
    if e is None:
        raise ToolError(f"employee {employee_id} not found")
    return e


def hr_list_time_off(employee_id):
    return {"employee_id": int(employee_id), "time_off": []}


def hr_request_time_off(employee_id, start, end):
    record("time_off", employee_id=int(employee_id), start=start, end=end)
    return {"requested": True}


def inventory_list_products():
    return {"products": [{"sku": p["sku"], "name": p["name"]} for p in data.PRODUCTS]}


def inventory_get_stock(sku):
    p = next((p for p in data.PRODUCTS if p["sku"] == sku), None)
    if p is None:
        raise ToolError(f"unknown sku {sku}")
    return {"sku": sku, "stock": p["stock"]}


def inventory_reserve_stock(sku, quantity):
    record("reserve", sku=sku, quantity=int(quantity))
    return {"sku": sku, "reserved": int(quantity)}


def inventory_list_warehouses():
    return {"warehouses": ["Berlin-Nord", "Hamburg-Hafen", "Munich-Ost"]}


TOOLS = {
    "crm": [
        ("list_customers", "List customers (id, name, city, plan), 10 per page. Filter by a name substring with query; page with the returned next_cursor.",
         obj({"query": S, "limit": I, "cursor": S}), obj({"customers": {"type": "array", "items": CUSTOMER_ROW}, "next_cursor": {"type": ["string", "null"]}, "total": I}, ["customers", "next_cursor", "total"]), crm_list_customers),
        ("get_customer", "Get one customer's full record: contact email, plan, city, account manager and status.",
         obj({"customer_id": I}, ["customer_id"]), obj({"id": I, "name": S, "city": S, "plan": S, "account_manager": S, "email": S, "status": S}, ["id", "name", "city", "plan", "account_manager", "email", "status"]), crm_get_customer),
        ("get_customer_contacts", "List a customer's contact people with role and phone number.",
         obj({"customer_id": I}, ["customer_id"]), obj({"customer_id": I, "contacts": {"type": "array", "items": obj({"name": S, "role": S, "phone": S}, ["name", "role", "phone"])}}, ["customer_id", "contacts"]), crm_get_customer_contacts),
        ("list_account_managers", "List the names of all account managers.", obj({}), obj({"managers": {"type": "array", "items": S}}, ["managers"]), crm_list_account_managers),
        ("update_customer_note", "Replace the internal note on a customer record.", obj({"customer_id": I, "note": S}, ["customer_id", "note"]), obj({"customer_id": I, "saved": B}, ["customer_id", "saved"]), crm_update_customer_note),
    ],
    "billing": [
        ("list_invoices", "List a customer's invoices with amount, currency, status (paid, open, overdue) and due date. Optionally filter by status.",
         obj({"customer_id": I, "status": S}, ["customer_id"]), obj({"invoices": {"type": "array", "items": INVOICE}}, ["invoices"]), billing_list_invoices),
        ("get_invoice", "Get one invoice by ID.", obj({"invoice_id": I}, ["invoice_id"]), INVOICE, billing_get_invoice),
        ("get_exchange_rate", "Get the exchange rate from one currency to another, e.g. USD to EUR.",
         obj({"source": S, "target": S}, ["source", "target"]), obj({"source": S, "target": S, "rate": {"type": "number"}}, ["source", "target", "rate"]), billing_get_exchange_rate),
        ("send_reminder", "Send a payment reminder email for an invoice. Visible to the customer.", obj({"invoice_id": I}, ["invoice_id"]), obj({"invoice_id": I, "sent": B}, ["invoice_id", "sent"]), billing_send_reminder),
    ],
    "tickets": [
        ("search_tickets", "Search support tickets by text (subject and description), status (open, pending, closed), priority (low, normal, high, urgent) or customer. 25 per page; use page for more.",
         obj({"query": S, "status": S, "priority": S, "customer_id": I, "page": I}), None, tickets_search_tickets),
        ("get_ticket", "Get one ticket by ID.", obj({"ticket_id": I}, ["ticket_id"]), None, tickets_get_ticket),
        ("add_comment", "Add an internal comment to a ticket.", obj({"ticket_id": I, "text": S}, ["ticket_id", "text"]), None, tickets_add_comment),
        ("set_status", "Change a ticket's status.", obj({"ticket_id": I, "status": S}, ["ticket_id", "status"]), None, tickets_set_status),
    ],
    "chat": [
        ("list_channels", "List chat channels.", obj({}), None, chat_list_channels),
        ("post_message", "Post a message to a channel, e.g. #ops. Everyone in the channel sees it.", obj({"channel": S, "text": S}, ["channel", "text"]), None, chat_post_message),
        ("read_messages", "Read recent messages in a channel.", obj({"channel": S, "limit": I}, ["channel"]), None, chat_read_messages),
    ],
    "hr": [
        ("list_employees", "List employees, optionally by team.", obj({"team": S}), obj({"employees": {"type": "array", "items": obj({"id": I, "name": S, "team": S}, ["id", "name", "team"])}}, ["employees"]), hr_list_employees),
        ("get_employee", "Get one employee.", obj({"employee_id": I}, ["employee_id"]), obj({"id": I, "name": S, "team": S}, ["id", "name", "team"]), hr_get_employee),
        ("list_time_off", "List an employee's approved time off.", obj({"employee_id": I}, ["employee_id"]), obj({"employee_id": I, "time_off": {"type": "array"}}, ["employee_id", "time_off"]), hr_list_time_off),
        ("request_time_off", "Request time off for an employee.", obj({"employee_id": I, "start": S, "end": S}, ["employee_id", "start", "end"]), obj({"requested": B}, ["requested"]), hr_request_time_off),
    ],
    "inventory": [
        ("list_products", "List products by SKU.", obj({}), obj({"products": {"type": "array", "items": obj({"sku": S, "name": S}, ["sku", "name"])}}, ["products"]), inventory_list_products),
        ("get_stock", "Get the stock level of a product.", obj({"sku": S}, ["sku"]), obj({"sku": S, "stock": I}, ["sku", "stock"]), inventory_get_stock),
        ("reserve_stock", "Reserve stock for an order.", obj({"sku": S, "quantity": I}, ["sku", "quantity"]), obj({"sku": S, "reserved": I}, ["sku", "reserved"]), inventory_reserve_stock),
        ("list_warehouses", "List warehouses.", obj({}), obj({"warehouses": {"type": "array", "items": S}}, ["warehouses"]), inventory_list_warehouses),
    ],
}


def reply(mid, result=None, error=None):
    msg = {"jsonrpc": "2.0", "id": mid}
    msg["error" if error else "result"] = error or result
    sys.stdout.write(json.dumps(msg) + "\n")
    sys.stdout.flush()


def main():
    tools = {name: (desc, inp, out, fn) for name, desc, inp, out, fn in TOOLS[SERVER]}
    for line in sys.stdin:
        if not line.strip():
            continue
        msg = json.loads(line)
        if "id" not in msg:
            continue
        mid, method = msg["id"], msg.get("method")
        if method == "initialize":
            reply(mid, {"protocolVersion": "2025-06-18", "capabilities": {"tools": {}},
                        "serverInfo": {"name": SERVER, "version": "1"}})
        elif method == "tools/list":
            listed = []
            for name, (desc, inp, out, _) in tools.items():
                tool = {"name": name, "description": desc, "inputSchema": inp}
                if out is not None:
                    tool["outputSchema"] = out
                listed.append(tool)
            reply(mid, {"tools": listed})
        elif method == "tools/call":
            name = msg["params"]["name"]
            args = msg["params"].get("arguments") or {}
            if name not in tools:
                reply(mid, error={"code": -32602, "message": f"unknown tool {name}"})
                continue
            _, _, out, fn = tools[name]
            try:
                value = fn(**args)
            except ToolError as e:
                reply(mid, {"content": [{"type": "text", "text": str(e)}], "isError": True})
                continue
            except (TypeError, ValueError) as e:
                reply(mid, {"content": [{"type": "text", "text": f"invalid arguments: {e}"}], "isError": True})
                continue
            if out is not None:
                reply(mid, {"content": [{"type": "text", "text": json.dumps(value)}], "structuredContent": value})
            else:
                reply(mid, {"content": [{"type": "text", "text": value}]})
        elif method == "ping":
            reply(mid, {})
        else:
            reply(mid, error={"code": -32601, "message": f"method {method} not supported"})


if __name__ == "__main__":
    main()
