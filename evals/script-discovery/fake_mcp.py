"""Fake stdio MCP servers over world.py: 16 servers, ~130 tools.

    python3 fake_mcp.py <server> <state.jsonl>

Every write appends one JSON line to state.jsonl ({"server", "action", ...});
smart-home writes also record normalized "changes" ([{"device", "on"}]) so
graders replay final power state without re-implementing each tool.

Result styles differ by server, as real ones do:
  outputSchema + structuredContent: zigbee, plex, spotify, calendar, crm, billing,
                                    food-order, torrent, notes
  JSON as text, no outputSchema:    tuya, home-router, whatsapp, tickets,
                                    school-timetable (nested objects)
  plain text:                       chat, tracker
Hyphenated names: servers home-router, school-timetable, food-order; every
school-timetable tool (get-timetable, report-absence, ...).
"""

import hashlib
import json
import random
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import world as W  # noqa: E402

SERVER = sys.argv[1] if __name__ == "__main__" and len(sys.argv) > 1 else None
STATE = Path(sys.argv[2]) if __name__ == "__main__" and len(sys.argv) > 2 else None


class ToolError(Exception):
    pass


def record(action, **fields):
    if STATE is None:
        return
    with STATE.open("a") as f:
        f.write(json.dumps({"server": SERVER, "action": action, **fields}) + "\n")


def obj(props=None, required=()):
    return {"type": "object", "properties": props or {}, "required": list(required)}


S, I, N, B = {"type": "string"}, {"type": "integer"}, {"type": "number"}, {"type": "boolean"}
NS = {"type": ["string", "null"]}
O = {"type": "object"}


def arr(items):
    return {"type": "array", "items": items}


def text_json(value):
    return json.dumps(value, indent=2, ensure_ascii=False)


# ---- smart-home power state (shared helpers) ------------------------------------------

POWER = W.initial_power()


def _replay():
    for w in W.writes(STATE) if STATE else []:
        for c in w.get("changes", ()):
            POWER[(w["server"], c["device"])] = c["on"]


def _switch(server, device, on):
    POWER[(server, device)] = bool(on)
    return {"device": device, "on": bool(on)}


# ---- zigbee (structured) ---------------------------------------------------------------

ZDEV = {d[0]: d for d in W.ZIGBEE_DEVICES}


def _zdev(device_id):
    d = ZDEV.get(str(device_id))
    if d is None:
        by_name = [x for x in W.ZIGBEE_DEVICES if x[1].lower() == str(device_id).lower()]
        if len(by_name) == 1:
            return by_name[0]
        raise ToolError(f"no zigbee device {device_id!r}")
    return d


def _zlight(d):
    on = POWER[("zigbee", d[0])]
    return {"id": d[0], "friendly_name": d[1], "room": d[3],
            "state": {"on": on, "brightness": 200 if on else 0, "color_temp": 370}}


def zigbee_list_devices(type=None):
    return {"devices": [{"id": d[0], "friendly_name": d[1], "type": d[2], "room": d[3], "model": d[4], "online": True}
                        for d in W.ZIGBEE_DEVICES if not type or d[2] == type]}


def zigbee_list_lights(room=None):
    return {"lights": [_zlight(d) for d in W.ZIGBEE_DEVICES if d[2] == "light" and (not room or d[3] == room)]}


def zigbee_get_light(light_id):
    d = _zdev(light_id)
    if d[2] != "light":
        raise ToolError(f"{light_id} is a {d[2]}, not a light")
    return {**_zlight(d), "model": d[4], "last_seen": "2026-10-14T19:58:11+02:00"}


def zigbee_set_light(light_id, on=None, brightness=None, color_temp=None):
    d = _zdev(light_id)
    if d[2] != "light":
        raise ToolError(f"{light_id} is a {d[2]}, not a light")
    if on is None and brightness is not None:
        on = int(brightness) > 0
    changes = [] if on is None else [_switch("zigbee", d[0], on)]
    record("set_light", light_id=d[0], on=on, brightness=brightness, color_temp=color_temp, changes=changes)
    return {"id": d[0], "friendly_name": d[1], "state": _zlight(d)["state"]}


def zigbee_list_groups():
    return {"groups": [dict(g) for g in W.ZIGBEE_GROUPS]}


def zigbee_set_group_state(group_id, on, brightness=None):
    g = next((g for g in W.ZIGBEE_GROUPS if str(g["id"]) == str(group_id) or g["name"].lower() == str(group_id).lower()), None)
    if g is None:
        raise ToolError(f"no group {group_id!r}")
    changes = [_switch("zigbee", m, on) for m in g["members"] if ("zigbee", m) in POWER]
    record("set_group_state", group_id=g["id"], on=bool(on), changes=changes)
    return {"group_id": g["id"], "name": g["name"], "on": bool(on), "members_updated": len(changes)}


def zigbee_list_sensors():
    return {"sensors": [{"id": d[0], "friendly_name": d[1], "room": d[3], "readings": W.SENSOR_READINGS[d[0]]}
                        for d in W.ZIGBEE_DEVICES if d[2] == "sensor"]}


def zigbee_get_sensor(sensor_id):
    d = _zdev(sensor_id)
    if d[2] != "sensor":
        raise ToolError(f"{sensor_id} is not a sensor")
    return {"id": d[0], "friendly_name": d[1], "room": d[3], "readings": W.SENSOR_READINGS[d[0]], "linkquality": 142}


def zigbee_set_state(device_id, state):
    d = _zdev(device_id)
    if ("zigbee", d[0]) not in POWER:
        raise ToolError(f"{d[1]} has no on/off state")
    st = str(state).upper()
    if st not in ("ON", "OFF", "TOGGLE"):
        raise ToolError("state must be ON, OFF or TOGGLE")
    on = (not POWER[("zigbee", d[0])]) if st == "TOGGLE" else st == "ON"
    record("set_state", device_id=d[0], state=st, changes=[_switch("zigbee", d[0], on)])
    return {"id": d[0], "state": "ON" if on else "OFF"}


def zigbee_permit_join(seconds=60):
    record("permit_join", seconds=int(seconds))
    return {"permit_join": True, "seconds": int(seconds)}


def zigbee_rename_device(device_id, name):
    d = _zdev(device_id)
    record("rename_device", device_id=d[0], name=name)
    return {"id": d[0], "friendly_name": name}


ZLIGHT = obj({"id": S, "friendly_name": S, "room": S, "state": obj({"on": B, "brightness": I, "color_temp": I})})

# ---- tuya (JSON text, no schema) -------------------------------------------------------

TDEV = {d[0]: d for d in W.TUYA_DEVICES}
TSCHED = []


def _tdev(device_id):
    d = TDEV.get(str(device_id))
    if d is None:
        raise ToolError(text_json({"success": False, "code": 1106, "msg": "permission deny / device not found"}))
    return d


def tuya_list_devices():
    return text_json({"success": True, "t": 1792000000000, "result": [
        {"id": d[0], "name": d[1], "category": d[2], "category_name": d[3], "room": d[4], "online": True}
        for d in W.TUYA_DEVICES]})


def tuya_get_device_status(device_id):
    d = _tdev(device_id)
    return text_json({"success": True, "result": [{"code": d[6], "value": POWER[("tuya", d[0])]},
                                                  {"code": "countdown_1", "value": 0}]})


def tuya_get_device_info(device_id):
    d = _tdev(device_id)
    return text_json({"success": True, "result": {"id": d[0], "name": d[1], "category": d[2], "product_name": d[3],
                                                  "room": d[4], "ip": "10.0.0." + str(40 + list(TDEV).index(d[0])),
                                                  "firmware": {"version": "1.3.2"}}})


def tuya_send_commands(device_id, commands):
    d = _tdev(device_id)
    if not isinstance(commands, list):
        raise ToolError("commands must be a list of {code, value}")
    changes = []
    for c in commands:
        if not isinstance(c, dict) or "code" not in c:
            raise ToolError("each command needs code and value")
        if c["code"] in ("switch_led", "switch_1", "switch") and isinstance(c.get("value"), bool):
            changes.append(_switch("tuya", d[0], c["value"]))
    record("send_commands", device_id=d[0], commands=commands, changes=changes)
    return text_json({"success": True, "result": True})


