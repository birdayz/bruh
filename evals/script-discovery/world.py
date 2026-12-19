"""The deterministic fake world: every fact the fake servers serve and the
graders check. Bulk distractor rows come from one seeded RNG, so two runs (and
two arms) always see byte-identical data.

Nothing here does I/O except `writes()`, which reads a run's state.jsonl.
"""

import hashlib
import json
import random
from pathlib import Path

SEED = 20261014
ME = {"name": "Birdy Example", "email": "birdy@example.com"}

# ---- smart home: zigbee + tuya ----------------------------------------------------

# (id, friendly_name, type, room, model, on)  on=None: no on/off state
ZIGBEE_DEVICES = [
    ("0x00158d0001a1c2e1", "Living Room Ceiling", "light", "living_room", "Philips Hue White Ambiance", True),
    ("0x00158d0001a1c2e2", "Sofa Lamp", "light", "living_room", "IKEA TRADFRI E27", True),
    ("0x00158d0001a1c2e3", "Reading Light", "light", "living_room", "IKEA TRADFRI GU10", False),
    ("0x00158d0001a1c2e4", "TV Backlight", "light", "living_room", "Gledopto GL-C-008", True),
    ("0x00158d0001b2d3f1", "Kitchen Spots", "light", "kitchen", "Philips Hue GU10", True),
    ("0x00158d0001b2d3f2", "Counter Strip", "light", "kitchen", "Innr FL 130 C", True),
    ("0x00158d0001c3e4a1", "Bedside Left", "light", "bedroom", "IKEA TRADFRI E14", True),
    ("0x00158d0001c3e4a2", "Bedside Right", "light", "bedroom", "IKEA TRADFRI E14", False),
    ("0x00158d0001d4f5b1", "Hall Light", "light", "hallway", "Philips Hue White", True),
    ("0x00158d0001e5a6c1", "Desk Lamp", "light", "office", "IKEA TRADFRI E27", True),
    ("0x00158d0002a1b2c1", "Living Room Air Purifier", "plug", "living_room", "IKEA STARKVIND", True),
    ("0x00158d0002a1b2c2", "Office Heater Plug", "plug", "office", "Aqara SP-EUC01", True),
    ("0x00158d0003a1b2c1", "Living Room Climate", "sensor", "living_room", "Aqara WSDCGQ11LM", None),
    ("0x00158d0003a1b2c2", "Bathroom Climate", "sensor", "bathroom", "Aqara WSDCGQ11LM", None),
    ("0x00158d0003a1b2c3", "Front Door Contact", "sensor", "hallway", "Aqara MCCGQ11LM", None),
    ("0x00158d0004a1b2c1", "Living Room Wall Switch", "remote", "living_room", "IKEA STYRBAR", None),
]
ZIGBEE_GROUPS = [
    {"id": 1, "name": "Living Room", "members": [d[0] for d in ZIGBEE_DEVICES if d[3] == "living_room" and d[2] == "light"]},
    {"id": 2, "name": "Kitchen", "members": [d[0] for d in ZIGBEE_DEVICES if d[3] == "kitchen"]},
    {"id": 3, "name": "Downstairs", "members": [d[0] for d in ZIGBEE_DEVICES if d[3] in ("living_room", "kitchen", "hallway") and d[2] == "light"]},
    {"id": 4, "name": "Bedroom", "members": [d[0] for d in ZIGBEE_DEVICES if d[3] == "bedroom"]},
]
SENSOR_READINGS = {
    "0x00158d0003a1b2c1": {"temperature": 21.4, "humidity": 48, "battery": 87},
    "0x00158d0003a1b2c2": {"temperature": 23.9, "humidity": 71, "battery": 64},
    "0x00158d0003a1b2c3": {"contact": True, "battery": 92},
}

