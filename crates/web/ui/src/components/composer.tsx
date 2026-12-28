import { memo, useEffect, useRef, useState } from "react";
import {
  ArrowUp,
  Globe,
  Mic,
  Paperclip,
  Square,
  X,
  FileText,
  LoaderCircle,
} from "lucide-react";
import { Dictation, dictationUnavailable } from "@/lib/dictation";
import {
  PromptInput,
  PromptInputBody,
  PromptInputFooter,
  PromptInputProvider,
  PromptInputSubmit,
  PromptInputTextarea,
  PromptInputTools,
  usePromptInputAttachments,
  usePromptInputController,
  type PromptInputMessage,
} from "./ai-elements/prompt-input";
import { ModelSelectorLogo, ModelSelectorName } from "./ai-elements/model-selector";
import { providerLogo } from "./model-selector";
import { ContextMeter } from "./context-meter";
import type { AgentStatus } from "@/gen/bruh/web/v1/web_pb";

/**
 * Sending keeps the caret in the box. The first message of a conversation
 * moves the composer from the welcome page into the transcript once that
 * message comes back on the stream, which mounts a new one, possibly after
 * the send itself has finished; a composer mounted before this time takes
 * the focus the old one had.
 */
let refocusUntil = 0;
const REFOCUS_MS = 3000;
/**
 * Focus requests, numbered here rather than by the caller so that a number is
 * never reused; the last one answered, so a remount does not answer it again.
 */
let focusRequested = 0;
let focusAnswered = 0;
/** A new `focusRequest` for the composer, for opening a conversation. */
export const nextFocusRequest = () => ++focusRequested;

export type ComposerProps = {
  /** Where the draft is kept: the conversation, and the agent if not the root. */
  draftKey: string;
  /** The agent typed to, when it is not the root. */
  agent: string | null;
  /** The viewed agent is running a turn: input joins it. */
  busy: boolean;
  /** Messages are being restored; cached text alone is not ready to send. */
  loading: boolean;
  /** The conversation's snapshot has arrived. */
  ready: boolean;
  effort: string;
  /** The root's status, for the context meter. */
  status: AgentStatus | undefined;
  connected: boolean;
  /** The server's limit per attached file, in bytes. */
  maxFileSize: number;
  suggestion: { text: string; sequence: number };
  onSend: (message: PromptInputMessage) => Promise<void>;
  onStop: () => void;
  onError: (message: string) => void;
  onSettings: () => void;
  /** The model button, for the model picker to grow from. */
  settingsRef?: React.Ref<HTMLButtonElement>;
  onInteract?: () => void;
  /** The messaged agent's browser, when the human has recorded steps in it. */
  browser?: BrowserSteps;
  /** Raised each time a conversation is opened: the box takes the focus, once. */
  focusRequest?: number;
};
/** Memoized: the conversation streaming above it is none of its business. */
export const Composer = memo(function Composer(props: ComposerProps) {
  return (
    <PromptInputProvider>
      <ComposerInner {...props} />
    </PromptInputProvider>
  );
});
/**
 * Steps the human took in the browser of the agent being messaged: the server
 * sends them with the next message, which may then be empty.
 */
