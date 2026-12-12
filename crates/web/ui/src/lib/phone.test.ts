import { describe, expect, it } from "vitest";
import { avcCodec, parsePacket, streamUrl, toVideo } from "./phone";

describe("phone wire format", () => {
  it("parses a packet's flags, time and payload", () => {
    const buf = new ArrayBuffer(12);
    const v = new DataView(buf);
    v.setUint8(0, 2);
    v.setBigUint64(1, 12345n);
    v.setUint8(9, 0xaa);
    const p = parsePacket(buf)!;
    expect(p).toMatchObject({ config: false, key: true, pts: 12345 });
    expect(Array.from(p.data)).toEqual([0xaa, 0, 0]);
    expect(parsePacket(new ArrayBuffer(3))).toBeNull();
  });

  it("reads the codec string from the SPS the Pixel sent", () => {
    // The first bytes of the configuration packet recorded from a Pixel 2 XL.
    const config = new Uint8Array([0, 0, 0, 1, 0x67, 0x42, 0x80, 0x20, 0xda, 0, 0, 0, 1, 0x68, 0xce]);
    expect(avcCodec(config)).toBe("avc1.428020");
    expect(avcCodec(new Uint8Array([0, 0, 1, 0x68, 1, 2, 3]))).toBeNull();
  });

  it("maps a point on a letterboxed picture into the video", () => {
    const box = { left: 100, top: 0, width: 400, height: 400 };
    const video = { width: 640, height: 1280 };
    // 200 wide, centred: x from 200 to 400.
    expect(toVideo(300, 200, box, video)).toEqual({ x: 320, y: 640 });
    expect(toVideo(150, 200, box, video)).toBeNull();
    expect(toVideo(200, 0, box, video)).toEqual({ x: 0, y: 0 });
  });

  it("builds the stream URL for the page's scheme", () => {
    expect(streamUrl("A:5555", { protocol: "https:", host: "h:7777" })).toBe(
      "wss://h:7777/api/phone/stream?serial=A%3A5555",
    );
    expect(streamUrl("X", { protocol: "http:", host: "h" })).toBe("ws://h/api/phone/stream?serial=X");
  });
});