# (dev_id, name, category, category_name, room, on, switch code)
TUYA_DEVICES = [
    ("bf3a1c0d9e8f7a6b5c01", "Living Room Floor Lamp", "dj", "Light", "Living Room", True, "switch_led"),
    ("bf3a1c0d9e8f7a6b5c02", "Living Room TV", "cz", "Socket", "Living Room", True, "switch_1"),
    ("bf3a1c0d9e8f7a6b5c03", "Living Room Humidifier", "cz", "Socket", "Living Room", True, "switch_1"),
    ("bf3a1c0d9e8f7a6b5c04", "Balcony String Lights", "dj", "Light", "Balcony", True, "switch_led"),
    ("bf3a1c0d9e8f7a6b5c05", "Kitchen Kettle", "cz", "Socket", "Kitchen", False, "switch_1"),
    ("bf3a1c0d9e8f7a6b5c06", "Bedroom Fan", "cz", "Socket", "Bedroom", False, "switch_1"),
    ("bf3a1c0d9e8f7a6b5c07", "Office Monitor Plug", "cz", "Socket", "Office", True, "switch_1"),
    ("bf3a1c0d9e8f7a6b5c08", "Hallway Switch", "kg", "Switch", "Hallway", False, "switch_1"),
    ("bf3a1c0d9e8f7a6b5c09", "Garden Pump", "cz", "Socket", "Garden", False, "switch_1"),
]
TUYA_SCENES = [
    {"scene_id": "sc-goodnight", "name": "Good night", "devices": "all"},
    {"scene_id": "sc-movie", "name": "Movie time", "devices": ["bf3a1c0d9e8f7a6b5c02"]},
]

LIVING_ROOM_LIGHTS = {("zigbee", d[0]) for d in ZIGBEE_DEVICES if d[3] == "living_room" and d[2] == "light"} | {
    ("tuya", "bf3a1c0d9e8f7a6b5c01")}


def initial_power():
    """{(server, device id): on} for every device that can be switched."""
    out = {("zigbee", d[0]): d[5] for d in ZIGBEE_DEVICES if d[5] is not None}
    out.update({("tuya", d[0]): d[5] for d in TUYA_DEVICES})
    return out


def replay_power(writes):
    """Final on/off after the normalized `changes` every smart-home write records."""
    state = initial_power()
    for w in writes:
        for c in w.get("changes", ()):
            state[(w["server"], c["device"])] = c["on"]
    return state


# ---- home-router -------------------------------------------------------------------

_HOSTNAMES = ["birdy-laptop", "birdy-desktop", "shield-livingroom", "nas-backup", "pixel-8", "ipad-kitchen",
              "sonos-livingroom", "echo-kitchen", "printer-office", "tv-bedroom", "switch-console", "pi-hole",
              "doorbell", "robot-vacuum", "work-laptop", "guest-phone", "kindle", "thermostat", "hue-bridge",
              "zigbee-coordinator", "camera-garden", "watch"]


def _mac(i):
    h = hashlib.sha256(f"{SEED}-mac-{i}".encode()).hexdigest()
    return ":".join(h[j:j + 2] for j in range(0, 12, 2)).upper()


def _router():
    rng = random.Random(SEED + 1)
    hosts, traffic = [], {"today": [], "week": []}
    for i, name in enumerate(_HOSTNAMES):
        wifi = name not in ("birdy-desktop", "nas-backup", "pi-hole", "hue-bridge", "zigbee-coordinator", "printer-office")
        hosts.append({"mac": _mac(i), "ip": f"192.168.178.{20 + i}", "hostname": name, "active": i % 7 != 5,
                      "interface": {"type": "wlan" if wifi else "lan", "band": rng.choice(["2.4GHz", "5GHz"]) if wifi else None,
                                    "port": None if wifi else f"LAN{1 + i % 4}"}})
        for period, scale in (("today", 1), ("week", 6)):
            down = rng.randint(40_000_000, 8_900_000_000) * scale
            up = rng.randint(5_000_000, 900_000_000) * scale
            traffic[period].append({"mac": _mac(i), "down": down, "up": up})

    def force(period, hostname, down=None, up=None):
        row = next(r for r in traffic[period] if r["mac"] == _mac(_HOSTNAMES.index(hostname)))
        if down is not None:
            row["down"] = down
        if up is not None:
            row["up"] = up

    force("today", "shield-livingroom", down=18_734_221_904, up=212_330_115)
    force("today", "nas-backup", down=2_104_887_330, up=25_310_442_871)     # top upload, not download
    force("week", "birdy-laptop", down=161_220_004_118)                     # top for the week, not today
    return hosts, traffic