export type BrowserSteps = {
  steps: number;
  /** The human still holds control of that browser. */
  human: boolean;
  onDiscard: () => void;
  onRelease: () => void;
};
function ComposerInner({
  draftKey: key,
  agent,
  busy,
  loading,
  ready,
  effort,
  status,
  connected,
  maxFileSize,
  suggestion,
  onSend,
  onStop,
  onError,
  onSettings,
  settingsRef,
  onInteract,
  browser,
  focusRequest = 0,
}: ComposerProps) {
  const steps = browser?.steps ?? 0;
  const controller = usePromptInputController();
  const [uploading, setUploading] = useState(false);
  const submitting = useRef(false);
  const textarea = useRef<HTMLTextAreaElement>(null);
  const draftKey = `bruh-draft-${key}`;
  useEffect(() => {
    // Earlier versions kept drafts in sessionStorage: an open tab's carries over.
    controller.textInput.setInput(
      localStorage.getItem(draftKey) ?? sessionStorage.getItem(draftKey) ?? "",
    );
  }, [draftKey]); // state is local to each conversation
  const dictation = useDictation({
    textarea,
    value: controller.textInput.value,
    setValue: (value, final) => {
      controller.textInput.setInput(value);
      // Live updates come several times a second: keep the draft once final.
      if (final) localStorage.setItem(draftKey, value);
    },
    onError,
  });
  // Another conversation's box: whatever was being dictated is discarded.
  useEffect(() => dictation.cancel, [draftKey]);
  // Mounted in the old one's place, just after a send from it.
  useEffect(() => {
    // Only focus nobody else has taken since.
    const lost = !document.activeElement || document.activeElement === document.body;
    if (Date.now() < refocusUntil && lost) textarea.current?.focus();
  }, []);
  // A conversation just opened, from the sidebar or elsewhere: ready to type.
  // Not on a phone, where the keyboard would cover what was opened.
  useEffect(() => {
    if (focusRequest <= focusAnswered) return;
    focusAnswered = focusRequest;
    if (window.matchMedia?.("(pointer: fine)").matches) textarea.current?.focus();
  }, [focusRequest]);
  useEffect(() => {
    if (suggestion.sequence) {
      controller.textInput.setInput(suggestion.text);
      textarea.current?.focus();
    }
  }, [suggestion]);
  // Something to add to the turn, typed, attached, recorded or being dictated.
  const drafted = !!(
    controller.textInput.value.trim() ||
    controller.attachments.files.length ||
    steps ||
    dictation.state !== null
  );
  // Just after a send the box is empty again (and the turn it started may now
  // be running): a second tap on the same spot must not land on Stop. Each
  // send restarts the wait.
  const [sent, setSent] = useState(0);
  const [justSent, setJustSent] = useState(false);
  useEffect(() => {
    if (!sent) return;
    setJustSent(true);
    const timer = setTimeout(() => setJustSent(false), SENT_GRACE_MS);
    return () => clearTimeout(timer);
  }, [sent]);
  const stopping = busy && !drafted && !uploading && !justSent;
  const submit = async (message: PromptInputMessage) => {
    // Send while dictating does what Enter does: stop, and send the final
    // text once it is in. Rejected, so the box keeps what it holds now.
    if (dictation.state !== null) {
      dictation.stopAndSend();
      throw new Error("Dictating");
    }
    if (
      submitting.current ||
      uploading ||
      loading ||
      !connected ||
      !ready ||
      (!message.text.trim() && !message.files.length && !steps)
    )
      throw new Error("Not ready to send");
    submitting.current = true;
    const focused = document.activeElement === textarea.current;
    if (focused) refocusUntil = Date.now() + REFOCUS_MS;
    setUploading(true);
    try {
      await onSend(message);
      setSent((n) => n + 1);
      localStorage.removeItem(draftKey);
    } catch (error) {
      onError(String(error instanceof Error ? error.message : error));
      throw error;
    } finally {
      submitting.current = false;
      setUploading(false);
      if (focused) {
        refocusUntil = Date.now() + REFOCUS_MS;
        textarea.current?.focus();
      }
    }
  };
  return (
    <div className="composer-shell">
      {browser && steps > 0 && (
        <div className="browser-steps-chip" role="status">
          <Globe size={14} aria-hidden="true" />
          <span>
            <strong>Browser activity</strong> · {steps.toLocaleString()} step
            {steps === 1 ? "" : "s"} will be sent with your message
          </span>
          {browser.human && (
            <button
              type="button"
              className="text-button"
              onClick={browser.onRelease}
              title="Hand the browser back so the agent can use it"
            >
              Return browser
            </button>
          )}
          <button
            type="button"
            className="icon-button"
            onClick={browser.onDiscard}
            aria-label="Discard recorded browser steps"
            title="Discard recorded browser steps"
          >
            <X size={14} />
          </button>
        </div>
      )}
      <PromptInput
        onSubmit={submit}
        multiple
        globalDrop
        maxFiles={10}
        maxFileSize={maxFileSize}
        onError={(e) => onError(e.message)}
        className="composer"
        aria-busy={uploading || loading}
      >
        <AttachmentDrafts disabled={uploading} />
        <PromptInputBody>
          <PromptInputTextarea
            ref={textarea}
            aria-label={agent ? `Message ${agent}` : "Message bruh"}
            placeholder={
              loading
                ? "Loading messages…"
                : !connected
                  ? "Reconnect to continue…"
                  : busy
                    ? "Add to the running turn…"
                    : agent
                      ? `Message ${agent}…`
                      : "Ask anything, or drop a file…"
            }
            // Read-only, not disabled: a disabled box drops the focus.
            // Dictated text owns the box until it is in.
            readOnly={uploading || dictation.state !== null}
            aria-busy={uploading}
            onKeyDown={(e) => {
              dictation.onKeyDown(e);
              // With something drafted the button is Send; Escape still stops
              // (while dictating, the first Escape ends the dictation), but
              // not one that only closes an input method's candidates.
              const composingText = e.nativeEvent.isComposing || e.nativeEvent.keyCode === 229;
              if (!e.defaultPrevented && !composingText && e.key === "Escape" && busy && connected) {
                e.preventDefault();
                onStop();
              }
            }}
            onFocus={() => {
              if (!connected || !ready) onInteract?.();
            }}
            onChange={(e) => {
              localStorage.setItem(draftKey, e.target.value);
              if (!connected || !ready) onInteract?.();
            }}
            className="composer-textarea"
          />
        </PromptInputBody>
        <PromptInputFooter className="composer-footer">
          <PromptInputTools className="composer-settings">
            {/* AI Elements' ModelSelector trigger, as in its prompt-input
                examples: the vendor's logo and the model, then the effort. */}
            <button
              type="button"
              ref={settingsRef}
              className="effort-button"
              onClick={onSettings}
              disabled={!ready}
              aria-haspopup="dialog"
              aria-label={`Model settings: ${[status?.model || "default model", effort && `${effort} reasoning`].filter(Boolean).join(", ")}`}
              title="Model and reasoning settings"
            >
              {status?.provider && <ModelSelectorLogo provider={providerLogo(status.provider.type)} />}
              <ModelSelectorName className="effort-model">{status?.model || "Model"}</ModelSelectorName>
              {effort && <span className="effort-value">{effort}</span>}
              {!!status?.pendingActions && (
                <em className="model-pending" title="Applies when the current turn ends">
                  pending
                </em>
              )}
            </button>
            <ContextMeter status={status} />
          </PromptInputTools>
          <div className="composer-actions">
            {uploading && (
              <span className="upload-label">Uploading files…</span>
            )}
            <AttachButton disabled={uploading} maxFileSize={maxFileSize} textarea={textarea} />
            <MicButton
              state={dictation.state}
              holding={dictation.holding}
              onPointerDown={dictation.pointerDown}
              onPointerUp={dictation.pointerUp}
              onPointerCancel={dictation.pointerCancel}
              disabled={!connected || uploading}
              onClick={dictation.toggle}
            />
            {/* One button: while a turn runs, Stop until something is typed,
                then Send, which adds it to the running turn. */}
            <PromptInputSubmit
              className={stopping ? "send-button is-stop" : "send-button"}
              status={stopping ? "streaming" : "ready"}
              onStop={onStop}
              disabled={
                stopping
                  ? !connected
                  : uploading || loading || !connected || !ready || !drafted
              }
              aria-label={
                stopping
                  ? "Stop response"
                  : !ready
                    ? "Loading conversation"
                    : busy
                      ? "Add to the running turn"
                      : "Send message"
              }
              title={
                stopping
                  ? "Stop this turn"
                  : busy
                    ? "Add to the running turn · Enter"
                    : "Send · Enter, or Shift+Enter for a new line"
              }
            >
              {stopping ? (
                <Square className="size-4" fill="currentColor" />
              ) : uploading || loading || (!ready && connected) ? (
                <LoaderCircle className="size-5 animate-spin" />
              ) : (
                <ArrowUp className="size-5" />
              )}
            </PromptInputSubmit>
          </div>
        </PromptInputFooter>
      </PromptInput>
    </div>
  );
}
/** "starting" until the first audio reaches the server, then "listening". */
/**
 * "starting" until the first audio reaches the server, then "listening";
 * "stalled" when the browser will only start audio for another tap.
 */
