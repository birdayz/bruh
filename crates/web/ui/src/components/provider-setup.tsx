import { useEffect, useRef, useState } from "react";
import { ArrowLeft, ChevronRight, ExternalLink, Pencil } from "lucide-react";
import type { GetProviderSetupResponse, SetupProvider, SetupRequirement } from "@/gen/bruh/web/v1/web_pb";
import { client, errorMessage } from "@/lib/rpc";
import { providerKey, sameProvider, type ProviderId } from "@/lib/provider";
import { Button } from "@/components/ui/button";
import { ProviderSignIn } from "./provider-sign-in";
import "./provider-setup.css";

/** Plain HTTP, except loopback and Tailscale. */
export function unencrypted({ protocol, hostname }: Pick<Location, "protocol" | "hostname">): boolean {
  if (protocol !== "http:" || hostname === "localhost" || hostname === "[::1]") return false;
  if (hostname.endsWith(".ts.net") || hostname.startsWith("[fd7a:115c:a1e0:")) return false;
  if (!/^\d+\.\d+\.\d+\.\d+$/.test(hostname)) return true;
  const [a, b] = hostname.split(".").map(Number);
  return a !== 127 && !(a === 100 && b >= 64 && b < 128);
}

export type SetupNotice = { provider: ProviderId; summary: string };

/** One list in the host's order; no provider knowledge in the browser. */
export function ProviderSetup({ onSaved }: {
  onSaved: (notice: SetupNotice) => void;
}) {
  const [setup, setSetup] = useState<GetProviderSetupResponse>();
  const [failed, setFailed] = useState("");
  const [revision, setRevision] = useState(0);
  const [choice, setChoice] = useState<{ provider: SetupProvider; useReady?: boolean }>();
  const focus = useRef<ProviderId | undefined>(undefined);
  useEffect(() => {
    const abort = new AbortController();
    client.getProviderSetup({}, { signal: abort.signal }).then((response) => {
      if (abort.signal.aborted) return;
      setSetup(response);
      const provider = response.providers.find((p) => sameProvider(p.id, focus.current));
      if (provider) setChoice({ provider });
    }).catch((error) => {
      if (!abort.signal.aborted) setFailed(errorMessage(error));
    });
    return () => abort.abort();
  }, [revision]);
  function reload() {
    setSetup(undefined);
    setChoice(undefined);
    setFailed("");
    setRevision((n) => n + 1);
  }
  if (!failed && !setup) return <p className="setup-note" role="status">Looking for providers…</p>;
  if (!setup?.providers.length) return (
    <div>
      <p className="setup-problem" role="alert">{failed || "No providers available."}</p>
      <Button autoFocus onClick={reload}>Try again</Button>
    </div>
  );
  if (choice) return (
    <div className="setup" onKeyDown={(event) => {
      if (event.key === "Escape") setChoice(undefined);
      if (event.key === "Enter" && event.repeat) event.preventDefault();
    }}>
      <button type="button" autoFocus={choice.useReady || choice.provider.requirements} className="setup-back" onClick={() => setChoice(undefined)}>
        <ArrowLeft size={15} aria-hidden="true" /> All providers
      </button>
      <strong>{choice.provider.label}</strong>
      <Connect {...choice} setup={setup}
        onReload={reload} onSaved={onSaved} />
    </div>
  );
  const first = setup.providers.find((p) => sameProvider(p.id, focus.current)) ?? setup.providers[0];
  return (
    <div className="setup" onKeyDown={(event) => {
      if (event.key === "Enter" && event.repeat) event.preventDefault();
      if (event.key !== "ArrowDown" && event.key !== "ArrowUp") return;
      const rows = [...event.currentTarget.querySelectorAll<HTMLButtonElement>(".setup-provider")];
      const index = rows.findIndex((row) => row === event.target);
      if (index < 0) return;
      event.preventDefault();
      rows[(index + (event.key === "ArrowDown" ? 1 : -1) + rows.length) % rows.length].focus();
    }}>
      {setup.providers.map((provider, i) => {
        const choose = (useReady: boolean) => {
          focus.current = provider.id;
          setChoice({ provider, useReady });
        };
        return (
          <div key={providerKey(provider.id!)}>
            {provider.heading !== setup.providers[i - 1]?.heading && <h3>{provider.heading}</h3>}
            <div className="setup-row">
              <button type="button" className="setup-provider" autoFocus={provider === first}
                onClick={() => choose(provider.ready)}>
                <strong>{provider.label}</strong>
                <span>
                  {provider.found || provider.summary}
                  {!provider.takesKey && provider.keyFound && provider.keyFound !== provider.found && ` · ${provider.keyFound}`}
                </span>
                {provider.ready ? <b>Use</b> : <ChevronRight size={15} aria-hidden="true" />}
              </button>
              {provider.ready && (provider.takesKey || provider.address !== undefined) && (
                <button type="button" className="icon-button" aria-label={`Edit ${provider.label}`}
                  title="Edit connection" onClick={() => choose(false)}><Pencil size={14} /></button>
              )}
            </div>
          </div>
        );
      })}
    </div>
  );
}