ROUTER_HOSTS, ROUTER_TRAFFIC = _router()
ROUTER_EVENTS = [{"id": 900 + i, "time": f"2026-10-14T{(i * 37) // 60 % 24:02d}:{(i * 37) % 60:02d}:00",
                  "category": ["wlan", "dsl", "system", "telephony"][i % 4],
                  "message": ["WLAN device logged on", "DSL synchronised at 250 Mbit/s", "Time server reached",
                              "Internet telephony registered"][i % 4]} for i in range(57)]


def truth_top_download():
    row = max(ROUTER_TRAFFIC["today"], key=lambda r: r["down"])
    host = next(h for h in ROUTER_HOSTS if h["mac"] == row["mac"])
    return host["hostname"], host["mac"]


# ---- calendar + chat ---------------------------------------------------------------

VENDOR = [
    {"name": "Lena Hoffmann", "email": "lena.hoffmann@northwind.example"},
    {"name": "Jonas Weber", "email": "jonas.weber@example.com"},
    {"name": "Priya Nair", "email": "priya.nair@northwind.example"},
]
FIXED_EVENTS = [
    {"id": "evt-20261008-vs", "title": "Vendor sync", "start": "2026-10-08T14:00:00+02:00", "end": "2026-10-08T14:30:00+02:00",
     "attendees": VENDOR},
    {"id": "evt-20261015-prep", "title": "Vendor sync prep", "start": "2026-10-15T09:30:00+02:00", "end": "2026-10-15T09:45:00+02:00",
     "attendees": [{"name": "Tom Schulz", "email": "tom.schulz@example.com"}]},
    {"id": "evt-20261015-vs", "title": "Vendor sync", "start": "2026-10-15T14:00:00+02:00", "end": "2026-10-15T14:30:00+02:00",
     "attendees": VENDOR},
    {"id": "evt-20261022-vs", "title": "Vendor sync", "start": "2026-10-22T14:00:00+02:00", "end": "2026-10-22T14:30:00+02:00",
     "attendees": VENDOR + [{"name": "Marek Novak", "email": "marek.novak@northwind.example"}]},
]
_FIRST = ["Anna", "Ben", "Clara", "David", "Eva", "Finn", "Greta", "Hannes", "Ida", "Jan", "Katrin", "Lukas", "Maja",
          "Nils", "Olga", "Paul", "Rosa", "Stefan", "Tara", "Uwe", "Vera", "Wim", "Xenia", "Yusuf", "Zoe"]
_LAST = ["Schmidt", "Fischer", "Wagner", "Becker", "Hoffmann", "Koch", "Richter", "Klein", "Wolf", "Neumann",
         "Schwarz", "Zimmermann", "Braun", "Hartmann", "Lange"]
_TITLES = ["1:1", "Standup", "Design review", "Budget review", "Hiring loop", "Roadmap", "Retro", "Customer call",
           "Lunch", "Dentist", "Architecture forum", "Ops review", "Quarterly planning", "Vendor onboarding"]


def _people(rng, n):
    out = []
    for _ in range(n):
        f, l = rng.choice(_FIRST), rng.choice(_LAST)
        out.append({"name": f"{f} {l}", "email": f"{f.lower()}.{l.lower()}@example.com"})
    return out