type DictationState = "starting" | "stalled" | "listening" | "finishing" | null;

/**
 * Dictation into the box (docs/specs/speech.md). The dictated text replaces
 * itself at the caret as it settles; Enter stops and sends once the final text
 * is in, Escape stops, Ctrl-Space starts and stops.
 */
function useDictation({
  textarea,
  value,
  setValue,
  onError,
}: {
  textarea: React.RefObject<HTMLTextAreaElement | null>;
  value: string;
  setValue: (value: string, final: boolean) => void;
  onError: (message: string) => void;
}) {
  const [state, setState] = useState<DictationState>(null);
  const [sendWhen, setSendWhen] = useState<string | null>(null);
  const current = useRef<{
    session: Dictation;
    before: string;
    after: string;
    separator: string;
    send: boolean;
  } | null>(null);
  const valueRef = useRef(value);
  valueRef.current = value;
  const show = (text: string, final = false) => {
    const d = current.current;
    if (!d) return "";
    const next = d.before + (text ? d.separator + text : "") + d.after;
    setValue(next, final);
    return next;
  };
  const start = () => {
    const reason = dictationUnavailable();
    if (reason) {
      onError(reason);
      return;
    }
    const box = textarea.current;
    const text = valueRef.current;
    const from = box?.selectionStart ?? text.length;
    const to = box?.selectionEnd ?? from;
    const before = text.slice(0, from);
    const separator = before && !/\s$/.test(before) ? " " : "";
    const session = new Dictation({
      onAudio: () => setState((s) => (s === "starting" || s === "stalled" ? "listening" : s)),
      onStalled: () => setState((s) => (s === "starting" ? "stalled" : s)),
      onText: (committed, tentative) =>
        show([committed, tentative].filter(Boolean).join(" ")),
      onDone: (final) => {
        const d = current.current;
        const next = show(final, true);
        current.current = null;
        setState(null);
        if (d) {
          const caret = (d.before + (final ? d.separator + final : "")).length;
          requestAnimationFrame(() => textarea.current?.setSelectionRange(caret, caret));
          if (d.send) setSendWhen(next);
        }
      },
      onError: (message) => {
        current.current = null;
        setState(null);
        onError(`Dictation: ${message}`);
      },
    });
    current.current = { session, before, after: text.slice(to), separator, send: false };
    setState("starting");
    // Synchronously, still inside the tap: see Dictation.start.
    void session.start();
    // Keys (Enter, Escape) need the box focused; on a phone that would open
    // the keyboard over what is being dictated.
    if (window.matchMedia?.("(pointer: fine)").matches) textarea.current?.focus();
  };
  const stop = (send = false) => {
    const d = current.current;
    if (!d) return;
    d.send ||= send;
    d.session.stop();
    setState("finishing");
  };
  const cancel = () => {
    current.current?.session.cancel();
    current.current = null;
    setState(null);
  };
  // Sent once the box holds the final text, through the form like Enter.
  useEffect(() => {
    if (sendWhen !== null && value === sendWhen) {
      setSendWhen(null);
      textarea.current?.form?.requestSubmit();
    }
  }, [sendWhen, value]);
  useEffect(() => () => current.current?.session.cancel(), []);
  const onKeyDown = (e: React.KeyboardEvent<HTMLTextAreaElement>) => {
    if (e.key === " " && e.ctrlKey) {
      e.preventDefault();
      if (!current.current) start();
      else if (state === "stalled") resume();
      else if (state !== "finishing") stop();
      return;
    }
    if (!current.current) return;
    if (e.key === "Enter" && !e.shiftKey) {
      e.preventDefault();
      stop(true);
    } else if (e.key === "Escape") {
      e.preventDefault();
      e.stopPropagation();
      stop();
    }
  };
  // The tap a stalled browser waits for: audio starts inside it.
  const resume = () => {
    current.current?.session.resumeAudio();
    setState("starting");
  };
  const toggle = () => {
    if (!current.current) start();
    else if (state === "stalled") resume();
    else if (state !== "finishing") stop();
  };
  // The button by pointer: a short tap toggles, as `toggle`; holding it past
  // HOLD_MS is push-to-talk, and releasing it stops and sends.
  const press = useRef<{ at: number; starts: boolean; timer: number } | null>(null);
  const [holding, setHolding] = useState(false);
  const pointerDown = (e: React.PointerEvent<HTMLButtonElement>) => {
    if (e.button > 0) return;
    const starts = !current.current;
    if (!starts && state === "stalled") {
      resume();
      return;
    }
    if (!starts && state === "finishing") return;
    e.currentTarget.setPointerCapture?.(e.pointerId);
    if (starts) start();
    const timer = window.setTimeout(() => {
      if (press.current?.starts && current.current) setHolding(true);
    }, HOLD_MS);
    press.current = { at: Date.now(), starts, timer };
  };
  const pointerUp = (cancelled: boolean) => {
    const p = press.current;
    press.current = null;
    setHolding(false);
    if (!p) return;
    window.clearTimeout(p.timer);
    const held = Date.now() - p.at >= HOLD_MS;
    if (!p.starts) {
      // A tap on a running toggle dictation ends it.
      if (!cancelled) stop();
    } else if (held) {
      // Push-to-talk: release sends; a cancelled press (the page scrolled,
      // the system took the touch) keeps the text without sending.
      stop(!cancelled);
    } else {
      // A short tap leaves it listening. The release is a gesture that lets
      // a phone start audio, which the press may not have been.
      current.current?.session.nudge();
    }
  };
  return {
    state,
    holding,
    onKeyDown,
    toggle,
    cancel,
    stopAndSend: () => stop(true),
    pointerDown,
    pointerUp: () => pointerUp(false),
    pointerCancel: () => pointerUp(true),
  };
}

