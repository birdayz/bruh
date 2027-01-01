import {
  Component,
  lazy,
  memo,
  type RefObject,
  Suspense,
  useCallback,
  useEffect,
  useLayoutEffect,
  useMemo,
  useReducer,
  useRef,
  useState,
} from "react";
import { flushSync } from "react-dom";
import {
  Check,
  Download,
  Ellipsis,
  GitFork,
  Globe,
  LoaderCircle,
  LogOut,
  Moon,
  PanelLeft,
  PanelRight,
  Plus,
  RefreshCw,
  Search,
  Settings2,
  SquareTerminal,
  Smartphone,
  Sun,
  X,
} from "lucide-react";
import { useStickToBottomContext } from "use-stick-to-bottom";
import { ConnectError, type CallOptions } from "@connectrpc/connect";
import {
  Conversation,
  ConversationContent,
  ConversationScrollButton,
} from "./components/ai-elements/conversation";
import { api } from "./lib/api";
import { authenticationExpired } from "./lib/auth";
import { decodeTranscriptCache, TranscriptLog } from "./lib/transcript-cache";
import { transcriptStorage } from "./lib/transcript-storage";
import { forkKey } from "./lib/fork";
import { HomePage, ProjectHero } from "./components/home-page";
import { ProviderSetup, type SetupNotice } from "./components/provider-setup";
import { conversationPath, createdInThisTab, linkedConversation, rememberCreated } from "./lib/route";
import { mergeTitles, observeTitle, reuseChats, type TitleObservation } from "./lib/titles";
import { applyListChange, toChat } from "./lib/conversation-list";
import { client, Code, errorMessage, isCode, withProgress } from "./lib/rpc";
import { agentColor, waitingNotice } from "./lib/agents";
import { ExecutionScopeContext } from "./lib/execution-calls";
import { BrowserControl, BrowserControlAction, SessionSwitchState, type McpServer, type McpSettings, type SessionSwitch } from "./gen/bruh/web/v1/web_pb";
import { paneWidth } from "./lib/browser";
import { providerNotReady, sameProvider, type ProviderId } from "./lib/provider";
import { blurOutside, isMobileLayout, SIDEBAR_WIDTH } from "./lib/layout";
import { applyTheme, initialTheme, saveTheme, type Theme } from "./lib/theme";
import { useSidebarSwipe } from "./lib/sidebar-swipe";
import { ChunkBoundary, useReloadableLazy } from "./components/chunk-boundary";
import { PaneShell } from "./components/browser-shell";
import type { Handback } from "./components/browser-pane";
import { SIDE_PANEL_BESIDE_PANE, SIDE_PANEL_DEFAULT, SIDE_PANEL_MAX, SIDE_PANEL_MIN, SidePanel } from "./components/side-panel";
import { AgentState } from "./gen/bruh/web/v1/web_pb";
import { ModelSelector } from "./components/model-selector";
import { SecretPrompts, SecretsDialog, SecretsPill } from "./components/secrets";
import { ComputerPill } from "./components/computer-pill";
import { Composer, formatBytes, nextFocusRequest } from "./components/composer";
import { Wordmark } from "./components/brand";
import { inBar } from "./lib/in-bar";
import { Login } from "./components/login";
import { DiagnosticMessage } from "./components/diagnostic-message";
import {
  ChatList,
  ProjectBadge,
  ProjectChats,
  ProjectTiles,
} from "./components/projects";
import { ProjectSchedules } from "./components/project-schedules";
import { describe, colorStyle, toProjects, usePinnedChats, useStarredProjects, type Project } from "./lib/projects";
const TranscriptBlock = lazy(() =>
  import("./components/transcript").then((m) => ({
    default: m.TranscriptBlock,
  })),
);
const loadBrowserPane = () => import("./components/browser-pane");
const PhonePane = lazy(() => import("./components/phone-pane"));

import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogHeader,
  DialogTitle,
} from "./components/ui/dialog";
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuTrigger,
} from "./components/ui/dropdown-menu";
import { TooltipProvider } from "./components/ui/tooltip";
import {
  appendUserGeoloc,
  formatUserGeoloc,
  initialState,
  isBusy,
  lastGeolocOf,
  lastPromptOf,
  pushedCommits,
  pushedLines,
  requestTargets,
  reduceBatch,
  viewedAgent,
  type AgentView,
  type Attachment,
  type Chat,
  type Event,
} from "./lib/chat";
import type { PromptInputMessage } from "./components/ai-elements/prompt-input";

function toAccount(data: { cwd: string; maxUploadBytes: bigint }) {
  return {
    cwd: data.cwd,
    maxUpload: Number(data.maxUploadBytes) || 20 * 1024 * 1024,
  };
}

/** How often a conversation another bruh session is writing is tried again. */
const IN_USE_RETRY = 5000;
/** Backoff when offline: short while visible so a restored connection is noticed right away. */
const RETRY_BASE_MS = 200;
const RETRY_MAX_VISIBLE_MS = 2000;
const RETRY_MAX_HIDDEN_MS = 5000;
/** How long a connect attempt waits for its initial response before trying a fresh socket. */
const CONNECT_TIMEOUT_MS = 5000;
/**
 * Server sends a heartbeat every 20s; a stream silent this long has been lost.
 * Silent means no bytes at all: a large snapshot still arriving is not silence.
 */
const STREAM_STALL_MS = 30000;
/** Returning to a tab whose stream has been silent this long reopens it immediately. */
const RESUME_PROBE_MS = 15000;
/** The shortest interval between two renders of streamed text alone. */
const TEXT_FRAME_MS = 32;
const isTextDelta = (event: Event) =>
  event.type === "update" && event.update.change.case === "delta";

let dateFormat: Intl.DateTimeFormat | undefined;
/** The transcript's date heading; built once, not on every streamed frame. */
function conversationDate(ms: number): string {
  dateFormat ??= new Intl.DateTimeFormat(undefined, { month: "long", day: "numeric" });
  return dateFormat.format(new Date(ms));
}

function retryDelay(attempt: number): number {
  const max =
    typeof document !== "undefined" && document.visibilityState === "hidden"
      ? RETRY_MAX_HIDDEN_MS
      : RETRY_MAX_VISIBLE_MS;
  const base = Math.min(max, RETRY_BASE_MS * 1.6 ** attempt);
  return base * (0.8 + Math.random() * 0.4);
}

/**
 * Wait `ms` before the next attempt, or wake immediately when the browser
 * reports connectivity, the tab becomes active, or `wakeRef` is called.
 * Returns `true` when woken early.
 */
function waitRetry(
  ms: number,
  signal: AbortSignal,
  wakeRef?: { current: (() => void) | null },
): Promise<boolean> {
  return new Promise<boolean>((resolve) => {
    let settled = false;
    const finish = (woken: boolean) => {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      if (wakeRef && wakeRef.current === wake) wakeRef.current = null;
      signal.removeEventListener("abort", onAbort);
      window.removeEventListener("online", wake);
      window.removeEventListener("focus", wake);
      window.removeEventListener("pageshow", wake);
      document.removeEventListener("visibilitychange", onVisible);
      resolve(woken);
    };
    const onAbort = () => finish(false);
    const wake = () => finish(true);
    const onVisible = () => {
      if (document.visibilityState === "visible") finish(true);
    };
    const timer = setTimeout(() => finish(false), ms);
    if (wakeRef) wakeRef.current = wake;
    signal.addEventListener("abort", onAbort);
    window.addEventListener("online", wake);
    window.addEventListener("focus", wake);
    window.addEventListener("pageshow", wake);
    document.addEventListener("visibilitychange", onVisible);
  });
}

/**
 * Follow one of the host's streams that has no conversation (the list, the
 * home page's) until `signal` aborts: reopen it with backoff when it fails or
 * ends, give one up that has been silent past its heartbeats, and reopen at
 * once when a tab comes back to one that went quiet in the background. A
 * message for which `receive` returns true restarts the backoff. Stops,
 * calling `signedOut`, when the sign-in has expired.
 */
async function follow<T>(
  open: (options: CallOptions) => AsyncIterable<T>,
  receive: (message: T) => boolean,
  signal: AbortSignal,
  signedOut: () => void,
) {
  for (let attempt = 0; !signal.aborted; attempt++) {
    const attemptAbort = new AbortController();
    const onAbort = () => attemptAbort.abort();
    signal.addEventListener("abort", onAbort);
    let heard = false;
    let lastReceived = Date.now();
    const quietLimit = () => (heard ? STREAM_STALL_MS : CONNECT_TIMEOUT_MS);
    const check = () => {
      const quiet = Date.now() - lastReceived;
      if (quiet < quietLimit()) {
        watchdog = setTimeout(check, quietLimit() - quiet);
        return;
      }
      attemptAbort.abort();
    };
    let watchdog = setTimeout(check, CONNECT_TIMEOUT_MS);
    const received = () => {
      heard = true;
      lastReceived = Date.now();
    };
    let retryNow = false;
    // A tab back from the background may hold a stream that died there.
    const onResume = () => {
      if (document.visibilityState === "hidden") return;
      if (Date.now() - lastReceived >= (heard ? RESUME_PROBE_MS : 1000)) {
        retryNow = true;
        attemptAbort.abort();
      }
    };
    window.addEventListener("online", onResume);
    window.addEventListener("focus", onResume);
    window.addEventListener("pageshow", onResume);
    document.addEventListener("visibilitychange", onResume);
    try {
      for await (const message of open({ signal: attemptAbort.signal, ...withProgress(received) })) {
        received();
        if (receive(message)) attempt = 0;
      }
    } catch (e) {
      if (signal.aborted) return;
      if (isCode(e, Code.Unauthenticated)) return signedOut();
    } finally {
      clearTimeout(watchdog);
      signal.removeEventListener("abort", onAbort);
      window.removeEventListener("online", onResume);
      window.removeEventListener("focus", onResume);
      window.removeEventListener("pageshow", onResume);
      document.removeEventListener("visibilitychange", onResume);
    }
    if (signal.aborted) return;
    if (retryNow) {
      attempt = -1;
      continue;
    }
    if (await waitRetry(retryDelay(attempt), signal)) attempt = -1;
  }
}

/** A dialog, popover or menu is open: keys belong to it, not to the page behind it. */
const overlayOpen = () =>
  document.querySelector('[role="dialog"], [role="alertdialog"], [role="menu"]') !== null;
/** An input method is composing text; its keys are its own. */
const composing = (e: KeyboardEvent) => e.isComposing || e.keyCode === 229;

/** Only a fresh host can turn an unchosen refusal into setup (no error to show). */
async function creationError(error: unknown, allowAutomatic: boolean, signal?: AbortSignal): Promise<string | undefined> {
  const detail = providerNotReady(error);
  if (!detail) return errorMessage(error);
  if (allowAutomatic && !detail.chosen) {
    try {
      if ((await client.listProviders({}, { signal })).firstRun === true) return undefined;
    } catch { /* Keep the original refusal when the host cannot confirm first run. */ }
  }
  return `${errorMessage(error)} Open Home → Providers → Set up to choose a provider.`;
}

