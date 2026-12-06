# Stealth Firefox

A user-owned copy of the system Firefox that bruh can drive with a *natively*
clean environment: the remote agent is started at runtime as "not browser
automation", so `navigator.webdriver` is false without any injected script,
masked getter or replaced function.

## How it works

- `defaults/pref/autoconfig.js` loads `firefox.cfg` from the install
  directory (autoconfig lives beside the binary, never in the profile).
- `firefox.cfg` starts the remote agent via
  `RemoteAgent.startAtRuntime({ isBrowserAutomation: false })` — Firefox's
  own API, the one its "remote control" feature uses — and only for launches
  marked with `BRUH_DYNAMIC_AGENT=1`, so manual launches of the same binary
  stay inert.
- `patch-omni.py` adds one hook to `RemoteAgent.sys.mjs` so
  `BRUH_AGENT_PORT` picks the port (`0` = atomic allocation, as the
  `--remote-debugging-port 0` flag does), keeping concurrent bruh sessions
  working.

The config parser rejects a file that starts with a block statement; the
leading `dump` in `firefox.cfg` is load-bearing, not decorative.

## Build and update

```sh
crates/browser/stealth/make-stealth-firefox.sh /usr/lib/firefox ~/.local/opt/firefox-stealth
```

Re-run after every Firefox update (the copy is a full snapshot of the
install directory).

## Use

Point bruh at the copy
(`BRUH_FIREFOX=~/.local/opt/firefox-stealth/firefox`). bruh then launches
without `--remote-debugging-port`, marks the launch in the environment,
reads the listening port from Firefox's stderr as usual, and skips the
webdriver-masking preload — there is nothing to mask. A Firefox without the
autoconfig files falls back to the command-line launch and the masking
preload unchanged.
