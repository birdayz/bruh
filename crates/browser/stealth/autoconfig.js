// Loads firefox.cfg next to the Firefox binary. This file must live in
// <install>/defaults/pref/ of a Firefox whose autoconfig bruh may use.
pref("general.config.filename", "firefox.cfg");
pref("general.config.obscure_value", 0);
// The config file needs ChromeUtils and the observer service, which the
// sandboxed autoconfig does not provide.
pref("general.config.sandbox_enabled", false);