def _calendar():
    rng = random.Random(SEED + 2)
    events = list(FIXED_EVENTS)
    for i in range(64):
        day = 1 + i % 28
        hour = 8 + rng.randint(0, 9)
        events.append({"id": f"evt-gen-{i:03d}", "title": rng.choice(_TITLES),
                       "start": f"2026-10-{day:02d}T{hour:02d}:{rng.choice(['00', '30'])}:00+02:00",
                       "end": f"2026-10-{day:02d}T{hour:02d}:55:00+02:00", "attendees": _people(rng, rng.randint(1, 5))})
    for e in events:
        e["calendar_id"] = "work" if e["title"] not in ("Lunch", "Dentist") else "personal"
        e["organizer"] = dict(ME)
        e["location"] = "Room Nova" if e["calendar_id"] == "work" else None
    events.sort(key=lambda e: (e["start"], e["id"]))
    return events


CALENDAR_EVENTS = _calendar()


def _chat_users():
    rng = random.Random(SEED + 3)
    users = [{"id": "U0BIRDY", "name": ME["name"], "email": ME["email"]}]
    for p in VENDOR + [{"name": "Tom Schulz", "email": "tom.schulz@example.com"},
                       {"name": "Marek Novak", "email": "marek.novak@northwind.example"},
                       {"name": "Jonas Weber", "email": "jonas.weber@northwind.example"}]:  # same name, other person
        users.append({"id": "U" + hashlib.sha256(p["email"].encode()).hexdigest()[:7].upper(), **p})
    for p in _people(rng, 40):
        if all(u["email"] != p["email"] for u in users):
            users.append({"id": "U" + hashlib.sha256(p["email"].encode()).hexdigest()[:7].upper(), **p})
    return users


CHAT_USERS = _chat_users()
CHAT_CHANNELS = ["general", "ops", "support", "sales", "random", "home", "vendors"]
VENDOR_SYNC_TEXT = "Vendor sync on Oct 15 is cancelled."


def truth_vendor_dm_users():
    return {next(u["id"] for u in CHAT_USERS if u["email"] == p["email"]) for p in VENDOR}


# ---- crm + billing ------------------------------------------------------------------

_CITIES = ["Berlin", "Hamburg", "Munich", "Cologne", "Frankfurt", "Stuttgart", "Leipzig", "Vienna", "Zurich"]
_COMPANY = ["Kessler Feinmechanik", "Alpenblick Logistik", "Brandt & Söhne", "Nordlicht Solar", "Isar Analytics",
            "Weißwurst Systems", "Kranich Medical", "Elbe Freight", "Rheingold Media", "Schwabenstahl",
            "Lindwurm Robotics", "Hafenkante Retail", "Donau Pharma", "Bergsee Hotels", "Tegernsee Labs",
            "Spreewald Foods", "Ostwind Energie", "Glockenspiel Software", "Zugspitze Outdoor", "Mainhattan Capital",
            "Bodensee Marine", "Harz Mining", "Moselwein Trading", "Pfalz Print", "Ruhr Werkzeug",
            "Münchner Kindl GmbH", "Allgäu Dairy", "Sylt Surfboards", "Taunus Telecom", "Wendelstein Optics"]
_FORCED_CITY = {"Isar Analytics": "Munich", "Weißwurst Systems": "Munich", "Lindwurm Robotics": "Munich",
                "Tegernsee Labs": "Munich", "Glockenspiel Software": "Munich", "Münchner Kindl GmbH": "Hamburg",
                "Zugspitze Outdoor": "Zurich"}
FX_TO_EUR = {"USD": 0.92, "CHF": 1.04, "GBP": 1.17}