export default function App() {
  const [auth, setAuth] = useState<"loading" | "in" | "out">("loading");
  const signedOut = auth === "out";
  const authRef = useRef(auth);
  authRef.current = auth;
  const transcriptLog = useRef<{ log: TranscriptLog; save: () => void } | null>(null);
  const [account, setAccount] = useState(() => ({
    cwd: localStorage.getItem("bruh-cwd") ?? "",
    maxUpload: 20 * 1024 * 1024,
  }));
  const [state, dispatch] = useReducer(reduceBatch, initialState);
  const [connection, setConnection] = useState<
    "connecting" | "online" | "offline" | "in-use" | "failed"
  >("connecting");
  const [connectionError, setConnectionError] = useState("");
  const [epoch, setEpoch] = useState(0);
  /** Ends the wait before looking again at a conversation in use elsewhere. */
  const checkNow = useRef<(() => void) | null>(null);
  // A link names its conversation; null, at a bare `/`, is the home page.
  const [conversation, setConversation] = useState<string | null>(() =>
    linkedConversation(window.location.pathname),
  );
  const [viewing, setViewing] = useState<string | null>(null);
  const [chats, setChats] = useState<Chat[]>([]);
  /** The first list has arrived; until then an empty one is not known to be empty. */
  const [hasList, setHasList] = useState(false);
  const titles = useRef(new Map<string, TitleObservation>());
  const rememberTitle = useCallback((id: string, title: string, revision: bigint) => {
    if (observeTitle(titles.current, id, title, revision))
      setChats((chats) => mergeTitles(chats, titles.current));
  }, []);
  /** The project picked in the sidebar, by directory; null for all of them. */
  const [project, setProject] = useState<string | null>(() =>
    localStorage.getItem("bruh-project"),
  );
  const picked = useRef(project);
  picked.current = project;
  /** Projects listed first, by directory. */
  const [starred, toggleStar] = useStarredProjects();
  /** Conversations listed first, by ID. */
  const [pinned, togglePin] = usePinnedChats();
  const [query, setQuery] = useState("");
  /** The sidebar lists only the open conversation's project's conversations. */
  const [onlyHere, setOnlyHere] = useState(
    () => localStorage.getItem("bruh-only-project") === "1",
  );
  const [sidebar, setSidebar] = useState(() => !isMobileLayout());
  /** PROTOTYPE: the right-hand panel, open or not, and its width. */
  const [sidePanel, setSidePanelState] = useState(
    () => !isMobileLayout() && localStorage.getItem("bruh-side-panel") !== "0",
  );
  const setSidePanel = useCallback((open: boolean) => {
    setSidePanelState(open);
    if (!isMobileLayout()) localStorage.setItem("bruh-side-panel", open ? "1" : "0");
  }, []);
  const [sidePanelWidth, setSidePanelWidthState] = useState(() => {
    const saved = Number(localStorage.getItem("bruh-side-panel-width"));
    return saved >= SIDE_PANEL_MIN && saved <= SIDE_PANEL_MAX ? saved : SIDE_PANEL_DEFAULT;
  });
  const setSidePanelWidth = useCallback((w: number) => {
    setSidePanelWidthState(w);
    localStorage.setItem("bruh-side-panel-width", String(w));
  }, []);
  /** The layout's frame, which a phone's sideways swipe opens the sidebar on. */
  const [layout, setLayout] = useState<HTMLDivElement | null>(null);
  const [windowWidth, setWindowWidth] = useState(() => window.innerWidth);
  const [mobile, setMobile] = useState(isMobileLayout);
  const [browserOpen, setBrowserOpen] = useState(
    () => sessionStorage.getItem("bruh-browser-open") === "1" && !isMobileLayout(),
  );
  const [phoneOpen, setPhoneOpen] = useState(() => sessionStorage.getItem("bruh-phone-open") === "1");
  /** How many phones this machine has connected; the toggle shows while any is. */
  const [phones, setPhones] = useState(0);
  useEffect(() => {
    if (auth !== "in") return;
    let timer: ReturnType<typeof setTimeout>;
    let stopped = false;
    const poll = async () => {
      try {
        const res = await fetch("/api/phone/devices", { credentials: "same-origin" });
        if (res.ok) {
          const body = await res.json();
          if (!stopped) setPhones(Array.isArray(body.devices) ? body.devices.length : 0);
        }
      } catch {
        // Offline or signed out: keep the last answer.
      }
      if (!stopped) timer = setTimeout(poll, 15000);
    };
    void poll();
    return () => {
      stopped = true;
      clearTimeout(timer);
    };
  }, [auth]);
  useEffect(() => {
    if (phoneOpen) sessionStorage.setItem("bruh-phone-open", "1");
    else sessionStorage.removeItem("bruh-phone-open");
  }, [phoneOpen]);
  const [browserWidth, setBrowserWidth] = useState(() =>
    Number(localStorage.getItem("bruh-browser-width")),
  );
  const [theme, setTheme] = useState<Theme>(initialTheme);
  const [suggestion, setSuggestion] = useState({ text: "", sequence: 0 });
  /** Raised when a conversation is opened, for its composer to take the focus. */
  const [composerFocus, setComposerFocus] = useState(0);
  const [settings, setSettings] = useState(false);
  const [secretsOpen, setSecretsOpen] = useState(false);
  const [rename, setRename] = useState<Chat | null>(null);
  const [name, setName] = useState("");
  const [renaming, setRenaming] = useState(false);
  const [preview, setPreview] = useState<Attachment | null>(null);
  const [retry, setRetry] = useState(false);
  const [dragging, setDragging] = useState(false);
  const [uploading, setUploading] = useState(false);
  const [creating, setCreating] = useState(false);
  // When cwd is present, retry creation in that same directory after setup.
  const [setup, setSetup] = useState<{ cwd?: string } | null>(null);
  const [setupRevision, setSetupRevision] = useState(0);
  // After a creation attempt, its own check supersedes Home’s first-run snapshot.
  const [offerInlineSetup, setOfferInlineSetup] = useState(true);
  const [setupNotice, setSetupNotice] = useState<SetupNotice & { id: string }>();
  const openSetup = useCallback(() => setSetup({}), []);
  useEffect(() => { if (auth !== "in") setSetup(null); }, [auth]);
  const [forkSource, setForkSource] = useState<string | null>(null);
  const [forking, setForking] = useState(false);
  const [forkError, setForkError] = useState<string | null>(null);
  const [forkNotice, setForkNotice] = useState<{ id: string; publication: bigint; records: bigint } | null>(null);
  const uploadBusy = useRef(false);
  const blocked = uploading || creating;
  /** What the page-wide keys must know, as of the latest render. */
  const keyState = useRef({ blocked: false, sheetOpen: false });
  const selected = useRef<string | null>(conversation);
  selected.current = conversation;
  const search = useRef<HTMLInputElement>(null);
  const root = state.agents[0];
  const agent = viewedAgent(state, viewing);
  const atRoot = !agent || agent === root;
  const busy = isBusy(agent);
  const colorOf = useCallback(
    (name: string) => agentColor(name, name === root?.name),
    [root?.name],
  );
  const notify = useCallback(
    (message: string) => dispatch([{ type: "error", message }]),
    [],
  );
  // Every conversation, live, for as long as this browser is signed in: the
  // whole list, then each change any process makes to the session store.
  useEffect(() => {
    if (auth !== "in") return;
    setHasList(false);
    const abort = new AbortController();
    const { signal } = abort;
    const listed = (next: (previous: Chat[]) => Chat[]) =>
      setChats((previous) => reuseChats(previous, mergeTitles(next(previous), titles.current)));
    const observe = (chats: Chat[]) => {
      for (const chat of chats) observeTitle(titles.current, chat.id, chat.title, chat.revision);
      return chats;
    };
    void follow(
      (options) => client.watchConversations({}, options),
      (response) => {
        const update = response.update;
        if (update.case === "snapshot") {
          const chats = observe(update.value.conversations.map(toChat));
          listed(() => chats);
          setHasList(true);
          return true;
        }
        if (update.case === "changed") {
          const upserted = observe(update.value.upserted.map(toChat));
          const removed = update.value.removed;
          listed((previous) => applyListChange(previous, upserted, removed));
        }
        return false;
      },
      signal,
      () => setAuth("out"),
    );
    return () => abort.abort();
  }, [auth]);
  // The host's MCP servers, live while the home page shows. The last list
  // stays for the next time it does.
  const home = conversation === null;
  const [hostMcp, setHostMcp] = useState<McpServer[] | null>(null);
  const [hostMcpSettings, setHostMcpSettings] = useState<McpSettings | undefined>(undefined);
  useEffect(() => {
    if (auth !== "in" || !home) return;
    const abort = new AbortController();
    void follow(
      (options) => client.watchHost({}, options),
      (response) => {
        if (response.update.case !== "mcp") return false;
        setHostMcp(response.update.value.servers);
        setHostMcpSettings(response.update.value.settings);
        return true;
      },
      abort.signal,
      () => setAuth("out"),
    );
    return () => abort.abort();
  }, [auth, home]);
  useEffect(() => {
    const expired = () => {
      authRef.current = "out";
      setAuth("out");
    };
    authenticationExpired.addEventListener("expired", expired);
    return () => authenticationExpired.removeEventListener("expired", expired);
  }, []);
  useEffect(() => {
    void import("./components/transcript");
  }, []);
  useEffect(() => {
    applyTheme(theme);
    saveTheme(theme);
  }, [theme]);
  useEffect(() => {
    const abort = new AbortController();
    const { signal } = abort;
    const expired = () => abort.abort();
    authenticationExpired.addEventListener("expired", expired);
    void (async () => {
      for (let attempt = 0; !signal.aborted; attempt++) {
        const callAbort = new AbortController();
        const onAbort = () => callAbort.abort();
        signal.addEventListener("abort", onAbort);
        const timer = setTimeout(() => callAbort.abort(), CONNECT_TIMEOUT_MS);
        try {
          const data = await client.getAccount({}, { signal: callAbort.signal });
          if (signal.aborted) return;
          localStorage.setItem("bruh-cwd", data.cwd);
          setAccount(toAccount(data));
          setAuth("in");
          return;
        } catch (e) {
          if (signal.aborted) return;
          if (isCode(e, Code.Unauthenticated)) {
            setAuth("out");
            return;
          }
        } finally {
          clearTimeout(timer);
          signal.removeEventListener("abort", onAbort);
        }
        const woken = await waitRetry(retryDelay(attempt), signal, checkNow);
        if (woken) attempt = -1;
      }
    })();
    return () => {
      abort.abort();
      authenticationExpired.removeEventListener("expired", expired);
    };
  }, []);
  // The address names the open conversation, or `/` the home page. Going
  // to another adds a history entry, unless it takes the place of one that
  // is gone.
  const replaceAddress = useRef(true);
  useEffect(() => {
    const path = conversation ? conversationPath(conversation) : "/";
    const replace = replaceAddress.current;
    replaceAddress.current = false;
    if (window.location.pathname === path) return;
    if (replace) window.history.replaceState(null, "", path);
    else window.history.pushState(null, "", path);
  }, [conversation]);
  useEffect(() => {
    const resized = () => {
      setWindowWidth(window.innerWidth);
      setMobile(isMobileLayout());
    };
    window.addEventListener("resize", resized);
    return () => window.removeEventListener("resize", resized);
  }, []);
  // A phone opens the panel only when asked: it would cover the conversation.
  useEffect(() => {
    if (mobile) setSidePanelState(false);
  }, [mobile]);
  useEffect(() => {
    if (browserOpen) sessionStorage.setItem("bruh-browser-open", "1");
    else sessionStorage.removeItem("bruh-browser-open");
  }, [browserOpen]);
  useEffect(() => {
    if (project) localStorage.setItem("bruh-project", project);
    else localStorage.removeItem("bruh-project");
  }, [project]);
  useEffect(() => {
    if (onlyHere) localStorage.setItem("bruh-only-project", "1");
    else localStorage.removeItem("bruh-only-project");
  }, [onlyHere]);
  useEffect(() => {
    if (auth !== "out") return;
    transcriptLog.current = null;
    geoloc.current = null;
    sentGeoloc.current.clear();
    dispatch([{ type: "opening", id: null }]);
    void transcriptStorage.clear();
  }, [auth]);
  const geoloc = useRef<string | null>(null);
  const sentGeoloc = useRef(new Map<string, string>());
  useEffect(() => {
    if (auth !== "in" || typeof navigator === "undefined") return;
    const geo = navigator.geolocation;
    if (typeof geo?.watchPosition !== "function") return;
    const id = geo.watchPosition(
      (pos) => {
        const next = formatUserGeoloc(pos.coords);
        if (next) geoloc.current = next;
      },
      () => {},
      { enableHighAccuracy: false, maximumAge: 300_000, timeout: 10_000 },
    );
    return () => geo.clearWatch?.(id);
  }, [auth]);
  // Watch the selected conversation for as long as it is selected; closing
  // or switching aborts the stream and stops nothing on the server.
  useEffect(() => {
    // The home page watches none.
    if (auth !== "in" || !conversation) return;
    const abort = new AbortController();
    const { signal } = abort;
    setConnection("connecting");
    setConnectionError("");
    let frame = 0;
    let cacheTimer: ReturnType<typeof setTimeout> | undefined;
    let log = new TranscriptLog(conversation);
    const persist = () => {
      cacheTimer = undefined;
      if (authRef.current !== "in") return;
      const bytes = log.encode();
      if (bytes) void transcriptStorage.put(conversation, bytes);
    };
    const saveCache = () => {
      if (!cacheTimer) cacheTimer = setTimeout(persist, 500);
    };
    let queue: Event[] = [];
    let flushed = 0;
    let wait: ReturnType<typeof setTimeout> | undefined;
    const flush = () => {
      if (frame) {
        cancelAnimationFrame(frame);
        frame = 0;
      }
      clearTimeout(wait);
      wait = undefined;
      if (queue.length) {
        flushed = performance.now();
        dispatch(queue);
        queue = [];
      }
    };
    // Streamed text is shown at most every TEXT_FRAME_MS; anything else on
    // the next frame. Re-rendering Markdown at the display's full rate
    // doubles the CPU for a difference nobody can read.
    const push = (event: Event) => {
      queue.push(event);
      if (wait && !isTextDelta(event)) {
        clearTimeout(wait);
        wait = undefined;
      }
      if (frame || wait) return;
      const early = TEXT_FRAME_MS - (performance.now() - flushed);
      // A timer, not a frame, for text that came too soon: a frame requested
      // and not used still costs the page a rendering pass.
      if (early > 0 && queue.every(isTextDelta))
        wait = setTimeout(() => {
          wait = undefined;
          frame = requestAnimationFrame(flush);
        }, early);
      else frame = requestAnimationFrame(flush);
    };
    dispatch([{ type: "opening", id: conversation }]);
    void (async () => {
      const cached = decodeTranscriptCache(conversation, await transcriptStorage.get(conversation));
      if (signal.aborted) return;
      log = new TranscriptLog(conversation, cached);
      transcriptLog.current = { log, save: saveCache };
      if (cached) dispatch([{ type: "cached", snapshot: cached }]);
      for (let attempt = 0; !signal.aborted; attempt++) {
        const attemptAbort = new AbortController();
        const onAbort = () => attemptAbort.abort();
        signal.addEventListener("abort", onAbort);
        let connected = false;
        let retryImmediately = false;
        // Anything from the server yet: the response, a chunk of its body, a message.
        let heard = false;
        let lastReceived = Date.now();
        const quietLimit = () => (heard ? STREAM_STALL_MS : CONNECT_TIMEOUT_MS);
        // Gives up only once nothing has arrived for the limit; the snapshot
        // can take far longer than that to arrive over a slow link.
        const check = () => {
          const quiet = Date.now() - lastReceived;
          if (quiet < quietLimit()) {
            watchdog = setTimeout(check, quietLimit() - quiet);
            return;
          }
          retryImmediately = connected;
          attemptAbort.abort();
        };
        let watchdog = setTimeout(check, CONNECT_TIMEOUT_MS);
        const received = () => {
          heard = true;
          lastReceived = Date.now();
        };
        const onOnline = () => {
          retryImmediately = true;
          attemptAbort.abort();
        };
        const onResume = () => {
          if (document.visibilityState === "hidden") return;
          // Before anything arrives, a second is long enough to try afresh;
          // once bytes flow, a reconnect would throw away what came.
          if (Date.now() - lastReceived >= (heard ? RESUME_PROBE_MS : 1000)) {
            retryImmediately = true;
            attemptAbort.abort();
          }
        };
        checkNow.current = onResume;
        window.addEventListener("online", onOnline);
        window.addEventListener("focus", onResume);
        window.addEventListener("pageshow", onResume);
        document.addEventListener("visibilitychange", onResume);
        const offered = log.offer();
        let initialSnapshot = true;
        try {
          for await (const response of client.watch(
            { conversationId: conversation, transcriptCache: offered.transcriptCache },
            { signal: attemptAbort.signal, ...withProgress(received) },
          )) {
            received();
            const update = response.update;
            switch (update.case) {
              case "snapshot": {
                let snapshot;
                try {
                  snapshot = log.accept(update.value, initialSnapshot ? offered : undefined);
                } catch (error) {
                  // Never join a delta to a different prefix. Retry without a
                  // cursor instead of showing a partial or duplicated log.
                  log.reset();
                  retryImmediately = true;
                  attemptAbort.abort();
                  throw error;
                }
                if (
                  update.value.sessionSwitch?.state === SessionSwitchState.SWITCHED &&
                  update.value.sessionSwitch.targetConversationId
                ) {
                  const targetId = update.value.sessionSwitch.targetConversationId;
                  const oldDraft = localStorage.getItem(`bruh-draft-${conversation}`);
                  if (oldDraft && !localStorage.getItem(`bruh-draft-${targetId}`)) {
                    localStorage.setItem(`bruh-draft-${targetId}`, oldDraft);
                  }
                  replaceAddress.current = true;
                  setViewing(null);
                  setSuggestion({ text: "", sequence: 0 });
                  attemptAbort.abort();
                  dispatch([{ type: "opening", id: targetId }]);
                  setConversation(targetId);
                  return;
                }
                initialSnapshot = false;
                connected = true;
                attempt = 0;
                queue.push({ type: "snapshot", snapshot });
                queue.push({
                  type: "tasks",
                  conversationId: conversation,
                  tasks: { list: update.value.taskList?.tasks ?? [], omitted: update.value.taskList?.omitted ?? 0n, at: Date.now() },
                });
                queue.push({
                  type: "session_switch",
                  conversationId: conversation,
                  sessionSwitch: update.value.sessionSwitch ?? null,
                  now: performance.now(),
                });
                saveCache();
                flush();
                rememberTitle(update.value.conversationId, update.value.title, update.value.titleRevision ?? 0n);
                setConnection("online");
                void import("./components/transcript");
                break;
              }
              case "agent":
                log.update(update.value);
                if (update.value.change.case === "entry") saveCache();
                push({ type: "update", update: update.value });
                break;
              case "removed":
                log.removed(update.value.names);
                saveCache();
                push({ type: "removed", names: update.value.names });
                break;
              case "title":
                log.title(update.value.title, update.value.revision);
                saveCache();
                push({ type: "title", conversationId: conversation, title: update.value.title, revision: update.value.revision });
                rememberTitle(conversation, update.value.title, update.value.revision);
                break;
              // Live state: never part of the transcript cache.
              case "browsers":
                push({ type: "browsers", conversationId: conversation, browsers: update.value.browsers });
                break;
              case "secrets":
                push({ type: "secrets", conversationId: conversation, secrets: update.value });
                break;
              case "panel":
                push({ type: "panel", conversationId: conversation, panel: update.value });
                break;
              case "taskList":
                push({
                  type: "tasks",
                  conversationId: conversation,
                  tasks: { list: update.value.tasks, omitted: update.value.omitted, at: Date.now() },
                });
                break;
              case "sessionSwitch": {
                const sw: SessionSwitch = update.value;
                if (sw.state === SessionSwitchState.SWITCHED && sw.targetConversationId) {
                  const targetId = sw.targetConversationId;
                  const oldDraft = localStorage.getItem(`bruh-draft-${conversation}`);
                  if (oldDraft && !localStorage.getItem(`bruh-draft-${targetId}`)) {
                    localStorage.setItem(`bruh-draft-${targetId}`, oldDraft);
                  }
                  flush();
                  replaceAddress.current = true;
                  setViewing(null);
                  setSuggestion({ text: "", sequence: 0 });
                  attemptAbort.abort();
                  dispatch([{ type: "opening", id: targetId }]);
                  setConversation(targetId);
                  return;
                }
                push({
                  type: "session_switch",
                  conversationId: conversation,
                  sessionSwitch: sw,
                  now: performance.now(),
                });
                break;
              }
            }
          }
        } catch (e) {
          if (signal.aborted) return;
          // A conversation this tab started that the server no longer has
          // was never written (a restart forgot it): nothing is lost, so
          // start afresh in its place rather than report it missing.
          if (isCode(e, Code.NotFound) && createdInThisTab(conversation)) {
            flush();
            let id: string | null = null;
            let failure: string | undefined;
            const cwd = picked.current ?? "";
            try {
              ({ id } = await client.createConversation(
                { cwd },
                { signal },
              ));
              rememberCreated(id);
            } catch (error) {
              if (signal.aborted) return;
              setOfferInlineSetup(false);
              failure = await creationError(error, true, signal);
              if (failure === undefined && !signal.aborted) setSetup((current) => current ?? { cwd });
            }
            if (signal.aborted) return;
            replaceAddress.current = true;
            dispatch([{ type: "opening", id }]);
            if (failure !== undefined) notify(failure);
            setConversation(id);
            return;
          }
          if ([
            Code.FailedPrecondition, Code.PermissionDenied, Code.NotFound,
            Code.InvalidArgument, Code.Unimplemented, Code.DataLoss,
          ].some(code => isCode(e, code))) {
            // A saved-session or protocol failure is not a lost connection.
            flush();
            dispatch([{ type: "disconnected" }]);
            setConnectionError(errorMessage(e));
            setConnection("failed");
            return;
          }
          if (!retryImmediately) {
            if (isCode(e, Code.Unauthenticated)) return setAuth("out");
            // Another bruh session is writing it. Look again now and then:
            // once that one lets go, it opens here.
            if (isCode(e, Code.Aborted)) {
              flush();
              dispatch([{ type: "disconnected" }]);
              setConnection("in-use");
              await waitRetry(
                IN_USE_RETRY * (0.75 + Math.random() / 2),
                signal,
                checkNow,
              );
              continue;
            }
          }
        } finally {
          clearTimeout(watchdog);
          if (checkNow.current === onResume) checkNow.current = null;
          signal.removeEventListener("abort", onAbort);
          window.removeEventListener("online", onOnline);
          window.removeEventListener("focus", onResume);
          window.removeEventListener("pageshow", onResume);
          document.removeEventListener("visibilitychange", onResume);
        }
        if (signal.aborted) return;
        flush();
        dispatch([{ type: "disconnected" }]);
        if (retryImmediately) {
          attempt = -1;
          setConnection("connecting");
          continue;
        }
        setConnection("offline");
        const woken = await waitRetry(retryDelay(attempt), signal, checkNow);
        if (woken) attempt = -1;
        if (!signal.aborted) setConnection("connecting");
      }
    })();
    return () => {
      abort.abort();
      cancelAnimationFrame(frame);
      clearTimeout(wait);
      clearTimeout(cacheTimer);
      if (transcriptLog.current?.log === log) transcriptLog.current = null;
      persist();
    };
  }, [auth, conversation, epoch, rememberTitle, notify]);
  const saveRename = async (title: string) => {
    if (!rename || renaming) return;
    setRenaming(true);
    try {
      const renamed = await client.renameConversation({ id: rename.id, title, revision: rename.revision });
      rememberTitle(rename.id, renamed.title, renamed.revision);
      setRename(null);
    } catch (error) {
      notify(errorMessage(error));
    } finally {
      setRenaming(false);
    }
  };
  // An agent that is gone takes the view back to the root.
  useEffect(() => {
    if (viewing && state.ready && !state.agents.some((a) => a.name === viewing))
      setViewing(null);
  }, [viewing, state.ready, state.agents]);
  const openChat = useCallback((id: string) => {
    if (uploadBusy.current) return;
    if (id !== selected.current) {
      dispatch([{ type: "opening", id }]);
      setConversation(id);
    }
    setViewing(null);
    setSuggestion({ text: "", sequence: 0 });
    setComposerFocus(nextFocusRequest());
    if (isMobileLayout()) setSidebar(false);
  }, []);
  /** The home page: the host at a glance, no conversation open. */
  const goHome = useCallback(() => {
    if (uploadBusy.current) return;
    if (selected.current !== null) {
      dispatch([{ type: "opening", id: null }]);
      setConversation(null);
    }
    setViewing(null);
    if (isMobileLayout()) setSidebar(false);
  }, []);
  // Back and Forward open the conversation the address then names, or the home page.
  useEffect(() => {
    const popped = () => {
      const id = linkedConversation(window.location.pathname);
      if (id === selected.current) return;
      // An upload in progress keeps its conversation open, and the address with it.
      if (uploadBusy.current) {
        window.history.replaceState(
          null,
          "",
          selected.current ? conversationPath(selected.current) : "/",
        );
        return;
      }
      if (id) openChat(id);
      else goHome();
    };
    window.addEventListener("popstate", popped);
    return () => window.removeEventListener("popstate", popped);
  }, [openChat, goHome]);
  /** A new conversation in `cwd`; by default in the picked project. */
  const newChat = useCallback(async (cwd = picked.current ?? "", afterSetup?: SetupNotice) => {
    if (uploadBusy.current) return;
    setOfferInlineSetup(false);
    setCreating(true);
    try {
      const { id } = await client.createConversation({ cwd });
      rememberCreated(id);
      if (afterSetup) setSetupNotice({ id, ...afterSetup });
      openChat(id);
    } catch (e) {
      const failure = await creationError(e, afterSetup === undefined);
      if (authRef.current !== "in") return;
      if (failure === undefined) setSetup((current) => current ?? { cwd });
      else notify(failure);
    } finally {
      setCreating(false);
    }
  }, [openChat, notify]);
  function setupSaved(notice: SetupNotice, cwd?: string) {
    setSetup(null);
    setOfferInlineSetup(false);
    setSetupRevision((n) => n + 1);
    if (cwd !== undefined) void newChat(cwd, notice);
  }
  const forkChat = useCallback(async () => {
    if (!forkSource || forking) return;
    // Keep the same key until a successful response, including across reload.
    // HTTP disconnection never implies that the host job failed or was undone.
    const storageKey = `bruh-fork-${forkSource}`;
    const key = sessionStorage.getItem(storageKey) ?? forkKey();
    sessionStorage.setItem(storageKey, key);
    setForking(true);
    setForkError(null);
    try {
      const result = await client.forkConversation({
        sourceConversationId: forkSource,
        idempotencyKey: key,
      });
      sessionStorage.removeItem(storageKey);
      setForkSource(null);
      setForkNotice({ id: result.id, publication: result.sourcePublication, records: result.recordCount });
      openChat(result.id);
    } catch (error) {
      setForkError(errorMessage(error));
    } finally {
      setForking(false);
    }
  }, [forkSource, forking, openChat]);
  useEffect(() => {
    const key = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        setDragging(false);
        // On a phone it closes the drawer, once nothing in it has taken the
        // key: a search to clear, a menu.
        if (!e.defaultPrevented && !composing(e) && isMobileLayout() && !overlayOpen())
          setSidebar(false);
        return;
      }
      // The shortcuts are for the signed-in page, not a login, nor a phone's
      // browser sheet with the page inert behind it; not for a held key, an
      // input method, an open dialog or menu, or a key already handled.
      if (authRef.current !== "in" || keyState.current.sheetOpen) return;
      if (
        !(e.metaKey || e.ctrlKey) ||
        e.altKey ||
        e.repeat ||
        e.defaultPrevented ||
        composing(e) ||
        overlayOpen()
      )
        return;
      const letter = e.key.toLowerCase();
      if (letter === "k" && !e.shiftKey) {
        e.preventDefault();
        // Shown before it is asked for focus: a hidden sidebar takes none.
        flushSync(() => setSidebar(true));
        search.current?.focus();
        search.current?.select();
      } else if (letter === "o" && e.shiftKey) {
        e.preventDefault();
        // As the button: nothing while a conversation is being made or an upload runs.
        if (!keyState.current.blocked) void newChat();
      }
    };
    document.addEventListener("keydown", key);
    return () => document.removeEventListener("keydown", key);
  }, [newChat]);
  /** The agent a command names: empty for the root. */
  const target = atRoot ? "" : agent.name;
  const command = useCallback(
    (run: () => Promise<unknown>) => {
      run().catch((e) => notify(errorMessage(e)));
    },
    [notify],
  );
  /** One page of `of`'s entries from before its window, shown and returned. */
  const earlier = useCallback(
    async (of: AgentView, before: bigint) => {
      const conversationId = selected.current ?? "";
      const cached = transcriptLog.current;
      const revision = cached?.log.pageRevision(of.name, of.epoch);
      const page = await client.getTranscript({
        conversationId,
        agent: of.name,
        before,
        epoch: of.epoch,
      });
      if (selected.current !== conversationId) return page;
      if (cached !== transcriptLog.current || (cached?.log.id === conversationId && revision !== undefined && cached.log.pageRevision(of.name, of.epoch) !== revision))
        throw new ConnectError("The transcript changed. Load earlier messages again.", Code.FailedPrecondition);
      if (cached?.log.id === conversationId && revision !== undefined) {
        cached.log.earlier(of.name, of.epoch, before, page.start, page.entries, revision);
        cached.save();
      }
      dispatch([
        {
          type: "earlier",
          agent: of.name,
          epoch: of.epoch,
          before,
          start: page.start,
          entries: page.entries,
        },
      ]);
      return page;
    },
    [],
  );
  const transcriptGeoloc = lastGeolocOf(agent);
  const speakerName = atRoot ? null : agent.name;
  /** Stable while it streams, so settled blocks stay memoized. */
  const speaker = useMemo(
    () => (speakerName === null ? null : { name: speakerName, color: colorOf(speakerName) }),
    [speakerName, colorOf],
  );
  /** The viewed agent now; its blocks change with every streamed frame. */
  const agentRef = useRef(agent);
  agentRef.current = agent;
  useEffect(() => {
    if (!conversation || !transcriptGeoloc) return;
    const key = `${conversation}:${target}`;
    sentGeoloc.current.set(key, transcriptGeoloc);
    sessionStorage.setItem(`bruh-geoloc-${key}`, transcriptGeoloc);
  }, [conversation, target, transcriptGeoloc]);
  const sendText = useCallback(
    async (text: string, attachmentIds: string[]) => {
      const agent = agentRef.current;
      const conversationId = selected.current;
      if (!conversationId) throw new Error("No conversation is open.");
      const key = `${conversationId}:${target}`;
      const lastKnown =
        sentGeoloc.current.get(key) ??
        lastGeolocOf(agent) ??
        sessionStorage.getItem(`bruh-geoloc-${key}`);
      const prepared = appendUserGeoloc(text, geoloc.current, lastKnown);
      await client.send({
        conversationId,
        agent: target,
        text: prepared.text,
        attachmentIds,
      });
      if (prepared.geoloc) {
        sentGeoloc.current.set(key, prepared.geoloc);
        sessionStorage.setItem(`bruh-geoloc-${key}`, prepared.geoloc);
      }
      dispatch([{ type: "sent", agent: agent?.name ?? "" }]);
    },
    [target],
  );
  const submit = useCallback(
    async ({ text, files }: PromptInputMessage) => {
      if (new TextEncoder().encode(text).length > 128 * 1024)
        throw new Error(
          "Your message is too long. Attach it as a text file instead.",
        );
      if (uploadBusy.current)
        throw new Error("An upload is already in progress.");
      const conversation = selected.current;
      uploadBusy.current = true;
      setUploading(true);
      try {
        const ids: string[] = [];
        // Sequential uploads keep host image-decoding memory bounded.
        for (const file of files) {
          const blob = await (await fetch(file.url)).blob();
          const result = await api<Attachment>(
            `uploads?name=${encodeURIComponent(file.filename ?? "attachment")}`,
            { method: "POST", body: blob, signal: null },
          );
          ids.push(result.id);
        }
        if (selected.current !== conversation)
          throw new Error(
            "The conversation changed. Please resend your message.",
          );
        await sendText(text, ids).catch((e) => {
          throw new Error(errorMessage(e));
        });
      } finally {
        uploadBusy.current = false;
        setUploading(false);
      }
    },
    [sendText],
  );
  // The model button opens the picker and, while it is open, closes it.
  const toggleSettings = useCallback(() => setSettings((open) => !open), []);
  /** The composer's model button: the model picker grows up from it. */
  const settingsButton = useRef<HTMLButtonElement | null>(null);
  /**
   * The workspace menu's Model settings. A phone's drawer would stay open over
   * the picker, so it goes first.
   */
  const openModelSettings = useCallback(() => {
    if (isMobileLayout()) setSidebar(false);
    setSettings(true);
  }, []);
  const stop = useCallback(
    () =>
      command(() =>
        client.stop({ conversationId: conversation ?? "", agent: target }),
      ),
    [command, conversation, target],
  );
  const interact = useCallback(() => checkNow.current?.(), []);
  const applyModel = useCallback(
    (selection: { provider: ProviderId | undefined; model: string; effort: string | null }) => {
      command(() =>
        client.configure({
          conversationId: conversation ?? "",
          provider: selection.provider,
          model: selection.model,
          effort: selection.effort ?? "",
        }),
      );
      setSettings(false);
    },
    [command, conversation],
  );
  const compact = useCallback(() => {
    command(() => client.compact({ conversationId: conversation ?? "" }));
    setSettings(false);
  }, [command, conversation]);
  const deleteAgent = (name: string) => {
    if (!state.ready || connection !== "online") return;
    command(() =>
      client.deleteAgent({ conversationId: conversation ?? "", agent: name }),
    );
  };
  const browsers = state.browsers;
  const showPhone = phoneOpen && phones > 0;
  const showBrowser =
    !showPhone && browserOpen && browsers.length > 0 && !!conversation && state.id === conversation;
  // The phone's sheet is all there is: the chat behind it takes no focus and
  // no typing, so nothing meant for the page can reach the composer.
  const sheetOpen = (showBrowser || showPhone) && mobile;
  /**
   * The session panel shares the right with the browser and phone panes: on a
   * window too narrow for all three it gives way while one is open.
   */
  const sidePanelShown = sidePanel && !home && !((showBrowser || showPhone) && !mobile && windowWidth < SIDE_PANEL_BESIDE_PANE);
  keyState.current = { blocked, sheetOpen };
  // What a phone's open drawer or sheet covers is out of reach of keys and
  // taps, so that Tab cannot wind up on the page behind it. The sidebar is
  // out of reach while it is shut, or shown only for a swipe.
  const pageInert = sheetOpen || (mobile && (sidebar || sidePanelShown));
  // Tell the host how much room the panel has, so its agents can fit what
  // they publish (docs/specs/panel.md). Settled first: a drag reports once.
  const panelViewWidth = mobile ? Math.min(360, Math.round(windowWidth * 0.88)) : sidePanelWidth;
  useEffect(() => {
    if (!conversation || !state.ready) return;
    const timer = setTimeout(() => {
      client.reportPanelView({ conversationId: conversation, open: sidePanelShown, widthPx: panelViewWidth }).catch(() => {});
    }, 500);
    return () => clearTimeout(timer);
  }, [conversation, state.ready, sidePanelShown, panelViewWidth]);
  /** Where a page puts its heading: the app bar, beside the brand. */
  const [barSlot, setBarSlot] = useState<HTMLElement | null>(null);
  useEffect(() => {
    if (sheetOpen) {
      setSidebar(false);
      blurOutside(document.querySelector(".browser-pane"));
    }
  }, [sheetOpen]);
  useSidebarSwipe(layout, { enabled: mobile && !sheetOpen, open: sidebar, onSettle: setSidebar });
  const pane = paneWidth(
    browserWidth,
    windowWidth,
    (sidebar && !mobile ? SIDEBAR_WIDTH : 0) + (sidePanelShown && !mobile ? sidePanelWidth : 0),
  );
  const [BrowserPane, reloadBrowserPane] = useReloadableLazy(loadBrowserPane);
  /** The open pane's handback, which lets go of held input before control returns. */
  const handback = useRef<Handback["current"]>(null);
  // Loaded while the page's chunk names are current, not first after an upgrade.
  const hasBrowsers = browsers.length > 0;
  useEffect(() => {
    if (hasBrowsers) void loadBrowserPane().catch(() => {});
  }, [hasBrowsers]);
  /**
   * The viewed agent's browser, if it has one: the one the pane and its
   * toggle show, and whose recorded steps go with a message to that agent.
   */
  const messaged = browsers.find((b) => b.agent === agent?.name);
  const browserLive = !!messaged?.running;
  const browserHuman = messaged?.control === BrowserControl.HUMAN;
  const controlBrowser = useCallback(
    (name: string, action: BrowserControlAction) =>
      command(() =>
        client.controlBrowser({ conversationId: conversation ?? "", agent: name, action }),
      ),
    [command, conversation],
  );
  const browserSteps = useMemo(
    () =>
      messaged && messaged.recordedSteps > 0
        ? {
            steps: messaged.recordedSteps,
            human: messaged.control === BrowserControl.HUMAN,
            onDiscard: () => controlBrowser(messaged.agent, BrowserControlAction.DISCARD),
            onRelease: () => {
              if (!handback.current?.(messaged.agent))
                controlBrowser(messaged.agent, BrowserControlAction.RELEASE);
            },
          }
        : undefined,
    [messaged, controlBrowser],
  );
  const chat = chats.find((c) => c.id === state.id);
  // Which transcript a script's calls are paged from (RFC 0036).
  const executionScope = useMemo(() => ({ conversationId: state.id ?? "", agent: agent?.name ?? "" }), [state.id, agent?.name]);
  const blocks = agent?.blocks ?? [];
  // Where each commit shown went, from every push in this transcript.
  const pushed = useMemo(() => pushedCommits(agent?.blocks ?? []), [agent?.blocks]);
  const targets = useMemo(() => requestTargets(agent?.blocks ?? []), [agent?.blocks]);
  const lastUser = lastPromptOf(agent);
  const loadingConversation = connection === "connecting" && !state.ready;
  const empty =
    atRoot &&
    blocks.length === 0 &&
    state.agents.length < 2 &&
    connection !== "in-use";
  const projects = useMemo(
    () => toProjects(chats, account.cwd, starred),
    [chats, account.cwd, starred],
  );
  const lookOf = useCallback(
    (cwd: string) =>
      projects.find((p) => p.cwd === (cwd || account.cwd)) ??
      describe(cwd || account.cwd),
    [projects, account.cwd],
  );
  const projectOf = useCallback((c: Chat) => lookOf(c.cwd), [lookOf]);
  /** The picked project, if the server still knows it. */
  const chosen = projects.find((p) => p.cwd === project) ?? null;
  /** Where the open conversation works. */
  const here = lookOf(
    root?.status.cwd || chat?.cwd || (state.ready ? "" : (project ?? "")),
  );
  // The same object while the project stays: the sidebar re-renders only for that.
  const hereLook = useMemo(() => lookOf(here.cwd), [lookOf, here.cwd]);
  /** Every conversation, or only the open one's project's; then the search. */
  const filtered = useMemo(() => {
    const needle = query.trim().toLowerCase();
    return chats.filter(
      (c) =>
        (!onlyHere || (c.cwd || account.cwd) === hereLook.cwd) &&
        c.title.toLowerCase().includes(needle),
    );
  }, [chats, onlyHere, hereLook.cwd, account.cwd, query]);
  /**
   * Go to a project: a new conversation open there, its page listing the
   * project's others. All of them (null) is the home page.
   */
  const rootCwd = root?.status.cwd;
  const selectProject = useCallback(
    (cwd: string | null) => {
      setProject(cwd);
      picked.current = cwd;
      setQuery("");
      if (cwd === null) goHome();
      else if (!(empty && state.ready && rootCwd === cwd)) void newChat(cwd);
      else if (isMobileLayout()) setSidebar(false);
    },
    [empty, state.ready, rootCwd, newChat, goHome],
  );
  const startChat = useCallback(() => void newChat(), [newChat]);
  const closeSidebar = useCallback(() => setSidebar(false), []);
  const openSidebar = useCallback(() => setSidebar(true), []);
  const dismissError = useCallback(() => dispatch([{ type: "clear_error" }]), []);
  const startRename = useCallback((c: Chat) => {
    setRename(c);
    setName(c.title);
  }, []);
  const toggleTheme = useCallback(
    () => setTheme((theme) => (theme === "dark" ? "light" : "dark")),
    [],
  );
  const startFork = useCallback(() => {
    setForkError(null);
    setForkSource(conversation);
  }, [conversation]);
  const title = state.title || chat?.title || "New conversation";
  useEffect(() => {
    document.title = home
      ? "bruh"
      : empty
        ? `${here.name} — bruh`
        : `${title} · ${here.name} — bruh`;
  }, [home, title, empty, here.name]);
  const signOut = useCallback(() => {
    void (async () => {
      try {
        await api("logout", { method: "POST" });
      } finally {
        // Unsent drafts are conversation text kept on this device: signing
        // out takes them along. An expired sign-in keeps them, to send later.
        for (const key of Object.keys(localStorage))
          if (key.startsWith("bruh-draft-")) localStorage.removeItem(key);
        setAuth("out");
      }
    })().catch((e) => notify(e.message));
  }, [notify]);
  const loggedIn = async () => {
    const data = await client.getAccount({});
    localStorage.setItem("bruh-cwd", data.cwd);
    setAccount(toAccount(data));
    setAuth("in");
  };
  const secretPrompts =
    conversation && state.id === conversation ? (
      <SecretPrompts
        conversationId={conversation}
        secrets={state.secrets}
        connected={connection === "online"}
      />
    ) : null;
  const sessionSwitch = state.id === conversation ? state.sessionSwitch : null;
  const isSwitching = sessionSwitch !== null;
  const isClosingSwitch = sessionSwitch?.switch.state === SessionSwitchState.CLOSING;
  const [switchNow, setSwitchNow] = useState(() => performance.now());
  useEffect(() => {
    if (!isClosingSwitch) return;
    setSwitchNow(performance.now());
    const timer = setInterval(() => setSwitchNow(performance.now()), 100);
    return () => clearInterval(timer);
  }, [isClosingSwitch, sessionSwitch?.anchoredAt]);
  const switchDisplay = useMemo(() => {
    if (!sessionSwitch || sessionSwitch.switch.state !== SessionSwitchState.CLOSING) return null;
    if (sessionSwitch.closingStarted === null) return null;
    if (switchNow - sessionSwitch.closingStarted < 300) return null;
    const elapsed = Math.max(0, switchNow - sessionSwitch.anchoredAt);
    const remMs = Math.max(0, Number(sessionSwitch.switch.remainingMs) - elapsed);
    const secs = Math.ceil(remMs / 1000);
    const label = sessionSwitch.switch.targetLabel || sessionSwitch.switch.targetConversationId || "target session";
    const p = sessionSwitch.switch.processes;
    const a = sessionSwitch.switch.activeAgents;
    const what =
      p === 0 && a === 0
        ? "background work"
        : p > 0 && a === 0
          ? `${p} background ${p === 1 ? "job" : "jobs"}`
          : p === 0 && a > 0
            ? `${a} active ${a === 1 ? "agent" : "agents"}`
            : `${p} background ${p === 1 ? "job" : "jobs"}, ${a} ${a === 1 ? "agent" : "agents"}`;
    return {
      label,
      what,
      secs,
      finishing: remMs === 0,
    };
  }, [sessionSwitch, switchNow]);
  const forceSwitchNow = useCallback(() => {
    if (!conversation) return;
    void client.forceSwitch({ conversationId: conversation }).catch((e) => notify(errorMessage(e)));
  }, [conversation, notify]);
  const draftKey = `${conversation ?? "new"}${atRoot ? "" : `:${agent.name}`}`;
  const composer = (
    <Composer
      key={draftKey}
      draftKey={draftKey}
      agent={atRoot ? null : agent.name}
      busy={busy}
      loading={loadingConversation}
      ready={state.ready && !!agent && !isSwitching}
      effort={root?.status.effort ?? ""}
      status={root?.status}
      connected={connection === "online"}
      maxFileSize={account.maxUpload}
      suggestion={suggestion}
      onSend={submit}
      onStop={stop}
      onError={notify}
      onSettings={toggleSettings}
      settingsRef={settingsButton}
      onInteract={interact}
      browser={browserSteps}
      focusRequest={composerFocus}
    />
  );
  const error = state.error ?? agent?.error;
  const notice = agent?.retryNotice || agent?.notice;
  const last = blocks.at(-1);
  const dragHandlers = {
    onDragEnter: (e: React.DragEvent) => {
      // Files go to a conversation's composer; the home page has none.
      if (!home && e.dataTransfer.types.includes("Files")) setDragging(true);
    },
    onDragLeave: (e: React.DragEvent) => {
      if (!e.relatedTarget) setDragging(false);
    },
    onDrop: () => setDragging(false),
  };
  const secretsPill = (
                <SecretsPill
                  secrets={state.secrets}
                  onClick={() => setSecretsOpen(true)}
                />
  );
  // Where the agent on screen runs its tools, the root's included.
  const computerPill = agent?.status.execution ? (
    <ComputerPill agent={agent.name} target={agent.status.execution} />
  ) : null;
  const browserToggle = browsers.length > 0 ? (
                  <button
                    className={`fork-button browser-toggle-button ${showBrowser ? "is-open" : ""}`}
                    aria-label={`${showBrowser ? "Hide" : "Show"} browser${!messaged ? ` (${agent?.name} has none)` : browserHuman ? " (you're in control)" : browserLive ? " (running)" : ""}`}
                    aria-pressed={showBrowser}
                    title={
                      !messaged
                        ? `Browser: ${agent?.name} has none`
                        : browserHuman
                          ? "Browser: you're in control"
                          : browserLive
                            ? "Browser: live"
                            : "Browser: not running"
                    }
                    onClick={() => {
                      setBrowserOpen(!showBrowser);
                      if (!showBrowser) setPhoneOpen(false);
                      if (mobile) setSidebar(false);
                    }}
                  >
                    <Globe size={15} />
                    <span className="pill-label">Browser</span>
                    {(browserLive || browserHuman) && (
                      <i className={browserHuman ? "browser-dot human" : "browser-dot"} aria-hidden="true" />
                    )}
                  </button>
  ) : null;
  // The conversation's name, if it has one. Its title is the page's heading
  // unless the start page below carries it, as the project's name.
  const named = state.title || chat?.title;
  const Heading = empty && state.loaded ? "span" : "h1";
  const forkDisabled = !conversation || !state.ready || connection !== "online" || blocked || forking;
  const modelSelector = (
                <ModelSelector
                  open={settings}
                  onOpenChange={setSettings}
                  anchor={settingsButton}
                  provider={root?.status.provider}
                  model={root?.status.model ?? ""}
                  effort={root?.status.effort || null}
                  disabled={!state.ready || !root || connection !== "online"}
                  canCompact={!!root?.blocks.length}
                  onApply={applyModel}
                  onCompact={compact}
                />
  );
  // Everything below a conversation's top bar: banners, then the in-use
  // notice, its start page or its transcript, then the composer.
  const body = (
          <>
            {setupNotice?.id === conversation && root && empty && sameProvider(setupNotice.provider, root.status.provider) && (
              <div className="connection-banner" role="status">
                <span>{setupNotice.summary} · {root.status.model} · Change in Model settings</span>
                <button aria-label="Dismiss setup notice" onClick={() => setSetupNotice(undefined)}><X size={14} /></button>
              </div>
            )}
            {forkNotice?.id === conversation && (
              <div className="connection-banner" role="status">
                <span>
                  Forked at committed publication {String(forkNotice.publication)} ({String(forkNotice.records)} records).
                  Unfinished output and later source results are not included. Working files are shared with the source.
                </span>
                <button aria-label="Dismiss fork notice" onClick={() => setForkNotice(null)}><X size={14} /></button>
              </div>
            )}
            {switchDisplay && (
              <div className="connection-banner session-switch-banner" role="status">
                <LoaderCircle size={16} className="animate-spin" aria-hidden="true" />
                <span>
                  {switchDisplay.finishing
                    ? `Switching to ${switchDisplay.label} — finishing…`
                    : `Switching to ${switchDisplay.label} — waiting for ${switchDisplay.what} (${switchDisplay.secs}s)`}
                </span>
                {!switchDisplay.finishing && (
                  <button onClick={forceSwitchNow}>Switch now</button>
                )}
              </div>
            )}
            {loadingConversation && (
              <div className="connection-banner conversation-loading" role="status">
                <LoaderCircle size={16} className="animate-spin" aria-hidden="true" />
                <span>Loading messages…</span>
              </div>
            )}
            {connection === "offline" && (
              <div className="connection-banner is-warning" role="status">
                <span>
                  Connection lost. Your conversation keeps running on your
                  host. Reconnecting…
                </span>
                <button onClick={() => setEpoch((e) => e + 1)}>
                  Reconnect <RefreshCw size={14} />
                </button>
              </div>
            )}
            {connection === "failed" && (
              <div className="connection-banner" role="alert">
                <DiagnosticMessage message={connectionError} prefix="Could not open conversation: " />
                <button onClick={() => setEpoch((e) => e + 1)}>
                  Retry <RefreshCw size={14} />
                </button>
              </div>
            )}
            {connection === "in-use" ? (
              <div className="welcome-scroll">
                <section className="in-use-notice" role="status">
                  <SquareTerminal size={26} strokeWidth={1.8} />
                  <h2>Open in another bruh session</h2>
                  <p>
                    Another process, such as a terminal, has this conversation
                    open, and only one bruh can write to it at a time. Close it
                    there and it opens here automatically.
                  </p>
                  <button
                    className="text-button"
                    onClick={() => checkNow.current?.()}
                  >
                    <RefreshCw size={14} />
                    Check now
                  </button>
                </section>
              </div>
            ) : !state.loaded && !blocks.length ? (
              <>
                <div className="conversation flex-1" aria-hidden="true" />
                {/* Keyed like the transcript's, so loading keeps the draft. */}
                <div key="composer" className="bottom-composer">
                  {secretPrompts}
                  {composer}
                </div>
              </>
            ) : empty ? (
              <>
              {/* The composer stays at the bottom here too: sending the first
                  message must not move it. */}
              <div className="welcome-scroll">
                <section className="welcome">
                  <ProjectHero project={here} starred={starred.has(here.cwd)} onStar={toggleStar} />
                  <ProjectChats
                    key={here.cwd}
                    project={here}
                    chats={projects.find((p) => p.cwd === here.cwd)?.chats ?? []}
                    projectOf={projectOf}
                    disabled={blocked}
                    pinned={pinned}
                    onOpen={openChat}
                    onPin={togglePin}
                  />
                  <ProjectSchedules project={here.cwd} onOpen={openChat} />
                </section>
              </div>
              <div key="composer" className="bottom-composer">
                {secretPrompts}
                {composer}
              </div>
              </>
            ) : (
              <>
                <Conversation
                  key={agent?.name}
                  className="conversation"
                  aria-busy={!state.ready}
                  resize="instant"
                  initial="instant"
                >
                  {/* Blocks shown later but older have negative keys: only a
                      new prompt scrolls. */}
                  <ScrollOnSend
                    userKey={lastUser && lastUser.key >= 0 ? lastUser.key : undefined}
                  />
                  <ConversationContent className="transcript" scrollClassName="transcript-scroll">
                    <RenderAhead />
                    {agent && (
                      <EarlierMessages
                        more={agent.start > 0n}
                        ready={state.ready}
                        firstKey={blocks[0]?.key}
                        onLoad={() => earlier(agent, agent.start)}
                      />
                    )}
                    <div className="conversation-date" data-transcript-head="">
                      {conversationDate(chat?.activity ?? Date.now())}
                    </div>
                    <ExecutionScopeContext.Provider value={executionScope}>
                    {blocks.map((block, i) => (
                      <Suspense
                        key={block.key}
                        fallback={
                          <div className="assistant-prose whitespace-pre-wrap">
                            {block.text}
                          </div>
                        }
                      >
                        <TranscriptBlock
                          block={block}
                          onPreview={setPreview}
                          showIdentity={
                            i === 0 || blocks[i - 1].kind === "user"
                          }
                          speaker={speaker}
                          colorOf={colorOf}
                          creatorModel={agent?.status.model}
                          creatorEffort={agent?.status.effort}
                          pushed={pushedLines(block, pushed)}
                          requestTarget={targets.get(block.key)}
                        />
                      </Suspense>
                    ))}
                    </ExecutionScopeContext.Provider>
                    {!blocks.length && !busy && (
                      <div className="turn-notice">
                        Nothing here yet.
                      </div>
                    )}
                    {busy && !last?.streaming && (
                      <div className="thinking-status" role="status" aria-label="Working">
                        <span className="thinking-dots">
                          <i />
                          <i />
                          <i />
                        </span>
                        <span>{waitingNotice(agent.status)}</span>
                      </div>
                    )}
                    {!busy &&
                      agent.status.lastError &&
                      agent.status.lastError !== agent.error && (
                        <div className="turn-notice turn-error" role="status">
                          <DiagnosticMessage message={agent.status.lastError} prefix="Last turn failed: " />
                        </div>
                      )}
                    {notice && (
                      <div className="turn-notice" role="status">
                        <DiagnosticMessage message={notice} />
                      </div>
                    )}
                    {!busy &&
                      lastUser &&
                      Boolean(
                        agent.error ||
                          agent.status.lastError ||
                          agent.status.pausedReason.startsWith("a failure:"),
                      ) && (
                        <div className="turn-actions">
                          <button
                            className="text-button"
                            onClick={() => setRetry(true)}
                            disabled={!state.ready}
                          >
                            <RefreshCw size={14} />
                            Try again
                          </button>
                          <span>or keep the conversation going</span>
                        </div>
                      )}
                  </ConversationContent>
                  <ConversationScrollButton
                    className="scroll-bottom"
                    aria-label="Scroll to latest message"
                  />
                </Conversation>
                <div key="composer" className="bottom-composer">
                  {secretPrompts}
                  {composer}
                </div>
              </>
            )}
            {error && (
              <div className="error-toast" role="alert">
                <DiagnosticMessage message={error} />
                <button
                  className="icon-button"
                  aria-label="Dismiss error"
                  onClick={() => dispatch([{ type: "clear_error" }])}
                >
                  <X size={16} />
                </button>
              </div>
            )}
          </>
  );
  const phoneToggle = phones > 0 ? (
                  <button
                    className={`fork-button browser-toggle-button ${showPhone ? "is-open" : ""}`}
                    aria-label={`${showPhone ? "Hide" : "Show"} phone`}
                    aria-pressed={showPhone}
                    title="Phone: the Android phone connected to this machine, live"
                    onClick={() => {
                      setPhoneOpen(!showPhone);
                      if (!showPhone) setBrowserOpen(false);
                      if (mobile) setSidebar(false);
                    }}
                  >
                    <Smartphone size={15} />
                    <span className="pill-label">Phone</span>
                  </button>
  ) : null;
  const phonePane = showPhone ? (
            <ChunkBoundary
              onRetry={() => window.location.reload()}
              fallback={() => (
                <PaneShell label="Phone" mobile={mobile} width={pane.width}>
                  <div className="browser-empty" role="alert">
                    <h3>The phone could not load</h3>
                    <button className="text-button" onClick={() => setPhoneOpen(false)}>
                      Close
                    </button>
                    <button className="text-button" onClick={() => window.location.reload()}>
                      Reload the page
                    </button>
                  </div>
                </PaneShell>
              )}
            >
              <Suspense fallback={<PaneShell label="Phone" mobile={mobile} width={pane.width} busy />}>
                <PhonePane mobile={mobile} width={pane.width} onClose={() => setPhoneOpen(false)} />
              </Suspense>
            </ChunkBoundary>
  ) : null;
  const browserPane = showBrowser && conversation ? (
            <ChunkBoundary
              onRetry={reloadBrowserPane}
              fallback={(retry) => (
                <PaneShell mobile={mobile} width={pane.width}>
                  <div className="browser-empty" role="alert">
                    <h3>The browser could not load</h3>
                    <p>bruh may have been updated since this page opened.</p>
                    <button className="browser-primary" onClick={retry}>
                      <RefreshCw size={14} />
                      Try again
                    </button>
                    <button className="text-button" onClick={() => window.location.reload()}>
                      Reload the page
                    </button>
                    <button className="text-button" onClick={() => setBrowserOpen(false)}>
                      Close
                    </button>
                  </div>
                </PaneShell>
              )}
            >
            <Suspense fallback={<PaneShell mobile={mobile} width={pane.width} busy />}>
              <BrowserPane
                conversationId={conversation}
                agent={agent?.name ?? ""}
                browser={messaged}
                mobile={mobile}
                width={pane.width}
                maxWidth={pane.max}
                onWidth={(width, done) => {
                  setBrowserWidth(width);
                  if (done) localStorage.setItem("bruh-browser-width", String(width));
                }}
                onClose={() => setBrowserOpen(false)}
                handback={handback}
              />
            </Suspense>
            </ChunkBoundary>
  ) : null;
  // The conversation's heading: project, title and actions, in the app bar.
  const conversationBar = (
            <header className="topbar" style={colorStyle(here.color)}>
              <div className="topbar-left">
                <div className="topbar-heading">
                  <div className="topbar-meta">
                    <button
                      className="project-pill"
                      style={colorStyle(here.color)}
                      title={`${here.cwd}: show its conversations`}
                      onClick={() => {
                        setProject(here.cwd);
                        picked.current = here.cwd;
                        setQuery("");
                        setSidebar(true);
                      }}
                    >
                      <here.icon size={14} strokeWidth={2} />
                      <span>{here.name}</span>
                    </button>
                    {computerPill}
                  </div>
                  <Heading
                    className={`topbar-title ${named ? "" : "is-empty"}`}
                    title={named || undefined}
                  >
                    {named || "New conversation"}
                  </Heading>
                </div>
              </div>
              <div className="topbar-actions">
                <span
                  className={`connection-status ${connection}`}
                  title={
                    connection === "online"
                      ? "Connected to your bruh host"
                      : "Connection to host"
                  }
                >
                  <i />
                  <span className="connection-label">
                    {connection === "online"
                      ? "Connected"
                      : connection === "connecting"
                        ? "Connecting"
                        : connection === "in-use"
                          ? "In use elsewhere"
                          : connection === "failed"
                            ? "Open failed"
                            : "Offline"}
                  </span>
                </span>
                <div className="topbar-pills">
                  {secretsPill}
                  {/* Kept where the viewed agent has none, so the pane can say so. */}
                  {browserToggle}
                  {phoneToggle}
                </div>
                <button
                  className="icon-button topbar-fork"
                  aria-label="Fork conversation"
                  title="Fork conversation: a new one from this one's committed history. This one keeps running."
                  disabled={forkDisabled}
                  onClick={startFork}
                >
                  <GitFork size={16} />
                </button>
              </div>
            </header>
  );
  const dropOverlay = dragging ? (
            <div
              className="drop-overlay"
              onDragOver={(e) => e.preventDefault()}
              onDrop={() => setDragging(false)}
            >
              <div>
                <Plus size={32} />
                <h2>Attach files</h2>
                <p>Drop images or files to add them to your message.</p>
                <small>Up to 10 files · {formatBytes(account.maxUpload)} each</small>
              </div>
            </div>
  ) : null;
  return (
    <TooltipProvider delayDuration={250}>
      {signedOut ? (
        <Login loading={false} onLogin={loggedIn} />
      ) : (
        <div
          ref={setLayout}
          className={`app-layout ${sidebar ? "" : "sidebar-hidden"} ${(showBrowser || showPhone) && !mobile ? "with-browser" : ""} ${sidePanelShown ? "with-side-panel" : ""}`}
          style={{ "--side-panel-width": `${sidePanelWidth}px` } as React.CSSProperties}
          {...dragHandlers}
        >
          {/* One bar across the top, as in agy: the brand and the sidebar's
              toggle stay at its left whether the sidebar shows or not; the
              page's heading follows. The sidebar and the page are below it. */}
          <header className="app-bar" inert={pageInert}>
            {/* On a phone it only opens the drawer, which closes itself. */}
            <BrandRow
              className="app-brand"
              blocked={blocked}
              onHome={() => selectProject(null)}
              open={sidebar && !mobile}
              onToggle={sidebar && !mobile ? closeSidebar : openSidebar}
            />
            <div className="app-bar-page" ref={setBarSlot} />
            {!home && (
              <button
                className="icon-button side-panel-toggle"
                onClick={() => {
                  setSidePanel(!sidePanelShown);
                  // Asked for beside a pane with no room for both: it takes the pane's place.
                  if (!sidePanelShown && !mobile && windowWidth < SIDE_PANEL_BESIDE_PANE) {
                    setBrowserOpen(false);
                    setPhoneOpen(false);
                  }
                  if (mobile) setSidebar(false);
                }}
                aria-label={sidePanelShown ? "Collapse panel" : "Open panel"}
                title={sidePanelShown ? "Collapse panel" : "Open panel"}
                aria-expanded={sidePanelShown}
              >
                <PanelRight size={18} strokeWidth={1.9} />
                {!sidePanelShown && state.agents.some((a) => a.status.state !== AgentState.IDLE) && (
                  <i
                    className={`dot ${state.agents.some((a) => a.status.state === AgentState.PAUSED) ? "warn" : ""}`}
                    aria-hidden="true"
                  />
                )}
              </button>
            )}
          </header>
          {/* On a phone it stays, faded out, for a swipe to fade it in. */}
          {(sidebar || mobile) && (
            <button
              className="sidebar-scrim"
              aria-label="Close sidebar"
              onClick={() => setSidebar(false)}
              inert={sheetOpen || !sidebar}
            />
          )}
          <Sidebar
            drawer={mobile}
            inert={sheetOpen || !sidebar}
            blocked={blocked}
            loading={!hasList}
            chosen={chosen}
            projects={projects}
            total={chats.length}
            query={query}
            onQuery={setQuery}
            here={hereLook}
            onlyHere={onlyHere}
            onOnlyHere={setOnlyHere}
            chats={filtered}
            pinned={pinned}
            onPin={togglePin}
            current={state.id}
            projectOf={projectOf}
            cwd={account.cwd}
            theme={theme}
            modelSettings={
              home ? "hidden" : state.ready && !!root && connection === "online" ? "ready" : "unavailable"
            }
            searchRef={search}
            onSelectProject={selectProject}
            onNewChat={startChat}
            onClose={closeSidebar}
            onOpen={openChat}
            onRename={startRename}
            onSettings={openModelSettings}
            onToggleTheme={toggleTheme}
            onSignOut={signOut}
          />
          {home ? (
            <HomePage
              bar={barSlot}
              inert={pageInert}
              sidebar={sidebar}
              cwd={account.cwd}
              mcp={hostMcp}
              mcpSettings={hostMcpSettings}
              projects={projects}
              chosen={chosen}
              disabled={blocked}
              onSelectProject={selectProject}
              onStar={toggleStar}
              onNewChat={startChat}
              onOpen={openChat}
              onSetUp={creating ? undefined : openSetup}
              setupRevision={setupRevision}
              noConversations={hasList && !chats.length && !setup && offerInlineSetup}
              onFirstSetup={(notice) => setupSaved(notice, picked.current ?? "")}
              error={state.error}
              onDismissError={dismissError}
            />
          ) : (
          <main className="main-panel" style={colorStyle(here.color)} inert={pageInert}>
            {inBar(barSlot, conversationBar)}
            {body}
          </main>
          )}
          {phonePane ?? browserPane}
          {!home && mobile && (
            <button
              className="side-panel-scrim"
              aria-label="Close panel"
              onClick={() => setSidePanel(false)}
              inert={sheetOpen || !sidePanelShown}
            />
          )}
          {!home && (
            <SidePanel
              agents={state.agents}
              viewing={agent?.name ?? ""}
              onView={(name) => {
                setViewing(name === root?.name ? null : name);
                if (mobile) setSidePanel(false);
              }}
              onDelete={deleteAgent}
              canDelete={state.ready && connection === "online"}
              doc={state.panel}
              tasks={state.tasks}
              conversationId={conversation ?? ""}
              project={chat?.cwd || root?.status.cwd || ""}
              onOpenConversation={openChat}
              shown={sidePanelShown}
              width={sidePanelWidth}
              onWidth={setSidePanelWidth}
              drawer={mobile}
              inert={sheetOpen || !sidePanelShown || (mobile && sidebar)}
              onClose={() => setSidePanel(false)}
            />
          )}
          {dropOverlay}
        </div>
      )}
      {modelSelector}
      <SecretsDialog
        open={secretsOpen}
        onOpenChange={setSecretsOpen}
        conversationId={conversation ?? ""}
        secrets={state.secrets}
        connected={connection === "online"}
      />
      <Dialog open={!!setup} onOpenChange={(open) => { if (!open) setSetup(null); }}>
        <DialogContent className="setup-dialog">
          <DialogHeader>
            <DialogTitle>Set up a provider</DialogTitle>
            <DialogDescription>Choose the default for new conversations.</DialogDescription>
          </DialogHeader>
          {setup && <ProviderSetup onSaved={(notice) => setupSaved(notice, setup.cwd)} />}
        </DialogContent>
      </Dialog>
      <Dialog open={!!forkSource} onOpenChange={(open) => { if (!open && !forking) setForkSource(null); }}>
        <DialogContent>
          <DialogHeader>
            <DialogTitle>Fork conversation</DialogTitle>
            <DialogDescription>
              <span>Starts a new conversation from this one’s committed history, even while it is working. This conversation keeps running.</span>
              <span>Unfinished streamed text and reasoning, queued input, unsent drafts and later results are not copied.</span>
              <span>Both conversations share working files and external services, so file changes are not isolated.</span>
            </DialogDescription>
          </DialogHeader>
          {forkError && <>
            <p role="alert" className="dialog-alert">{forkError} Retry uses the same fork request, not a new copy.</p>
            <button className="text-button" disabled={forking} onClick={() => {
              if (forkSource) sessionStorage.removeItem(`bruh-fork-${forkSource}`);
              setForkError(null);
            }}>Start a separate fork request</button>
            <p className="dialog-note">A separate request uses a new cutoff and key. The previous request may already have created a saved fork.</p>
          </>}
          <button className="primary-button" disabled={forking} onClick={() => void forkChat()}>
            {forking ? <LoaderCircle size={16} className="animate-spin" /> : <GitFork size={16} />}
            {forking ? "Opening fork…" : forkError ? "Retry fork" : "Fork and open"}
          </button>
        </DialogContent>
      </Dialog>
      <Dialog
        open={!!rename}
        onOpenChange={(open) => {
          if (!open) setRename(null);
        }}
      >
        <DialogContent>
          <DialogHeader>
            <DialogTitle>Rename conversation</DialogTitle>
            <DialogDescription>
              Setting or clearing the name turns off automatic naming. The
              conversation history is unchanged.
            </DialogDescription>
          </DialogHeader>
          <form
            onSubmit={(e) => {
              e.preventDefault();
              void saveRename(name);
            }}
          >
            <input
              className="standalone-input"
              aria-label="Conversation name"
              value={name}
              onChange={(e) => setName(e.target.value)}
              autoFocus
              maxLength={256}
            />
            <button
              className="primary-button mt-4"
              disabled={!name.trim() || renaming}
            >
              Save name{" "}
              {renaming ? (
                <LoaderCircle size={16} className="animate-spin" />
              ) : (
                <Check size={16} />
              )}
            </button>
            <button type="button" className="text-button mt-4" disabled={renaming} onClick={() => void saveRename("")}>Clear name</button>
          </form>
        </DialogContent>
      </Dialog>
      <Dialog
        open={!!preview}
        onOpenChange={(open) => {
          if (!open) setPreview(null);
        }}
      >
        <DialogContent className="preview-dialog">
          <DialogHeader>
            <DialogTitle>{preview?.name}</DialogTitle>
            <DialogDescription>
              Images are optimized for the model. Animated images use the first
              frame.
            </DialogDescription>
          </DialogHeader>
          {preview && (
            <>
              <img src={`/api/uploads/${preview.id}`} alt={preview.name} />
              <a
                className="primary-button"
                href={`/api/uploads/${preview.id}`}
                download={preview.name}
              >
                <Download size={17} />
                Download image
              </a>
            </>
          )}
        </DialogContent>
      </Dialog>
      <Dialog open={retry} onOpenChange={setRetry}>
        <DialogContent>
          <DialogHeader>
            <DialogTitle>Resend the last message?</DialogTitle>
            <DialogDescription>
              Sends the last message again. Tools can run again and repeat
              their changes on this host.
            </DialogDescription>
          </DialogHeader>
          <button
            className="primary-button"
            disabled={blocked || busy || !lastUser || connection !== "online"}
            onClick={() => {
              if (lastUser)
                command(() =>
                  sendText(
                    lastUser.text,
                    lastUser.attachments?.map((a) => a.id) ?? [],
                  ),
                );
              setRetry(false);
            }}
          >
            Try again <RefreshCw size={16} />
          </button>
        </DialogContent>
      </Dialog>
    </TooltipProvider>
  );
}
/** The brand (Home) and the sidebar's toggle: in the app bar, and in a phone's drawer. */
function BrandRow({ className, blocked, onHome, open, onToggle }: {
  className: string;
  blocked: boolean;
  onHome: () => void;
  /** The sidebar shows, so the toggle collapses it. */
  open: boolean;
  onToggle: () => void;
}) {
  const label = open ? "Collapse sidebar" : "Open sidebar";
  return (
    <div className={className}>
      <button className="wordmark" onClick={onHome} disabled={blocked} title="Home">
        <Wordmark />
      </button>
      <button className="icon-button" onClick={onToggle} aria-label={label} title={label} aria-expanded={open}>
        <PanelLeft size={18} strokeWidth={1.9} />
      </button>
    </div>
  );
}

