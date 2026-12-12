import { memo, useEffect, useRef, useState } from "react";
import { RadioGroup } from "radix-ui";
import { Check, ChevronDown, LoaderCircle, X } from "lucide-react";
import { DialogClose } from "@/components/ui/dialog";
import {
  ModelSelector as Selector,
  ModelSelectorContent,
  ModelSelectorEmpty,
  ModelSelectorGroup,
  ModelSelectorInput,
  ModelSelectorItem,
  ModelSelectorList,
  ModelSelectorLogo,
  ModelSelectorName,
  ModelSelectorTrigger,
} from "./ai-elements/model-selector";
import { client, errorMessage } from "@/lib/rpc";
import type { Info } from "@/lib/chat";
import { providerKey, providerLabel, sameProvider, type ProviderId } from "@/lib/provider";
import { ProviderQuota } from "./provider-quota";
import { ProviderSignIn } from "./provider-sign-in";

type Selection = { provider: ProviderId | undefined; model: string; effort: string | null };
type ProviderChoice = { id: ProviderId; available: boolean; interactiveLogin: boolean; loginNotice?: string };
type Catalog = { provider: ProviderId; model: string; info: Info };
/** One provider's model list, as the picker last loaded it. */
type Listing = { models: string[]; defaultModel: string } | { error: string } | "loading";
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

/** Which bundled logo a provider type wears: the vendor whose models it serves. */
export function providerLogo(type: string): string {
  switch (type) {
    case "anthropic":
    case "claude-subscription":
    case "claude-code-sdk":
      return "anthropic";
    case "codex":
      return "openai";
    case "gemini":
    case "google-ai-ultra":
    case "antigravity":
      return "google";
    case "deepseek":
      return "deepseek";
    case "kimi-code":
      return "moonshotai";
    case "grok-build":
      return "xai";
    default:
      return type;
  }
}

/** cmdk's value for a row: unique across providers, searchable by both names. */
const rowValue = (provider: ProviderId, model: string) => `${providerKey(provider)} ${model}`;

/**
 * AI Elements' ModelSelector: one searchable list of every configured
 * provider's models, grouped by provider. Below it, what applies to the chosen
 * model: reasoning effort, context, quota, and the actions.
 *
 * Memoized: a streamed frame changes nothing it shows.
 */
