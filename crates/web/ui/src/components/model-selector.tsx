import { memo, useEffect, useRef, useState } from "react";
import { Popover, RadioGroup } from "radix-ui";
import {
  Check,
  ChevronDown,
  Cpu,
  Layers,
  LoaderCircle,
  Search,
  SlidersHorizontal,
  X,
} from "lucide-react";
import { client, errorMessage } from "@/lib/rpc";
import type { Info } from "@/lib/chat";
import { providerKey, providerLabel, sameProvider, type ProviderId } from "@/lib/provider";
import { ProviderQuota } from "./provider-quota";
import { ProviderSignIn } from "./provider-sign-in";

type Selection = { provider: ProviderId | undefined; model: string; effort: string | null };
type ProviderChoice = { id: ProviderId; available: boolean; interactiveLogin: boolean; loginNotice?: string };
type Catalog = { provider: ProviderId; model: string; info: Info };
type Props = Selection & {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  disabled: boolean;
  /** A model switch or compaction is queued until the turn ends. */
  pending: boolean;
  canCompact: boolean;
  onApply: (selection: Selection) => void;
  onCompact: () => void;
};

/** Memoized: a streamed frame changes nothing it shows. */
export const ModelSelector = memo(function ModelSelector(props: Props) {
  const { open, onOpenChange, provider, model, effort, disabled } = props;
  const [selection, setSelection] = useState<Selection>({
    provider,
    model,
    effort,
  });
  const [providers, setProviders] = useState<ProviderChoice[]>([]);
  const [catalog, setCatalog] = useState<Catalog | null>(null);
  const [query, setQuery] = useState("");
  const [error, setError] = useState("");
  const [providerError, setProviderError] = useState("");
  const [retry, setRetry] = useState(0);
  const [loading, setLoading] = useState(false);
  const modelList = useRef<HTMLDivElement>(null);

  useEffect(() => {
    if (open) {
      setSelection({ provider, model, effort });
      setQuery("");
      setError("");
    }
  }, [open, provider?.type, provider?.name, model, effort]);

  useEffect(() => {
    if (disabled && open) onOpenChange(false);
  }, [disabled, open, onOpenChange]);

  useEffect(() => {
    if (!open) return;
    const controller = new AbortController();
    setProviders([]);
    setProviderError("");
    client
      .listProviders({}, { signal: controller.signal, timeoutMs: 15000 })
      .then(({ providers }) => {
        if (!controller.signal.aborted)
          setProviders(
            providers.flatMap(({ id, available, interactiveLogin, loginNotice }) =>
              id ? [{ id, available, interactiveLogin, loginNotice }] : []),
          );
      })
      .catch((e) => {
        if (!controller.signal.aborted) setProviderError(errorMessage(e));
      });
    return () => controller.abort();
  }, [open, retry]);

  useEffect(() => {
    if (!open || !selection.provider) return;
    const controller = new AbortController();
    const { provider, model } = selection;
    setLoading(true);
    setError("");
    client
      .getModelInfo(
        { provider, model },
        { signal: controller.signal, timeoutMs: 15000 },
      )
      .then((response) => {
        const info: Info = {
          default_model: response.defaultModel,
          models: response.models,
          context_window:
            response.contextWindow === undefined
              ? null
              : Number(response.contextWindow),
          efforts: response.efforts,
        };
        if (controller.signal.aborted) return;
        const chosen = model || info.default_model || info.models[0] || "";
        setCatalog({ provider, model: chosen, info });
      })
      .catch((e) => {
        if (!controller.signal.aborted) setError(errorMessage(e));
      })
      .finally(() => {
        if (!controller.signal.aborted) setLoading(false);
      });
    return () => controller.abort();
  }, [open, selection.provider?.type, selection.provider?.name, selection.model, retry]);

  const info = catalog && sameProvider(catalog.provider, selection.provider) ? catalog.info : null;
  const selectedModel = selection.model || (info ? catalog!.model : "");
  const currentInfo = info && catalog?.model === selectedModel && !loading;
  const choices =
    info?.models.filter((name) =>
      name.toLowerCase().includes(query.toLowerCase().trim()),
    ) ?? [];
  useEffect(() => {
    if (open)
      modelList.current
        ?.querySelector('[data-state="checked"]')
        ?.scrollIntoView({ block: "nearest" });
  }, [open, selectedModel, info]);

  const selectedProvider = providers.find((p) => sameProvider(p.id, selection.provider));
  const valid =
    currentInfo &&
    info.models.includes(selectedModel) &&
    (!selection.effort || info.efforts.includes(selection.effort)) &&
    selectedProvider?.available &&
    !error &&
    !providerError;

  return (
    <Popover.Root open={open} onOpenChange={onOpenChange}>
      <Popover.Trigger asChild>
        <button
          className="model-picker"
          disabled={disabled}
          aria-label={`Choose model: ${model || "bruh"}`}
        >
          <span>{model || "bruh"}</span>
          {props.pending && (
            <em
              className="model-pending"
              title="Applies when the current turn ends"
            >
              pending
            </em>
          )}
          <ChevronDown size={14} />
        </button>
      </Popover.Trigger>
      <Popover.Portal>
        <Popover.Content
          className="model-popover"
          align="start"
          sideOffset={10}
          collisionPadding={12}
          aria-label="Model settings"
        >
          <div className="model-popover-heading">
            <div>
              <SlidersHorizontal size={16} />
              <strong>Models &amp; quota</strong>
            </div>
            <Popover.Close
              className="icon-button"
              aria-label="Close model selector"
            >
              <X size={16} />
            </Popover.Close>
          </div>
          <div className="provider-field">
            <Cpu size={18} aria-hidden="true" />
            <label>
              <span>Provider</span>
              <select
                aria-label="Provider"
                value={selection.provider ? providerKey(selection.provider) : ""}
                disabled={!providers.length}
                onChange={(e) => {
                  const chosen = providers.find((p) => providerKey(p.id) === e.target.value);
                  if (!chosen) return;
                  setSelection({
                    provider: chosen.id,
                    model: "",
                    effort: null,
                  });
                  setQuery("");
                }}
              >
                {!providers.some((p) => sameProvider(p.id, selection.provider)) && (
                  <option value={selection.provider ? providerKey(selection.provider) : ""}>
                    {selection.provider ? providerLabel(selection.provider) : "Loading…"}
                  </option>
                )}
                {providers.map((p) => (
                  <option key={providerKey(p.id)} value={providerKey(p.id)} disabled={!p.available && !p.interactiveLogin}>
                    {providerLabel(p.id)}
                    {p.available ? "" : p.interactiveLogin ? " · sign-in required" : " · not configured"}
                  </option>
                ))}
              </select>
            </label>
            <ChevronDown size={14} aria-hidden="true" />
          </div>
          {open && selectedProvider?.interactiveLogin && !selectedProvider.available && (
            <ProviderSignIn key={providerKey(selectedProvider.id)} id={selectedProvider.id}
              notice={selectedProvider.loginNotice} onComplete={() => setRetry((value) => value + 1)} />
          )}
          <ProviderQuota provider={selection.provider} pickerOpen={open} />
          <div className="model-search">
            <Search size={15} aria-hidden="true" />
            <input
              aria-label="Search models"
              placeholder="Find a model…"
              value={query}
              onChange={(e) => setQuery(e.target.value)}
              autoComplete="off"
              spellCheck={false}
            />
            {query && (
              <button
                aria-label="Clear model search"
                onClick={() => setQuery("")}
              >
                <X size={13} />
              </button>
            )}
          </div>
          <div className="model-list-heading">
            <span>Models</span>
            {loading ? (
              <LoaderCircle
                size={12}
                className="animate-spin"
                aria-label="Loading models"
              />
            ) : (
              <span>{info?.models.length ?? 0}</span>
            )}
          </div>
          <RadioGroup.Root
            ref={modelList}
            className="model-options"
            aria-label="Model"
            value={selectedModel}
            onValueChange={(model) =>
              setSelection((value) => ({ ...value, model, effort: null }))
            }
          >
            {choices.map((name) => (
              <RadioGroup.Item
                className="model-option"
                key={name}
                value={name}
                title={name}
              >
                <span>{name}</span>
                <RadioGroup.Indicator>
                  <Check size={15} />
                </RadioGroup.Indicator>
              </RadioGroup.Item>
            ))}
            {!choices.length && (
              <p className="model-empty">
                {loading
                  ? "Fetching models…"
                  : query
                    ? "No matching models. Try another name."
                    : "No models available."}
              </p>
            )}
          </RadioGroup.Root>
          <div className="model-effort">
            <div className="model-list-heading">
              <span>Reasoning effort</span>
              {currentInfo && info.context_window && (
                <span>
                  {new Intl.NumberFormat("en", {
                    notation: "compact",
                    maximumFractionDigits: 0,
                  }).format(info.context_window)}{" "}
                  context
                </span>
              )}
            </div>
            <RadioGroup.Root
              className="effort-options"
              aria-label="Reasoning effort"
              value={selection.effort ?? ""}
              disabled={!currentInfo}
              onValueChange={(effort) =>
                setSelection((value) => ({ ...value, effort: effort || null }))
              }
            >
              <RadioGroup.Item
                value=""
                title="Use the provider’s default effort"
              >
                Auto
              </RadioGroup.Item>
              {currentInfo &&
                info.efforts.map((effort) => (
                  <RadioGroup.Item key={effort} value={effort}>
                    {effort}
                  </RadioGroup.Item>
                ))}
            </RadioGroup.Root>
            <p>
              {!currentInfo
                ? "Loading reasoning options…"
                : info.efforts.length
                  ? "More reasoning, more time. Auto uses the provider default."
                  : "This model manages its own reasoning effort."}
            </p>
          </div>
          {(providerError || error) && (
            <div className="model-picker-error" role="alert">
              {providerError || error}
              <button onClick={() => setRetry((value) => value + 1)}>
                Retry
              </button>
            </div>
          )}
          <div className="model-popover-footer">
            <button
              className="text-button"
              disabled={!props.canCompact || disabled}
              onClick={props.onCompact}
              title="Summarize older context to make room"
            >
              <Layers size={14} />
              Compact
            </button>
            <button
              className="primary-button"
              disabled={!valid || disabled}
              onClick={() =>
                props.onApply({ ...selection, model: selectedModel })
              }
            >
              Use model
              <Check size={14} />
            </button>
          </div>
        </Popover.Content>
      </Popover.Portal>
    </Popover.Root>
  );
});