/**
 * Projects, search and every saved conversation. Memoized with stable
 * callbacks: a streamed frame re-renders the transcript, never this list.
 */
const Sidebar = memo(function Sidebar({
  drawer,
  inert,
  blocked,
  loading,
  chosen,
  projects,
  total,
  query,
  onQuery,
  here,
  onlyHere,
  onOnlyHere,
  chats,
  pinned,
  onPin,
  current,
  projectOf,
  cwd,
  theme,
  modelSettings,
  searchRef,
  onSelectProject,
  onNewChat,
  onClose,
  onOpen,
  onRename,
  onSettings,
  onToggleTheme,
  onSignOut,
}: {
  inert: boolean;
  blocked: boolean;
  /** The first list of conversations has not arrived. */
  loading: boolean;
  chosen: Project | null;
  projects: Project[];
  /** Conversations in every project. */
  total: number;
  query: string;
  onQuery: (query: string) => void;
  /** The open conversation's project. */
  here: Pick<Project, "cwd" | "name" | "color" | "icon">;
  /** List only `here`'s conversations. */
  onlyHere: boolean;
  onOnlyHere: (only: boolean) => void;
  /** Those matching the filter and search. */
  chats: Chat[];
  /** Conversations listed first, by ID. */
  pinned: ReadonlySet<string>;
  onPin: (id: string) => void;
  current: string | null;
  projectOf: (chat: Chat) => Pick<Project, "name" | "color" | "icon">;
  cwd: string;
  theme: string;
  /**
   * The model picker that Model settings opens. The home page has none, and
   * one that is not ready (connecting, offline) cannot be opened.
   */
  modelSettings: "hidden" | "unavailable" | "ready";
  searchRef: React.RefObject<HTMLInputElement | null>;
  onSelectProject: (cwd: string | null) => void;
  onNewChat: () => void;
  onClose: () => void;
  /** It slides over the page (a phone), with a brand row of its own. */
  drawer: boolean;
  onOpen: (id: string) => void;
  onRename: (chat: Chat) => void;
  onSettings: () => void;
  onToggleTheme: () => void;
  onSignOut: () => void;
}) {
  const mac = navigator.platform.startsWith("Mac");
  const list = useRef<HTMLElement>(null);
  /** A search is under way; spaces alone are not one. */
  const searching = query.trim() !== "";
  /** The directory a new conversation starts in. */
  const startsIn = chosen?.cwd ?? cwd;
  /** Model settings was chosen: the picker it opens takes focus, not the menu's button. */
  const settingsChosen = useRef(false);
  /** The conversations' buttons in order: what the arrow keys move between. */
  const rows = () =>
    Array.from(
      list.current?.querySelectorAll<HTMLButtonElement>(".chat-select:not(:disabled)") ?? [],
    );
  const searchKey = (e: React.KeyboardEvent<HTMLInputElement>) => {
    // Keys that pick a candidate in an input method belong to it.
    if (composing(e.nativeEvent)) return;
    if (e.key === "ArrowDown") {
      const [first] = rows();
      if (!first) return;
      e.preventDefault();
      first.focus();
    } else if (e.key === "Enter") {
      if (!searching || blocked || !chats.length) return;
      e.preventDefault();
      onOpen(chats[0].id);
    } else if (e.key === "Escape") {
      if (query) {
        // The search clears first; on a phone the next Escape closes the drawer.
        e.preventDefault();
        onQuery("");
      } else if (!isMobileLayout()) e.currentTarget.blur();
    }
  };
  const listKey = (e: React.KeyboardEvent<HTMLElement>) => {
    if (e.key !== "ArrowDown" && e.key !== "ArrowUp") return;
    if (e.altKey || e.ctrlKey || e.metaKey || e.shiftKey) return;
    if (!(e.target instanceof Element && e.target.matches(".chat-select"))) return;
    const all = rows();
    const next = all[all.indexOf(e.target as HTMLButtonElement) + (e.key === "ArrowDown" ? 1 : -1)];
    e.preventDefault();
    if (next) next.focus();
    // Above the first is the search it came from.
    else if (e.key === "ArrowUp") searchRef.current?.focus();
  };
  const clearSearch = () => {
    onQuery("");
    searchRef.current?.focus();
  };
  return (
    <aside className="sidebar" aria-label="Conversation sidebar" inert={inert}>
      {/* On a wide screen the brand and the toggle are in the app bar; a
          phone's drawer covers that bar, so it brings its own. */}
      {drawer && (
        <BrandRow className="sidebar-brand" blocked={blocked} onHome={() => onSelectProject(null)} open onToggle={onClose} />
      )}
      {/* Always the same: where it starts is in its name and tooltip, and in
          the picked tile, never in a line of its own that moves what follows. */}
      <button
        className="new-chat"
        onClick={onNewChat}
        disabled={blocked}
        title={startsIn ? `New conversation in ${startsIn}` : undefined}
        aria-keyshortcuts="Control+Shift+O Meta+Shift+O"
      >
        <Plus size={17} strokeWidth={2.2} />
        <span className="new-chat-text">
          New conversation
          {chosen && <span className="sr-only"> in {chosen.name}</span>}
        </span>
        <kbd aria-hidden="true">{mac ? "⇧ ⌘ O" : "Ctrl ⇧ O"}</kbd>
      </button>
      <ProjectTiles
        projects={projects}
        selected={chosen?.cwd ?? null}
        total={total}
        disabled={blocked}
        onSelect={onSelectProject}
      />
      <div className="search-box">
        <Search size={15} strokeWidth={2} aria-hidden="true" />
        <input
          ref={searchRef}
          value={query}
          onChange={(e) => onQuery(e.target.value)}
          onKeyDown={searchKey}
          placeholder={onlyHere ? `Search ${here.name}` : "Search conversations"}
          aria-label="Search conversations"
          aria-keyshortcuts="Control+K Meta+K"
          autoComplete="off"
          spellCheck={false}
          enterKeyHint="go"
        />
        {query ? (
          <button
            className="icon-button"
            aria-label="Clear search"
            title="Clear search"
            onClick={clearSearch}
          >
            <X size={14} />
          </button>
        ) : (
          <kbd aria-hidden="true">{mac ? "⌘ K" : "Ctrl K"}</kbd>
        )}
      </div>
      <label className="only-project" style={colorStyle(here.color)} title={here.cwd}>
        <input
          type="checkbox"
          checked={onlyHere}
          onChange={(e) => onOnlyHere(e.target.checked)}
        />
        <span>Only this project</span>
        <ProjectBadge project={here} size={10} />
        <b>{here.name}</b>
      </label>
      <div
        className="history-heading"
        style={onlyHere && !searching ? colorStyle(here.color) : undefined}
      >
        {searching ? (
          <span>Results</span>
        ) : onlyHere ? (
          <span className="history-project">
            <ProjectBadge project={here} size={10} />
            {here.name}
          </span>
        ) : (
          <span>All conversations</span>
        )}
        <span className="count">{loading ? "" : chats.length}</span>
      </div>
      <nav
        ref={list}
        className="chat-list"
        aria-label="Saved conversations"
        aria-busy={loading}
        onKeyDown={listKey}
      >
        <ChatList
          chats={chats}
          current={current}
          projectOf={projectOf}
          showProject={!onlyHere}
          disabled={blocked}
          pinned={pinned}
          onOpen={onOpen}
          onRename={onRename}
          onPin={onPin}
        />
        {!chats.length && (
          <div className="history-empty" role={loading ? "status" : undefined}>
            {loading ? (
              <p>Loading conversations…</p>
            ) : searching ? (
              <>
                <p>No matching conversations{onlyHere && ` in ${here.name}`}</p>
                {onlyHere && (
                  <button onClick={() => onOnlyHere(false)}>Search all projects</button>
                )}
                <button onClick={clearSearch}>Clear search</button>
              </>
            ) : (
              <p>{onlyHere ? `No conversations in ${here.name}` : "No conversations"}</p>
            )}
          </div>
        )}
      </nav>
      <div className="sr-only" role="status">
        {searching && !loading
          ? `${chats.length} matching ${chats.length === 1 ? "conversation" : "conversations"}`
          : ""}
      </div>
      <div className="sidebar-bottom">
        <div className="workspace-row">
          <div className="workspace-info">
            <span>Workspace</span>
            <strong title={cwd}>
              {cwd.split("/").filter(Boolean).at(-1) ?? "Local workspace"}
            </strong>
          </div>
          <DropdownMenu>
            <DropdownMenuTrigger asChild>
              <button className="icon-button" aria-label="Workspace menu">
                <Ellipsis size={18} />
              </button>
            </DropdownMenuTrigger>
            <DropdownMenuContent
              align="end"
              side="top"
              collisionPadding={12}
              onCloseAutoFocus={(e) => {
                // Back on its button, focus would dismiss the picker just opened.
                if (!settingsChosen.current) return;
                settingsChosen.current = false;
                e.preventDefault();
              }}
            >
              {modelSettings !== "hidden" && (
                <DropdownMenuItem
                  onClick={() => {
                    settingsChosen.current = true;
                    onSettings();
                  }}
                  disabled={modelSettings !== "ready"}
                >
                  <Settings2 size={15} />
                  Model settings
                </DropdownMenuItem>
              )}
              <DropdownMenuItem onClick={onToggleTheme}>
                {theme === "dark" ? <Sun size={15} /> : <Moon size={15} />}
                Switch to {theme === "dark" ? "light" : "dark"} theme
              </DropdownMenuItem>
              <DropdownMenuItem onClick={onSignOut}>
                <LogOut size={15} />
                Sign out
              </DropdownMenuItem>
            </DropdownMenuContent>
          </DropdownMenu>
        </div>
      </div>
    </aside>
  );
});

