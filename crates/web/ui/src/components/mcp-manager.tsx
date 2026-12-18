import { useEffect, useMemo, useState } from "react";
import { create } from "@bufbuild/protobuf";
import { ConnectError } from "@connectrpc/connect";
import { ExternalLink, Plus, Trash2, X } from "lucide-react";
import {
  McpAction,
  McpCatalogTtlSchema,
  McpHttpTransport,
  McpServerConfigSchema,
  McpServerState,
  McpSettingsSchema,
  McpVariableSchema,
  type McpServer,
  type McpServerConfig,
  type McpSettings,
  type McpTool,
  type McpVariable,
} from "@/gen/bruh/web/v1/web_pb";
import { client } from "@/lib/rpc";
import { Button } from "@/components/ui/button";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog";
import "./mcp-manager.css";

/**
 * Managing the host's MCP servers from the home page (docs/specs/web.md):
 * one server's details, actions, options and tools; a new server; and the
 * settings they all share. Every call names the generation shown, so it
 * never applies to a server that changed since.
 */

/** What went wrong, as the host said it. */
export function errorText(error: unknown): string {
  return error instanceof ConnectError ? error.rawMessage : String(error);
}

/** The actions a server's state allows, as the terminal's Ctrl-M offers them. */
export function mcpActions(state: McpServerState): { label: string; action: McpAction }[] {
  const disable = { label: "Disable", action: McpAction.DISABLE };
  switch (state) {
    case McpServerState.DISABLED:
      return [{ label: "Enable", action: McpAction.ENABLE }];
    case McpServerState.AUTHORIZATION_REQUIRED:
      return [{ label: "Sign in", action: McpAction.AUTHENTICATE }, disable];
    case McpServerState.AUTHORIZING:
      return [{ label: "Cancel sign-in", action: McpAction.CANCEL_AUTHORIZATION }, disable];
    case McpServerState.APPLYING:
      return [disable];
    default:
      return [{ label: "Reconnect", action: McpAction.RECONNECT }, disable];
  }
}

/** A sign-in page the host is waiting on, safe to link to. */
function signInUrl(server: McpServer): string | null {
  if (server.state !== McpServerState.AUTHORIZING || !server.detail) return null;
  try {
    const url = new URL(server.detail);
    return url.protocol === "https:" || url.protocol === "http:" ? url.href : null;
  } catch {
    return null;
  }
}

function useCall() {
  const [busy, setBusy] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const run = async (key: string, call: () => Promise<unknown>): Promise<boolean> => {
    if (busy) return false;
    setBusy(key);
    setError(null);
    try {
      await call();
      return true;
    } catch (e) {
      setError(errorText(e));
      return false;
    } finally {
      setBusy(null);
    }
  };
  return { busy, error, setError, run };
}

// ---- Catalog TTL ----------------------------------------------------------

type Ttl = { mode: "inherit" | "seconds" | "never"; seconds: string };

function ttlOf(ttl: { seconds: bigint; never: boolean } | undefined, inherit: boolean): Ttl {
  if (!ttl) return { mode: inherit ? "inherit" : "seconds", seconds: "300" };
  return ttl.never ? { mode: "never", seconds: "300" } : { mode: "seconds", seconds: String(ttl.seconds) };
}

function ttlText(ttl: { seconds: bigint; never: boolean } | undefined): string {
  if (!ttl) return "";
  if (ttl.never) return "never";
  return ttl.seconds === 0n ? "every step" : `${ttl.seconds} s`;
}

function TtlField({ value, onChange, inherited }: {
  value: Ttl; onChange: (ttl: Ttl) => void; inherited?: string;
}) {
  return (
    <div className="mcp-ttl">
      <select
        aria-label="Catalog TTL"
        value={value.mode}
        onChange={(e) => onChange({ ...value, mode: e.target.value as Ttl["mode"] })}
      >
        {inherited !== undefined && <option value="inherit">Shared ({inherited})</option>}
        <option value="seconds">Seconds</option>
        <option value="never">Never</option>
      </select>
      {value.mode === "seconds" && (
        <input
          aria-label="Catalog TTL seconds"
          inputMode="numeric"
          value={value.seconds}
          onChange={(e) => onChange({ ...value, seconds: e.target.value.replace(/\D/g, "") })}
        />
      )}
    </div>
  );
}