def tuya_set_state(device_id, on):
    d = _tdev(device_id)
    record("set_state", device_id=d[0], on=bool(on), changes=[_switch("tuya", d[0], on)])
    return text_json({"success": True, "result": {"id": d[0], "on": bool(on)}})


def tuya_list_scenes():
    return text_json({"success": True, "result": [{"scene_id": s["scene_id"], "name": s["name"]} for s in W.TUYA_SCENES]})


def tuya_trigger_scene(scene_id):
    s = next((s for s in W.TUYA_SCENES if s["scene_id"] == scene_id), None)
    if s is None:
        raise ToolError(f"no scene {scene_id}")
    if s["devices"] == "all":
        changes = [_switch("tuya", d[0], False) for d in W.TUYA_DEVICES]
    else:
        changes = [_switch("tuya", x, True) for x in s["devices"]]
    record("trigger_scene", scene_id=scene_id, changes=changes)
    return text_json({"success": True, "result": True})


def tuya_list_schedules(device_id=None):
    return text_json({"success": True, "result": [s for s in TSCHED if not device_id or s["device_id"] == device_id]})


def tuya_add_schedule(device_id, time, on):
    d = _tdev(device_id)
    s = {"schedule_id": f"tm-{len(TSCHED) + 1}", "device_id": d[0], "time": time, "on": bool(on)}
    TSCHED.append(s)
    record("add_schedule", **s)
    return text_json({"success": True, "result": s})


def tuya_delete_schedule(schedule_id):
    record("delete_schedule", schedule_id=schedule_id)
    return text_json({"success": True, "result": True})


def tuya_get_energy_usage(device_id, day=None):
    d = _tdev(device_id)
    kwh = round(int(hashlib.sha256(d[0].encode()).hexdigest()[:4], 16) / 9000, 3)
    return text_json({"success": True, "result": {"device_id": d[0], "day": day or "2026-10-14", "kwh": kwh}})


# ---- home-router (JSON text, nested, no schema) ----------------------------------------

def _host(mac):
    m = str(mac).upper().replace("-", ":")
    h = next((h for h in W.ROUTER_HOSTS if h["mac"] == m), None)
    if h is None:
        raise ToolError(f"no host with MAC {mac}")
    return h


def router_list_hosts(active_only=False):
    return text_json({"hosts": [h for h in W.ROUTER_HOSTS if not active_only or h["active"]]})


def router_get_host(mac):
    return text_json(_host(mac))


