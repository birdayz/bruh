# Configuration

`~/.bruh/config.yaml` is the user-facing configuration file. Version 1 starts
with the selection bruh should restore for a new interactive session:

```yaml
version: 1
selection:
  provider:
    type: anthropic
    name: default
  model: claude-sonnet-4-6
  effort: high
providers: {}
```

**implemented.** A successful interactive provider, model, or effort change
updates `selection` atomically. The file is read again immediately before the
write so unrelated edits made since startup survive. An invalid file is never
overwritten. Command-line provider/model/effort flags override the selection for
that invocation, or until [setup](setup.md#what-else-is-written) saves another,
and are not persisted. Interactive startup restores the selected
model and effort without waiting for provider metadata. Before the first model
request, core validates the restored effort: an unavailable saved effort warns
and uses the model default without rewriting configuration; an unavailable
explicit `--effort` fails before the provider request. Plain and one-shot startup
retain eager validation. Opening the UI, typing, panels and quitting do not wait
for that validation.

## Named provider instances

`providers` is a map of implementation kinds to named instances:

```yaml
providers:
  anthropic:
    account-1:
      api_key: sk-ant-...
    account-2:
      api_key: sk-ant-...
  openai-compat:
    local:
      base_url: http://127.0.0.1:11434/v1
selection:
  provider:
    type: anthropic
    name: account-1
  model: claude-sonnet-4-6
```

Select an instance with `--provider anthropic/account-2`, in the model
picker, or through an agent's structured provider setting. Provider identity is
always a `(type, name)` pair, serialized as `{type: ..., name: ...}` in selections,
sessions and APIs. The CLI and display use `type/name`; bare types are not accepted. Names use ASCII letters, digits, underscores
and hyphens. An empty instance (`account-1: {}` or `account-1:`) uses that
provider's default settings. Provider-specific settings are documented in each
provider crate's README; explicit configuration paths must be absolute.

A key need not be in this file: one stored in `~/.bruh/credentials.json` is used
where the instance sets none here, before the environment variable
([setup](setup.md#where-a-key-is-stored)).

Omitted kinds keep their built-in `default` instance (for example,
`{type: anthropic, name: default}`). Declaring a kind replaces its built-in instance
with the named entries; `anthropic: {}` disables it. Set `selection.provider` or `--provider` when replacing
the selected built-in instance. Unknown kinds and invalid settings are startup
errors. The old flat settings shape, such as `providers.anthropic.api_key`, is no
longer supported.

Edits require a restart; selection updates preserve all instance definitions.
bruh uses exactly the instance that is selected. It never switches to another
account or instance to get around a quota or rate limit; that limit is reported
as an error.

## Tools

```yaml
tools:
  mode: minimal
```

`tools.mode` is `script` (the default), `minimal`, or `standard`. `standard`
offers every tool to the model directly, the way most harnesses do. Minimal keeps
`bash`, `write`, `read`, `edit`, `tasks` and `script` in the model's direct tool
list. `script` keeps only `script` direct; every nestable built-in (`read`,
`write`, `edit`, `bash`, `tasks`), plugin, harness capability and MCP tool is
reached from inside `script` through its script-native bindings and discovery.
Custom coordinators and tools that explicitly refuse nesting stay direct so the
policy cannot make them unreachable:

```ts
const matches = tools.search('browser');
// Return matches, then inspect tools.describe(name) and call tools.call(name, args).
return matches;
```

Unlike `--only`, this does not remove capabilities or bypass permissions. It
also applies to newly discovered integrations and child agents. Accepted edits
apply at the next model step without restarting; an in-flight call keeps its
catalog. Standard mode restores source-selected exposure, including the MCP
feature flag below. Without `script`, nested tools remain directly reachable.

## Agents

```yaml
agents:
  max_live: 50
```

**implemented.** `agents.max_live` is the maximum number of live child agents per
session, excluding the root. It defaults to 50 and must be a positive integer.
Idle agents count toward the limit too; deleting an agent frees its slot.

Changes apply to subsequent agent creation without restarting the session.
Raising the limit permits more agents; lowering it never deletes existing or
restored agents, but prevents new ones until the live count is below the limit.
Invalid settings preserve the last accepted configuration. Selection updates
preserve this section.

## Palette

The inline TUI status bar has a configurable semantic palette. Every entry is optional;
omitted entries use the built-in Tokyo Night palette. Colours are quoted
six-digit RGB values:

```yaml
palette:
  status:
    background: "#24283b"
    foreground: "#a9b1d6"
    model-background: "#3d59a1"
    effort-background: "#414868"
    segment-foreground: "#c0caf5"
  state:
    waiting:
      background: "#9ece6a"
      foreground: "#1a1b26"
    provider:
      background: "#e0af68"
      foreground: "#1a1b26"
    tool-call:
      background: "#bb9af7"
      foreground: "#1a1b26"
  markdown:
    code: "#a6e22e"
```

`markdown.code` is the highlight used for inline code and fenced or indented
code blocks. Its default is the terminal's ANSI green.

### Agent colours

Agents ([agents](agents.md)) are told apart by colour in the status bar, the
live strip, the panel and the transcript. Each agent takes a colour from
`pool` by its name, so the same agent keeps its colour across views and
restarts; the root has its own.

By default both come from the [syntax colour scheme](#syntax-colours), after
its `highlights` overrides: the root takes `@operator`'s colour (`@string.escape`
for a scheme without one), the pool takes `@keyword`, `@variable.parameter`,
`@string`, `@function`, `@variable.builtin`, `@number`, `@type` and
`@property`, without repeats and without the root's colour. So `colorscheme:
ansi` gives agents the terminal's own colours, and recolouring `@keyword`
recolours the agents that use it. `root` and `pool` here replace those
defaults. An empty pool leaves agents in the terminal's default colour, names
still written.

```yaml
palette:
  agents:
    root: "#7dcfff"
    pool: ["#bb9af7", "#e0af68", "#9ece6a", "#7aa2f7", "#f7768e", "#ff9e64", "#c0caf5"]
```

### Syntax colours

Code in `edit` and `write` results, and fenced code blocks in replies, is
coloured the way Neovim does it: pick a colour scheme, then replace single
highlight groups by name. Languages: Rust, Go, Java, C, C++, Protobuf, Python,
TypeScript/TSX, JavaScript, JSON, YAML, TOML, Bash, Markdown, CSS and HTML.

```yaml
palette:
  syntax:
    colorscheme: monokai        # like :colorscheme monokai
    highlights:                 # like nvim_set_hl(0, group, {...})
      "@comment": "#75715e"     # a bare colour is { fg: ... }
      "@keyword": { fg: "#f92672", italic: true }
      DiffAdd: { bg: "#23321f" }
```

Built-in schemes: `tokyonight` (the default, matching the status bar),
`catppuccin`, `dracula`, `gruvbox`, `monokai`, `onedark`, and `ansi`, which
uses the terminal's own sixteen colours for a terminal that is already themed.
An unknown name rejects the candidate like any other bad palette value.

Code groups are tree-sitter captures with Neovim's `@` names (`@keyword`,
`@function`, `@string`, `@type`, `@comment`, `@markup.heading`, ...). A group
falls back through its dotted parents, so `@function.method.call` uses
`@function.method`, then `@function`. The diff rows use Neovim's UI groups:
`DiffAdd` and `DiffDelete` for the row background, `Added` and `Removed` for
the sign, and `LineNr` for the line-number gutter. A group entry takes `fg`,
`bg`, `bold`, `italic` and `underline`, and replaces the scheme's definition of
that group entirely, as `nvim_set_hl` does. Group names are not checked: a name
no capture uses has no effect.

**implemented.** A terminal reads the palette when it starts and keeps it: a
change applies to the next terminal ([RFC 0037](../rfcs/0037-terminal-client.md#stage-2-as-built);
until stage 2 the in-process terminal repainted live). A malformed colour or
unknown palette field rejects the candidate as a whole, so a terminal starting
then uses the last-known-good palette. Selection writes preserve the palette.

### Terminal renderer

`tui.renderer` chooses the interactive terminal's display at startup: `fullscreen`
(the default) uses an alternate screen; `inline` uses native scrollback.
`--inline` and `--fullscreen` override it for one invocation. The last flag
wins. With `TERM=dumb` the terminal always uses inline. Neither setting nor
flags change plain or one-shot output.

### Full-screen colours

The full-screen terminal draws Tokyo Night and adapts each
frame to the terminal. `tui` says what to adapt to; `auto` (the default)
detects it:

```yaml
tui:
  theme: light      # auto | dark | light; auto asks the terminal (OSC 11)
  colors: 256       # auto | truecolor | 256 | 16 | none
```

`BRUH_THEME` and `BRUH_COLORS` override these for one run; `colors` set here
overrides `NO_COLOR`. On a light background the built-in colours, the syntax
schemes included, are turned around in lightness. The colours `palette` sets
for what it draws (`markdown`, `syntax`, `agents`) are drawn as written
instead, so highlights chosen for a light terminal stay as chosen; fewer
colours only approximate them. A configured colour equal to one of the
built-in colours (the chrome's or the colour scheme's) turns with them. The `ansi`
scheme's colours are the terminal's own and pass through unchanged. With
other schemes, full-screen tool cards adapt the inline renderer's named cyan
and red to the theme, except for bold agent names. The full-screen heading
and expanded raw output have their own styles. The inline terminal does not
read `theme` or `colors`.

## MCP

The `mcp` section holds the configured servers and the settings shared by all of
their tools. Servers are keyed by a stable user-chosen name. Transport-specific
settings live below the transport name (`stdio` or `http`):

```yaml
mcp:
  max_output_bytes: 30000
  catalog_ttl_seconds: 300
  servers:
    demo:
      enabled: true
      stdio:
        command: npx
        args:
          - -y
          - "@modelcontextprotocol/server-everything"
    grafana:
      http:
        url: https://example.com/mcp
    home:
      catalog_ttl_seconds: 0
      http:
        url: http://127.0.0.1:9947/mcp
```

Every `stdio` entry requires a non-empty `command`. `args`, `cwd`, and `env` are
also stdio process settings and therefore belong inside `stdio`. `enabled` is a
property of the named MCP server, not its transport, and defaults to `true` when
omitted.

`max_output_bytes` is the longest MCP tool-result text the model sees, 30,000 if
omitted; it must be positive. See [mcp.md](mcp.md) for what happens to a longer
result. Changing it applies to the next call without reconnecting any server.

`catalog_ttl_seconds` is how long a server's discovered tool catalog is trusted
before a model step rediscovers it, 300 if omitted. A server entry's own
`catalog_ttl_seconds` overrides it for that server; omitted, the server inherits
the section's value. Both accept a non-negative integer number of seconds or
`never`: `0` rediscovers before every model step, and `never` sets no TTL of
bruh's own. A shorter `ttlMs` the server sends with its catalog wins either way.
Anything else (a negative number, a fraction, another string) rejects the file.
Changing either value applies at the next model step without reconnecting the
server. See [mcp.md](mcp.md#catalog-ttl).

An older file in which `mcp` is the server map itself, with no `servers` key,
still loads with default settings. The next config write, such as an MCP enable
toggle, saves it in the sectioned shape. The presence of `servers` is what
selects the sectioned shape, so a server cannot be named `servers` in the older
form.
