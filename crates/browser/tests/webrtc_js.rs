//! The live viewer's stream manager (`src/live/webrtc.js`) run in QuickJS,
//! against stand-ins for Firefox's media stack: the cleanup a real Firefox
//! only reaches when something fails. A capture nothing stops keeps
//! capturing the tab until Firefox exits, so each case checks which tracks
//! were stopped and that the stream is gone or kept as it should be.
//!
//! The stand-ins are only as faithful as their shapes; `tests/live_firefox.rs`
//! runs the success paths against a real Firefox.

use rquickjs::{Context, Promise, Runtime};
use serde_json::{Value, json};

const WEBRTC: &str = include_str!("../src/live/webrtc.js");

/// Firefox's chrome window as far as `webrtc.js` reaches into it. `fail`
/// says which step throws; `log` says what was stopped and closed;
/// `capturing()` which captures still run.
const FIREFOX: &str = r#"
globalThis.window = globalThis;
globalThis.log = [];
globalThis.fail = {};
// Timers only clean up after viewers that went away; none fire here.
globalThis.setTimeout = () => 0;
globalThis.clearTimeout = () => {};
globalThis.tracks = [];
const track = () => {
  const made = {
    id: tracks.length + 1,
    readyState: "live",
    stop() {
      this.readyState = "ended";
      log.push(`stop track ${this.id}`);
    },
  };
  tracks.push(made);
  return made;
};
globalThis.capturing = () => tracks.filter((t) => t.readyState === "live").map((t) => t.id);
// Swaps a test lets finish one at a time, with `fail.heldReplace`.
globalThis.swaps = [];
// Turns of the job queue, bounded: a switch that never gets as far as a test
// waits for fails the test instead of hanging it.
globalThis.until = async (done, what) => {
  for (let turn = 0; turn < 1000 && !done(); turn++) await null;
  if (!done()) throw new Error(`never: ${what}`);
};
globalThis.ChromeUtils = {
  importESModule: () => ({
    NavigableManager: { getBrowsingContextById: () => ({ browserId: 7 }) },
  }),
};
globalThis.navigator = {
  mediaDevices: {
    getUserMedia: async () => {
      const t = track();
      return { getVideoTracks: () => [t] };
    },
  },
};
globalThis.RTCPeerConnection = class {
  constructor() {
    if (fail.connection) throw new Error("peer connections are disabled");
    this.iceGatheringState = "complete";
    this.localDescription = null;
    this.remoteDescription = null;
  }
  // The track goes in as a transceiver, its send settings given there.
  addTransceiver(track, init) {
    if (fail.addTrack) throw new Error("cannot add the track");
    this.added = init;
    const pc = this;
    const sender = {
      getParameters: () => ({}),
      setParameters: async () => {},
      replaceTrack: () => {
        if (pc.closed) return Promise.reject(new Error("the connection is closed"));
        if (fail.replace) return Promise.reject(new Error("cannot replace"));
        // As in Firefox: an operation on a connection closed before it
        // finishes never settles.
        return new Promise((resolve) => {
          const finish = () => pc.closed || resolve();
          if (fail.heldReplace) swaps.push(finish);
          else finish();
        });
      },
    };
    return { sender };
  }
  addEventListener() {}
  async createOffer() {
    if (fail.offer) throw new Error("no offer");
    return { type: "offer", sdp: "v=0 offer" };
  }
  async setLocalDescription(description) {
    this.localDescription = description;
  }
  close() {
    this.closed = true;
    log.push("close peer");
  }
};
"#;

/// Install the manager in a fresh chrome window, run `scenario` (an async
/// function body), and return what it returned.
fn run(scenario: &str) -> Value {
    let runtime = Runtime::new().unwrap();
    let context = Context::full(&runtime).unwrap();
    context.with(|ctx| {
        ctx.eval::<(), _>(FIREFOX).unwrap();
        let installed: String = ctx.eval(WEBRTC).unwrap();
        assert_eq!(installed, "installed");
        let script = format!(
            "(async () => {{ const live = window.__bruhLive; {scenario} }})().then(JSON.stringify)"
        );
        let promise: Promise = ctx.eval(script).unwrap();
        let out: String = promise
            .finish()
            .unwrap_or_else(|error| panic!("the scenario failed: {error} {:?}", ctx.catch()));
        serde_json::from_str(&out).unwrap()
    })
}