function ttlMessage(ttl: Ttl) {
  if (ttl.mode === "inherit") return undefined;
  return create(McpCatalogTtlSchema, ttl.mode === "never"
    ? { never: true }
    : { seconds: BigInt(ttl.seconds || "0") });
}

// ---- Named values (env, headers) -------------------------------------------

/** A header or environment variable. `kept`: configured, its value unseen. */
type Variable = { name: string; value: string; kept: boolean };

function variablesOf(list: McpVariable[]): Variable[] {
  return list.map((v) => ({ name: v.name, value: "", kept: true }));
}

/** Kept values that were left empty go back without a value: the host keeps them. */
function variableMessages(list: Variable[]): McpVariable[] {
  return list
    .filter((v) => v.name.trim())
    .map((v) => create(McpVariableSchema, v.kept && !v.value
      ? { name: v.name.trim() }
      : { name: v.name.trim(), value: v.value }));
}

function VariablesField({ label, list, onChange }: {
  label: string; list: Variable[]; onChange: (list: Variable[]) => void;
}) {
  const set = (i: number, patch: Partial<Variable>) =>
    onChange(list.map((v, j) => (j === i ? { ...v, ...patch } : v)));
  return (
    <fieldset className="mcp-variables">
      <legend>{label}</legend>
      {list.map((v, i) => (
        <div className="mcp-variable" key={i}>
          <input
            aria-label={`${label} name`}
            placeholder="NAME"
            value={v.name}
            readOnly={v.kept}
            onChange={(e) => set(i, { name: e.target.value })}
          />
          <input
            aria-label={`${label} value`}
            type="password"
            autoComplete="off"
            placeholder={v.kept ? "unchanged" : "value"}
            value={v.value}
            onChange={(e) => set(i, { value: e.target.value })}
          />
          <button
            type="button"
            className="mcp-icon-button"
            aria-label={`Remove ${v.name || label}`}
            onClick={() => onChange(list.filter((_, j) => j !== i))}
          >
            <X size={14} aria-hidden="true" />
          </button>
        </div>
      ))}
      <button
        type="button"
        className="mcp-add-row"
        onClick={() => onChange([...list, { name: "", value: "", kept: false }])}
      >
        <Plus size={13} aria-hidden="true" /> Add
      </button>
      {list.some((v) => v.kept) && (
        <p className="mcp-hint">Values are never shown. Leave one empty to keep it.</p>
      )}
    </fieldset>
  );
}

// ---- A server's options -----------------------------------------------------

type Form = {
  id: string;
  enabled: boolean;
  ttl: Ttl;
  kind: "stdio" | "http";
  command: string;
  args: string;
  cwd: string;
  env: Variable[];
  url: string;
  headers: Variable[];
  transport: McpHttpTransport;
  insecure: boolean;
};

export function formOf(id: string, config: McpServerConfig | undefined): Form {
  const form: Form = {
    id,
    enabled: config?.enabled ?? true,
    ttl: ttlOf(config?.catalogTtl, true),
    kind: "stdio",
    command: "",
    args: "",
    cwd: "",
    env: [],
    url: "",
    headers: [],
    transport: McpHttpTransport.UNSPECIFIED,
    insecure: false,
  };
  const t = config?.transport;
  if (t?.case === "stdio") {
    Object.assign(form, {
      command: t.value.command,
      args: t.value.args.join("\n"),
      cwd: t.value.cwd ?? "",
      env: variablesOf(t.value.env),
    });
  } else if (t?.case === "http") {
    Object.assign(form, {
      kind: "http",
      url: t.value.url,
      headers: variablesOf(t.value.headers),
      transport: t.value.transport,
      insecure: t.value.allowInsecureHttp,
    });
  }
  return form;
}