/** Held this long, the microphone button is push-to-talk instead of a toggle. */
const HOLD_MS = 350;

function MicButton({
  state,
  holding,
  disabled,
  onClick,
  onPointerDown,
  onPointerUp,
  onPointerCancel,
}: {
  state: DictationState;
  holding: boolean;
  disabled: boolean;
  /** Keyboard activation; pointers go through the press handlers. */
  onClick: () => void;
  onPointerDown: (e: React.PointerEvent<HTMLButtonElement>) => void;
  onPointerUp: () => void;
  onPointerCancel: () => void;
}) {
  const unavailable = dictationUnavailable();
  const label =
    state === "listening"
      ? "Stop dictating"
      : state === "starting"
        ? "Starting the microphone… · tap to cancel"
      : state === "stalled"
        ? "Tap to start the microphone"
      : state === "finishing"
        ? "Transcribing…"
        : unavailable ?? "Dictate · tap to toggle, hold to talk and release to send · Ctrl-Space";
  return (
    <button
      type="button"
      className={`mic-button${state ? ` ${state}` : ""}`}
      // A pointer's click is handled by press and release; only the keyboard's
      // (Enter, Space on the focused button: detail 0) toggles here.
      onClick={(e) => {
        if (e.detail === 0) onClick();
      }}
      onPointerDown={(e) => {
        // Keep the focus where it is: a tap that blurs the box closes the
        // phone's keyboard, the composer jumps, and the click lands elsewhere.
        e.preventDefault();
        if (!disabled) onPointerDown(e);
      }}
      onPointerUp={onPointerUp}
      onPointerCancel={onPointerCancel}
      // A long press must not open the context menu or select text.
      onContextMenu={(e) => e.preventDefault()}
      // Unavailable is not disabled: a phone shows no tooltip, so a tap
      // says why (start reports the reason).
      disabled={disabled || state === "finishing"}
      data-unavailable={!state && unavailable !== null ? "" : undefined}
      aria-label={
        state === "stalled"
          ? "Tap to start the microphone"
          : state === "listening" || state === "starting"
            ? "Stop dictating"
            : "Dictate"
      }
      aria-pressed={state === "listening" || state === "starting" || state === "stalled"}
      title={label}
    >
      {state === "finishing" ? (
        <LoaderCircle className="size-[18px] animate-spin" />
      ) : (
        <Mic size={18} />
      )}
      {state === "stalled" && <span className="mic-hint">Tap to start</span>}
      {holding && state !== "stalled" && <span className="mic-hint">Release to send</span>}
    </button>
  );
}
export const formatBytes = (bytes: number) =>
  bytes >= 1024 * 1024
    ? `${Math.round(bytes / 1024 / 1024)} MB`
    : `${Math.max(1, Math.round(bytes / 1024))} KB`;