/** Screens of transcript kept loaded above the view. */
const PRELOAD_SCREENS = 3;
/** How long to wait before asking again when the window moved under a page. */
const MOVED_RETRY_MS = 1000;

/**
 * Loads the transcript's earlier pages as the view nears them, so scrolling up
 * finds them already there: while fewer than PRELOAD_SCREENS screens lie above
 * the view, the page before what is shown, one at a time. A failure stops it
 * until **Try again** or a reconnect.
 */
function EarlierMessages({
  more,
  ready,
  firstKey,
  onLoad,
}: {
  /** The window does not start at the transcript's start. */
  more: boolean;
  /** The snapshot has arrived and the stream is live. */
  ready: boolean;
  firstKey?: number;
  /** Shows the page before what is shown; rejects as `earlier` does. */
  onLoad: () => Promise<unknown>;
}) {
  const { scrollRef, contentRef } = useStickToBottomContext();
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [moved, setMoved] = useState(false);
  const load = useRef(onLoad);
  useLayoutEffect(() => {
    load.current = onLoad;
  });
  // A reconnect may have cured what failed.
  useEffect(() => {
    if (!ready) setError(null);
  }, [ready]);
  const idle = more && ready && !loading && !error && !moved;
  useEffect(() => {
    const scroller = scrollRef.current;
    if (!idle || !scroller) return;
    let asked = false;
    // A scroller not on screen has no height, and asks for nothing.
    const near = () => {
      if (asked || scroller.scrollTop >= PRELOAD_SCREENS * scroller.clientHeight)
        return;
      asked = true;
      setLoading(true);
      load.current().then(
        () => setLoading(false),
        (e) => {
          setLoading(false);
          if (!isCode(e, Code.FailedPrecondition)) {
            setError(errorMessage(e));
            return;
          }
          // The window moved; a snapshot with the new one may be coming.
          setMoved(true);
          setTimeout(() => setMoved(false), MOVED_RETRY_MS);
        },
      );
    };
    near();
    scroller.addEventListener("scroll", near, { passive: true });
    return () => scroller.removeEventListener("scroll", near);
  }, [idle, firstKey, scrollRef]);
  return (
    <>
      {more && (
        <div className="turn-actions show-earlier" data-transcript-head="">
          {error ? (
            <>
              <DiagnosticMessage
                message={error}
                prefix="Could not load earlier messages: "
              />
              <button className="text-button" onClick={() => setError(null)}>
                Try again
              </button>
            </>
          ) : (
            <>
              <LoaderCircle size={12} className="animate-spin" aria-hidden="true" />
              <span>Loading earlier messages…</span>
            </>
          )}
        </div>
      )}
      <KeepPlace firstKey={firstKey} scroller={scrollRef} content={contentRef} />
    </>
  );
}