export function configOf(form: Form): McpServerConfig {
  return create(McpServerConfigSchema, {
    enabled: form.enabled,
    catalogTtl: ttlMessage(form.ttl),
    transport: form.kind === "stdio"
      ? { case: "stdio", value: {
          command: form.command.trim(),
          // One argument a line; a blank line is not an argument.
          args: form.args.split("\n").filter((a) => a.length > 0),
          cwd: form.cwd.trim() || undefined,
          env: variableMessages(form.env),
        } }
      : { case: "http", value: {
          url: form.url.trim(),
          headers: variableMessages(form.headers),
          transport: form.transport,
          allowInsecureHttp: form.insecure,
        } },
  });
}

const ID = /^[A-Za-z0-9_.-]+$/;

function ServerForm({ initial, isNew, sharedTtl, busy, onSave, onRemove }: {
  initial: Form;
  isNew: boolean;
  sharedTtl: string;
  busy: string | null;
  onSave: (form: Form) => void;
  onRemove?: () => void;
}) {
  const [form, setForm] = useState(initial);
  const [confirmRemove, setConfirmRemove] = useState(false);
  const set = (patch: Partial<Form>) => setForm((f) => ({ ...f, ...patch }));
  const dirty = useMemo(() => JSON.stringify(form) !== JSON.stringify(initial), [form, initial]);
  const idOk = !isNew || (ID.test(form.id) && !form.id.endsWith("."));
  const ready = idOk && (form.kind === "stdio" ? !!form.command.trim() : !!form.url.trim())
    && (form.ttl.mode !== "seconds" || form.ttl.seconds !== "");
  return (
    <form
      className="mcp-form"
      onSubmit={(e) => {
        e.preventDefault();
        if (ready) onSave(form);
      }}
    >
      {isNew && (
        <label className="mcp-field">
          <span>Name</span>
          <input
            value={form.id}
            autoFocus
            placeholder="files"
            aria-invalid={!!form.id && !idOk}
            onChange={(e) => set({ id: e.target.value })}
          />
          <small>Letters, digits, <code>_ . -</code>. Tools appear as <code>{form.id || "name"}.tool</code>.</small>
        </label>
      )}
      <label className="mcp-check">
        <input type="checkbox" checked={form.enabled} onChange={(e) => set({ enabled: e.target.checked })} />
        Enabled
      </label>
      <div className="mcp-field">
        <span>Transport</span>
        <div className="mcp-segments" role="radiogroup" aria-label="Transport">
          {(["stdio", "http"] as const).map((kind) => (
            <button
              key={kind}
              type="button"
              role="radio"
              aria-checked={form.kind === kind}
              onClick={() => set({ kind })}
            >
              {kind === "stdio" ? "Command (stdio)" : "HTTP"}
            </button>
          ))}
        </div>
      </div>
      {form.kind === "stdio" ? (
        <>
          <label className="mcp-field">
            <span>Command</span>
            <input value={form.command} placeholder="npx" onChange={(e) => set({ command: e.target.value })} />
          </label>
          <label className="mcp-field">
            <span>Arguments</span>
            <textarea
              rows={Math.min(6, Math.max(2, form.args.split("\n").length))}
              value={form.args}
              placeholder={"one per line\n-y\n@modelcontextprotocol/server-filesystem"}
              onChange={(e) => set({ args: e.target.value })}
            />
          </label>
          <label className="mcp-field">
            <span>Working directory</span>
            <input value={form.cwd} placeholder="the host's working directory" onChange={(e) => set({ cwd: e.target.value })} />
          </label>
          <VariablesField label="Environment" list={form.env} onChange={(env) => set({ env })} />
        </>
      ) : (
        <>
          <label className="mcp-field">
            <span>URL</span>
            <input value={form.url} type="url" placeholder="https://example.com/mcp" onChange={(e) => set({ url: e.target.value })} />
          </label>
          <label className="mcp-field">
            <span>Protocol</span>
            <select
              value={form.transport}
              onChange={(e) => set({ transport: Number(e.target.value) as McpHttpTransport })}
            >
              <option value={McpHttpTransport.UNSPECIFIED}>Auto (Streamable HTTP, then SSE)</option>
              <option value={McpHttpTransport.STREAMABLE_HTTP}>Streamable HTTP</option>
              <option value={McpHttpTransport.SSE}>Legacy SSE</option>
            </select>
          </label>
          <label className="mcp-check">
            <input type="checkbox" checked={form.insecure} onChange={(e) => set({ insecure: e.target.checked })} />
            Allow plain HTTP to a non-loopback host
          </label>
          <VariablesField label="Headers" list={form.headers} onChange={(headers) => set({ headers })} />
        </>
      )}
      <div className="mcp-field">
        <span>Catalog TTL</span>
        <TtlField value={form.ttl} inherited={sharedTtl} onChange={(ttl) => set({ ttl })} />
        <small>How long its tool list is trusted before a model step asks again.</small>
      </div>
      <div className="mcp-form-actions">
        {onRemove && (confirmRemove ? (
          <span className="mcp-confirm">
            Remove it from the configuration?
            <Button type="button" size="sm" variant="destructive" disabled={!!busy} onClick={onRemove}>Remove</Button>
            <Button type="button" size="sm" variant="ghost" onClick={() => setConfirmRemove(false)}>Keep</Button>
          </span>
        ) : (
          <Button type="button" size="sm" variant="ghost" className="mcp-remove" onClick={() => setConfirmRemove(true)}>
            <Trash2 aria-hidden="true" /> Remove
          </Button>
        ))}
        {!isNew && dirty && (
          <Button type="button" size="sm" variant="ghost" onClick={() => setForm(initial)}>Discard</Button>
        )}
        <Button type="submit" size="sm" disabled={!ready || (!isNew && !dirty) || !!busy}>
          {busy === "save" ? "Saving…" : isNew ? "Add server" : "Save"}
        </Button>
      </div>
    </form>
  );
}

