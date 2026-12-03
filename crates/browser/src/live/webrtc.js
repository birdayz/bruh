// Native tab video for the live viewer (RFC 0026), evaluated in Firefox's
// chrome context. Firefox captures a tab by its `browserId` exactly as it does
// for screen sharing — rendered frames, headless or headful, hidden or not —
// and its own WebRTC stack encodes and sends them. No screenshots, no encoder
// of ours, nothing per frame crossing BiDi.
//
// Installed once per browser window; every call after that is a method on it.
// Peers clean up after themselves: a viewer that never answers, or whose
// connection fails, does not leave a capture running.
(() => {
  if (window.__bruhLive) return "installed";
  const { NavigableManager } = ChromeUtils.importESModule(
    "chrome://remote/content/shared/NavigableManager.sys.mjs",
  );
  const peers = new Map();
  const capture = async (contextId, width, height) => {
    const navigable = NavigableManager.getBrowsingContextById(contextId);
    if (!navigable) throw new Error(`no tab ${contextId}`);
    const stream = await window.navigator.mediaDevices.getUserMedia({
      audio: false,
      video: {
        mediaSource: "browser",
        deviceId: { exact: String(navigable.browserId) },
        frameRate: { ideal: 30, max: 60 },
        width: { ideal: width },
        height: { ideal: height },
      },
    });
    const track = stream.getVideoTracks()[0];
    // Text and UI, not a camera: keep edges sharp, drop frames under pressure.
    try {
      track.contentHint = "detail";
    } catch {}
    return { stream, track };
  };
  const gathered = (pc, within) =>
    new Promise((resolve) => {
      if (pc.iceGatheringState === "complete") return resolve();
      const done = () => pc.iceGatheringState === "complete" && resolve();
      pc.addEventListener("icegatheringstatechange", done);
      setTimeout(resolve, within);
    });
  // The offer for a registered peer; `start`'s second half.
  const offer = async (id, peer) => {
    const { pc } = peer;
    pc.addEventListener("connectionstatechange", () => {
      const state = pc.connectionState;
      clearTimeout(peer.lost);
      if (state === "failed" || state === "closed") live.stop(id);
      // Consent freshness already took a while; give a roaming viewer a
      // little longer to come back before letting the capture go.
      else if (state === "disconnected") peer.lost = setTimeout(() => live.stop(id), 15000);
    });
    await pc.setLocalDescription(await pc.createOffer());
    await gathered(pc, 2500);
    peer.timer = setTimeout(() => {
      if (!pc.remoteDescription) live.stop(id);
    }, 30000);
    return pc.localDescription.sdp;
  };
  const switchTo = async (id, peer, contextId, width, height) => {
    if (peers.get(id) !== peer) throw new Error("the stream has ended");
    if (peer.contextId === contextId && peer.track.readyState === "live") return "same";
    const { track } = await capture(contextId, width, height);
    // Held where stop() finds it: a connection closed mid-swap never settles
    // the swap, so nothing after it would run.
    peer.pending.add(track);
    try {
      if (peers.get(id) !== peer) throw new Error("the stream has ended");
      await peer.sender.replaceTrack(track);
    } catch (error) {
      track.stop();
      throw error;
    } finally {
      peer.pending.delete(track);
    }
    // Stopped meanwhile: stop() has already stopped this capture.
    if (peers.get(id) !== peer) return "gone";
    const old = peer.track;
    peer.track = track;
    peer.contextId = contextId;
    old.stop();
    return "switched";
  };
  const live = {
    async start(id, contextId, width, height) {
      const { stream, track } = await capture(contextId, width, height);
      // Registered before anything can fail, so a failure leaves no capture.
      const peer = {
        pc: null, sender: null, track, contextId, timer: null, lost: null,
        // Captures a switch has made but not yet swapped in; one switch at a time.
        pending: new Set(), switching: Promise.resolve(),
      };
      peers.set(id, peer);
      try {
        peer.pc = new RTCPeerConnection({ iceServers: [] });
        // Settings that must be set before negotiation are given here; set
        // later they are refused. Text is hinted as `detail` on the track, so
        // under pressure Firefox keeps resolution and lets the rate give.
        // Which codec a viewer picks is decided where the offer leaves for
        // it (`offer_codecs`): Firefox's own setCodecPreferences leaves
        // feedback lines for codecs it removed, and Chrome refuses the offer.
        const transceiver = peer.pc.addTransceiver(track, {
          direction: "sendonly",
          streams: [stream],
          sendEncodings: [{ maxFramerate: 30 }],
        });
        peer.sender = transceiver.sender;
        return await offer(id, peer);
      } catch (error) {
        live.stop(id);
        throw error;
      }
    },
    async answer(id, sdp) {
      const peer = peers.get(id);
      if (!peer) throw new Error("the stream has ended");
      await peer.pc.setRemoteDescription({ type: "answer", sdp });
      return "answered";
    },
    show(id, contextId, width, height) {
      const peer = peers.get(id);
      if (!peer) return Promise.reject(new Error("the stream has ended"));
      // Each switch starts from the track the one before it left.
      const turn = peer.switching.then(() => switchTo(id, peer, contextId, width, height));
      peer.switching = turn.catch(() => {});
      return turn;
    },
    stop(id) {
      const peer = peers.get(id);
      if (!peer) return "gone";
      peers.delete(id);
      clearTimeout(peer.timer);
      clearTimeout(peer.lost);
      for (const track of [peer.track, ...peer.pending]) {
        try {
          track.stop();
        } catch {}
      }
      peer.pending.clear();
      try {
        peer.pc.close();
      } catch {}
      return "stopped";
    },
  };
  window.__bruhLive = live;
  return "installed";
})()