function Connect({ provider, setup, useReady, onReload, onSaved }: {
  provider: SetupProvider;
  setup: GetProviderSetupResponse;
  useReady?: boolean;
  onReload: () => void;
  onSaved: (notice: SetupNotice) => void;
}) {
  const id = provider.id!;
  const [key, setKey] = useState("");
  const [address, setAddress] = useState(provider.address ?? "");
  const [problem, setProblem] = useState("");
  const [models, setModels] = useState<string[]>([]);
  const [model, setModel] = useState("");
  const saving = useRef<AbortController | null>(null);
  const [busy, setBusy] = useState(false);
  const [refused, setRefused] = useState(false);
  const [requirements, setRequirements] = useState<SetupRequirement[]>([]);
  const [progress, setProgress] = useState("");
  const [prepared, setPrepared] = useState(!provider.requirements);
  const [signedIn, setSignedIn] = useState(provider.ready);
  const server = provider.address !== undefined;
  const fields = provider.takesKey || server;
  const login = provider.interactiveLogin && !signedIn && !fields;
  const moved = provider.address !== undefined &&
    address.trim().replace(/\/+$/, "") !== provider.address.replace(/\/+$/, "");

  function edited() {
    setModel("");
    setModels([]);
    setRefused(false);
    setProblem("");
  }

  async function run(action: "check" | "install" | "save" | "unchecked") {
    if (saving.current) return;
    const abort = new AbortController();
    saving.current = abort;
    setBusy(true);
    setProblem("");
    setRefused(false);
    try {
      if (action === "check" || action === "install") {
        let last: SetupRequirement[] | undefined;
        setProgress("");
        for await (const update of client.prepareProviderSetup({ provider: id, install: action === "install" },
          { signal: abort.signal, timeoutMs: 310000 })) {
          if (abort.signal.aborted) return;
          if (update.progress) setProgress(update.progress);
          else last = update.requirements;
        }
        if (abort.signal.aborted) return;
        if (!last) throw new Error("The host did not report any requirements.");
        setRequirements(last);
        if (last.some((r) => !r.met)) return;
        setPrepared(true);
        if (fields || login) return;
      }
      const { result } = await client.saveProviderSetup({
        provider: id,
        key: key.trim() || undefined,
        // A changed address with no new key drops the stored key on the host.
        address: moved || (server && key.trim()) ? address.trim() : undefined,
        model,
        select: true,
        unchecked: action === "unchecked",
      }, { signal: abort.signal, timeoutMs: 60000 });
      if (abort.signal.aborted) return;
      if (result.case === "saved") {
        setKey("");
        const summary = provider.label + (key.trim() ? ` · Key saved in ${setup.credentialsPath}` : "");
        onSaved({ provider: id, summary });
      } else if (result.case === "chooseModel") {
        setModels(result.value.models);
        setModel(result.value.models[0] ?? "");
      } else {
        setProblem(result.value?.message || "The host did not answer.");
        setRefused(result.case === "problem");
      }
    } catch (error) {
      if (!abort.signal.aborted) setProblem(errorMessage(error));
    } finally {
      if (saving.current === abort) saving.current = null;
      if (!abort.signal.aborted) setBusy(false);
    }
  }

  useEffect(() => {
    if (provider.requirements) void run("check");
    else if (useReady) void run("save");
    return () => saving.current?.abort();
  }, []);

  const missing = requirements.find((r) => !r.met);
  if (!prepared) return (
    <div className="setup-connect">
      {requirements.map((r, i) => (
        <div key={i}>
          <p>{r.met ? "✓" : "–"} {r.text}</p>
          {r === missing && <p>{r.action}</p>}
          {r.error && <p className="setup-problem" role="alert">{r.error}</p>}
        </div>
      ))}
      {problem && <p className="setup-problem" role="alert">{problem}</p>}
      {busy ? <p role="status">{progress || "Checking requirements…"}</p> : (
        <div><Button autoFocus onClick={() => void run(missing?.installable ? "install" : "check")}>
          {missing?.installable ? "Install" : "Check again"}
        </Button></div>
      )}
    </div>
  );
  if (login) return (
    <ProviderSignIn autoFocus id={id} notice={provider.loginNotice} onComplete={() => {
      setSignedIn(true);
      void run("save");
    }} />
  );
  if (!fields && !provider.requirements && !signedIn) return (
    <div className="setup-connect">
      {provider.keyFound && <p>{provider.keyFound}</p>}
      <p className="setup-problem">{provider.problem}</p>
      <div><Button autoFocus variant="outline" onClick={onReload}>Check again</Button></div>
    </div>
  );
  const disabled = busy || (server && !address.trim()) ||
    (provider.takesKey && !server && !provider.keyFound && !provider.ready && !key.trim());
  return (
    <form className="setup-connect" autoComplete="off" onSubmit={(event) => {
      event.preventDefault();
      if (!disabled) void run("save");
    }}>
      {problem && <p className="setup-problem" role="alert">{problem}</p>}
      {server && (
        <label>
          <span>Address</span>
          <input
            type="url"
            spellCheck={false}
            autoFocus={!useReady}
            readOnly={busy}
            value={address}
            onChange={(event) => { edited(); setAddress(event.target.value); }}
          />
          <small>Saved in {setup.configPath} on the host.</small>
        </label>
      )}
      {provider.takesKey && (
        <label>
          <span>API key{(server || provider.keyFound) && " (optional)"}</span>
          <input
            type="password"
            autoComplete="off"
            autoFocus={!server && !useReady}
            readOnly={busy}
            maxLength={8192}
            value={key}
            onChange={(event) => { edited(); setKey(event.target.value); }}
          />
          <small>
            Stored in {setup.credentialsPath} on the host (0600).{" "}
            {provider.keyUrl && (
              <a href={provider.keyUrl} target="_blank" rel="noopener noreferrer">
                Create a key <ExternalLink size={11} aria-hidden="true" />
              </a>
            )}
          </small>
          {moved ? <small>Changing the address removes the stored key. An empty field uses the environment key if set.</small>
            : provider.keyFound && <small>Leave blank to use the {provider.keyFound}.</small>}
        </label>
      )}
      {!provider.takesKey && provider.keyFound && <p>{provider.keyFound}</p>}
      {provider.takesKey && unencrypted(window.location) && (
        <p className="setup-warning">
          This page uses HTTP. Others on the network can read a key entered here.
        </p>
      )}
      {models.length > 0 && (
        <label>
          <span>Model</span>
          <select autoFocus disabled={busy} value={model} onChange={(event) => { setRefused(false); setModel(event.target.value); }}>
            {models.map((name) => <option key={name}>{name}</option>)}
          </select>
          <small>You can change it in any conversation.</small>
        </label>
      )}
      <div className="setup-actions">
        <Button
          type="submit"
          autoFocus={!fields && !useReady}
          disabled={disabled}
        >
          {busy ? "Checking…" : models.length ? "Use this model" : fields ? "Check and save" : "Use"}
        </Button>
        {refused && !busy && (
          <Button type="button" variant="ghost" onClick={() => void run("unchecked")}>Save anyway</Button>
        )}
      </div>
    </form>
  );
}