// ---- Tools --------------------------------------------------------------------

function pretty(schema: string): string {
  try {
    return JSON.stringify(JSON.parse(schema), null, 2);
  } catch {
    return schema;
  }
}

function Tools({ tools }: { tools: McpTool[] }) {
  const [filter, setFilter] = useState("");
  const shown = tools.filter((t) =>
    !filter || t.name.toLowerCase().includes(filter.toLowerCase())
    || t.description.toLowerCase().includes(filter.toLowerCase()));
  return (
    <>
      {tools.length > 8 && (
        <input
          className="mcp-tool-filter"
          aria-label="Filter tools"
          placeholder="Filter tools"
          value={filter}
          onChange={(e) => setFilter(e.target.value)}
        />
      )}
      <ul className="mcp-tools">
        {shown.map((tool) => (
          <li key={tool.name}>
            <details>
              <summary>
                <code>{tool.name}</code>
                <span>{tool.description.split("\n")[0]}</span>
              </summary>
              {tool.description.includes("\n") && <p className="mcp-tool-description">{tool.description}</p>}
              <h5>Input</h5>
              <pre>{pretty(tool.inputSchema)}</pre>
              <h5>Output</h5>
              {tool.outputSchema ? <pre>{pretty(tool.outputSchema)}</pre> : <p className="mcp-hint">No output schema declared.</p>}
            </details>
          </li>
        ))}
      </ul>
    </>
  );
}

// ---- Dialogs ------------------------------------------------------------------