/** Where an element was in the view. */
type Place = { element: Element; top: number };

/** The first transcript element not above the view, and where it is in it. */
function placeOf(scroller: HTMLElement, content: HTMLElement): Place | null {
  const top = scroller.getBoundingClientRect().top;
  for (const element of content.children) {
    // The loading row and the date stay at the top whatever goes in.
    if (element.hasAttribute("data-transcript-head")) continue;
    const box = element.getBoundingClientRect();
    if (box.bottom > top) return { element, top: box.top - top };
  }
  return null;
}

/**
 * Scrolls `place`'s element back to where it was in the view. Browsers that
 * anchor scrolling themselves may have done so already, leaving nothing to
 * move.
 */
function keepPlace(scroller: HTMLElement, place: Place | null) {
  if (!place?.element.isConnected) return;
  const moved =
    place.element.getBoundingClientRect().top -
    scroller.getBoundingClientRect().top -
    place.top;
  if (moved) scroller.scrollTop += moved;
}

/** Screens either side of the view whose blocks are laid out off screen. */
const RENDER_AHEAD_SCREENS = 2;

/**
 * Lays out transcript blocks near the view, not only those on it. A block not
 * laid out yet (`content-visibility`) has a placeholder height; it takes its
 * real one here, out of sight, rather than as it scrolls in under the reader,
 * and what is on screen keeps its place while it does.
 */