export const ModelSelector = memo(function ModelSelector(props: Props) {
  const { open, onOpenChange, provider, model, effort, disabled } = props;
  const [selection, setSelection] = useState<Selection>({ provider, model, effort });
  const [providers, setProviders] = useState<ProviderChoice[]>([]);
  const [listings, setListings] = useState<Record<string, Listing>>({});
  const [catalog, setCatalog] = useState<Catalog | null>(null);
  const [error, setError] = useState("");
  const [providerError, setProviderError] = useState("");
  const [retry, setRetry] = useState(0);
  const [loading, setLoading] = useState(false);
  const searchBox = useRef<HTMLInputElement>(null);
  const content = useRef<HTMLDivElement>(null);
  /** What had the focus when the picker opened, to give it back on close. */
  const returnTo = useRef<HTMLElement | null>(null);
  /** The picker was dismissed by interacting with something else. */
  const outside = useRef(false);

  useEffect(() => {
    if (open) {
      setSelection({ provider, model, effort });
      setError("");
    }
  }, [open, provider?.type, provider?.name, model, effort]);

  useEffect(() => {
    if (disabled && open) onOpenChange(false);
  }, [disabled, open, onOpenChange]);

  // Every configured instance, and each available one's models.
  useEffect(() => {
    if (!open) return;
    const controller = new AbortController();
    const options = { signal: controller.signal, timeoutMs: 15000 };
    setProviders([]);
    setListings({});
    setProviderError("");
    client
      .listProviders({}, options)
      .then(({ providers }) => {
        if (controller.signal.aborted) return;
        const choices = providers.flatMap(({ id, available, interactiveLogin, loginNotice }) =>
          id ? [{ id, available, interactiveLogin, loginNotice }] : []);
        setProviders(choices);
        const available = choices.filter((p) => p.available);
        setListings(Object.fromEntries(available.map((p) => [providerKey(p.id), "loading" as const])));
        for (const choice of available)
          client
            .getModelInfo({ provider: choice.id, model: "" }, options)
            .then(
              (info): Listing => ({ models: info.models, defaultModel: info.defaultModel ?? "" }),
              (e): Listing => ({ error: errorMessage(e) }),
            )
            .then((listing) => {
              if (!controller.signal.aborted)
                setListings((all) => ({ ...all, [providerKey(choice.id)]: listing }));
            });
      })
      .catch((e) => {
        if (!controller.signal.aborted) setProviderError(errorMessage(e));
      });
    return () => controller.abort();
  }, [open, retry]);

  const selectedListing = selection.provider ? listings[providerKey(selection.provider)] : undefined;
  const listed = selectedListing && selectedListing !== "loading" && "models" in selectedListing ? selectedListing : null;
  // No model chosen yet: the provider's default, once its list says which.
  const selectedModel = selection.model || (listed ? listed.defaultModel || listed.models[0] || "" : "");

  // The chosen model's own details: its efforts and context window.
  useEffect(() => {
    if (!open || !selection.provider || !selectedModel) return;
    const controller = new AbortController();
    const { provider } = selection;
    const model = selectedModel;
    setLoading(true);
    setError("");
    client
      .getModelInfo({ provider, model }, { signal: controller.signal, timeoutMs: 15000 })
      .then((response) => {
        const info: Info = {
          default_model: response.defaultModel,
          models: response.models,
          context_window: response.contextWindow === undefined ? null : Number(response.contextWindow),
          efforts: response.efforts,
        };
        if (controller.signal.aborted) return;
        setCatalog({ provider, model, info });
      })
      .catch((e) => {
        if (!controller.signal.aborted) setError(errorMessage(e));
      })
      .finally(() => {
        if (!controller.signal.aborted) setLoading(false);
      });
    return () => controller.abort();
  }, [open, selection.provider?.type, selection.provider?.name, selectedModel, retry]);

  const info = catalog && sameProvider(catalog.provider, selection.provider) ? catalog.info : null;
  const currentInfo = info && catalog?.model === selectedModel && !loading;
  const selectedProvider = providers.find((p) => sameProvider(p.id, selection.provider));
  const valid =
    currentInfo &&
    info.models.includes(selectedModel) &&
    (!selection.effort || info.efforts.includes(selection.effort)) &&
    selectedProvider?.available &&
    !error &&
    !providerError;
  // The current instance first, then the host's order.
  const groups = [...providers].sort(
    (a, b) => Number(sameProvider(b.id, provider)) - Number(sameProvider(a.id, provider)),
  );
  const current = selection.provider && selectedModel ? rowValue(selection.provider, selectedModel) : "";
  const choose = (id: ProviderId, name: string) =>
    setSelection((value) =>
      sameProvider(value.provider, id) && value.model === name
        ? value
        : { provider: id, model: name, effort: null },
    );

  return (
    <Selector open={open} onOpenChange={onOpenChange}>
      <ModelSelectorTrigger asChild>
        <button className="model-picker" disabled={disabled} aria-label={`Choose model: ${model || "bruh"}`}>
          {provider && <ModelSelectorLogo provider={providerLogo(provider.type)} className="model-picker-logo" />}
          <span>{model || "bruh"}</span>
          {props.pending && (
            <em className="model-pending" title="Applies when the current turn ends">
              pending
            </em>
          )}
          <ChevronDown size={14} />
        </button>
      </ModelSelectorTrigger>
      <ModelSelectorContent
        ref={content}
        title="Model settings"
        aria-label="Model settings"
        className="model-popover model-selector"
        showCloseButton={false}
        command={{ defaultValue: current, loop: true }}
        onOpenAutoFocus={(event) => {
          // Remember what has the focus (the composer's settings button, say)
          // to give it back when this closes.
          const active = document.activeElement;
          returnTo.current =
            active instanceof HTMLElement && active !== document.body && !active.classList.contains("model-picker")
              ? active
              : null;
          outside.current = false;
          // Type to find a model; a touchscreen would raise its keyboard, so
          // there the dialog itself takes the focus.
          event.preventDefault();
          if (window.matchMedia?.("(pointer: fine)").matches) searchBox.current?.focus();
          else content.current?.focus({ preventScroll: true });
        }}
        onInteractOutside={() => {
          outside.current = true;
        }}
        onCloseAutoFocus={(event) => {
          const target = returnTo.current;
          returnTo.current = null;
          // Clicking elsewhere keeps the focus where that click put it.
          if (target?.isConnected && !outside.current) {
            event.preventDefault();
            target.focus();
          }
        }}
      >
        <div className="model-popover-heading">
          <strong>Model settings</strong>
          <DialogClose className="icon-button" aria-label="Close model selector">
            <X size={16} />
          </DialogClose>
        </div>
        <ModelSelectorInput ref={searchBox} aria-label="Search models" placeholder="Search models…" />
        <ModelSelectorList className="model-selector-list">
          <ModelSelectorEmpty>No matching models.</ModelSelectorEmpty>
          {!providers.length && !providerError && (
            <div className="model-skeleton" aria-hidden="true">
              <i />
              <i />
              <i />
              <i />
            </div>
          )}
          {selection.provider && providers.length > 0 && !selectedProvider && (
            <ModelSelectorGroup
              heading={
                <span className="model-group-heading">
                  <ModelSelectorLogo provider={providerLogo(selection.provider.type)} />
                  <span>{providerLabel(selection.provider)}</span>
                  <em>no longer configured</em>
                </span>
              }
            />
          )}
          {groups.map((choice) => {
            const key = providerKey(choice.id);
            const listing = listings[key];
            const label = providerLabel(choice.id);
            return (
              <ModelSelectorGroup
                key={key}
                data-provider={key}
                heading={
                  <span className="model-group-heading">
                    <ModelSelectorLogo provider={providerLogo(choice.id.type)} />
                    <span>{label}</span>
                    {!choice.available && (
                      <em>{choice.interactiveLogin ? "sign-in required" : "not configured"}</em>
                    )}
                  </span>
                }
              >
                {open && !choice.available && choice.interactiveLogin && (
                  <ProviderSignIn
                    id={choice.id}
                    notice={choice.loginNotice}
                    onComplete={() => setRetry((value) => value + 1)}
                  />
                )}
                {listing === "loading" && (
                  <p className="model-group-note" role="status">
                    <LoaderCircle size={12} className="animate-spin" aria-hidden /> Fetching models…
                  </p>
                )}
                {listing && listing !== "loading" && "error" in listing && (
                  <p className="model-group-note model-group-error">{listing.error}</p>
                )}
                {listing && listing !== "loading" && "models" in listing &&
                  listing.models.map((name) => {
                    const checked = sameProvider(selection.provider, choice.id) && selectedModel === name;
                    return (
                      <ModelSelectorItem
                        key={name}
                        value={rowValue(choice.id, name)}
                        keywords={[name, label]}
                        className="model-option"
                        data-checked={checked || undefined}
                        aria-checked={checked}
                        onSelect={() => choose(choice.id, name)}
                      >
                        <ModelSelectorName title={name}>{name}</ModelSelectorName>
                        {checked && <Check size={15} aria-label="Selected" />}
                      </ModelSelectorItem>
                    );
                  })}
              </ModelSelectorGroup>
            );
          })}
        </ModelSelectorList>
        <div className="model-selector-details">
          <div className="model-effort">
            <div className="model-list-heading">
              <span className="model-label">Reasoning effort</span>
              {currentInfo && info.context_window ? (
                <span className="model-meta">
                  {new Intl.NumberFormat("en", { notation: "compact", maximumFractionDigits: 0 }).format(
                    info.context_window,
                  )}{" "}
                  context
                </span>
              ) : (
                loading && <LoaderCircle size={12} className="animate-spin" aria-label="Loading model details" />
              )}
            </div>
            <RadioGroup.Root
              className="effort-options"
              aria-label="Reasoning effort"
              value={selection.effort ?? ""}
              disabled={!currentInfo}
              onValueChange={(effort) => setSelection((value) => ({ ...value, effort: effort || null }))}
            >
              <RadioGroup.Item value="" title="Use the provider’s default effort">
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
                  ? "Higher effort takes longer. Auto uses the provider default."
                  : "This model manages its own reasoning effort."}
            </p>
          </div>
          <ProviderQuota provider={selection.provider} pickerOpen={open} />
          {(providerError || error) && (
            <div className="model-picker-error" role="alert">
              {providerError || error}
              <button type="button" onClick={() => setRetry((value) => value + 1)}>
                Retry
              </button>
            </div>
          )}
        </div>
        <div className="model-popover-footer">
          <button
            type="button"
            className="text-button"
            disabled={!props.canCompact || disabled}
            onClick={props.onCompact}
            title="Summarize older context to make room"
          >
            Compact
          </button>
          <button
            type="button"
            className="primary-button"
            disabled={!valid || disabled}
            onClick={() => props.onApply({ ...selection, model: selectedModel })}
          >
            Use model
          </button>
        </div>
      </ModelSelectorContent>
    </Selector>
  );
});