export const MCP_STATE_LABELS: Record<McpServerState, string> = {
  [McpServerState.UNSPECIFIED]: "Unknown",
  [McpServerState.APPLYING]: "Starting",
  [McpServerState.READY]: "Connected",
  [McpServerState.DEGRADED]: "Failing",
  [McpServerState.AUTHORIZATION_REQUIRED]: "Needs sign-in",
  [McpServerState.AUTHORIZING]: "Signing in",
  [McpServerState.DISABLED]: "Disabled",
};

/** One server: what it is doing, what can be done, how it is configured, its tools. */
export function McpServerDialog({ server, settings, onClose }: {
  server: McpServer;
  settings: McpSettings | undefined;
  onClose: () => void;
}) {
  const { busy, error, run } = useCall();
  const [tab, setTab] = useState<"options" | "tools">("options");
  const signIn = signInUrl(server);
  const initial = useMemo(() => formOf(server.id, server.config), [server.id, server.config]);
  const act = (action: McpAction) => run(`action-${action}`, () =>
    client.runMcpAction({ conversationId: "", serverId: server.id, generation: server.generation, action }));
  return (
    <Dialog open onOpenChange={(open) => { if (!open) onClose(); }}>
      <DialogContent className="mcp-dialog">
        <DialogHeader>
          <DialogTitle>{server.id}</DialogTitle>
          <DialogDescription asChild>
            <div className="mcp-summary">
              <span className="mcp-state" data-state={server.state}>{MCP_STATE_LABELS[server.state] ?? "Unknown"}</span>
              <span>{server.transport}</span>
              {server.endpoint && <code title={server.endpoint}>{server.endpoint}</code>}
              {server.transport === "HTTP" && <span>{server.authenticated ? "signed in" : "not signed in"}</span>}
            </div>
          </DialogDescription>
        </DialogHeader>
        {server.detail && !signIn && <p className="mcp-detail">{server.detail}</p>}
        <div className="mcp-actions">
          {signIn && (
            <Button asChild size="sm">
              <a href={signIn} target="_blank" rel="noreferrer noopener">
                <ExternalLink aria-hidden="true" /> Open sign-in page
              </a>
            </Button>
          )}
          {mcpActions(server.state).map(({ label, action }) => (
            <Button
              key={action}
              size="sm"
              variant={action === McpAction.DISABLE ? "outline" : "secondary"}
              disabled={!!busy}
              onClick={() => void act(action)}
            >
              {busy === `action-${action}` ? `${label}…` : label}
            </Button>
          ))}
        </div>
        {signIn && (
          <p className="mcp-hint">The sign-in page returns to the host on a local address, so finish it in a browser on that machine.</p>
        )}
        {error && <p className="mcp-error" role="alert">{error}</p>}
        <div className="mcp-tabs" role="tablist">
          <button role="tab" aria-selected={tab === "options"} onClick={() => setTab("options")}>Options</button>
          <button role="tab" aria-selected={tab === "tools"} onClick={() => setTab("tools")}>
            Tools {server.state === McpServerState.READY ? <span>{server.tools}</span> : null}
          </button>
        </div>
        <div className="mcp-tab-body">
          {tab === "options" ? (
            server.config ? (
              <>
                <ServerForm
                  key={`${server.id}:${JSON.stringify(initial)}`}
                  initial={initial}
                  isNew={false}
                  sharedTtl={ttlText(settings?.catalogTtl) || "shared"}
                  busy={busy}
                  onSave={(form) => void run("save", () => client.saveMcpServer({
                    serverId: server.id, generation: server.generation, config: configOf(form),
                  }))}
                  onRemove={() => void run("remove", () => client.removeMcpServer({
                    serverId: server.id, generation: server.generation,
                  }))}
                />
                <p className="mcp-hint">Saved to <code>{server.configLocation}</code>. Changing the connection restarts the server.</p>
              </>
            ) : (
              <p className="mcp-hint">This host does not show its configuration.</p>
            )
          ) : server.state !== McpServerState.READY ? (
            <p className="mcp-hint">Tools are listed once the server is connected.</p>
          ) : !server.catalog.length ? (
            <p className="mcp-hint">It offers no tools.</p>
          ) : (
            <Tools tools={server.catalog} />
          )}
        </div>
      </DialogContent>
    </Dialog>
  );
}