function RenderAhead() {
  const { scrollRef, contentRef } = useStickToBottomContext();
  useEffect(() => {
    const scroller = scrollRef.current;
    const content = contentRef.current;
    if (!scroller || !content || typeof IntersectionObserver === "undefined")
      return;
    const near = new IntersectionObserver(
      (entries) => {
        const place = placeOf(scroller, content);
        for (const { target, isIntersecting } of entries)
          target.toggleAttribute("data-near", isIntersecting);
        keepPlace(scroller, place);
      },
      {
        root: scroller,
        rootMargin: `${RENDER_AHEAD_SCREENS * window.innerHeight}px 0px`,
      },
    );
    for (const child of content.children) near.observe(child);
    const children = new MutationObserver((records) => {
      for (const record of records) {
        for (const node of record.addedNodes)
          if (node instanceof Element) near.observe(node);
        for (const node of record.removedNodes)
          if (node instanceof Element) near.unobserve(node);
      }
    });
    children.observe(content, { childList: true });
    return () => {
      near.disconnect();
      children.disconnect();
    };
  }, [scrollRef, contentRef]);
  return null;
}

/**
 * Keeps what is on screen where it was when the first block changes, as it
 * does when a page goes in above: the first transcript element not above the
 * view goes back to where it was. A class, because only
 * `getSnapshotBeforeUpdate` sees the page before React changes it.
 */
class KeepPlace extends Component<{
  firstKey?: number;
  scroller: RefObject<HTMLElement | null>;
  content: RefObject<HTMLElement | null>;
}> {
  getSnapshotBeforeUpdate(prev: KeepPlace["props"]): Place | null {
    const scroller = this.props.scroller.current;
    const content = this.props.content.current;
    if (prev.firstKey === this.props.firstKey || !scroller || !content)
      return null;
    return placeOf(scroller, content);
  }
  componentDidUpdate(_props: unknown, _state: unknown, place: Place | null) {
    const scroller = this.props.scroller.current;
    if (scroller) keepPlace(scroller, place);
  }
  render() {
    return null;
  }
}

function ScrollOnSend({ userKey }: { userKey?: number }) {
  const { scrollToBottom } = useStickToBottomContext();
  useEffect(() => {
    void scrollToBottom({ animation: "instant" });
  }, [userKey, scrollToBottom]);
  return null;
}
