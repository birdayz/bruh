/**
 * The phone pane's wire format and arithmetic, apart from React so it can be
 * tested. The server's side is crates/web/src/phone.rs.
 */

export type PhoneDevice = {
  serial: string;
  name: string;
  state: string;
  human: boolean;
};

export type Packet = {
  config: boolean;
  key: boolean;
  /** Microseconds. */
  pts: number;
  data: Uint8Array;
};

/** One binary message: a flags byte, 8 bytes of PTS, the packet. */
export function parsePacket(buf: ArrayBuffer): Packet | null {
  if (buf.byteLength < 9) return null;
  const view = new DataView(buf);
  const flags = view.getUint8(0);
  const pts = Number(view.getBigUint64(1));
  return {
    config: (flags & 1) !== 0,
    key: (flags & 2) !== 0,
    pts,
    data: new Uint8Array(buf, 9),
  };
}

/**
 * The `avc1.PPCCLL` codec string WebCodecs wants, from the SPS in a
 * configuration packet (Annex B, so NAL units after start codes).
 */
export function avcCodec(config: Uint8Array): string | null {
  for (let i = 0; i + 4 < config.length; i++) {
    const start3 = config[i] === 0 && config[i + 1] === 0 && config[i + 2] === 1;
    if (!start3) continue;
    const nal = i + 3;
    if ((config[nal] & 0x1f) === 7 && nal + 3 < config.length) {
      const hex = (b: number) => b.toString(16).padStart(2, "0");
      return `avc1.${hex(config[nal + 1])}${hex(config[nal + 2])}${hex(config[nal + 3])}`;
    }
  }
  return null;
}

export function concat(a: Uint8Array, b: Uint8Array): Uint8Array {
  const out = new Uint8Array(a.length + b.length);
  out.set(a, 0);
  out.set(b, a.length);
  return out;
}

/**
 * Where a point on the drawn video is in the video's own pixels, given the
 * element's box and the video size, with `object-fit: contain` letterboxing.
 * `null` outside the picture.
 */
export function toVideo(
  clientX: number,
  clientY: number,
  box: { left: number; top: number; width: number; height: number },
  video: { width: number; height: number },
): { x: number; y: number } | null {
  if (box.width <= 0 || box.height <= 0 || video.width <= 0 || video.height <= 0) return null;
  const scale = Math.min(box.width / video.width, box.height / video.height);
  const w = video.width * scale;
  const h = video.height * scale;
  const left = box.left + (box.width - w) / 2;
  const top = box.top + (box.height - h) / 2;
  const x = (clientX - left) / scale;
  const y = (clientY - top) / scale;
  if (x < 0 || y < 0 || x >= video.width || y >= video.height) return null;
  return { x, y };
}

/** The narrowest the pane gets: its bar (Back, Home, Recents, typing, Hand back) needs that. */
export const MIN_PANE_WIDTH = 340;

/**
 * How wide the phone pane should be: as wide as the screen's picture at the
 * height it gets, plus its border, and no wider than the room `available` —
 * a tall phone in a wide pane is black bars, not phone.
 */
export function fittedWidth(
  available: number,
  video: { width: number; height: number } | null,
  screenHeight: number,
): number {
  if (!video || video.height <= 0 || screenHeight <= 0) return available;
  const picture = Math.ceil((screenHeight * video.width) / video.height) + 2;
  return Math.min(available, Math.max(MIN_PANE_WIDTH, picture));
}

/** Keys the pane forwards as keys rather than text. */
export const PHONE_KEYS = new Set([
  "Enter",
  "Backspace",
  "Delete",
  "Tab",
  "Escape",
  "ArrowUp",
  "ArrowDown",
  "ArrowLeft",
  "ArrowRight",
  "Home",
  "End",
  "PageUp",
  "PageDown",
]);

export async function listPhones(signal?: AbortSignal): Promise<{ available: boolean; devices: PhoneDevice[] }> {
  const res = await fetch("/api/phone/devices", { credentials: "same-origin", signal });
  if (!res.ok) throw new Error((await res.text()) || `HTTP ${res.status}`);
  return res.json();
}

export function streamUrl(
  serial: string,
  loc: { protocol: string; host: string } = window.location,
  video = true,
): string {
  const scheme = loc.protocol === "https:" ? "wss" : "ws";
  return `${scheme}://${loc.host}/api/phone/stream?serial=${encodeURIComponent(serial)}${video ? "" : "&video=0"}`;
}

/** The URL of one still of the phone's screen; `since` makes an unchanged one a 204. */
export function frameUrl(serial: string, since: string | null): string {
  return `/api/phone/frame?serial=${encodeURIComponent(serial)}${since ? `&since=${since}` : ""}`;
}