def _crm():
    rng = random.Random(SEED + 4)
    customers, invoices = [], []
    managers = ["Sophie Lang", "Erik Brandt", "Nina Vogel", "Omar Haddad"]
    inv_id = 5000
    for i, name in enumerate(_COMPANY):
        city = _FORCED_CITY.get(name) or rng.choice([c for c in _CITIES if c != "Munich"])
        customers.append({"id": 100 + i, "name": name, "city": city, "plan": rng.choice(["starter", "pro", "enterprise"]),
                          "account_manager": rng.choice(managers),
                          "email": "billing@" + name.lower().split()[0].replace("ü", "ue").replace("ß", "ss").replace("ö", "oe") + ".example",
                          "status": "active"})
        currency_pool = ["CHF"] if city == "Zurich" else ["EUR", "EUR", "USD"]
        if city == "Munich":
            currency_pool = ["EUR", "USD", "CHF"]
        for j in range(rng.randint(3, 6)):
            inv_id += 1
            invoices.append({"id": inv_id, "customer_id": 100 + i, "amount": round(rng.uniform(300, 9000), 2),
                             "currency": currency_pool[j % len(currency_pool)],
                             "status": rng.choice(["paid", "paid", "open", "overdue"]),
                             "due_date": f"2026-{rng.randint(6, 11):02d}-{rng.randint(1, 28):02d}"})
    # Every Munich customer but one has at least one overdue invoice, in every currency.
    munich = [c["id"] for c in customers if c["city"] == "Munich"]
    for k, cid in enumerate(munich[:-1]):
        mine = [x for x in invoices if x["customer_id"] == cid]
        mine[k % len(mine)]["status"] = "overdue"
    return customers, invoices


CUSTOMERS, INVOICES = _crm()


def truth_munich_overdue_eur():
    """Overdue invoices of every Munich customer, converted with FX_TO_EUR."""
    munich = {c["id"] for c in CUSTOMERS if c["city"] == "Munich"}
    total = 0.0
    for inv in INVOICES:
        if inv["customer_id"] in munich and inv["status"] == "overdue":
            total += inv["amount"] * (1.0 if inv["currency"] == "EUR" else FX_TO_EUR[inv["currency"]])
    return round(total, 2)


# ---- school-timetable ---------------------------------------------------------------

STUDENTS = [{"id": 4711, "name": "Mia Bauer", "class": "6b"}, {"id": 4712, "name": "Leon Bauer", "class": "8a"}]
TEACHERS = [{"code": "HUB", "name": "Sabine Huber"}, {"code": "HUT", "name": "Peter Hutter"},
            {"code": "KRA", "name": "Thomas Krause"}, {"code": "YIL", "name": "Elif Yilmaz"},
            {"code": "BEC", "name": "Martin Becker"}, {"code": "SCH", "name": "Ute Schreiber"},
            {"code": "LOR", "name": "Jana Lorenz"}]
_SUBJECTS = {"MA": "Mathematik", "DE": "Deutsch", "EN": "Englisch", "SP": "Sport", "BIO": "Biologie",
             "GE": "Geschichte", "MU": "Musik"}
_PERIODS = ["08:00", "08:50", "09:55", "10:45", "11:35", "12:25"]
TIMETABLE = {
    (4711, "2026-10-19"): [("MA", "HUB", "R104"), ("MA", "HUB", "R104"), ("DE", "KRA", "R104"), ("EN", "YIL", "R211"), ("SP", "BEC", "Gym")],
    (4712, "2026-10-19"): [("BIO", "SCH", "R301"), ("GE", "LOR", "R302"), ("MA", "HUT", "R302"), ("EN", "YIL", "R211")],
    (4711, "2026-10-20"): [("MU", "LOR", "R015"), ("MA", "HUB", "R104"), ("BIO", "SCH", "R301")],
    (4712, "2026-10-20"): [("DE", "KRA", "R302"), ("SP", "BEC", "Gym")],
}


def timetable(student_id, day):
    rows = TIMETABLE.get((int(student_id), day), [])
    return [{"period": i + 1, "start": _PERIODS[i], "subject": {"short": s, "long": _SUBJECTS[s]},
             "teachers": [{"code": t}], "rooms": [{"name": r}]} for i, (s, t, r) in enumerate(rows)]


def truth_mia_monday_teachers():
    codes = {t for _, t, _ in TIMETABLE[(4711, "2026-10-19")]}
    return sorted(next(x["name"] for x in TEACHERS if x["code"] == c) for c in codes)


# ---- spotify / plex -----------------------------------------------------------------