/** A new server. */
export function NewMcpServerDialog({ settings, onClose, onAdded }: {
  settings: McpSettings | undefined;
  onClose: () => void;
  onAdded: (id: string) => void;
}) {
  const { busy, error, run } = useCall();
  const initial = useMemo(() => formOf("", undefined), []);
  return (
    <Dialog open onOpenChange={(open) => { if (!open) onClose(); }}>
      <DialogContent className="mcp-dialog">
        <DialogHeader>
          <DialogTitle>Add MCP server</DialogTitle>
          <DialogDescription>Every conversation on this host gets its tools.</DialogDescription>
        </DialogHeader>
        {error && <p className="mcp-error" role="alert">{error}</p>}
        <ServerForm
          initial={initial}
          isNew
          sharedTtl={ttlText(settings?.catalogTtl) || "shared"}
          busy={busy}
          onSave={async (form) => {
            const id = form.id.trim();
            if (await run("save", () => client.saveMcpServer({ serverId: id, config: configOf(form) }))) onAdded(id);
          }}
        />
      </DialogContent>
    </Dialog>
  );
}

/** What every server shares. */
export function McpSettingsDialog({ settings, onClose }: {
  settings: McpSettings;
  onClose: () => void;
}) {
  const { busy, error, run } = useCall();
  const [maxOutput, setMaxOutput] = useState(String(settings.maxOutputBytes));
  const [ttl, setTtl] = useState(() => ttlOf(settings.catalogTtl, false));
  const [scriptOnly, setScriptOnly] = useState(settings.toolsMcpOnly);
  useEffect(() => {
    setMaxOutput(String(settings.maxOutputBytes));
    setTtl(ttlOf(settings.catalogTtl, false));
    setScriptOnly(settings.toolsMcpOnly);
  }, [settings]);
  const ready = /^[1-9]\d*$/.test(maxOutput) && (ttl.mode !== "seconds" || ttl.seconds !== "");
  return (
    <Dialog open onOpenChange={(open) => { if (!open) onClose(); }}>
      <DialogContent className="mcp-dialog">
        <DialogHeader>
          <DialogTitle>MCP settings</DialogTitle>
          <DialogDescription>Shared by every MCP server on this host.</DialogDescription>
        </DialogHeader>
        {error && <p className="mcp-error" role="alert">{error}</p>}
        <form
          className="mcp-form"
          onSubmit={async (e) => {
            e.preventDefault();
            if (!ready) return;
            const saved = await run("save", () => client.saveMcpSettings({
              settings: create(McpSettingsSchema, {
                maxOutputBytes: BigInt(maxOutput),
                catalogTtl: ttlMessage(ttl),
                toolsMcpOnly: scriptOnly,
              }),
            }));
            if (saved) onClose();
          }}
        >
          <label className="mcp-field">
            <span>Longest tool output (bytes)</span>
            <input inputMode="numeric" value={maxOutput} onChange={(e) => setMaxOutput(e.target.value.replace(/\D/g, ""))} />
            <small>A longer result is saved to a file; the model gets its head and the path.</small>
          </label>
          <div className="mcp-field">
            <span>Catalog TTL</span>
            <TtlField value={ttl} onChange={setTtl} />
            <small>How long a tool list is trusted before a model step asks again. A server can set its own.</small>
          </div>
          <label className="mcp-check">
            <input type="checkbox" checked={scriptOnly} onChange={(e) => setScriptOnly(e.target.checked)} />
            Reach MCP tools only from <code>script</code>
          </label>
          <div className="mcp-form-actions">
            <Button type="submit" size="sm" disabled={!ready || !!busy}>{busy ? "Saving…" : "Save"}</Button>
          </div>
        </form>
      </DialogContent>
    </Dialog>
  );
}
