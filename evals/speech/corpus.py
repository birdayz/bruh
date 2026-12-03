"""Dictations a human would speak into bruh's prompt.

Each clip is a list of phrases spoken with a pause between them. Words in
braces, like {ähm}, are spoken but not expected in the text: a filler is not
part of the message.
"""

# Piper voices (https://huggingface.co/rhasspy/piper-voices). Each was trained
# on an openly licensed dataset: Thorsten and Kerstin CC0, Alba and Cori
# CC BY 4.0, Northern English Male CC BY-SA 4.0. See each voice's MODEL_CARD.
DE = ["de_DE-thorsten-medium", "de_DE-kerstin-low", "de_DE-thorsten-high", "de_DE-thorsten_emotional-medium"]
EN = ["en_GB-alba-medium", "en_GB-cori-medium", "en_GB-northern_english_male-medium"]

# (id, voices, phrases, pause between phrases in seconds)
SCRIPTS = [
    ("de-tui-key", DE[:2], ["Kannst du bitte im TUI eine neue Taste für die Spracherkennung einbauen? Danach führst du cargo test und clippy aus."], 0),
    ("de-main-rs", DE[1:3], ["Schau dir mal die Datei main.rs im CLI Crate an und erklär mir, warum der Webserver beim Start manchmal hängen bleibt."], 0),
    ("de-build", [DE[0], DE[3]], ["Der Build ist kaputt. Bitte lies die Fehlermeldung, repariere den Fehler und committe danach nur die relevanten Änderungen."], 0),
    ("de-sort", DE[2:3], ["Ich möchte, dass die Sitzungsliste im Browser nach dem Datum sortiert wird, die neuesten oben."], 0),
    ("de-branch", DE[0:1], ["Erstelle einen neuen Branch, implementiere die Änderung und öffne anschließend einen Pull Request auf GitHub."], 0),
    ("de-gpu", DE[1:2], ["Wie viel Speicher braucht das Modell auf der Grafikkarte?", "Und können wir es nach fünf Minuten wieder entladen?"], 1.2),
    ("de-test", DE[3:4], ["Bitte schreib einen Test, der prüft, dass leere Eingaben nicht abgeschickt werden."], 0),
    ("de-next", DE[0:1], ["Das sieht gut aus.", "Mach weiter mit dem nächsten Punkt auf der Liste."], 0.9),
    ("de-filler", DE[0:1], ["{Ähm,} also ich glaube, der Fehler liegt eher im Parser, {äh,} nicht im Lexer."], 0),
    ("en-origin", EN[0:2], ["Refactor the WebSocket handler so that it checks the origin header first, then run the integration tests again."], 0),
    ("en-clippy", EN[1:3], ["Can you look at the failing clippy warnings in the speech crate and fix them without changing any behavior?"], 0),
    ("en-config", EN[2:3], ["Add a configuration option for the microphone source.", "Document it in the spec and update the journal."], 1.0),
    ("en-daemon", EN[0:1], ["Why does the attached terminal lose its connection after the daemon restarts? Please find the root cause."], 0),
    ("en-rename", EN[1:2], ["Rename the function, update every call site, and make sure the build stays green."], 0),
    ("en-accent", DE[0:2], ["Please run the full test suite and tell me which tests are still failing."], 0),
    ("mix-rebase", DE[0:2], ["Bitte mach ein git rebase auf main und push das Ganze dann mit force with lease."], 0),
    ("mix-review", DE[2:4], ["Der Pull Request hat noch zwei offene Review Comments, kannst du die bitte fixen?"], 0),
    ("mix-systemd", DE[1:2], ["Check mal, ob der systemd Service nach dem Deploy wieder läuft, und schau in die Logs mit journalctl."], 0),
    ("mix-switch", [DE[2]], ["Erst mal danke dafür.", "Now please run the full test suite.", "Und dann sag mir Bescheid, wenn alles grün ist."], 1.3),
    ("short-ja", DE[0:2], ["Ja, mach das."], 0),
    ("short-stop", EN[0:1], ["Stop."], 0),
    ("short-weiter", DE[3:4], ["Okay, weiter."], 0),
    # Held out: jargon that is not in the vocabulary prompt the runs try.
    ("ho-docker", DE[0:2], ["Kannst du das Docker Image neu bauen und danach den Container mit dem neuen Tag starten?"], 0),
    ("ho-postgres", EN[0:2], ["Add an index on the user id column in Postgres and check whether the slow query gets faster."], 0),
    ("ho-react", DE[2:3], ["Die React Komponente rendert zu oft, schau mal, ob da ein useEffect ohne Dependencies drin ist."], 0),
    ("ho-json", DE[3:4], ["Lies die JSON Datei ein, filtere alle Einträge ohne Datum raus und schreib das Ergebnis zurück."], 0),
    ("ho-grafana", EN[2:3], ["Open the Grafana dashboard and tell me why the memory usage keeps growing overnight."], 0),
    ("ho-tailscale", DE[1:2], ["Ist der Server über Tailscale erreichbar, oder blockiert die Firewall den Port?"], 0),
    ("ho-timeout", DE[0:1], ["Setz das Timeout auf 30 Sekunden und die maximale Anzahl der Versuche auf 5."], 0),
    ("ho-thinking", DE[0:1], ["Okay, also", "ich würde sagen,", "wir machen erst mal den einfachen Fix und schauen dann weiter."], 0.7),
    ("ho-npm", EN[1:2], ["Run npm install, then start the dev server and open the login page in Firefox."], 0),
    ("long-de", DE[1:2], [
        "Ich habe mir die Änderungen angesehen und finde die Richtung grundsätzlich gut. "
        "Allerdings ist die Funktion zum Laden der Konfiguration inzwischen viel zu lang geworden, "
        "und die Fehlerbehandlung ist an mehreren Stellen doppelt. "
        "Bitte teile sie in kleinere Funktionen auf, schreib für jede einen eigenen Test, "
        "und achte darauf, dass die Fehlermeldungen weiterhin den Pfad der Datei enthalten. "
        "Wenn du damit fertig bist, lass bitte die komplette Testsuite laufen und zeig mir das Ergebnis."
    ], 0),
    ("long-en", EN[0:1], [
        "I looked at the pull request and the overall direction is fine, but the configuration loader has grown far too long, "
        "and the error handling is duplicated in several places. Please split it into smaller functions, give each one its own test, "
        "and make sure the error messages still include the path of the file. When you are done, run the whole test suite and show me the result."
    ], 0),
]

# (id suffix, rate, SNR in dB or None, gain in dB)
CONDITIONS = [
    ("clean", "+0%", None, 0),
    ("noisy", "+0%", 15, 0),
    ("fast", "+20%", None, 0),
    ("quiet", "+0%", 30, -18),
]

# Which conditions each script is heard in, beyond "clean".
EXTRA = {
    "de-tui-key": ["noisy", "fast"],
    "en-origin": ["noisy", "quiet"],
    "mix-rebase": ["fast"],
    "de-gpu": ["noisy"],
    "mix-switch": ["quiet"],
    "short-ja": ["noisy"],
}

# Clips with no speech at all: nothing may come out of them.
SILENCE = [("silence-room", 4.0, 25), ("silence-digital", 3.0, None)]