function AttachButton({
  disabled,
  maxFileSize,
  textarea,
}: {
  disabled: boolean;
  maxFileSize: number;
  /** The box to type in: focused again once the file picker closes. */
  textarea: React.RefObject<HTMLTextAreaElement | null>;
}) {
  const files = usePromptInputAttachments();
  const open = () => {
    const input = files.fileInputRef.current;
    // Picked or cancelled, the next thing is to type: back to the box. Not on
    // a phone, where focusing it would open the keyboard over the drafts.
    if (input && window.matchMedia?.("(pointer: fine)").matches) {
      const back = () => {
        input.removeEventListener("change", back);
        input.removeEventListener("cancel", back);
        setTimeout(() => textarea.current?.focus());
      };
      input.addEventListener("change", back);
      input.addEventListener("cancel", back);
    }
    files.openFileDialog();
  };
  return (
    <button
      className="composer-attach"
      type="button"
      onClick={open}
      aria-label="Attach images or files"
      title={`Attach images or files · up to ${formatBytes(maxFileSize)} each`}
      disabled={disabled}
    >
      <Paperclip size={18} aria-hidden="true" />
    </button>
  );
}
function AttachmentDrafts({ disabled }: { disabled: boolean }) {
  const files = usePromptInputAttachments();
  if (!files.files.length) return null;
  return (
    <div className="attachment-drafts">
      {files.files.map((f) => (
        <div className="draft-file" key={f.id}>
          {/^image\/(png|jpeg|webp|gif)$/.test(f.mediaType) ? (
            <img src={f.url} alt={f.filename ?? "Image attachment"} />
          ) : (
            <span className="draft-file-icon">
              <FileText size={20} aria-hidden="true" />
            </span>
          )}
          <span className="draft-file-name">
            {f.filename || "Attachment"}
            <small>
              {f.mediaType.startsWith("image/") ? "Image" : "Document"}
            </small>
          </span>
          <button
            type="button"
            onClick={() => files.remove(f.id)}
            disabled={disabled}
            aria-label={`Remove ${f.filename || "attachment"}`}
            className="icon-button"
          >
            <X size={14} />
          </button>
        </div>
      ))}
    </div>
  );
}/** How long the button stays Send after a send, before Stop can return. */
export const SENT_GRACE_MS = 1500;