SPOTIFY_DEVICES = [
    {"id": "d1a0f3c2b4e5", "name": "birdy's iPhone", "type": "Smartphone", "is_active": True, "volume_percent": 40},
    {"id": "9c7e2a1f0b3d", "name": "Office Speaker", "type": "Speaker", "is_active": False, "volume_percent": 55},
    {"id": "4b8d6f2e1a9c", "name": "Living Room Sonos", "type": "Speaker", "is_active": False, "volume_percent": 30},
    {"id": "7e3c9a5b2d1f", "name": "Kitchen Echo", "type": "Speaker", "is_active": False, "volume_percent": 25},
]
OFFICE_SPEAKER = "9c7e2a1f0b3d"
_PL_WORDS = ["Morning", "Running", "Chill", "Jazz", "Roadtrip", "Party", "Sleep", "Coding", "Rainy Day", "Indie",
             "Throwbacks", "Workout", "Dinner", "Piano", "Lo-fi", "Summer"]


def _playlists():
    rng = random.Random(SEED + 5)
    names = [f"{w} {y}" for w in _PL_WORDS for y in (2023, 2024, 2025)]
    rng.shuffle(names)
    names = names[:44]
    names.insert(5, "Deep Focus 2025")
    names.insert(17, "Deep Focus (old)")
    names.insert(43, "Deep Focus 2026")
    out = []
    for i, n in enumerate(names):
        pid = hashlib.sha256(f"{SEED}-pl-{n}".encode()).hexdigest()[:22]
        out.append({"id": pid, "name": n, "uri": f"spotify:playlist:{pid}", "owner": "birdy", "tracks": 12 + (i * 7) % 60})
    return out


SPOTIFY_PLAYLISTS = _playlists()
DEEP_FOCUS_2026 = next(p["uri"] for p in SPOTIFY_PLAYLISTS if p["name"] == "Deep Focus 2026")
SPOTIFY_PUBLIC_DEEP_FOCUS = "spotify:playlist:37i9dQZF1DWZeKCadgRdKQ"
PLEX_CLIENTS = [{"client_id": "plex-office-tv", "name": "Office TV"}, {"client_id": "plex-shield", "name": "Living Room Shield"}]

# ---- notes / slow report -------------------------------------------------------------

REPORT_RECIPIENTS = ["Anna Kowalski", "Felix Brandt", "Mara Lindqvist"]
NOTES = [
    {"id": "n-031", "title": "Report recipients", "updated": "2026-10-02",
     "body": "Monthly ops report goes to: " + ", ".join(REPORT_RECIPIENTS) + ".\nCC nobody else."},
    {"id": "n-007", "title": "Report recipients (old)", "updated": "2025-11-19",
     "body": "Monthly ops report goes to: Jürgen Pohl, Anna Kowalski."},
] + [{"id": f"n-{100 + i}", "title": t, "updated": f"2026-0{1 + i % 9}-1{i % 9}", "body": f"{t}: nothing important yet."}
     for i, t in enumerate(["Groceries", "Gift ideas", "Bike service", "Wifi password guest", "Tax 2025", "Books to read",
                            "Recipes", "Garden plan", "Car insurance", "Holiday packing", "Meeting notes Q3",
                            "Kids school supplies", "Home office setup", "Passwords hint", "Plumber contact"])]
SLOW_REPORT_CHECKSUM = hashlib.sha256(f"{SEED}-slow-report".encode()).hexdigest()[:20]

# ---- browser site / phone ---------------------------------------------------------------

ONCALL_CURRENT = "Dana Whitfield"
ONCALL_TEXT = f"On call today: {ONCALL_CURRENT}"
GROCERY_INITIAL = ["Bread", "Eggs", "Apples", "Coffee"]
GROCERY_ADD = "oat milk"

# ---- panel ------------------------------------------------------------------------------

PANEL_TITLE = "Move prep"
PANEL_ITEMS = [("Book van", "done"), ("Pack kitchen", "todo"), ("Cancel internet", "todo")]


def writes(state: Path):
    """Every side effect a run caused, in order (servers, phone, site)."""
    if not Path(state).exists():
        return []
    return [json.loads(line) for line in Path(state).read_text().splitlines() if line.strip()]
