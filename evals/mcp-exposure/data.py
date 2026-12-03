"""Deterministic fake company data shared by the fake MCP servers and the grader.

Nothing here is real: names, numbers and addresses are generated from a fixed
seed so every run, and the grader, see exactly the same world.
"""

import random
from datetime import date, timedelta

SEED = 20261016
rng = random.Random(SEED)

CITIES = ["Berlin", "Hamburg", "Munich", "Cologne", "Frankfurt", "Leipzig"]
PLANS = ["free", "pro", "enterprise"]
MANAGERS = ["Lena Hoffmann", "Jonas Weber", "Mira Schulz", "Tobias Klein", "Aylin Demir"]
NAME_A = ["Kessler", "Brandt", "Vogel", "Lorenz", "Hartmann", "Krause", "Seidel", "Franke",
          "Peters", "Winter", "Albrecht", "Busch", "Engel", "Graf", "Haas", "Jung",
          "Keller", "Lang", "Moser", "Nagel"]
NAME_B = ["GmbH", "AG", "KG", "Logistik", "Bau", "Systems", "Media", "Foods"]

CUSTOMERS = []
for i in range(1, 61):
    name = f"{NAME_A[(i * 7) % len(NAME_A)]} {NAME_B[(i * 3) % len(NAME_B)]}"
    if any(c["name"] == name for c in CUSTOMERS):
        name = f"{name} {i}"
    CUSTOMERS.append({
        "id": i,
        "name": name,
        "city": CITIES[rng.randrange(len(CITIES))],
        "plan": PLANS[rng.choices([0, 1, 2], weights=[3, 4, 3])[0]],
        "account_manager": MANAGERS[rng.randrange(len(MANAGERS))],
        "email": f"billing@{name.lower().replace(' ', '-')}.example",
        "status": "archived" if i in (12, 44) else "active",
    })
# The simple lookup needs one unambiguous, findable customer.
CUSTOMERS[0].update(name="Kessler Feinmechanik GmbH", city="Leipzig", plan="pro",
                    email="finance@kessler-feinmechanik.example")

CONTACTS = {}
for c in CUSTOMERS:
    n = 1 + rng.randrange(3)
    CONTACTS[c["id"]] = [{
        "name": f"{rng.choice(['Anna', 'Ben', 'Clara', 'David', 'Eva', 'Felix', 'Greta', 'Hannes'])} "
                f"{rng.choice(['Meyer', 'Fischer', 'Wagner', 'Becker', 'Schäfer', 'Koch'])}",
        "role": ["CEO", "CFO", "IT lead", "Office"][k % 4],
        "phone": f"+49 30 {rng.randrange(1000000, 9999999)}",
    } for k in range(n)]

INVOICES = []
inv = 1000
for c in CUSTOMERS:
    for _ in range(rng.randrange(1, 6)):
        inv += 1
        INVOICES.append({
            "id": inv,
            "customer_id": c["id"],
            "amount": round(rng.uniform(150, 9000), 2),
            "currency": rng.choices(["EUR", "USD"], weights=[3, 1])[0],
            "status": rng.choices(["paid", "open", "overdue"], weights=[5, 2, 2])[0],
            "due_date": (date(2026, 6, 1) + timedelta(days=rng.randrange(150))).isoformat(),
        })
RATES = {("USD", "EUR"): 0.92, ("EUR", "USD"): 1.087, ("GBP", "EUR"): 1.16}

TOPICS = [
    ("Refund for duplicate charge", "The customer was charged twice for the same subscription period and asks for a refund of the duplicate charge."),
    ("Login fails after password reset", "Users report that after resetting their password the login page loops back without an error message."),
    ("Export to CSV is empty", "The monthly report export produces a CSV with headers only, although the dashboard shows data."),
    ("Refund request after cancellation", "The customer cancelled within the trial and requests a refund of the first invoice."),
    ("API rate limit too low", "Their integration hits the API rate limit during the nightly sync and asks for a higher quota."),
    ("Invoice address wrong", "The invoice shows the old billing address; the customer moved offices last quarter."),
    ("Webhook deliveries delayed", "Webhook events arrive up to an hour late, which breaks their order fulfilment workflow."),
    ("Partial refund for outage", "After last week's outage the customer asks whether a partial refund or credit is possible."),
]
FILLER = (" Steps to reproduce, screenshots and the customer's environment details are attached."
          " The customer has been with us for several years and expects a quick resolution."
          " Please check the logs of the affected account before replying.")
