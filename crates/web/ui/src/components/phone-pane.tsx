import { useCallback, useEffect, useRef, useState } from "react";
import { ArrowLeft, Circle, Hand, RefreshCw, Smartphone, Square, X } from "lucide-react";
import { PaneShell } from "./browser-shell";
import {
  PHONE_KEYS,
  fittedWidth,
  avcCodec,
  concat,
  listPhones,
  parsePacket,
  frameUrl,
  streamUrl,
  toVideo,
  type PhoneDevice,
} from "../lib/phone";

type Control = { holder: "agent" | "human"; you: boolean };

/**
 * The phone connected to this machine, live: its screen as video, and — once
 * taken — a person's touches, keys and text. The agent's `phone` tool is
 * refused input while a person holds it, and told its view went stale when
 * it is handed back.
 */
export default function PhonePane({
  mobile,
  width,
  onClose,
}: {
  mobile: boolean;
  width: number;
  onClose: () => void;
}) {
  const [devices, setDevices] = useState<PhoneDevice[] | null>(null);
  const [listError, setListError] = useState<string | null>(null);
  const [serial, setSerial] = useState<string | null>(null);
  const [status, setStatus] = useState<"connecting" | "live" | "error">("connecting");
  const [error, setError] = useState<string | null>(null);
  const [control, setControl] = useState<Control>({ holder: "agent", you: false });
  const [size, setSize] = useState<{ width: number; height: number } | null>(null);
  const [attempt, setAttempt] = useState(0);
  const [draft, setDraft] = useState("");
  const canvas = useRef<HTMLCanvasElement | null>(null);
  /** The height the screen gets, measured: the pane's width follows from it. */
  const [screenHeight, setScreenHeight] = useState(0);
  const observed = useRef<ResizeObserver | null>(null);
  const screenRef = useCallback((el: HTMLDivElement | null) => {
    observed.current?.disconnect();
    observed.current = null;
    if (!el) return;
    const measure = () => setScreenHeight(el.clientHeight);
    measure();
    if (typeof ResizeObserver !== "undefined") {
      observed.current = new ResizeObserver(measure);
      observed.current.observe(el);
    }
  }, []);
  const socket = useRef<WebSocket | null>(null);
  const pressed = useRef(false);
  const [mode, setMode] = useState<"video" | "frames">("video");
  const [notice, setNotice] = useState<string | null>(null);

  useEffect(() => {
    const abort = new AbortController();
    let timer: ReturnType<typeof setTimeout>;
    const poll = async () => {
      try {
        const list = await listPhones(abort.signal);
        setDevices(list.devices);
        setListError(list.available ? null : "This machine has no adb, so it cannot reach a phone.");
      } catch (e) {
        if (!abort.signal.aborted) setListError(String((e as Error).message ?? e));
      }
      timer = setTimeout(poll, 5000);
    };
    void poll();
    return () => {
      abort.abort();
      clearTimeout(timer);
    };
  }, []);

  const ready = devices?.filter((d) => d.state === "device") ?? [];
  useEffect(() => {
    if (serial && ready.some((d) => d.serial === serial)) return;
    setSerial(ready[0]?.serial ?? null);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [devices]);

  useEffect(() => {
    if (!serial) return;
    setStatus("connecting");
    setError(null);
    let disposed = false;
    let ws: WebSocket | null = null;
    let decoder: VideoDecoder | null = null;
    let watchdog: ReturnType<typeof setTimeout> | undefined;
    let poll: ReturnType<typeof setTimeout> | undefined;
    let videoSize: { width: number; height: number } | null = null;
    const log = (message: string) => {
      if (ws && ws.readyState === WebSocket.OPEN) ws.send(JSON.stringify({ type: "log", text: message }));
    };
    const draw = (source: CanvasImageSource, w: number, h: number) => {
      const c = canvas.current;
      const ctx = c?.getContext("2d");
      if (!c || !ctx) return;
      const target = videoSize ?? { width: w, height: h };
      if (c.width !== target.width || c.height !== target.height) {
        c.width = target.width;
        c.height = target.height;
      }
      ctx.drawImage(source, 0, 0, c.width, c.height);
      setStatus("live");
    };

    // Still frames: for browsers that cannot decode the video (Firefox for
    // Android has no WebCodecs video decoder), or when decoding failed.
    let since: string | null = null;
    const frames = async () => {
      if (disposed) return;
      try {
        const res = await fetch(frameUrl(serial, since), { credentials: "same-origin" });
        if (res.status === 423) {
          // A protected screen: nothing to see, but it can still be tapped.
          setNotice(await res.text());
          since = null;
          const c = canvas.current;
          const ctx = c?.getContext("2d");
          if (c && ctx) {
            const target = videoSize ?? { width: c.width > 300 ? c.width : 640, height: c.height > 150 ? c.height : 1280 };
            c.width = target.width;
            c.height = target.height;
            if (!videoSize) setSize(target);
            ctx.fillStyle = "#000";
            ctx.fillRect(0, 0, c.width, c.height);
          }
          setStatus("live");
        } else if (res.status === 200) {
          setNotice(null);
          since = res.headers.get("x-frame");
          const bitmap = await createImageBitmap(await res.blob());
          if (!videoSize) setSize({ width: bitmap.width, height: bitmap.height });
          draw(bitmap, bitmap.width, bitmap.height);
          bitmap.close();
        } else if (res.status !== 204) {
          setError((await res.text()) || `HTTP ${res.status}`);
          setStatus("error");
        }
      } catch (e) {
        if (!disposed) setError(String((e as Error).message ?? e));
      }
      if (!disposed) poll = setTimeout(frames, 150);
    };

    const connect = (video: boolean) => {
      ws = new WebSocket(streamUrl(serial, window.location, video));
      ws.binaryType = "arraybuffer";
      socket.current = ws;
      let config: Uint8Array | null = null;
      let configured = false;
      let software = false;
      const fallBack = (why: string) => {
        if (disposed || !decoder) return;
        // A hardware decoder (VA-API on Linux) may reject what software
        // decodes fine: try that once before giving up on video.
        if (!software && why.startsWith("decoder error")) {
          software = true;
          log(`retrying video with software decoding: ${why}`);
          configured = false;
          const old = decoder;
          decoder = new VideoDecoder({
            output: (frame) => {
              clearTimeout(watchdog);
              draw(frame, frame.displayWidth, frame.displayHeight);
              frame.close();
            },
            error: (e) => fallBack(`software decoder error: ${e.message}`),
          });
          if (old.state !== "closed") old.close();
          ws!.send(JSON.stringify({ type: "key_frame" }));
          return;
        }
        log(`falling back to still frames: ${why}`);
        clearTimeout(watchdog);
        if (decoder.state !== "closed") decoder.close();
        decoder = null;
        ws!.onclose = null;
        ws!.close();
        setMode("frames");
        connect(false);
        void frames();
      };
      if (video) {
        decoder = new VideoDecoder({
          output: (frame) => {
            clearTimeout(watchdog);
            draw(frame, frame.displayWidth, frame.displayHeight);
            frame.close();
          },
          error: (e) => fallBack(`decoder error: ${e.message}`),
        });
        watchdog = setTimeout(() => fallBack("no video frame within 6 s"), 6000);
      }
      ws.onmessage = (event) => {
        if (typeof event.data === "string") {
          const m = JSON.parse(event.data);
          if (m.type === "control") setControl({ holder: m.holder, you: !!m.you });
          else if (m.type === "session") {
            videoSize = { width: m.width, height: m.height };
            setSize(videoSize);
            configured = false;
          } else if (m.type === "error") {
            setError(m.message);
            setStatus("error");
          }
          return;
        }
        const d = decoder;
        if (!d) return;
        const p = parsePacket(event.data as ArrayBuffer);
        if (!p) return;
        if (p.config) {
          config = p.data.slice();
          configured = false;
          return;
        }
        if (d.state === "closed") return;
        if (!configured) {
          if (!p.key || !config) return;
          const codec = avcCodec(config);
          if (!codec) return;
          configured = true;
          const first = concat(config, p.data);
          const pts = p.pts;
          void VideoDecoder.isConfigSupported({ codec, optimizeForLatency: true })
            .then((support) => {
              if (decoder !== d) return;
              if (!support.supported) return fallBack(`${codec} is not supported here`);
              d.configure({
                codec,
                optimizeForLatency: true,
                ...(software ? { hardwareAcceleration: "prefer-software" as const } : {}),
              });
              d.decode(new EncodedVideoChunk({ type: "key", timestamp: pts, data: first }));
            })
            .catch((e) => fallBack(`configure failed: ${e}`));
          return;
        }
        if (d.state !== "configured") return;
        try {
          d.decode(new EncodedVideoChunk({ type: p.key ? "key" : "delta", timestamp: p.pts, data: p.data }));
        } catch (e) {
          fallBack(`decode threw: ${e}`);
        }
      };
      ws.onclose = () => {
        setStatus("error");
        setError((e) => e ?? "The connection to the phone closed.");
      };
    };

    const canDecode = typeof window !== "undefined" && "VideoDecoder" in window;
    setMode(canDecode ? "video" : "frames");
    connect(canDecode);
    if (!canDecode) void frames();
    return () => {
      disposed = true;
      clearTimeout(watchdog);
      clearTimeout(poll);
      if (ws) {
        ws.onclose = null;
        ws.close();
      }
      if (decoder && decoder.state !== "closed") decoder.close();
      socket.current = null;
    };
  }, [serial, attempt]);

  const send = useCallback((m: object) => {
    const ws = socket.current;
    if (ws && ws.readyState === WebSocket.OPEN) ws.send(JSON.stringify(m));
  }, []);

  const point = (e: { clientX: number; clientY: number }) => {
    const c = canvas.current;
    if (!c || !size) return null;
    return toVideo(e.clientX, e.clientY, c.getBoundingClientRect(), size);
  };

  const mine = control.holder === "human" && control.you;
  const someoneElse = control.holder === "human" && !control.you;

  const onPointerDown = (e: React.PointerEvent<HTMLCanvasElement>) => {
    if (!mine) return;
    const p = point(e);
    if (!p) return;
    e.currentTarget.setPointerCapture(e.pointerId);
    e.currentTarget.focus();
    pressed.current = true;
    send({ type: "touch", action: "down", ...p });
  };
  const onPointerMove = (e: React.PointerEvent<HTMLCanvasElement>) => {
    if (!mine || !pressed.current) return;
    const p = point(e);
    if (p) send({ type: "touch", action: "move", ...p });
  };
  const onPointerUp = (e: React.PointerEvent<HTMLCanvasElement>) => {
    if (!pressed.current) return;
    pressed.current = false;
    const p = point(e) ?? { x: 0, y: 0 };
    send({ type: "touch", action: "up", ...p });
  };
  const onWheel = (e: React.WheelEvent<HTMLCanvasElement>) => {
    if (!mine) return;
    const p = point(e);
    if (!p) return;
    send({ type: "scroll", ...p, dx: 0, dy: e.deltaY > 0 ? -1 : 1 });
  };
  const onKeyDown = (e: React.KeyboardEvent<HTMLCanvasElement>) => {
    if (!mine || e.ctrlKey || e.metaKey || e.altKey) return;
    if (PHONE_KEYS.has(e.key)) {
      send({ type: "key", key: e.key === "Escape" ? "back" : e.key });
      e.preventDefault();
    } else if (e.key.length === 1) {
      send({ type: "text", text: e.key });
      e.preventDefault();
    }
  };
  const onPaste = (e: React.ClipboardEvent<HTMLCanvasElement>) => {
    const text = e.clipboardData.getData("text");
    if (mine && text) {
      send({ type: "text", text });
      e.preventDefault();
    }
  };

  const device = ready.find((d) => d.serial === serial);
  let body;
  const close = (
    <button className="browser-primary" onClick={onClose}>
      <X size={14} /> Close
    </button>
  );
  if (listError) {
    body = (
      <div className="browser-empty" role="alert">
        <Smartphone size={28} />
        <h3>No phone</h3>
        <p>{listError}</p>
        {close}
      </div>
    );
  } else if (devices && !device) {
    const waiting = devices.find((d) => d.state !== "device");
    body = (
      <div className="browser-empty">
        <Smartphone size={28} />
        <h3>No phone connected</h3>
        <p>
          {waiting?.state === "unauthorized"
            ? `${waiting.name} is plugged in: unlock it and allow USB debugging.`
            : "Plug an Android phone into this machine over USB, with USB debugging on."}
        </p>
        {close}
      </div>
    );
  } else {
    body = (
      <>
        <div className="phone-screen" ref={screenRef}>
          <canvas
            ref={canvas}
            className={`phone-canvas ${mine ? "is-mine" : ""}`}
            tabIndex={0}
            aria-label={`${device?.name ?? "Phone"} screen`}
            onPointerDown={onPointerDown}
            onPointerMove={onPointerMove}
            onPointerUp={onPointerUp}
            onPointerCancel={onPointerUp}
            onWheel={onWheel}
            onKeyDown={onKeyDown}
            onPaste={onPaste}
            onContextMenu={(e) => e.preventDefault()}
          />
          {notice && status === "live" && <div className="phone-notice" role="status">{notice}</div>}
          {status !== "live" && (
            <div className="phone-overlay" role={status === "error" ? "alert" : "status"}>
              {status === "error" ? (
                <>
                  <p>{error ?? "The phone's video stopped."}</p>
                  <button className="browser-primary" onClick={() => setAttempt((n) => n + 1)}>
                    <RefreshCw size={14} /> Reconnect
                  </button>
                  {close}
                </>
              ) : (
                <>
                  <p>Connecting to {device?.name ?? "the phone"}…</p>
                  {close}
                </>
              )}
            </div>
          )}
        </div>
        <div className="phone-bar">
          <button className="icon-button" aria-label="Back" title="Back" disabled={!mine} onClick={() => send({ type: "key", key: "back" })}>
            <ArrowLeft size={16} />
          </button>
          <button className="icon-button" aria-label="Home" title="Home" disabled={!mine} onClick={() => send({ type: "key", key: "home" })}>
            <Circle size={16} />
          </button>
          <button className="icon-button" aria-label="Recent apps" title="Recent apps" disabled={!mine} onClick={() => send({ type: "key", key: "recents" })}>
            <Square size={14} />
          </button>
          {mine && (
            <form
              className="phone-type"
              onSubmit={(e) => {
                e.preventDefault();
                if (draft) send({ type: "text", text: draft });
                setDraft("");
              }}
            >
              <input
                value={draft}
                onChange={(e) => setDraft(e.target.value)}
                placeholder="Type on the phone…"
                aria-label="Text to type on the phone"
                autoComplete="off"
              />
            </form>
          )}
          <button
            className={`browser-primary phone-control ${mine ? "is-human" : ""}`}
            onClick={() => send({ type: mine || someoneElse ? "release" : "take" })}
            title={mine ? "Give the phone back to the agent" : "Stop the agent's input and use the phone yourself"}
          >
            <Hand size={14} />
            {mine ? "Hand back" : someoneElse ? "Return to agent" : "Take control"}
          </button>
        </div>
      </>
    );
  }

  return (
    <PaneShell label="Phone" mobile={mobile} width={fittedWidth(width, size, screenHeight)}>
      <div className="phone-header">
        <Smartphone size={16} />
        <span className="phone-title">
          {device ? device.name : "Phone"}
          {control.holder === "human" && <em>{mine ? " · you're in control" : " · a person is in control"}</em>}
          {mode === "frames" && status === "live" && <em> · still frames</em>}
        </span>
        {ready.length > 1 && (
          <select value={serial ?? ""} onChange={(e) => setSerial(e.target.value)} aria-label="Which phone">
            {ready.map((d) => (
              <option key={d.serial} value={d.serial}>
                {d.name}
              </option>
            ))}
          </select>
        )}
        <button className="icon-button" aria-label="Close phone" onClick={onClose}>
          <X size={16} />
        </button>
      </div>
      {body}
    </PaneShell>
  );
}