/// What `start` threw, for a scenario to return.
const START: &str = r#"
  let error = null;
  try {
    await live.start("s1", "tab-1", 1280, 800);
  } catch (e) {
    error = e.message;
  }
"#;

#[test]
fn a_stream_starts_with_an_offer_and_stops_its_capture() {
    let out = run(r#"
        const offer = await live.start("s1", "tab-1", 1280, 800);
        const stopped = live.stop("s1");
        return { offer, stopped, again: live.stop("s1"), log };
    "#);
    assert_eq!(
        out,
        json!({
            "offer": "v=0 offer", "stopped": "stopped", "again": "gone",
            "log": ["stop track 1", "close peer"],
        })
    );
}

#[test]
fn a_peer_connection_that_cannot_be_made_leaves_no_capture() {
    let out = run(&format!(
        r#"fail.connection = true; {START} return {{ error, log, after: live.stop("s1") }};"#
    ));
    assert_eq!(
        out,
        json!({ "error": "peer connections are disabled", "log": ["stop track 1"], "after": "gone" })
    );
}

#[test]
fn a_track_that_cannot_be_added_leaves_no_capture_and_no_peer() {
    let out = run(&format!(
        r#"fail.addTrack = true; {START} return {{ error, log, after: live.stop("s1") }};"#
    ));
    assert_eq!(
        out,
        json!({
            "error": "cannot add the track", "log": ["stop track 1", "close peer"],
            "after": "gone",
        })
    );
}

#[test]
fn an_offer_that_fails_leaves_no_capture_and_no_peer() {
    let out = run(&format!(
        r#"fail.offer = true; {START} return {{ error, log, after: live.stop("s1") }};"#
    ));
    assert_eq!(
        out,
        json!({
            "error": "no offer", "log": ["stop track 1", "close peer"], "after": "gone",
        })
    );
}

#[test]
fn a_switch_that_fails_stops_the_new_capture_and_keeps_the_stream() {
    let out = run(r#"
        await live.start("s1", "tab-1", 1280, 800);
        fail.replace = true;
        let error = null;
        try {
          await live.show("s1", "tab-2", 1280, 800);
        } catch (e) {
          error = e.message;
        }
        const during = [...log];
        return { error, during, stopped: live.stop("s1"), log };
    "#);
    assert_eq!(
        out,
        json!({
            "error": "cannot replace",
            "during": ["stop track 2"],
            "stopped": "stopped",
            "log": ["stop track 2", "stop track 1", "close peer"],
        })
    );
}

/// The swap a closed connection never finishes: nothing after it runs, so
/// stopping the stream must stop the capture it was swapping in.
#[test]
fn a_stream_stopped_while_switching_stops_the_capture_it_was_switching_to() {
    let out = run(r#"
        await live.start("s1", "tab-1", 1280, 800);
        fail.heldReplace = true;
        let settled = false;
        live.show("s1", "tab-2", 1280, 800).finally(() => (settled = true));
        await until(() => swaps.length === 1, "the switch swapped");
        const stopped = live.stop("s1");
        swaps[0]();
        for (let turn = 0; turn < 100; turn++) await null;
        return { stopped, settled, capturing: capturing(), log };
    "#);
    assert_eq!(
        out,
        json!({
            "stopped": "stopped",
            "settled": false,
            "capturing": [],
            "log": ["stop track 1", "stop track 2", "close peer"],
        })
    );
}

/// Switches of one stream go one at a time, each from the track the last
/// left: however their swaps finish, one capture runs, of the last tab asked.
#[test]
fn overlapping_switches_leave_one_capture_of_the_last_tab() {
    let out = run(r#"
        await live.start("s1", "tab-1", 1280, 800);
        fail.heldReplace = true;
        const first = live.show("s1", "tab-2", 1280, 800);
        const second = live.show("s1", "tab-3", 1280, 800);
        await until(() => swaps.length === 1, "the first switch swapped");
        // The second has not started: it has captured nothing yet.
        const captured = tracks.length;
        swaps[0]();
        await until(() => swaps.length === 2, "the second switch swapped");
        swaps[1]();
        const results = [await first, await second];
        fail.heldReplace = false;
        const last = await live.show("s1", "tab-3", 1280, 800);
        return { results, captured, capturing: capturing(), last, log };
    "#);
    assert_eq!(
        out,
        json!({
            "results": ["switched", "switched"],
            "captured": 2,
            "capturing": [3],
            "last": "same",
            "log": ["stop track 1", "stop track 2"],
        })
    );
}