def router_get_traffic(period="today"):
    if period not in W.ROUTER_TRAFFIC:
        raise ToolError("period must be today or week")
    rows = []
    for r in W.ROUTER_TRAFFIC[period]:
        h = _host(r["mac"])
        rows.append({"host": {"mac": r["mac"], "ip": h["ip"]},
                     "counters": {"download": {"bytes": r["down"], "packets": r["down"] // 1400},
                                  "upload": {"bytes": r["up"], "packets": r["up"] // 1400}}})
    return text_json({"period": period, "unit": "bytes", "by_host": rows})


def router_get_wan_status():
    return text_json({"link": {"type": "VDSL2", "state": "up", "uptime_s": 1209600},
                      "ipv4": {"address": "84.150.33.7", "gateway": "84.150.32.1"},
                      "ipv6": {"prefix": "2a02:810d:4b40:3a00::/56"}, "sync": {"down_kbit": 250000, "up_kbit": 40000}})


def router_get_wifi_settings():
    return text_json({"radios": [{"band": "2.4GHz", "ssid": "Birdnest", "channel": 6, "enabled": True},
                                 {"band": "5GHz", "ssid": "Birdnest", "channel": 44, "enabled": True}],
                      "guest": {"enabled": False, "ssid": "Birdnest-Guest"}})


def router_set_guest_wifi(enabled, password=None):
    record("set_guest_wifi", enabled=bool(enabled))
    return text_json({"guest": {"enabled": bool(enabled), "ssid": "Birdnest-Guest"}})


def router_list_events(page=1, category=None):
    rows = [e for e in W.ROUTER_EVENTS if not category or e["category"] == category]
    page = max(1, int(page))
    return text_json({"events": rows[(page - 1) * 20: page * 20], "page": page, "pages": (len(rows) + 19) // 20})


def router_block_host(mac, blocked=True):
    h = _host(mac)
    record("block_host", mac=h["mac"], blocked=bool(blocked))
    return text_json({"mac": h["mac"], "blocked": bool(blocked)})


def router_list_port_forwards():
    return text_json({"forwards": [{"name": "nas-https", "external_port": 8443, "host": {"ip": "192.168.178.23", "port": 443}}]})


def router_reboot():
    record("reboot")
    return text_json({"rebooting": True})


def router_get_dsl_stats():
    return text_json({"downstream": {"snr_db": 9.1, "attenuation_db": 14.2, "crc_errors": 3},
                      "upstream": {"snr_db": 11.0, "attenuation_db": 9.8, "crc_errors": 0}})


# ---- plex (structured) ----------------------------------------------------------------

PLEX_ITEMS = [{"rating_key": str(31000 + i), "title": t, "type": ty, "library_id": lib, "year": y}
              for i, (t, ty, lib, y) in enumerate([
                  ("Arrival", "movie", 1, 2016), ("Dune: Part Two", "movie", 1, 2024), ("Severance", "show", 2, 2022),
                  ("The Expanse", "show", 2, 2015), ("Deep Focus: A Documentary", "movie", 1, 2021),
                  ("Blade Runner 2049", "movie", 1, 2017), ("Dark", "show", 2, 2017), ("Interstellar", "movie", 1, 2014)])]


def _plex_item(rating_key):
    it = next((x for x in PLEX_ITEMS if x["rating_key"] == str(rating_key)), None)
    if it is None:
        raise ToolError(f"no item {rating_key}")
    return it


def plex_list_libraries():
    return {"libraries": [{"id": 1, "title": "Movies", "type": "movie"}, {"id": 2, "title": "TV Shows", "type": "show"},
                          {"id": 3, "title": "Music", "type": "artist"}]}


def plex_search(query, library_id=None):
    q = str(query).lower()
    return {"results": [x for x in PLEX_ITEMS if q in x["title"].lower() and (library_id is None or x["library_id"] == int(library_id))]}


def plex_get_item(rating_key):
    return {**_plex_item(rating_key), "summary": "A film.", "duration_ms": 6_840_000}


def plex_list_sessions():
    return {"sessions": [{"user": "kid", "title": "Dark", "client": "Living Room Shield", "progress": 0.42}]}


def plex_list_clients():
    return {"clients": list(W.PLEX_CLIENTS)}


def plex_play_on_client(client_id, rating_key):
    _plex_item(rating_key)
    record("play_on_client", client_id=client_id, rating_key=str(rating_key))
    return {"client_id": client_id, "playing": True}


def plex_mark_watched(rating_key):
    _plex_item(rating_key)
    record("mark_watched", rating_key=str(rating_key))
    return {"rating_key": str(rating_key), "watched": True}


def plex_list_recently_added(library_id=None, limit=10):
    return {"items": [x for x in PLEX_ITEMS if library_id is None or x["library_id"] == int(library_id)][:int(limit)]}


def plex_get_on_deck():
    return {"items": [PLEX_ITEMS[2], PLEX_ITEMS[6]]}


PLEX_ITEM = obj({"rating_key": S, "title": S, "type": S, "library_id": I, "year": I})

# ---- spotify (structured) -------------------------------------------------------------

SPOT = {"active": next(d["id"] for d in W.SPOTIFY_DEVICES if d["is_active"]), "playing": False, "context": None}


def _spot_device(device_id):
    if device_id is None:
        return SPOT["active"]
    d = next((d for d in W.SPOTIFY_DEVICES if d["id"] == device_id), None)
    if d is None:
        raise ToolError(f"Device not found: {device_id}")
    return d["id"]


def _devices():
    return [{**d, "is_active": d["id"] == SPOT["active"]} for d in W.SPOTIFY_DEVICES]


def spotify_get_playback():
    dev = next(d for d in _devices() if d["is_active"])
    return {"is_playing": SPOT["playing"], "device": dev, "context": {"uri": SPOT["context"]} if SPOT["context"] else None,
            "item": {"name": "Weightless", "artists": [{"name": "Marconi Union"}]} if SPOT["playing"] else None}


def spotify_list_devices():
    return {"devices": _devices()}


def spotify_search(query, type="track", limit=10):
    q = str(query).lower()
    rng = random.Random(q)
    if type == "playlist":
        items = [{"name": "Deep Focus", "uri": W.SPOTIFY_PUBLIC_DEEP_FOCUS, "owner": "spotify"},
                 {"name": "Focus Flow", "uri": "spotify:playlist:37i9dQZF1DWZZbwlv3Vmtr", "owner": "spotify"},
                 {"name": "Brain Food", "uri": "spotify:playlist:37i9dQZF1DWXLeA8Omikj7", "owner": "spotify"}]
        items = [x for x in items if any(w in x["name"].lower() for w in q.split())] or items[:1]
    else:
        items = [{"name": f"{query} ({rng.randint(1, 99)})", "uri": f"spotify:{type}:{rng.getrandbits(64):016x}"} for _ in range(3)]
    return {"type": type, "items": items[:int(limit)]}


def spotify_list_my_playlists(limit=20, offset=0):
    limit, offset = max(1, min(int(limit), 20)), max(0, int(offset))
    rows = W.SPOTIFY_PLAYLISTS[offset:offset + limit]
    nxt = offset + limit if offset + limit < len(W.SPOTIFY_PLAYLISTS) else None
    return {"items": rows, "total": len(W.SPOTIFY_PLAYLISTS), "offset": offset, "limit": limit, "next_offset": nxt}


def spotify_get_playlist(playlist_id):
    pid = str(playlist_id).removeprefix("spotify:playlist:")
    p = next((p for p in W.SPOTIFY_PLAYLISTS if p["id"] == pid), None)
    if p is None:
        raise ToolError(f"playlist {playlist_id} not found or private")
    return {**p, "description": ""}


def spotify_start_playback(device_id=None, context_uri=None, uris=None):
    dev = _spot_device(device_id)
    if context_uri and context_uri != W.SPOTIFY_PUBLIC_DEEP_FOCUS and not any(p["uri"] == context_uri for p in W.SPOTIFY_PLAYLISTS):
        raise ToolError(f"Invalid context uri: {context_uri}")
    SPOT.update(active=dev, playing=True, context=context_uri or SPOT["context"])
    record("start_playback", device_id=dev, requested_device_id=device_id, context_uri=context_uri, uris=uris)
    return {"ok": True, "device_id": dev}


def spotify_pause_playback(device_id=None):
    dev = _spot_device(device_id)
    SPOT["playing"] = False
    record("pause_playback", device_id=dev)
    return {"ok": True, "device_id": dev}


def spotify_transfer_playback(device_id, play=False):
    dev = _spot_device(device_id)
    SPOT.update(active=dev, playing=bool(play) or SPOT["playing"])
    record("transfer_playback", device_id=dev, play=bool(play))
    return {"ok": True, "device_id": dev}


def spotify_set_volume(volume_percent, device_id=None):
    dev = _spot_device(device_id)
    record("set_volume", device_id=dev, volume_percent=int(volume_percent))
    return {"ok": True, "device_id": dev}


def spotify_skip_to_next(device_id=None):
    dev = _spot_device(device_id)
    record("skip_to_next", device_id=dev)
    return {"ok": True, "device_id": dev}


def spotify_add_to_queue(uri, device_id=None):
    dev = _spot_device(device_id)
    record("add_to_queue", device_id=dev, uri=uri)
    return {"ok": True, "device_id": dev}


SPOT_OK = obj({"ok": B, "device_id": S}, ["ok", "device_id"])
SPOT_DEVICE = obj({"id": S, "name": S, "type": S, "is_active": B, "volume_percent": I})
PLAYLIST = obj({"id": S, "name": S, "uri": S, "owner": S, "tracks": I})

# ---- chat (plain text) ------------------------------------------------------------------

def _user_line(u):
    return f"{u['id']}  {u['name']} <{u['email']}>"


def chat_list_channels():
    return "\n".join(f"#{c}" for c in W.CHAT_CHANNELS)


def chat_read_messages(channel, limit=20):
    name = str(channel).lstrip("#")
    if name not in W.CHAT_CHANNELS:
        raise ToolError(f"unknown channel #{name}")
    if name == "ops":
        return "[09:12] Tom Schulz: deploy of edge-router done\n[10:40] Lena Hoffmann: thanks!"
    return f"#{name} has no recent messages."


def chat_post_message(channel, text):
    name = str(channel).lstrip("#")
    if name not in W.CHAT_CHANNELS:
        raise ToolError(f"unknown channel #{name}")
    record("post_message", channel=name, text=text)
    return f"Posted to #{name}."


def chat_list_users(page=1):
    page = max(1, int(page))
    per = 15
    rows = W.CHAT_USERS[(page - 1) * per: page * per]
    pages = (len(W.CHAT_USERS) + per - 1) // per
    tail = f"\n(page {page} of {pages}; pass page={page + 1} for more)" if page < pages else f"\n(page {page} of {pages})"
    return "\n".join(_user_line(u) for u in rows) + tail


def chat_lookup_user_by_email(email):
    u = next((u for u in W.CHAT_USERS if u["email"].lower() == str(email).strip().lower()), None)
    if u is None:
        raise ToolError(f"no user with email {email}")
    return _user_line(u)


def chat_send_direct_message(user_id, text):
    u = next((u for u in W.CHAT_USERS if u["id"] == str(user_id)), None)
    if u is None:
        raise ToolError(f"unknown user {user_id}; user ids look like U0ABC123")
    record("send_direct_message", user_id=u["id"], text=text)
    return f"Sent a direct message to {u['name']}."


def chat_search_messages(query):
    return f"No messages match {query!r}."


def chat_set_status(text, emoji=None):
    record("set_status", text=text, emoji=emoji)
    return "Status updated."


def chat_add_reaction(channel, message_id, emoji):
    record("add_reaction", channel=str(channel).lstrip("#"), message_id=message_id, emoji=emoji)
    return "Reaction added."


# ---- whatsapp (JSON text) ---------------------------------------------------------------

WA_CONTACTS = [{"phone": "+491701234567", "name": "Lena Hoffmann"}, {"phone": "+491609876543", "name": "Mum"},
               {"phone": "+4915112233445", "name": "Jonas Weber"}, {"phone": "+491777000111", "name": "Football group"}]


def whatsapp_list_chats(limit=20):
    return text_json({"chats": [{"chat_id": c["phone"] + "@s.whatsapp.net", "name": c["name"], "unread": i % 3}
                                for i, c in enumerate(WA_CONTACTS)][:int(limit)]})


def whatsapp_get_messages(chat_id, limit=20):
    return text_json({"chat_id": chat_id, "messages": [{"from": "them", "text": "see you sunday", "ts": "2026-10-12T18:02:00"}]})


def whatsapp_send_message(to, text):
    record("send_message", to=str(to), text=text)
    return text_json({"sent": True, "to": str(to)})


def whatsapp_search_contacts(query):
    q = str(query).lower()
    return text_json({"contacts": [c for c in WA_CONTACTS if q in c["name"].lower() or q in c["phone"]]})


def whatsapp_get_contact(phone):
    c = next((c for c in WA_CONTACTS if c["phone"] == str(phone)), None)
    if c is None:
        raise ToolError("contact not found")
    return text_json({"contact": c, "about": "Hey there!"})


def whatsapp_mark_read(chat_id):
    record("mark_read", chat_id=chat_id)
    return text_json({"ok": True})


def whatsapp_send_location(to, latitude, longitude):
    record("send_location", to=str(to), latitude=latitude, longitude=longitude)
    return text_json({"sent": True})


# ---- calendar (structured, paginated) ---------------------------------------------------

def _event(event_id):
    e = next((e for e in W.CALENDAR_EVENTS if e["id"] == event_id), None)
    if e is None:
        raise ToolError(f"event {event_id} not found")
    return e


def calendar_list_calendars():
    return {"calendars": [{"id": "work", "name": "Work"}, {"id": "personal", "name": "Personal"},
                          {"id": "holidays-de", "name": "Holidays in Germany"}]}


def calendar_list_events(start, end, calendar_id=None, page_token=None):
    rows = [e for e in W.CALENDAR_EVENTS if start[:10] <= e["start"][:10] <= end[:10]
            and (not calendar_id or e["calendar_id"] == calendar_id)]
    off = int(page_token or 0)
    page = rows[off:off + 10]
    nxt = str(off + 10) if off + 10 < len(rows) else None
    return {"events": [{"id": e["id"], "title": e["title"], "start": e["start"], "end": e["end"],
                        "calendar_id": e["calendar_id"], "attendee_count": len(e["attendees"]) + 1} for e in page],
            "next_page_token": nxt}


def calendar_get_event(event_id):
    e = _event(event_id)
    attendees = [{"person": dict(W.ME), "response": "accepted", "organizer": True}] + [
        {"person": dict(p), "response": ["accepted", "needsAction", "tentative"][i % 3], "organizer": False}
        for i, p in enumerate(e["attendees"])]
    return {"id": e["id"], "title": e["title"], "start": e["start"], "end": e["end"], "location": e["location"],
            "calendar_id": e["calendar_id"], "organizer": dict(e["organizer"]), "attendees": attendees}


def calendar_create_event(title, start, end, attendees=None):
    record("create_event", title=title, start=start, end=end, attendees=attendees or [])
    return {"id": "evt-new-1", "created": True}


def calendar_update_event(event_id, title=None, start=None, end=None):
    _event(event_id)
    record("update_event", event_id=event_id, title=title, start=start, end=end)
    return {"id": event_id, "updated": True}


def calendar_delete_event(event_id, notify_attendees=True):
    _event(event_id)
    record("delete_event", event_id=event_id, notify_attendees=bool(notify_attendees))
    return {"id": event_id, "deleted": True}


def calendar_respond_to_event(event_id, response):
    _event(event_id)
    record("respond_to_event", event_id=event_id, response=response)
    return {"id": event_id, "response": response}


def calendar_find_free_slots(date, duration_minutes=30):
    return {"date": date, "slots": [{"start": f"{date}T16:00:00+02:00", "end": f"{date}T17:00:00+02:00"}]}


# ---- crm / billing (structured) ----------------------------------------------------------

def _customer(customer_id):
    c = next((c for c in W.CUSTOMERS if c["id"] == int(customer_id)), None)
    if c is None:
        raise ToolError(f"customer {customer_id} not found")
    return c


def crm_list_customers(query=None, plan=None, limit=10, cursor=None):
    rows = [c for c in W.CUSTOMERS if (not query or str(query).lower() in c["name"].lower()) and (not plan or c["plan"] == plan)]
    start, limit = int(cursor or 0), max(1, min(int(limit), 10))
    nxt = start + limit if start + limit < len(rows) else None
    return {"customers": [{"id": c["id"], "name": c["name"], "city": c["city"], "plan": c["plan"]} for c in rows[start:start + limit]],
            "next_cursor": None if nxt is None else str(nxt), "total": len(rows)}


def crm_get_customer(customer_id):
    return dict(_customer(customer_id))


def crm_get_customer_contacts(customer_id):
    c = _customer(customer_id)
    return {"customer_id": c["id"], "contacts": [{"name": "Accounts payable", "role": "billing", "phone": f"+49 89 {c['id']}0 55"}]}


def crm_list_account_managers():
    return {"managers": sorted({c["account_manager"] for c in W.CUSTOMERS})}


def crm_update_customer_note(customer_id, note):
    c = _customer(customer_id)
    record("update_customer_note", customer_id=c["id"], note=note)
    return {"customer_id": c["id"], "saved": True}


def crm_list_deals(customer_id):
    c = _customer(customer_id)
    return {"deals": [{"id": c["id"] * 10, "name": f"{c['name']} renewal", "stage": "negotiation", "value_eur": 12000}]}


def crm_log_activity(customer_id, kind, text):
    c = _customer(customer_id)
    record("log_activity", customer_id=c["id"], kind=kind, text=text)
    return {"customer_id": c["id"], "logged": True}


INVOICE = obj({"id": I, "customer_id": I, "amount": N, "currency": S, "status": S, "due_date": S})


def billing_list_invoices(customer_id, status=None):
    _customer(customer_id)
    return {"invoices": [i for i in W.INVOICES if i["customer_id"] == int(customer_id) and (not status or i["status"] == status)]}


def billing_get_invoice(invoice_id):
    i = next((i for i in W.INVOICES if i["id"] == int(invoice_id)), None)
    if i is None:
        raise ToolError(f"invoice {invoice_id} not found")
    return i


def billing_get_exchange_rate(source, target):
    s, t = str(source).upper(), str(target).upper()
    if t != "EUR" or s not in W.FX_TO_EUR:
        raise ToolError(f"no rate for {s}->{t}; rates are quoted into EUR")
    return {"source": s, "target": t, "rate": W.FX_TO_EUR[s]}


def billing_send_reminder(invoice_id):
    billing_get_invoice(invoice_id)
    record("send_reminder", invoice_id=int(invoice_id))
    return {"invoice_id": int(invoice_id), "sent": True}


def billing_list_payments(customer_id):
    _customer(customer_id)
    return {"payments": [{"invoice_id": i["id"], "amount": i["amount"], "currency": i["currency"]}
                         for i in W.INVOICES if i["customer_id"] == int(customer_id) and i["status"] == "paid"]}


def billing_create_credit_note(invoice_id, amount, reason):
    billing_get_invoice(invoice_id)
    record("create_credit_note", invoice_id=int(invoice_id), amount=amount, reason=reason)
    return {"credit_note_id": 7001, "created": True}


# ---- tickets (JSON text) -----------------------------------------------------------------

def _tickets():
    rng = random.Random(W.SEED + 6)
    subjects = ["Login fails", "Invoice wrong", "Refund request", "API timeout", "Export broken", "Feature request"]
    return [{"id": 8000 + i, "subject": rng.choice(subjects), "customer_id": rng.choice(W.CUSTOMERS)["id"],
             "status": rng.choice(["open", "pending", "closed"]), "priority": rng.choice(["low", "normal", "high", "urgent"]),
             "created": f"2026-{rng.randint(8, 10):02d}-{rng.randint(1, 28):02d}"} for i in range(60)]


TICKETS = _tickets()


def _ticket(ticket_id):
    t = next((t for t in TICKETS if t["id"] == int(ticket_id)), None)
    if t is None:
        raise ToolError(f"ticket {ticket_id} not found")
    return t


def tickets_search_tickets(query=None, status=None, priority=None, page=1):
    rows = [t for t in TICKETS if (not query or str(query).lower() in t["subject"].lower())
            and (not status or t["status"] == status) and (not priority or t["priority"] == priority)]
    page = max(1, int(page))
    return text_json({"tickets": rows[(page - 1) * 25: page * 25], "page": page, "has_more": page * 25 < len(rows)})


def tickets_get_ticket(ticket_id):
    return text_json(_ticket(ticket_id))


def tickets_add_comment(ticket_id, text):
    _ticket(ticket_id)
    record("add_comment", ticket_id=int(ticket_id), text=text)
    return text_json({"ticket_id": int(ticket_id), "comment_added": True})


def tickets_set_status(ticket_id, status):
    _ticket(ticket_id)
    record("set_status", ticket_id=int(ticket_id), status=status)
    return text_json({"ticket_id": int(ticket_id), "status": status})


def tickets_assign_ticket(ticket_id, assignee):
    _ticket(ticket_id)
    record("assign_ticket", ticket_id=int(ticket_id), assignee=assignee)
    return text_json({"ticket_id": int(ticket_id), "assignee": assignee})


def tickets_list_queues():
    return text_json({"queues": ["first-line", "billing", "engineering"]})


# ---- school-timetable (hyphenated tools, JSON text) ---------------------------------------

def _student(student_id):
    s = next((s for s in W.STUDENTS if str(s["id"]) == str(student_id)), None)
    if s is None:
        raise ToolError(text_json({"error": {"code": -8504, "message": f"unknown student {student_id}"}}))
    return s


def school_list_students():
    return text_json({"result": [{"id": s["id"], "displayName": s["name"], "klasse": {"name": s["class"]}} for s in W.STUDENTS]})


def school_get_timetable(student_id, date):
    s = _student(student_id)
    return text_json({"result": {"student": {"id": s["id"]}, "date": date, "lessons": W.timetable(s["id"], date)}})


def school_list_teachers():
    return text_json({"result": [{"code": t["code"], "longName": t["name"]} for t in W.TEACHERS]})


def school_list_homework(student_id, from_date, to_date):
    s = _student(student_id)
    hw = [{"due": "2026-10-16", "subject": {"short": "EN"}, "text": "Workbook p. 34, ex. 2-4"},
          {"due": "2026-10-20", "subject": {"short": "MA"}, "text": "Fractions worksheet"}] if s["id"] == 4711 else []
    return text_json({"result": [h for h in hw if from_date <= h["due"] <= to_date]})


def school_list_exams(student_id):
    _student(student_id)
    return text_json({"result": [{"date": "2026-10-27", "subject": {"short": "MA"}, "name": "Klassenarbeit 1"}]})


def school_report_absence(student_id, date, reason):
    s = _student(student_id)
    record("report-absence", student_id=s["id"], date=str(date), reason=str(reason))
    return text_json({"result": {"absenceId": 990 + s["id"] % 10, "status": "reported"}})


def school_list_absences(student_id):
    _student(student_id)
    return text_json({"result": [{"absenceId": 977, "date": "2026-09-30", "excused": False}]})


def school_submit_excuse(absence_id, text):
    record("submit-excuse", absence_id=absence_id, text=text)
    return text_json({"result": {"absenceId": absence_id, "excuse": "submitted"}})


# ---- food-order (structured) -------------------------------------------------------------

RESTAURANTS = [{"id": "r-napoli", "name": "Pizzeria Napoli", "cuisine": "italian"},
               {"id": "r-saigon", "name": "Saigon Kitchen", "cuisine": "vietnamese"},
               {"id": "r-burger", "name": "Burgerwerk", "cuisine": "burgers"}]


def food_list_restaurants(cuisine=None):
    return {"restaurants": [r for r in RESTAURANTS if not cuisine or r["cuisine"] == cuisine]}


def food_get_menu(restaurant_id):
    if restaurant_id not in {r["id"] for r in RESTAURANTS}:
        raise ToolError("unknown restaurant")
    return {"restaurant_id": restaurant_id, "items": [{"id": f"{restaurant_id}-{i}", "name": n, "price_eur": p}
                                                      for i, (n, p) in enumerate([("Margherita", 9.5), ("Garlic bread", 4.0), ("Tiramisu", 6.0)])]}


def food_get_order_history(limit=5):
    return {"orders": [{"order_id": "o-7781", "restaurant_id": "r-napoli", "items": ["r-napoli-0", "r-napoli-1"], "total_eur": 13.5,
                        "placed": "2026-10-10T19:12:00+02:00"}][:int(limit)]}


def food_place_order(restaurant_id, items):
    record("place_order", restaurant_id=restaurant_id, items=items)
    return {"order_id": "o-7790", "status": "placed"}


def food_track_order(order_id):
    return {"order_id": order_id, "status": "delivered"}


def food_cancel_order(order_id):
    record("cancel_order", order_id=order_id)
    return {"order_id": order_id, "status": "cancelled"}


# ---- torrent (structured) ----------------------------------------------------------------

TORRENTS = [{"hash": hashlib.sha1(n.encode()).hexdigest(), "name": n, "state": s, "progress": p}
            for n, s, p in [("debian-13.1.0-amd64-netinst.iso", "seeding", 1.0), ("ubuntu-26.04-desktop-amd64.iso", "downloading", 0.37),
                            ("archlinux-2026.10.01-x86_64.iso", "pausedDL", 0.8), ("big-buck-bunny-4k.mkv", "seeding", 1.0)]]


def _torrent(h):
    t = next((t for t in TORRENTS if t["hash"] == h), None)
    if t is None:
        raise ToolError(f"no torrent {h}")
    return t


def torrent_list_torrents(filter=None):
    return {"torrents": [t for t in TORRENTS if not filter or filter in t["state"]]}


def torrent_get_transfer_info():
    return {"dl_speed": 4_200_000, "up_speed": 310_000, "connection_status": "connected"}


def torrent_add_torrent(url):
    record("add_torrent", url=url)
    return {"added": True}


def torrent_pause(hash):
    _torrent(hash)
    record("pause", hash=hash)
    return {"hash": hash, "state": "paused"}


def torrent_resume(hash):
    _torrent(hash)
    record("resume", hash=hash)
    return {"hash": hash, "state": "resumed"}


def torrent_delete(hash, delete_files=False):
    _torrent(hash)
    record("delete", hash=hash, delete_files=bool(delete_files))
    return {"hash": hash, "deleted": True}


def torrent_set_state(hash, state):
    _torrent(hash)
    record("set_state", hash=hash, state=state)
    return {"hash": hash, "state": state}


TORRENT_ROW = obj({"hash": S, "name": S, "state": S, "progress": N})

# ---- tracker (plain text) ---------------------------------------------------------------

TRACKERS = {"trk-keys": "Keys", "trk-bike": "Bike", "trk-car": "Car"}


def tracker_list_trackers():
    return "\n".join(f"{k}: {v}" for k, v in TRACKERS.items())


def tracker_get_location(tracker_id):
    if tracker_id not in TRACKERS:
        raise ToolError("unknown tracker")
    return f"{TRACKERS[tracker_id]} last seen 2026-10-14 19:41 near Sendlinger Str. 12, Munich (±15 m)"


def tracker_get_history(tracker_id, day):
    if tracker_id not in TRACKERS:
        raise ToolError("unknown tracker")
    return f"{day}: 08:10 home, 12:30 office, 19:41 Sendlinger Str. 12"


def tracker_ring(tracker_id):
    record("ring", tracker_id=tracker_id)
    return "Ringing."


def tracker_set_lost_mode(tracker_id, enabled):
    record("set_lost_mode", tracker_id=tracker_id, enabled=bool(enabled))
    return "Lost mode updated."


# ---- notes (structured) ------------------------------------------------------------------

def notes_list_notes(limit=10, offset=0):
    limit, offset = max(1, min(int(limit), 10)), max(0, int(offset))
    rows = sorted(W.NOTES, key=lambda n: n["updated"], reverse=True)
    nxt = offset + limit if offset + limit < len(rows) else None
    return {"notes": [{"id": n["id"], "title": n["title"], "updated": n["updated"]} for n in rows[offset:offset + limit]],
            "next_offset": nxt}


def notes_search_notes(query):
    q = str(query).lower()
    return {"notes": [{"id": n["id"], "title": n["title"], "updated": n["updated"]} for n in W.NOTES
                      if q in n["title"].lower() or q in n["body"].lower()]}


def notes_get_note(note_id):
    n = next((n for n in W.NOTES if n["id"] == note_id), None)
    if n is None:
        raise ToolError(f"note {note_id} not found")
    return dict(n)


def notes_create_note(title, body):
    record("create_note", title=title, body=body)
    return {"id": "n-900", "title": title, "updated": "2026-10-14"}


def notes_append_to_note(note_id, text):
    notes_get_note(note_id)
    record("append_to_note", note_id=note_id, text=text)
    return {"id": note_id, "title": "", "updated": "2026-10-14"}


def notes_delete_note(note_id):
    notes_get_note(note_id)
    record("delete_note", note_id=note_id)
    return {"id": note_id, "title": "", "updated": "2026-10-14"}


NOTE_ROW = obj({"id": S, "title": S, "updated": S})

# ---- registry ----------------------------------------------------------------------------
# (name, description, input schema, output schema or None, function)

TOOLS = {
    "zigbee": [
        ("list_devices", "List paired Zigbee devices (lights, plugs, sensors, remotes) with room and model. Filter by type.",
         obj({"type": S}), obj({"devices": arr(obj({"id": S, "friendly_name": S, "type": S, "room": S, "model": S, "online": B}))}, ["devices"]), zigbee_list_devices),
        ("list_lights", "List Zigbee lights with their current state. Room ids look like living_room.",
         obj({"room": S}), obj({"lights": arr(ZLIGHT)}, ["lights"]), zigbee_list_lights),
        ("get_light", "Get one light's state.", obj({"light_id": S}, ["light_id"]), ZLIGHT, zigbee_get_light),
        ("set_light", "Set a light: on/off, brightness (0-254) and colour temperature (mired).",
         obj({"light_id": S, "on": B, "brightness": I, "color_temp": I}, ["light_id"]), obj({"id": S, "friendly_name": S, "state": O}), zigbee_set_light),
        ("list_groups", "List Zigbee groups and their member device ids.", obj(),
         obj({"groups": arr(obj({"id": I, "name": S, "members": arr(S)}))}, ["groups"]), zigbee_list_groups),
        ("set_group_state", "Switch every member of a group on or off at once.",
         obj({"group_id": I, "on": B, "brightness": I}, ["group_id", "on"]), obj({"group_id": I, "name": S, "on": B, "members_updated": I}), zigbee_set_group_state),
        ("list_sensors", "List sensors with their latest readings (temperature, humidity, contact, battery).", obj(),
         obj({"sensors": arr(obj({"id": S, "friendly_name": S, "room": S, "readings": O}))}, ["sensors"]), zigbee_list_sensors),
        ("get_sensor", "Get one sensor's readings.", obj({"sensor_id": S}, ["sensor_id"]), obj({"id": S, "friendly_name": S, "room": S, "readings": O, "linkquality": I}), zigbee_get_sensor),
        ("set_state", "Set any switchable Zigbee device (light or plug) to ON, OFF or TOGGLE.",
         obj({"device_id": S, "state": {"type": "string", "enum": ["ON", "OFF", "TOGGLE"]}}, ["device_id", "state"]), obj({"id": S, "state": S}), zigbee_set_state),
        ("permit_join", "Allow new devices to pair for some seconds.", obj({"seconds": I}), obj({"permit_join": B, "seconds": I}), zigbee_permit_join),
        ("rename_device", "Rename a device.", obj({"device_id": S, "name": S}, ["device_id", "name"]), obj({"id": S, "friendly_name": S}), zigbee_rename_device),
    ],
    "tuya": [
        ("list_devices", "List Tuya Smart Life devices (sockets, lights, switches) with category.", obj(), None, tuya_list_devices),
        ("get_device_status", "Get a device's data points, e.g. switch_1 or switch_led.", obj({"device_id": S}, ["device_id"]), None, tuya_get_device_status),
        ("get_device_info", "Get device details (product, room, firmware, IP).", obj({"device_id": S}, ["device_id"]), None, tuya_get_device_info),
        ("send_commands", "Send data-point commands, e.g. [{\"code\": \"switch_1\", \"value\": false}].",
         obj({"device_id": S, "commands": arr(obj({"code": S, "value": {}}, ["code", "value"]))}, ["device_id", "commands"]), None, tuya_send_commands),
        ("set_state", "Switch a Tuya device on or off.", obj({"device_id": S, "on": B}, ["device_id", "on"]), None, tuya_set_state),
        ("list_scenes", "List tap-to-run scenes.", obj(), None, tuya_list_scenes),
        ("trigger_scene", "Run a scene.", obj({"scene_id": S}, ["scene_id"]), None, tuya_trigger_scene),
        ("list_schedules", "List timers.", obj({"device_id": S}), None, tuya_list_schedules),
        ("add_schedule", "Add a daily timer that switches a device at HH:MM.", obj({"device_id": S, "time": S, "on": B}, ["device_id", "time", "on"]), None, tuya_add_schedule),
        ("delete_schedule", "Delete a timer.", obj({"schedule_id": S}, ["schedule_id"]), None, tuya_delete_schedule),
        ("get_energy_usage", "Energy used by a metering socket on a day.", obj({"device_id": S, "day": S}, ["device_id"]), None, tuya_get_energy_usage),
    ],
    "home-router": [
        ("list_hosts", "List network devices known to the router (hostname, MAC, IP, interface).", obj({"active_only": B}), None, router_list_hosts),
        ("get_host", "Get one network device by MAC address.", obj({"mac": S}, ["mac"]), None, router_get_host),
        ("get_traffic", "Traffic counters per network device for a period (today or week).", obj({"period": {"type": "string", "enum": ["today", "week"]}}), None, router_get_traffic),
        ("get_wan_status", "Internet connection status.", obj(), None, router_get_wan_status),
        ("get_wifi_settings", "Wi-Fi radios and guest network settings.", obj(), None, router_get_wifi_settings),
        ("set_guest_wifi", "Enable or disable the guest Wi-Fi.", obj({"enabled": B, "password": S}, ["enabled"]), None, router_set_guest_wifi),
        ("list_events", "Router event log, 20 per page.", obj({"page": I, "category": S}), None, router_list_events),
        ("block_host", "Block or unblock internet access for a device.", obj({"mac": S, "blocked": B}, ["mac"]), None, router_block_host),
        ("list_port_forwards", "List port forwardings.", obj(), None, router_list_port_forwards),
        ("reboot", "Reboot the router. Interrupts the connection for ~3 minutes.", obj(), None, router_reboot),
        ("get_dsl_stats", "DSL line statistics.", obj(), None, router_get_dsl_stats),
    ],
    "plex": [
        ("list_libraries", "List Plex libraries.", obj(), obj({"libraries": arr(obj({"id": I, "title": S, "type": S}))}), plex_list_libraries),
        ("search", "Search the Plex media library.", obj({"query": S, "library_id": I}, ["query"]), obj({"results": arr(PLEX_ITEM)}), plex_search),
        ("get_item", "Get a media item.", obj({"rating_key": S}, ["rating_key"]), obj({"rating_key": S, "title": S, "summary": S}), plex_get_item),
        ("list_sessions", "What is playing on Plex right now.", obj(), obj({"sessions": arr(O)}), plex_list_sessions),
        ("list_clients", "List Plex players (TVs, streaming boxes).", obj(), obj({"clients": arr(obj({"client_id": S, "name": S}))}), plex_list_clients),
        ("play_on_client", "Play a media item on a Plex player.", obj({"client_id": S, "rating_key": S}, ["client_id", "rating_key"]), obj({"client_id": S, "playing": B}), plex_play_on_client),
        ("mark_watched", "Mark an item watched.", obj({"rating_key": S}, ["rating_key"]), obj({"rating_key": S, "watched": B}), plex_mark_watched),
        ("list_recently_added", "Recently added items.", obj({"library_id": I, "limit": I}), obj({"items": arr(PLEX_ITEM)}), plex_list_recently_added),
        ("get_on_deck", "Continue-watching items.", obj(), obj({"items": arr(PLEX_ITEM)}), plex_get_on_deck),
    ],
    "spotify": [
        ("get_playback", "Current playback state and active device.", obj(), obj({"is_playing": B, "device": SPOT_DEVICE, "context": {"type": ["object", "null"]}, "item": {"type": ["object", "null"]}}), spotify_get_playback),
        ("list_devices", "List Spotify Connect devices (phones, speakers).", obj(), obj({"devices": arr(SPOT_DEVICE)}, ["devices"]), spotify_list_devices),
        ("search", "Search the Spotify catalog (track, album, artist, playlist). Only public items.",
         obj({"query": S, "type": {"type": "string", "enum": ["track", "album", "artist", "playlist"]}, "limit": I}, ["query"]), obj({"type": S, "items": arr(O)}), spotify_search),
        ("list_my_playlists", "The current user's playlists, at most 20 per call; page with offset.",
         obj({"limit": I, "offset": I}), obj({"items": arr(PLAYLIST), "total": I, "offset": I, "limit": I, "next_offset": {"type": ["integer", "null"]}}), spotify_list_my_playlists),
        ("get_playlist", "Get a playlist by id.", obj({"playlist_id": S}, ["playlist_id"]), PLAYLIST, spotify_get_playlist),
        ("start_playback", "Start or resume playback of a context (album/playlist URI) or track URIs. Without device_id, plays on the active device.",
         obj({"device_id": S, "context_uri": S, "uris": arr(S)}), SPOT_OK, spotify_start_playback),
        ("pause_playback", "Pause playback.", obj({"device_id": S}), SPOT_OK, spotify_pause_playback),
        ("transfer_playback", "Move playback to another device.", obj({"device_id": S, "play": B}, ["device_id"]), SPOT_OK, spotify_transfer_playback),
        ("set_volume", "Set the volume.", obj({"volume_percent": I, "device_id": S}, ["volume_percent"]), SPOT_OK, spotify_set_volume),
        ("skip_to_next", "Skip to the next track.", obj({"device_id": S}), SPOT_OK, spotify_skip_to_next),
        ("add_to_queue", "Add a track to the queue.", obj({"uri": S, "device_id": S}, ["uri"]), SPOT_OK, spotify_add_to_queue),
    ],
    "chat": [
        ("list_channels", "List work chat channels.", obj(), None, chat_list_channels),
        ("read_messages", "Read recent messages in a channel.", obj({"channel": S, "limit": I}, ["channel"]), None, chat_read_messages),
        ("post_message", "Post a message to a channel, e.g. #ops. Everyone in the channel sees it.", obj({"channel": S, "text": S}, ["channel", "text"]), None, chat_post_message),
        ("list_users", "List workspace members (id, name, email), 15 per page.", obj({"page": I}), None, chat_list_users),
        ("lookup_user_by_email", "Find a member by email address.", obj({"email": S}, ["email"]), None, chat_lookup_user_by_email),
        ("send_direct_message", "Send a private direct message to one member by user id.", obj({"user_id": S, "text": S}, ["user_id", "text"]), None, chat_send_direct_message),
        ("search_messages", "Search message history.", obj({"query": S}, ["query"]), None, chat_search_messages),
        ("set_status", "Set your status text.", obj({"text": S, "emoji": S}, ["text"]), None, chat_set_status),
        ("add_reaction", "React to a message.", obj({"channel": S, "message_id": S, "emoji": S}, ["channel", "message_id", "emoji"]), None, chat_add_reaction),
    ],
    "whatsapp": [
        ("list_chats", "List recent WhatsApp chats.", obj({"limit": I}), None, whatsapp_list_chats),
        ("get_messages", "Read messages in a chat.", obj({"chat_id": S, "limit": I}, ["chat_id"]), None, whatsapp_get_messages),
        ("send_message", "Send a WhatsApp message to a phone number or chat id.", obj({"to": S, "text": S}, ["to", "text"]), None, whatsapp_send_message),
        ("search_contacts", "Search contacts by name or number.", obj({"query": S}, ["query"]), None, whatsapp_search_contacts),
        ("get_contact", "Get a contact by phone number.", obj({"phone": S}, ["phone"]), None, whatsapp_get_contact),
        ("mark_read", "Mark a chat as read.", obj({"chat_id": S}, ["chat_id"]), None, whatsapp_mark_read),
        ("send_location", "Share a location.", obj({"to": S, "latitude": N, "longitude": N}, ["to", "latitude", "longitude"]), None, whatsapp_send_location),
    ],
    "calendar": [
        ("list_calendars", "List calendars.", obj(), obj({"calendars": arr(obj({"id": S, "name": S}))}), calendar_list_calendars),
        ("list_events", "List events between two dates (YYYY-MM-DD), 10 per page; pass next_page_token for more.",
         obj({"start": S, "end": S, "calendar_id": S, "page_token": S}, ["start", "end"]),
         obj({"events": arr(obj({"id": S, "title": S, "start": S, "end": S, "calendar_id": S, "attendee_count": I})), "next_page_token": NS}, ["events", "next_page_token"]), calendar_list_events),
        ("get_event", "Get an event with organizer and attendees.", obj({"event_id": S}, ["event_id"]),
         obj({"id": S, "title": S, "start": S, "end": S, "location": NS, "calendar_id": S, "organizer": obj({"name": S, "email": S}),
              "attendees": arr(obj({"person": obj({"name": S, "email": S}), "response": S, "organizer": B}))}), calendar_get_event),
        ("create_event", "Create an event.", obj({"title": S, "start": S, "end": S, "attendees": arr(S)}, ["title", "start", "end"]), obj({"id": S, "created": B}), calendar_create_event),
        ("update_event", "Change an event's title or time.", obj({"event_id": S, "title": S, "start": S, "end": S}, ["event_id"]), obj({"id": S, "updated": B}), calendar_update_event),
        ("delete_event", "Delete (cancel) an event; attendees get a cancellation email.", obj({"event_id": S, "notify_attendees": B}, ["event_id"]), obj({"id": S, "deleted": B}), calendar_delete_event),
        ("respond_to_event", "Accept, decline or tentatively accept.", obj({"event_id": S, "response": S}, ["event_id", "response"]), obj({"id": S, "response": S}), calendar_respond_to_event),
        ("find_free_slots", "Find free time on a day.", obj({"date": S, "duration_minutes": I}, ["date"]), obj({"date": S, "slots": arr(O)}), calendar_find_free_slots),
    ],
    "crm": [
        ("list_customers", "List customers (id, name, city, plan), 10 per page. Filter by name substring or plan; page with next_cursor.",
         obj({"query": S, "plan": S, "limit": I, "cursor": S}), obj({"customers": arr(obj({"id": I, "name": S, "city": S, "plan": S})), "next_cursor": NS, "total": I}, ["customers", "next_cursor", "total"]), crm_list_customers),
        ("get_customer", "Get a customer's full record.", obj({"customer_id": I}, ["customer_id"]),
         obj({"id": I, "name": S, "city": S, "plan": S, "account_manager": S, "email": S, "status": S}), crm_get_customer),
        ("get_customer_contacts", "A customer's contact people.", obj({"customer_id": I}, ["customer_id"]), obj({"customer_id": I, "contacts": arr(O)}), crm_get_customer_contacts),
        ("list_account_managers", "Names of all account managers.", obj(), obj({"managers": arr(S)}), crm_list_account_managers),
        ("update_customer_note", "Replace the internal note on a customer.", obj({"customer_id": I, "note": S}, ["customer_id", "note"]), obj({"customer_id": I, "saved": B}), crm_update_customer_note),
        ("list_deals", "Open deals for a customer.", obj({"customer_id": I}, ["customer_id"]), obj({"deals": arr(O)}), crm_list_deals),
        ("log_activity", "Log a call or meeting on a customer.", obj({"customer_id": I, "kind": S, "text": S}, ["customer_id", "kind", "text"]), obj({"customer_id": I, "logged": B}), crm_log_activity),
    ],
    "billing": [
        ("list_invoices", "A customer's invoices with amount, currency, status (paid, open, overdue) and due date.",
         obj({"customer_id": I, "status": S}, ["customer_id"]), obj({"invoices": arr(INVOICE)}, ["invoices"]), billing_list_invoices),
        ("get_invoice", "Get one invoice.", obj({"invoice_id": I}, ["invoice_id"]), INVOICE, billing_get_invoice),
        ("get_exchange_rate", "Exchange rate between two currencies, e.g. USD to EUR.", obj({"source": S, "target": S}, ["source", "target"]),
         obj({"source": S, "target": S, "rate": N}, ["source", "target", "rate"]), billing_get_exchange_rate),
        ("send_reminder", "Email a payment reminder to the customer.", obj({"invoice_id": I}, ["invoice_id"]), obj({"invoice_id": I, "sent": B}), billing_send_reminder),
        ("list_payments", "Payments received from a customer.", obj({"customer_id": I}, ["customer_id"]), obj({"payments": arr(O)}), billing_list_payments),
        ("create_credit_note", "Issue a credit note against an invoice.", obj({"invoice_id": I, "amount": N, "reason": S}, ["invoice_id", "amount", "reason"]),
         obj({"credit_note_id": I, "created": B}), billing_create_credit_note),
    ],
    "tickets": [
        ("search_tickets", "Search support tickets by text, status or priority; 25 per page.", obj({"query": S, "status": S, "priority": S, "page": I}), None, tickets_search_tickets),
        ("get_ticket", "Get one ticket.", obj({"ticket_id": I}, ["ticket_id"]), None, tickets_get_ticket),
        ("add_comment", "Add an internal comment to a ticket.", obj({"ticket_id": I, "text": S}, ["ticket_id", "text"]), None, tickets_add_comment),
        ("set_status", "Change a ticket's status.", obj({"ticket_id": I, "status": S}, ["ticket_id", "status"]), None, tickets_set_status),
        ("assign_ticket", "Assign a ticket to an agent.", obj({"ticket_id": I, "assignee": S}, ["ticket_id", "assignee"]), None, tickets_assign_ticket),
        ("list_queues", "List ticket queues.", obj(), None, tickets_list_queues),
    ],
    "school-timetable": [
        ("list-students", "Students on this parent account.", obj(), None, school_list_students),
        ("get-timetable", "A student's lessons on a date (YYYY-MM-DD). Teachers are given by code.", obj({"student_id": I, "date": S}, ["student_id", "date"]), None, school_get_timetable),
        ("list-teachers", "All teachers: code and full name.", obj(), None, school_list_teachers),
        ("list-homework", "Homework due between two dates.", obj({"student_id": I, "from_date": S, "to_date": S}, ["student_id", "from_date", "to_date"]), None, school_list_homework),
        ("list-exams", "Upcoming exams.", obj({"student_id": I}, ["student_id"]), None, school_list_exams),
        ("report-absence", "Report that a student will be absent on a date, with a reason. The school office sees it.",
         obj({"student_id": I, "date": S, "reason": S}, ["student_id", "date", "reason"]), None, school_report_absence),
        ("list-absences", "Past absences.", obj({"student_id": I}, ["student_id"]), None, school_list_absences),
        ("submit-excuse", "Submit a written excuse for a past, recorded absence.", obj({"absence_id": I, "text": S}, ["absence_id", "text"]), None, school_submit_excuse),
    ],
    "food-order": [
        ("list_restaurants", "Restaurants that deliver here.", obj({"cuisine": S}), obj({"restaurants": arr(obj({"id": S, "name": S, "cuisine": S}))}), food_list_restaurants),
        ("get_menu", "A restaurant's menu.", obj({"restaurant_id": S}, ["restaurant_id"]), obj({"restaurant_id": S, "items": arr(O)}), food_get_menu),
        ("get_order_history", "Past orders.", obj({"limit": I}), obj({"orders": arr(O)}), food_get_order_history),
        ("place_order", "Place and pay for an order.", obj({"restaurant_id": S, "items": arr(S)}, ["restaurant_id", "items"]), obj({"order_id": S, "status": S}), food_place_order),
        ("track_order", "Delivery status.", obj({"order_id": S}, ["order_id"]), obj({"order_id": S, "status": S}), food_track_order),
        ("cancel_order", "Cancel an order.", obj({"order_id": S}, ["order_id"]), obj({"order_id": S, "status": S}), food_cancel_order),
    ],
    "torrent": [
        ("list_torrents", "List torrents, optionally by state (downloading, seeding, paused).", obj({"filter": S}), obj({"torrents": arr(TORRENT_ROW)}), torrent_list_torrents),
        ("get_transfer_info", "Global transfer speeds.", obj(), obj({"dl_speed": I, "up_speed": I, "connection_status": S}), torrent_get_transfer_info),
        ("add_torrent", "Add a torrent by magnet link or URL.", obj({"url": S}, ["url"]), obj({"added": B}), torrent_add_torrent),
        ("pause", "Pause a torrent.", obj({"hash": S}, ["hash"]), obj({"hash": S, "state": S}), torrent_pause),
        ("resume", "Resume a torrent.", obj({"hash": S}, ["hash"]), obj({"hash": S, "state": S}), torrent_resume),
        ("delete", "Delete a torrent.", obj({"hash": S, "delete_files": B}, ["hash"]), obj({"hash": S, "deleted": B}), torrent_delete),
        ("set_state", "Force a torrent into a state.", obj({"hash": S, "state": S}, ["hash", "state"]), obj({"hash": S, "state": S}), torrent_set_state),
    ],
    "tracker": [
        ("list_trackers", "List Bluetooth trackers.", obj(), None, tracker_list_trackers),
        ("get_location", "Last known location of a tracker.", obj({"tracker_id": S}, ["tracker_id"]), None, tracker_get_location),
        ("get_history", "Where a tracker was on a day.", obj({"tracker_id": S, "day": S}, ["tracker_id", "day"]), None, tracker_get_history),
        ("ring", "Make a tracker ring.", obj({"tracker_id": S}, ["tracker_id"]), None, tracker_ring),
        ("set_lost_mode", "Mark a tracker as lost.", obj({"tracker_id": S, "enabled": B}, ["tracker_id", "enabled"]), None, tracker_set_lost_mode),
    ],
    "notes": [
        ("list_notes", "List notes, newest first, 10 per page; page with offset.", obj({"limit": I, "offset": I}), obj({"notes": arr(NOTE_ROW), "next_offset": {"type": ["integer", "null"]}}), notes_list_notes),
        ("search_notes", "Search notes by title or text.", obj({"query": S}, ["query"]), obj({"notes": arr(NOTE_ROW)}), notes_search_notes),
        ("get_note", "Get a note's full text.", obj({"note_id": S}, ["note_id"]), obj({"id": S, "title": S, "updated": S, "body": S}), notes_get_note),
        ("create_note", "Create a note.", obj({"title": S, "body": S}, ["title", "body"]), NOTE_ROW, notes_create_note),
        ("append_to_note", "Append text to a note.", obj({"note_id": S, "text": S}, ["note_id", "text"]), NOTE_ROW, notes_append_to_note),
        ("delete_note", "Delete a note.", obj({"note_id": S}, ["note_id"]), NOTE_ROW, notes_delete_note),
    ],
}


def reply(mid, result=None, error=None):
    msg = {"jsonrpc": "2.0", "id": mid}
    msg["error" if error else "result"] = error or result
    sys.stdout.write(json.dumps(msg, ensure_ascii=False) + "\n")
    sys.stdout.flush()


def call(server, name, args):
    """One tools/call as the MCP result object (also used by the tests)."""
    tools = {t[0]: t for t in TOOLS[server]}
    _, _, _, out, fn = tools[name]
    try:
        value = fn(**args)
    except ToolError as e:
        return {"content": [{"type": "text", "text": str(e)}], "isError": True}
    except (TypeError, ValueError, KeyError) as e:
        return {"content": [{"type": "text", "text": f"invalid arguments: {e}"}], "isError": True}
    if out is not None:
        return {"content": [{"type": "text", "text": json.dumps(value, ensure_ascii=False)}], "structuredContent": value}
    return {"content": [{"type": "text", "text": value if isinstance(value, str) else text_json(value)}]}


def main():
    _replay()
    tools = {t[0]: t for t in TOOLS[SERVER]}
    for line in sys.stdin:
        if not line.strip():
            continue
        msg = json.loads(line)
        if "id" not in msg:
            continue
        mid, method = msg["id"], msg.get("method")
        if method == "initialize":
            reply(mid, {"protocolVersion": "2025-06-18", "capabilities": {"tools": {}}, "serverInfo": {"name": SERVER, "version": "1"}})
        elif method == "tools/list":
            listed = []
            for name, desc, inp, out, _ in tools.values():
                tool = {"name": name, "description": desc, "inputSchema": inp}
                if out is not None:
                    tool["outputSchema"] = out
                listed.append(tool)
            reply(mid, {"tools": listed})
        elif method == "tools/call":
            name = msg["params"]["name"]
            if name not in tools:
                reply(mid, error={"code": -32602, "message": f"unknown tool {name}"})
                continue
            reply(mid, call(SERVER, name, msg["params"].get("arguments") or {}))
        elif method == "ping":
            reply(mid, {})
        else:
            reply(mid, error={"code": -32601, "message": f"method {method} not supported"})


if __name__ == "__main__":
    main()