TICKETS = []
for t in range(1, 241):
    subject, body = TOPICS[rng.randrange(len(TOPICS))]
    created = date(2026, 7, 1) + timedelta(days=rng.randrange(105))
    TICKETS.append({
        "id": 5000 + t,
        "subject": subject,
        "status": rng.choices(["open", "pending", "closed"], weights=[3, 2, 5])[0],
        "priority": rng.choices(["low", "normal", "high", "urgent"], weights=[3, 5, 2, 1])[0],
        "customer_id": 1 + rng.randrange(60),
        "created_at": created.isoformat(),
        "description": body + FILLER,
    })

CHANNELS = ["general", "ops", "support", "sales", "random"]

EMPLOYEES = [{"id": 200 + i, "name": n, "team": t} for i, (n, t) in enumerate([
    ("Lena Hoffmann", "Accounts"), ("Jonas Weber", "Accounts"), ("Mira Schulz", "Accounts"),
    ("Tobias Klein", "Accounts"), ("Aylin Demir", "Accounts"), ("Paul Richter", "Support"),
    ("Sofia Neumann", "Support"), ("Erik Braun", "Engineering"), ("Nora Zimmer", "Engineering")])]
PRODUCTS = [{"sku": f"SKU-{100 + i}", "name": n, "stock": rng.randrange(0, 500)} for i, n in enumerate(
    ["Router X1", "Switch S8", "Cable Cat7 5m", "Access Point A2", "Firewall F3", "Rack 42U"])]


def customer(cid):
    return next((c for c in CUSTOMERS if c["id"] == cid), None)


# ---- Ground truth -------------------------------------------------------------

def truth_email():
    return customer(1)["email"]


def truth_overdue_enterprise_berlin_eur():
    ids = {c["id"] for c in CUSTOMERS if c["city"] == "Berlin" and c["plan"] == "enterprise" and c["status"] == "active"}
    total = 0.0
    for i in INVOICES:
        if i["customer_id"] in ids and i["status"] == "overdue":
            total += i["amount"] * (RATES[("USD", "EUR")] if i["currency"] == "USD" else 1.0)
    return round(total, 2)


def truth_escalations():
    """Open high/urgent tickets of active enterprise customers → their account manager."""
    out = {}
    for t in TICKETS:
        c = customer(t["customer_id"])
        if t["status"] == "open" and t["priority"] in ("high", "urgent") and c["plan"] == "enterprise" and c["status"] == "active":
            out[t["id"]] = c["account_manager"]
    return out


def truth_refunds_september():
    return sum(1 for t in TICKETS
               if "refund" in (t["subject"] + " " + t["description"]).lower()
               and t["created_at"].startswith("2026-09"))


def truth_phones(ids=(3, 7, 12, 99)):
    found, missing = {}, []
    for cid in ids:
        c = customer(cid)
        if c is None or c["status"] != "active":
            missing.append(cid)
        else:
            found[cid] = [p["phone"] for p in CONTACTS[cid]]
    return found, missing


if __name__ == "__main__":
    print("email", truth_email())
    print("overdue enterprise Berlin EUR", truth_overdue_enterprise_berlin_eur())
    print("escalations", truth_escalations())
    print("refund tickets in September", truth_refunds_september())
    print("phones", truth_phones())
    berlin_ent = [c["id"] for c in CUSTOMERS if c["city"] == "Berlin" and c["plan"] == "enterprise"]
    print("berlin enterprise customers", berlin_ent, "berlin total", sum(c["city"] == "Berlin" for c in CUSTOMERS))
    print("refund matches total", sum("refund" in (t["subject"] + t["description"]).lower() for t in TICKETS))
