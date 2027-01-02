# Provider setup

A new user starts bruh, picks a provider, gives it a key or signs in, and is in a
conversation. No environment variable and no hand-written `config.yaml`. The host
owns the flow; the inline terminal, the full-screen terminal and the browser only
draw it.

Status: **implemented** on the host, in both terminals and in the browser,
including requirements and the [protocol](#protocol). [Later](#later) is not
part of the first version.

## When it opens

Setup opens automatically only for a first start with nothing set up. Otherwise
it opens only when the person asks for it. A provider becoming unavailable is
not a first start, and bruh never silently switches to a different account.

The host decides in `ListProvidersResponse.first_run`. It must have no chosen
startup provider, saved selection, configured provider instance (even an empty
settings object), stored key or usable provider. A disabled kind with no
instances is not an account. A configured instance or stored key counts even
when unavailable. A ready account, including one using an environment key,
counts even if it is not the default. A server kind that works without a key
counts only with an explicit address or key: the stock fallback address and a
server discovered there are not choices. Use the existing list's readiness;
never probe, list models or start an installer for this decision. An absent
flag, failed list or unavailable credential store cannot authorize setup.

`CreateConversation` refuses an instance that is not ready with
`FAILED_PRECONDITION` and a typed `ProviderNotReady` detail: the instance, why,
and whether anyone chose it (`--provider`, the saved `selection`, the journal
being resumed) or it is only the built-in default. Only an unchosen refusal
and a true `first_run` can open the provider list. Otherwise show the error
and how to start setup deliberately. After a first-run save retry the same
creation once. A ready start makes no extra call. A resumed conversation never
opens setup automatically. When resuming into a new journal, the host checks
the saved provider before making the copy, so failure leaves no destination.
A new copy needs an unused journal and settings path: it cannot take over an
existing settings file or share the source's.

An instance that supports interactive sign-in and was chosen still opens its
conversation before it is ready, as today
([daemon](daemon.md#provider-sign-in)). One that is only the built-in default
does not.

The browser's home page can show automatic setup only when `first_run` is true
and no conversation exists.

To open it later: `:setup` in either terminal, or **Set up** in the home page's
Providers section. Leaving it (Esc) saves nothing; at first run the terminal then
exits with status 1 and the [headless message](#without-a-terminal), or, when
attached, a setup command for that daemon.

## Two screens

**1. Provider.** One list under headings that say how a person pays, with no
question before it. Empty headings are left out:

1. **Ready:** a key in the environment or stored, a sign-in
   another tool left behind that the provider reads anyway, a local server that
   answers. A provider listed here is not repeated below.
2. **Coding subscription:** a plan paid by the month, however it is proven. So a
   membership whose service hands out a key belongs here, not under API key.
3. **API key:** paid by use.
4. **Local or custom server:** an address, with a key if it wants one.
5. **Other:** plugin kinds that declare nothing.

Within a heading the order is registration order. A stock provider that cannot
work yet says so and is registered last under its heading. The host sends the list in this order with each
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
more than one does setup ask which, and only when selecting a model. A save
without selection (`select: false`) checks the list but never asks for a model.

### The check

Before anything is saved the host builds the instance from the draft with the
kind's ordinary factory and reads its model list. It never registers that
instance, so no conversation, picker or agent can find it. `catalog_error()`
decides, not an empty list: a provider may answer with its default model. The
deadline is 30 seconds, and one setup call runs per host at a time.

No inference request is sent. A model list does not show an account without
balance, and a provider whose list is fixed or public cannot tell a wrong key. The
first message shows that. In a terminal its error names `:setup`. The browser
shows the provider's error and a retry action; to change providers or correct the
key, open **Home → Providers → Set up**. A provider must report a
failed list through `catalog_error()`; one that hides it cannot be checked. Some
gateways publish their list to anyone, so there a wrong key also shows with the
first message.

### When it fails

The provider's message is shown above the field, the input stays, and Enter tries
again. A second choice, **Save anyway**, appears only after a failure, for a
machine that is offline. Cancelling during the check writes nothing. Once the write begins, it finishes
even if the caller leaves.

## What a provider declares

`ProviderKind::with_setup(ProviderSetup)`, beside the existing login hooks, for
stock and plugin kinds alike. All of it is public text or a function; none of it
is a value:

- a label, a one-line summary and the heading it belongs under;
- the setting that holds its key, the environment variable that stands in for it,
  and the page where a person makes one;
- for a server, the setting that holds its address, the variable that stands in
  for it, and the default. If the address in use is a loopback address, the host
  looks for the server when the list opens: one `GET <address>/models` without
  any credential, for at most 500 ms;
- requirements: `ProviderKind::with_requirements` checks them in order, running
  local programs if it must. On an explicit install request it may also install
  the first missing one. It reports lines and a reason and never prints.
  Checking runs when the provider is chosen, not when the list is drawn.

Sign-in is not declared again: it is offered when the kind has an interactive
login, with that login's notice. A kind without a declaration still appears, under
its type name, with sign-in or its `ready()` message and **Check again**. So a
plugin's provider needs no change, and no frontend names a provider.

What a kind declares and why, its requirements and how it tells that it is signed
in are in its crate's README.

## Where a key is stored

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
declares one and has no logout of its own, whether or not the instance is
configured.

Instances are kept or rebuilt by their effective settings, the stored key and the
shared settings included, so replacing a key rebuilds exactly that instance. The
host that saved it has it at once; another bruh process reads the file when it
starts. For an existing instance declaring both server and key, an address
change made in setup here takes effect together with the key decision. Until
then the watcher keeps that instance's previous settings together. Changes by
hand, moves made by another host and incomplete moves require a restart: a
watcher cannot know whether a replacement key is still coming. The host reports
this and setup shows the instance as unavailable with a restart message, not
an editable address or a one-click choice. Setup neither probes it nor runs
requirements or accepts a save, even unchecked. Other instances still reload. Removal still removes an
instance; adding it back at another address cannot reuse the old cached key.

Startup reads without creating a lock file. It rechecks the
provider settings and keys under a shared lock if a writer has created the lock
file before or during the read. If the provider settings changed in between, it
reports that and uses no stored keys rather than pairing new keys with stale
settings.

A key entered in setup:

- is masked while typed, is not in editor history, drafts, `localStorage` or the
  transcript cache, and is dropped when setup closes;
- travels in the save request only, which is never logged, formatted or retried
  automatically;
- is held in a zeroizing save request on the host (provider settings and the
  registry still use ordinary strings), and is replaced by `•••` wherever it occurs in a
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
  one already in use or a key is being saved and the address is not in the file.
  The screen names the file.

Comments, order and everything else stay as they are. Where the address cannot be
added in place, for example to a section written on one line, setup changes nothing
and shows the lines to add by hand; it never rewrites the file for it.

Address and key belong together: saving a server replaces both, and an empty key
then means none, so a stored key is never sent to a new address. A key in the
environment is still used by a server that has none of its own, and the form says
so.

The host checks the current file under its lock, also for key-only saves.
If this instance has changed while its models were checked, setup asks for a retry.
Setup saves only the validated address the person submitted, even when it
started as a suggestion from the environment. It never silently copies a
variable. The confirmed address lives in the existing provider setting, not a
second address record in the credentials file. Changing endpoints by hand,
including for kinds without a declared server, does not remove stored keys:
log out first.

The host prepares the edit before touching credentials and holds the config
lock across both writes. Normally the key goes first, so a crash may leave a
stored key and the old selection. To move a server, it removes any old key,
replaces and syncs the config, then writes any new key. An interrupted move may
leave either address without a key, never the other address's key. After any
replacement, a failure is reported as a host error, including when a directory
sync failed and durability is uncertain. After a partial move check the files
and restart to use what is on disk before retrying.

Saving with `select: false` updates that instance without changing the selection.

The save answers once the host's registry has the instance, or with an error that
says it is saved and why this host cannot use it. The host's default for
new conversations follows its own successful selecting saves. After the first
such save it also follows the embedded model picker’s successful writes. Other
changes to the selection in the file take effect at restart.
A selecting save keeps the previous default until the pass with its intended
key succeeds, including when a watcher sees the selection first. The saved choice
takes precedence over the `--provider` the host was started with; that flag
applies again at its next start.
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

**implemented**.

One-shot and `--plain` runs, `bruh review`, and anything whose standard input or
output is not a terminal never prompt. They fail as today, before any request,
with the provider's own reason first and then how to set one up:

```text
Error: anthropic: no API key; set ANTHROPIC_API_KEY or providers.anthropic.<name>.api_key (...)

Run `bruh --setup` in a terminal to set up a provider, or set a key and choose it:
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
// install. Progress first, then the checklist. Cancelling stops it.
rpc PrepareProviderSetup(PrepareProviderSetupRequest) returns (stream PrepareProviderSetupResponse);
// Check one provider, then save it. Cancelling before the save writes nothing.
rpc SaveProviderSetup(SaveProviderSetupRequest) returns (SaveProviderSetupResponse);

message GetProviderSetupRequest {}
message GetProviderSetupResponse {
  repeated SetupProvider providers = 1;
  string credentials_path = 2;  // for people to read, as is the next
  string config_path = 3;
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
  optional string address = 11;  // the one in use; absent: not to be changed here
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
  optional string address = 3;  // required with a nonempty server key, even unchanged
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
// ListProvidersResponse gains:
//   ProviderIdentity default_provider = 2;
//   bool first_run = 3;  // only true authorizes automatic setup
```

A key or an address is at most 8 KiB, trimmed, and holds no control characters; an
address is an HTTP or HTTPS URL without a user name or password. An install has a
deadline of five minutes. Sign-in uses `StartProviderLogin` and `SubmitProviderLogin` unchanged,
then `SaveProviderSetup` without a key. A client that does not know the detail
shows the error's message, as today.

## Frontends

Use `:setup` in either terminal. If a conversation cannot start, run
`bruh --setup` to choose a provider first. This also works when attached to a
daemon and when the default is already ready. With `--provider`, setup starts
on that instance. If it is absent, setup reports the missing instance without
selecting another. A ready row still needs Enter. The save chooses the default
for new conversations and starts one with the checked model. Explicit
`--model` and `--effort` still apply to this conversation when staying on
the same provider. Esc from the list exits without opening a conversation.
`--setup` requires an interactive terminal. It cannot be combined with
`--resume`: run setup separately, then resume on the journal's own provider.

Without `--setup`, the terminal opens setup only when `CreateConversation`
refuses an unchosen provider on a first run and neither `--provider` nor
`--resume` was given. A save retries once. Otherwise a refusal prints the
reason and how to run setup, without choosing a different provider.

Both terminals share one implementation, a `bruh_tui::overlays` panel: full-screen
draws it as a window, inline on the alternate screen. At first run the same panel
runs before there is a conversation. The selected description or account status
uses the same contrast as the provider name. At 60×16 and larger, the connection
form shows each shortcut and its full action, including Esc, even after a
failed check or a resize. A long error cannot displace the focused API key
field or its caret.
Setup includes sign-in through the `SignIn` overlay of both terminals.
The browser has one component, used on the home page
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
  succeeds, a caller that leaves during one; fixture programs stand in for real
  ones.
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
