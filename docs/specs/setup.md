# Provider setup

A new user starts bruh, picks a provider, gives it a key or signs in, and is in a
conversation. No environment variable and no hand-written `config.yaml`. The host
owns the flow; the inline terminal, the full-screen terminal and the browser only
draw it.

Status: **intended**, except where a section says **implemented** or a sentence
says it describes what exists today. [Later](#later) is not part of the first
version.

## When it opens

Setup opens when a conversation cannot start because its provider is not ready,
and when asked for. Nothing else opens it.

`CreateConversation` refuses an instance that is not ready with
`FAILED_PRECONDITION` and a typed `ProviderNotReady` detail: the instance, why,
and whether anyone chose it (`--provider`, the saved `selection`, the journal
being resumed) or it is only the built-in default. The frontend opens setup
instead of failing, on that instance if it was chosen, otherwise on the list.
After a save it sends the same `CreateConversation` once more. A start with a
ready provider makes no extra call and asks nothing.

An instance that supports interactive sign-in and was chosen still opens its
conversation before it is ready, as today
([daemon](daemon.md#provider-sign-in)). One that is only the built-in default
does not.

The browser's home page shows setup in place of its projects while the host's
default instance (`ListProvidersResponse.default_provider`) is not ready and no
conversation exists.

To open it later: `:setup` in either terminal, or **Set up** in the home page's
Providers section. Leaving it (Esc) saves nothing; at first run the terminal then
exits with status 1 and the [headless message](#without-a-terminal).

## Two screens

**1. Provider.** One list under headings that say how a person pays, with no
question before it. Empty headings are left out:

1. **Works on this machine:** a key in the environment or stored, a sign-in
   another tool left behind that the provider reads anyway, a local server that
   answers. A provider listed here is not repeated below.
2. **Coding subscription:** a plan paid by the month, however it is proven. So a
   membership whose service hands out a key belongs here, not under API key.
3. **API key:** paid by use.
4. **Local or custom server:** an address, with a key if it wants one.
5. **Other:** plugin kinds that declare nothing.

Within a heading the order is registration order, and a provider that cannot work
yet says so and comes last. The host sends the list in this order with each
entry's heading; the frontends draw it.

The cursor starts on the first row, so Enter alone accepts something detected. It
is never taken without that Enter: a key in the environment may belong to another
account or to someone who pays. Each row says what it is and what was found (`key
in GEMINI_API_KEY`, `signed in`, `running, 3 models`). A kind disabled with an
empty map is not listed. An instance that answers "ready" although nothing of it
was configured or found, such as a local server that is not running, is listed as
not set up.

**2. Connect**, skipped when there is nothing to enter. One of:

- **A key:** one masked field, the page where a key is made, and where it will be
  stored.
- **Sign in:** the existing flow, with its link and the field for a pasted
  redirect or code.
- **A server:** its address, filled with the one in use, and its key, which may
  stay empty.
- **Requirements** on this machine, for a provider that runs on another program:
  one line for each, in order, with its state. The first one missing says in one
  line what to do. If bruh can do it, the line says what Enter will download and
  from where, and Enter does it with its progress shown; nothing is downloaded
  without that Enter. Otherwise the line has the command to run, and Enter checks
  again. A failure shows its reason in place and Enter tries again. When nothing is
  missing, setup goes straight on.
- Neither: the reason its `ready()` gives, and **Check again**.

Then the conversation opens, with one line: the provider, the model, where the key
went, and how to change the model. There is no model step, no effort step and no
question about defaults: the provider's default model is used at its default
effort. Only when the provider's list does not contain its default model and has
more than one does setup ask which.

### The check

Before anything is saved the host builds the instance from the draft with the
kind's ordinary factory and reads its model list. It never registers that
instance, so no conversation, picker or agent can find it. `catalog_error()`
decides, not an empty list: a provider may answer with its default model. The
deadline is 30 seconds, and one setup call runs per host at a time.

No inference request is sent. A model list does not show an account without
balance, and a provider whose list is fixed or public cannot tell a wrong key. The
first message shows that, and its error names `:setup`. A provider must report a
failed list through `catalog_error()`; one that hides it cannot be checked. Some
gateways publish their list to anyone, so there a wrong key also shows with the
first message.

### When it fails

The provider's message is shown above the field, the input stays, and Enter tries
again. A second choice, **Save anyway**, appears only after a failure, for a
machine that is offline. Cancelling drops the call and writes nothing.

## What a provider declares

`ProviderKind::with_setup(ProviderSetup)`, beside the existing login hooks, for
stock and plugin kinds alike. All of it is public text or a function; none of it
is a value:

- a label, a one-line summary and the heading it belongs under;
- the setting that holds its key, the environment variable that stands in for it,
  and the page where a person makes one;
- for a server, the setting that holds its address, the variable that stands in
  for it, and the default. If the default is a loopback address and none is
  configured, the host looks for it when the list opens: one `GET
  <address>/models` without any credential, for at most 500 ms;
- requirements: a function that checks them one after the other, running local
  programs if it must, and one that installs what bruh may install. They report
  lines and a reason and never print. Checking runs when the provider is chosen,
  not when the list is drawn.

Sign-in is not declared again: it is offered when the kind has an interactive
login, with that login's notice. A kind without a declaration still appears, under
its type name, with sign-in or its `ready()` message and **Check again**. So a
plugin's provider needs no change, and no frontend names a provider.

For the stock kinds this gives:

| Kind | Heading | Connect | Works already when |
|:-|:-|:-|:-|
| `codex` | Coding subscription | sign in with ChatGPT | its credential file, which it shares with the official CLI, holds a login |
| `claude-code-sdk` | Coding subscription | requirements, below | its `ready()` says so |
| `kimi-code` | Coding subscription: its keys spend the membership's quota | a key | the variable or a stored key is set |
| `google-ai-ultra` | Coding subscription, last: a plan, but plan requests do not work yet, and its summary says so | sign in with Google | signed in with the plan permission |
| `anthropic`, `gemini`, `deepseek` | API key | a key | the variable or a stored key is set |
| `openai-compat` | Local or custom server | an address and a key | the default address answers, or an address is configured |

### Claude through the installed Claude Code

The requirements of `claude-code-sdk`, in order:

1. a supported platform. Anywhere else the row itself says that it is not
   supported, and choosing it goes no further;
2. Node and npm, new enough;
3. Claude Code, new enough;
4. the SDK bridge this bruh needs. Enter installs it, as
   `bruh providers claude-code-sdk/<name> setup` does; nobody has to know that
   command. The line says first that npm packages are downloaded. A bridge from
   another bruh version counts as missing. npm's reason for a failure is shown with
   credentials in addresses removed;
5. signed in: `claude auth status` answers that locally, and setup reads only its
   yes or no. Otherwise the line shows `claude auth login`. bruh never handles the
   credential. Whether the service still accepts a saved sign-in only a request can
   tell, so the first message reports that.

Its `ready()` stays local and runs no program: platform, `claude` found, bridge
installed.

## Where a key is stored

**implemented:** the file, its precedence, rebuilding by effective settings and
`logout`. Entering a key is not.

In `~/.bruh/credentials.json`, mode `0600`, one entry per provider instance:

```json
{ "version": 1, "keys": { "anthropic/default": "sk-ant-..." } }
```

Not in `config.yaml`: agents read that file when asked to change a setting, and
people keep it in dotfiles repositories. Not in the system keychain: a daemon, an
SSH session or a container often has none, or one that is locked or hangs, so a
file would be needed anyway; and it does not keep the key from a program that runs
as the same user. The screen names the file.

An instance's key is, in this order: its own setting in `config.yaml`, the stored
key, the environment variable. Where `config.yaml` sets the key, setup says so and
does not ask for one. The host puts the stored key into the setting the
kind declared before it decodes the settings, so providers, plugins, login hooks
and actions see an ordinary key. No instance uses another's.

Writing takes a lock, reads the file again and replaces it by rename. A file that
cannot be read or decoded is reported, is never overwritten, and does not stop
bruh from starting; the instances that need it are not ready.
`bruh providers <kind>/<name> logout` removes a stored key for a kind that
declares one and has no logout of its own.

Instances are kept or rebuilt by their effective settings, the stored key and the
shared settings included, so replacing a key rebuilds exactly that instance. The
host that saved it has it at once; another bruh process has it when it next
accepts a configuration change or starts.

A key entered in setup:

- is masked while typed, is not in editor history, drafts, `localStorage` or the
  transcript cache, and is dropped when setup closes;
- travels in the save request only, which is never logged, formatted or retried
  automatically;
- is held zeroizing on the host, and is replaced by `•••` wherever it occurs in a
  message before that leaves the host;
- is never in an `Item`, journal, `Watch` update, diagnostic, process argument or
  environment variable. Setup is no tool, and no agent can call it.

This does not hide a key from an agent that reads the file on purpose: agents run
as the same user.

## What else is written

In `config.yaml`, under its lock and applied to the file as it is at that moment
([configuration](configuration.md#guarantees)):

- `selection`, as the model picker writes it;
- a server's address, as `providers.<type>.<name>.<setting>`, when it is not the
  one already in use. The screen names the file.

Comments, order and everything else stay as they are. Where the address cannot be
added in place, for example to a section written on one line, setup changes nothing
and shows the lines to add by hand; it never rewrites the file for it.

Address and key belong together: saving a server replaces both, and an empty key
then means none, so a stored key is never sent to a new address. A key in the
environment is still used by a server that has none of its own, and the form says
so.

The key is written first, so a crash in between leaves a stored key and the old
selection. Environment variables are never written or copied.

The selection is not changed when setup opened because a chosen instance was not
ready: that instance gets its key and the conversation that asked for it opens.

The save answers once the host's registry has the instance. The host's default for
new conversations follows the saved selection from then on, also over the
`--provider` it was started with; that flag applies again at its next start.
Running conversations keep their instance. `:setup` in a conversation also selects
the result there, like the model picker.

## Who may set up

The host writes its own files, never the terminal's machine or the browser's.
Whoever may call `SaveMcpServer` may set up a provider: a terminal of the same
user over the socket, and a signed-in browser with a same-origin request. Both
already direct agents that run commands as that user.

On a page served over plain HTTP from an address that is neither loopback nor
Tailscale, the key field warns that the key crosses the network unencrypted.

## Without a terminal

**implemented**, except that the message does not offer `bruh` in a terminal yet
and the servers do not say that none is set up.

One-shot and `--plain` runs, `bruh review`, and anything whose standard input or
output is not a terminal never prompt. They fail as today, before any request,
with the provider's own reason first and then how to set one up:

```text
Error: anthropic: no API key; set ANTHROPIC_API_KEY or providers.anthropic.<name>.api_key (...)

Run `bruh` in a terminal to set up a provider, or set a key and choose it:
  ANTHROPIC_API_KEY   --provider anthropic/default
  GEMINI_API_KEY      --provider gemini/default
  ...
```

The variables come from the declarations; one that is set is listed first, marked
`(set)`. `bruh web` and `bruh daemon` start without a ready provider, as today,
and say on standard error that none is set up.

## Protocol

Three calls on `BruhService`, and two additions:

```proto
// What can be set up, in the order to offer it. Looks for local servers.
rpc GetProviderSetup(GetProviderSetupRequest) returns (GetProviderSetupResponse);
// Check a provider's requirements, or install the first missing one that bruh may
// install: the lines as they change, until the call ends. Cancelling stops it.
rpc PrepareProviderSetup(PrepareProviderSetupRequest) returns (stream PrepareProviderSetupResponse);
// Check one provider, then save it. Cancelling before the save writes nothing.
rpc SaveProviderSetup(SaveProviderSetupRequest) returns (SaveProviderSetupResponse);

message GetProviderSetupRequest {}
message GetProviderSetupResponse {
  repeated SetupProvider providers = 1;
  string credentials_path = 2;
}
message SetupProvider {
  ProviderIdentity id = 1;
  string label = 2;
  string summary = 3;
  string heading = 4;       // drawn when it differs from the entry before
  bool ready = 5;           // works now: Enter is enough
  string found = 6;         // what was found: "key in GEMINI_API_KEY"
  string problem = 7;       // why not, in the provider's words
  bool takes_key = 8;
  string key_url = 9;
  string key_found = 10;    // what is used if the key stays empty
  optional string address = 11;  // the one in use; absent: takes none
  bool interactive_login = 12;
  optional string login_notice = 13;
  bool requirements = 14;   // call PrepareProviderSetup first
}
message PrepareProviderSetupRequest {
  ProviderIdentity provider = 1;
  bool install = 2;
}
message PrepareProviderSetupResponse {
  repeated SetupRequirement requirements = 1;  // all so far, in order
  string progress = 2;
}
message SetupRequirement {
  string text = 1;
  bool met = 2;
  string action = 3;     // what to do, one line
  bool installable = 4;  // Enter installs it
  string error = 5;      // why the last attempt failed
}
message SaveProviderSetupRequest {
  ProviderIdentity provider = 1;
  optional string key = 2;  // a secret: never log a request that holds one
  optional string address = 3;  // for a server, with its key
  string model = 4;         // empty: the provider's default
  bool select = 5;          // make it the selection
  bool unchecked = 6;       // save although the check failed
}
message SaveProviderSetupResponse {
  oneof result {
    SetupSaved saved = 1;
    SetupProblem problem = 2;
    SetupModels choose_model = 3;  // nothing saved: ask, then send it again
  }
}
message SetupSaved { string model = 1; }
message SetupProblem { string message = 1; }
message SetupModels { repeated string models = 1; }

// Detail of CreateConversation's FAILED_PRECONDITION.
message ProviderNotReady {
  ProviderIdentity provider = 1;
  string reason = 2;
  bool chosen = 3;
}
// ListProvidersResponse gains: ProviderIdentity default_provider = 2;
```

A key or an address is at most 8 KiB, trimmed, and holds no control characters; an
address is an HTTP or HTTPS URL without a user name or password. An install has a
deadline of five minutes. Sign-in uses `StartProviderLogin` and `SubmitProviderLogin` unchanged,
then `SaveProviderSetup` without a key. A client that does not know the detail
shows the error's message, as today.

## Frontends

Both terminals share one implementation, a `bruh_tui::overlays` panel: full-screen
draws it as a window, inline on the alternate screen. At first run the same panel
runs before there is a conversation. It includes sign-in, which the full-screen
terminal does not have today. The browser has one component, used on the home page
and in its dialog. No frontend decides what a provider needs, what counts as
ready, or whether a check passed.

## Later

- A server without a model list needs its `model` in
  [`config.yaml`](config.md#named-provider-instances).
- **Sign-in with a code on another device:** `LoginFlow` shows a link and takes a
  pasted redirect; over SSH or from a phone a short code to enter elsewhere is
  easier. The provider has to support it.
- Several accounts or servers of one kind are named there too.

## Tests

No network: a scripted provider kind, and loopback servers where HTTP matters.

- **Key file:** mode, lock, two writers, an unreadable and an invalid file (never
  overwritten), the order of the three sources, logout; replacing a key rebuilds
  that instance and keeps the handles of the others.
- **Declarations:** an undeclared plugin kind is listed; the local probe carries
  no credential and ends in time; a detected sign-in and a detected key come
  first.
- **Address:** golden files for an absent file, comments, an omitted kind, an
  existing entry and CRLF; a section on one line (nothing written); a new address
  without a key drops the stored one.
- **Requirements:** each one missing in turn, an install that fails and then
  succeeds, a caller that leaves during one, an unsupported platform, a bridge of
  another version; fixture programs stand in for Node, npm and `claude`.
- **Host:** wrong key, unreachable, default model not in the list, the caller
  leaving, two at once. A failed check leaves every file
  byte-identical. After a save a new conversation uses the new default without a
  restart. HTTP needs a session and the same origin.
- **Secrecy:** one sentinel key goes through every path, with a provider that
  echoes it in its error; the test searches configuration, journals, call log,
  diagnostics, `Watch` updates, responses and rendered screens for it.
- **Frontends:** the shared panel as rendered frames at 80x24 and narrower, for
  both terminals; a pseudo-terminal run of the real binary from an empty home to
  its first answer, counting the keystrokes; the browser component against fake
  calls, and a real Firefox run of the embedded page.
- **Headless:** `-p`, `--plain` and `bruh review` with closed standard input exit
  1 with the message and write nothing.
