//! Watching a phone live, and a human taking it over.
//!
//! The model looks at a phone one screenshot at a time. A person watching it
//! work wants video, and sometimes wants to take over — a sign-in, a 2FA
//! prompt, something quicker to do than to describe. Both come from one
//! [scrcpy] server on the phone: the same program the `scrcpy` window uses,
//! pushed from this machine's install, streaming H.264 from the phone's own
//! encoder and injecting touches, keys and text through Android's input
//! manager. Nothing is installed on the phone and nothing stays running there
//! once nobody is watching.
//!
//! Control is ownership, as with the browser: while a human holds a phone the
//! agent's input to it is refused rather than interleaved, and when they hand
//! it back the agent is told its picture of the screen is stale.
//!
//! [scrcpy]: https://github.com/Genymobile/scrcpy

use anyhow::{Context, Result, anyhow, bail};
use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{broadcast, mpsc};

/// Who is driving a phone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Holder {
    Agent,
    /// A person, through a viewer. `viewer` is the socket that took it; any
    /// viewer may hand it back.
    Human {
        viewer: u64,
    },
}

/// What a viewer receives.
#[derive(Debug, Clone)]
pub enum Frame {
    /// A new capture session: the video's size changed (a rotation, or the
    /// first frame). Input coordinates are in this space.
    Session { width: u32, height: u32 },
    /// Encoded video. `config` is the codec's parameter sets (SPS/PPS for
    /// H.264); a decoder needs it before the first `key` frame.
    Packet {
        config: bool,
        key: bool,
        pts: u64,
        data: Arc<[u8]>,
    },
    /// The mirror ended; `why` says how.
    Ended { why: String },
}

/// Every phone on this machine. One per process: there is one set of USB
/// ports, and two of these would start two servers on the same phone.
pub struct Hub {
    adb: PathBuf,
    mirrors: tokio::sync::Mutex<HashMap<String, Weak<Mirror>>>,
    control: Mutex<HashMap<String, Control>>,
    next_viewer: AtomicU64,
}

#[derive(Debug, Clone)]
struct Control {
    holder: Holder,
    /// Bumped on every change of hands, so an agent can tell its last look
    /// predates one.
    epoch: u64,
    since: Instant,
}

static HUB: OnceLock<Option<Arc<Hub>>> = OnceLock::new();

/// This process's hub, if the machine has `adb`.
pub fn hub() -> Option<Arc<Hub>> {
    HUB.get_or_init(|| {
        crate::adb::Adb::detect().map(|adb| Arc::new(Hub::new(adb.program().to_path_buf())))
    })
    .clone()
}

impl Hub {
    /// A hub driving phones through the `adb` at this path.
    pub fn new(adb: PathBuf) -> Hub {
        Hub {
            adb,
            mirrors: Default::default(),
            control: Default::default(),
            next_viewer: AtomicU64::new(1),
        }
    }

    pub fn viewer_id(&self) -> u64 {
        self.next_viewer.fetch_add(1, Ordering::Relaxed)
    }

    pub fn adb(&self) -> &std::path::Path {
        &self.adb
    }

    pub fn holder(&self, serial: &str) -> Holder {
        self.control
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(serial)
            .map_or(Holder::Agent, |c| c.holder.clone())
    }

    /// The change-of-hands counter for `serial`: 0 until anyone took it.
    pub fn epoch(&self, serial: &str) -> u64 {
        self.control
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(serial)
            .map_or(0, |c| c.epoch)
    }

    /// A person takes the phone. Idempotent for the viewer already holding it.
    pub fn take(&self, serial: &str, viewer: u64) {
        let mut all = self.control.lock().unwrap_or_else(|e| e.into_inner());
        let entry = all.entry(serial.to_string()).or_insert(Control {
            holder: Holder::Agent,
            epoch: 0,
            since: Instant::now(),
        });
        if entry.holder != (Holder::Human { viewer }) {
            entry.holder = Holder::Human { viewer };
            entry.epoch += 1;
            entry.since = Instant::now();
        }
    }

    /// The phone goes back to the agent. Returns how long the person had it.
    pub fn release(&self, serial: &str) -> Option<Duration> {
        let mut all = self.control.lock().unwrap_or_else(|e| e.into_inner());
        let entry = all.get_mut(serial)?;
        if entry.holder == Holder::Agent {
            return None;
        }
        let held = entry.since.elapsed();
        entry.holder = Holder::Agent;
        entry.epoch += 1;
        entry.since = Instant::now();
        Some(held)
    }

    /// The running mirror of `serial`, started if nobody is watching yet.
    pub async fn mirror(self: &Arc<Self>, serial: &str) -> Result<Arc<Mirror>> {
        let mut mirrors = self.mirrors.lock().await;
        if let Some(m) = mirrors.get(serial).and_then(Weak::upgrade)
            && !m.ended()
        {
            return Ok(m);
        }
        let m = Arc::new(Mirror::start(&self.adb, serial).await?);
        mirrors.insert(serial.to_string(), Arc::downgrade(&m));
        Ok(m)
    }

    /// The mirror of `serial` if one is running — for input that should go
    /// through it rather than start one.
    pub async fn running(&self, serial: &str) -> Option<Arc<Mirror>> {
        self.mirrors
            .lock()
            .await
            .get(serial)
            .and_then(Weak::upgrade)
            .filter(|m| !m.ended())
    }
}

/// The latest session size and codec configuration.
type Head = Arc<Mutex<(Option<(u32, u32)>, Option<Frame>)>>;

/// One scrcpy server on one phone, and the sockets to it. Dropped with its
/// last viewer, which stops the server.
pub struct Mirror {
    serial: String,
    adb: PathBuf,
    port: u16,
    frames: broadcast::Sender<Frame>,
    control: mpsc::Sender<Vec<u8>>,
    /// The latest session and codec configuration, for a viewer that joins
    /// mid-stream: it gets these, then waits for the next key frame.
    head: Head,
    ended: Arc<Mutex<Option<String>>>,
    server: Mutex<Option<tokio::process::Child>>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

/// The server's longest edge: what a viewer's pane needs, and four times
/// fewer pixels to encode than the phone's own 1440x2880.
const MAX_SIZE: u32 = 1280;

/// Where the server jar is: `BRUH_SCRCPY_SERVER`, else the distribution's.
fn server_jar() -> Result<PathBuf> {
    if let Some(p) = std::env::var_os("BRUH_SCRCPY_SERVER") {
        return Ok(PathBuf::from(p));
    }
    for p in [
        "/usr/share/scrcpy/scrcpy-server",
        "/usr/local/share/scrcpy/scrcpy-server",
        "/opt/homebrew/share/scrcpy/scrcpy-server",
    ] {
        if std::path::Path::new(p).is_file() {
            return Ok(PathBuf::from(p));
        }
    }
    bail!(
        "live view needs scrcpy's server, and it is not installed: install scrcpy \
         (pacman -S scrcpy, apt install scrcpy, brew install scrcpy), or point \
         BRUH_SCRCPY_SERVER at a scrcpy-server file"
    )
}

/// The server's version, which must match the jar exactly: scrcpy's
/// protocol has no compatibility between versions.
async fn server_version() -> Result<String> {
    if let Ok(v) = std::env::var("BRUH_SCRCPY_VERSION") {
        return Ok(v);
    }
    let out = tokio::process::Command::new("scrcpy")
        .arg("--version")
        .output()
        .await
        .context("running scrcpy --version to learn the server's version")?;
    let text = String::from_utf8_lossy(&out.stdout);
    text.lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .map(str::to_string)
        .ok_or_else(|| anyhow!("scrcpy --version printed no version: {text}"))
}

async fn adb(adb: &PathBuf, args: &[&str]) -> Result<String> {
    let out = tokio::process::Command::new(adb)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .await
        .with_context(|| format!("running adb {}", args.join(" ")))?;
    if !out.status.success() {
        bail!(
            "adb {}: {}",
            args.join(" "),
            crate::adb::explain(
                String::from_utf8_lossy(&out.stderr).trim(),
                out.status.code()
            )
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// What the encoder is asked for first: H.264 High, level 4.0.
///
/// Measured (docs/specs/phone.md#choosing-the-encoding): a Pixel 2 XL's
/// Qualcomm encoder defaults to plain Baseline (`avc1.428020`), which VA-API
/// hardware decoders refuse — Firefox on a Radeon failed every frame with
/// "The given encoding is not supported" — while High from the same encoder
/// decodes in hardware there and is the smallest of the options. Qualcomm's
/// encoder fails to configure with a profile but no level, hence both.
/// MediaFormat constants: AVCProfileHigh = 8, AVCLevel4 = 0x800.
const PREFERRED_OPTIONS: &str = "profile=8,level=2048";

impl Mirror {
    /// Start a mirror, asking for [`PREFERRED_OPTIONS`] and, if this phone's
    /// encoder refuses them, its defaults.
    async fn start(adb_path: &PathBuf, serial: &str) -> Result<Mirror> {
        match Mirror::start_with(adb_path, serial, Some(PREFERRED_OPTIONS)).await {
            Ok(m) => Ok(m),
            Err(e) => {
                eprintln!(
                    "phone: {serial}: the encoder refused {PREFERRED_OPTIONS} ({e:#}); using its defaults"
                );
                Mirror::start_with(adb_path, serial, None).await
            }
        }
    }

    async fn start_with(adb_path: &PathBuf, serial: &str, options: Option<&str>) -> Result<Mirror> {
        let jar = server_jar()?;
        let version = server_version().await?;
        // 31 bits, from the clock and the process: two mirrors of one phone
        // from two processes must not share a socket name.
        let scid = ((std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos() as u64)
            ^ u64::from(std::process::id()) << 7)
            & 0x7fff_ffff) as u32;
        // Per server, because `cleanup=true` deletes the jar when that
        // server stops — a shared path would be pulled from under another.
        let remote = format!("/data/local/tmp/bruh-scrcpy-{scid:08x}.jar");
        let jar_str = jar
            .to_str()
            .ok_or_else(|| anyhow!("the scrcpy server path is not UTF-8"))?;
        adb(adb_path, &["-s", serial, "push", jar_str, &remote]).await?;
        let socket = format!("localabstract:scrcpy_{scid:08x}");
        let port: u16 = adb(adb_path, &["-s", serial, "forward", "tcp:0", &socket])
            .await?
            .parse()
            .context("adb forward did not say which port it chose")?;
        let mut server = tokio::process::Command::new(adb_path);
        server
            .args(["-s", serial, "shell"])
            .arg(format!(
                "CLASSPATH={remote} app_process / com.genymobile.scrcpy.Server {version} \
                 scid={scid:08x} log_level=warn tunnel_forward=true audio=false control=true \
                 cleanup=true max_size={MAX_SIZE} video_codec=h264 send_device_meta=false \
                 clipboard_autosync=false power_on=true{}",
                options.map_or(String::new(), |o| format!(" video_codec_options={o}"))
            ))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut child = server.spawn().context("starting the scrcpy server")?;

        let connected = async {
            // Connecting succeeds as soon as the forward exists; the server
            // is there once it sends its dummy byte.
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                if let Ok(mut v) = TcpStream::connect(("127.0.0.1", port)).await {
                    let mut b = [0u8; 1];
                    if matches!(
                        tokio::time::timeout(Duration::from_millis(500), v.read_exact(&mut b))
                            .await,
                        Ok(Ok(_))
                    ) {
                        let c = TcpStream::connect(("127.0.0.1", port)).await?;
                        return Ok::<_, anyhow::Error>((v, c));
                    }
                }
                if Instant::now() > deadline {
                    bail!("the scrcpy server did not answer within 10 s");
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        };
        let (mut video, control) = match connected.await {
            Ok(v) => v,
            Err(e) => {
                let _ = child.start_kill();
                let mut why = String::new();
                if let Some(mut err) = child.stderr.take() {
                    let _ =
                        tokio::time::timeout(Duration::from_secs(1), err.read_to_string(&mut why))
                            .await;
                }
                let _ = adb(
                    adb_path,
                    &["-s", serial, "forward", "--remove", &format!("tcp:{port}")],
                )
                .await;
                return Err(e.context(format!("scrcpy server: {}", why.trim())));
            }
        };
        // An encoder that refuses the options fails only once it is
        // configured, after the sockets are up: wait for its configuration
        // packet before calling this a mirror.
        let head: Head = Arc::new(Mutex::new((None, None)));
        let first =
            tokio::time::timeout(Duration::from_secs(10), first_packets(&mut video, &head)).await;
        if let Err(e) = first
            .map_err(|_| anyhow!("no video within 10 s"))
            .and_then(|r| r)
        {
            let _ = child.start_kill();
            let mut why = String::new();
            if let Some(mut err) = child.stderr.take() {
                let _ = tokio::time::timeout(Duration::from_secs(1), err.read_to_string(&mut why))
                    .await;
            }
            let _ = adb(
                adb_path,
                &["-s", serial, "forward", "--remove", &format!("tcp:{port}")],
            )
            .await;
            let last = why
                .lines()
                .rfind(|l| l.contains("ERROR"))
                .unwrap_or("")
                .trim()
                .to_string();
            return Err(e.context(format!("scrcpy server: {last}")));
        }

        let (frames, _) = broadcast::channel(256);
        let ended = Arc::new(Mutex::new(None));
        let reader = tokio::spawn(read_video(
            video,
            frames.clone(),
            Arc::clone(&head),
            Arc::clone(&ended),
        ));
        let (tx, rx) = mpsc::channel::<Vec<u8>>(256);
        let writer = tokio::spawn(write_control(control, rx, Arc::clone(&ended)));
        Ok(Mirror {
            serial: serial.to_string(),
            adb: adb_path.clone(),
            port,
            frames,
            control: tx,
            head,
            ended,
            server: Mutex::new(Some(child)),
            tasks: vec![reader, writer],
        })
    }

    pub fn serial(&self) -> &str {
        &self.serial
    }

    pub fn ended(&self) -> bool {
        self.ended
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
    }

    /// The frames from now on, after the current session and configuration.
    /// Asks the encoder for a key frame, so the new viewer need not wait for
    /// the next scheduled one.
    pub async fn subscribe(&self) -> (Vec<Frame>, broadcast::Receiver<Frame>) {
        let rx = self.frames.subscribe();
        let (session, config) = self.head.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let mut first = Vec::new();
        if let Some((width, height)) = session {
            first.push(Frame::Session { width, height });
        }
        first.extend(config);
        let _ = self.send(vec![msg::RESET_VIDEO]).await;
        (first, rx)
    }

    /// The video's current size: the space touch coordinates are in.
    pub fn size(&self) -> Option<(u32, u32)> {
        self.head.lock().unwrap_or_else(|e| e.into_inner()).0
    }

    pub async fn send(&self, message: Vec<u8>) -> Result<()> {
        self.control
            .send(message)
            .await
            .map_err(|_| anyhow!("the phone's control connection is closed"))
    }
}

impl Drop for Mirror {
    fn drop(&mut self) {
        for t in &self.tasks {
            t.abort();
        }
        if let Some(mut child) = self.server.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = child.start_kill();
        }
        // The forward is the adb server's, not ours to leave behind.
        let _ = std::process::Command::new(&self.adb)
            .args([
                "-s",
                &self.serial,
                "forward",
                "--remove",
                &format!("tcp:{}", self.port),
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map(|mut c| std::thread::spawn(move || c.wait()));
    }
}

/// The codec id, the session and the codec configuration, into `head`.
async fn first_packets(video: &mut TcpStream, head: &Head) -> Result<()> {
    let mut codec = [0u8; 4];
    video
        .read_exact(&mut codec)
        .await
        .context("reading the codec")?;
    if &codec != b"h264" {
        bail!("the scrcpy server sent {codec:?}, not H.264");
    }
    loop {
        let mut header = [0u8; 12];
        video
            .read_exact(&mut header)
            .await
            .context("the encoder stopped before its first packet")?;
        match parse_header(&header) {
            Header::Session { width, height } => {
                head.lock().unwrap_or_else(|e| e.into_inner()).0 = Some((width, height));
            }
            Header::Packet {
                config,
                key,
                pts,
                size,
            } => {
                if size > 64 << 20 {
                    bail!("a {size}-byte video packet is not believable");
                }
                let mut data = vec![0u8; size as usize];
                video
                    .read_exact(&mut data)
                    .await
                    .context("reading the first packet")?;
                if config {
                    head.lock().unwrap_or_else(|e| e.into_inner()).1 = Some(Frame::Packet {
                        config,
                        key,
                        pts,
                        data: data.into(),
                    });
                    return Ok(());
                }
            }
        }
    }
}

async fn read_video(
    mut video: TcpStream,
    frames: broadcast::Sender<Frame>,
    head: Head,
    ended: Arc<Mutex<Option<String>>>,
) {
    let why = loop {
        let mut header = [0u8; 12];
        if let Err(e) = video.read_exact(&mut header).await {
            break format!("the video stream closed: {e}");
        }
        match parse_header(&header) {
            Header::Session { width, height } => {
                head.lock().unwrap_or_else(|e| e.into_inner()).0 = Some((width, height));
                let _ = frames.send(Frame::Session { width, height });
            }
            Header::Packet {
                config,
                key,
                pts,
                size,
            } => {
                if size > 64 << 20 {
                    break format!("a {size}-byte video packet is not believable");
                }
                let mut data = vec![0u8; size as usize];
                if let Err(e) = video.read_exact(&mut data).await {
                    break format!("the video stream closed mid-packet: {e}");
                }
                let frame = Frame::Packet {
                    config,
                    key,
                    pts,
                    data: data.into(),
                };
                if config {
                    head.lock().unwrap_or_else(|e| e.into_inner()).1 = Some(frame.clone());
                }
                let _ = frames.send(frame);
            }
        }
    };
    *ended.lock().unwrap_or_else(|e| e.into_inner()) = Some(why.clone());
    let _ = frames.send(Frame::Ended { why });
}

async fn write_control(
    mut control: TcpStream,
    mut rx: mpsc::Receiver<Vec<u8>>,
    ended: Arc<Mutex<Option<String>>>,
) {
    let (mut read, mut write) = control.split();
    // Device messages (clipboard, acknowledgements) are not used, but must be
    // read, or the server blocks writing them.
    let drain = async {
        let mut sink = [0u8; 4096];
        while matches!(read.read(&mut sink).await, Ok(n) if n > 0) {}
    };
    let pump = async {
        while let Some(m) = rx.recv().await {
            if write.write_all(&m).await.is_err() {
                break;
            }
        }
    };
    tokio::select! {
        () = drain => {}
        () = pump => {}
    }
    ended
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get_or_insert_with(|| "the control connection closed".into());
}

#[derive(Debug, PartialEq, Eq)]
enum Header {
    Session {
        width: u32,
        height: u32,
    },
    Packet {
        config: bool,
        key: bool,
        pts: u64,
        size: u32,
    },
}

/// scrcpy's 12-byte header: a session packet when the top bit is set,
/// otherwise PTS with config and key flags in its top bits, then a size.
fn parse_header(h: &[u8; 12]) -> Header {
    let be32 = |b: &[u8]| u32::from_be_bytes([b[0], b[1], b[2], b[3]]);
    if h[0] & 0x80 != 0 {
        return Header::Session {
            width: be32(&h[4..8]),
            height: be32(&h[8..12]),
        };
    }
    let flags = u64::from_be_bytes([h[0], h[1], h[2], h[3], h[4], h[5], h[6], h[7]]);
    Header::Packet {
        config: flags >> 62 & 1 == 1,
        key: flags >> 61 & 1 == 1,
        pts: flags & ((1 << 61) - 1),
        size: be32(&h[8..12]),
    }
}

/// scrcpy control messages, in its wire format (`ControlMessageReader`).
pub mod msg {
    pub const RESET_VIDEO: u8 = 17;

    /// `MotionEvent` actions.
    pub const DOWN: u8 = 0;
    pub const UP: u8 = 1;
    pub const MOVE: u8 = 2;

    /// scrcpy's id for "a finger", as opposed to the mouse.
    const FINGER: u64 = u64::MAX - 1;

    /// A touch at (`x`, `y`) in a video frame of `size`.
    pub fn touch(action: u8, x: i32, y: i32, size: (u32, u32)) -> Vec<u8> {
        let mut m = vec![2, action];
        m.extend_from_slice(&FINGER.to_be_bytes());
        position(&mut m, x, y, size);
        let pressure: u16 = if action == UP { 0 } else { 0xffff };
        m.extend_from_slice(&pressure.to_be_bytes());
        m.extend_from_slice(&0u32.to_be_bytes()); // action button
        m.extend_from_slice(&0u32.to_be_bytes()); // buttons
        m
    }

    /// A scroll of (`dx`, `dy`) notches; positive `dy` scrolls up, as Android's
    /// vertical scroll axis does.
    pub fn scroll(x: i32, y: i32, size: (u32, u32), dx: f32, dy: f32) -> Vec<u8> {
        let mut m = vec![3];
        position(&mut m, x, y, size);
        // Fixed point over [-1, 1]; the server multiplies by 16.
        let fixed = |v: f32| ((v / 16.0).clamp(-1.0, 1.0) * 32767.0) as i16;
        m.extend_from_slice(&fixed(dx).to_be_bytes());
        m.extend_from_slice(&fixed(dy).to_be_bytes());
        m.extend_from_slice(&0u32.to_be_bytes());
        m
    }

    /// One key event: `down` or up.
    pub fn key(down: bool, keycode: u32) -> Vec<u8> {
        let mut m = vec![0, if down { 0 } else { 1 }];
        m.extend_from_slice(&keycode.to_be_bytes());
        m.extend_from_slice(&0u32.to_be_bytes()); // repeat
        m.extend_from_slice(&0u32.to_be_bytes()); // meta state
        m
    }

    /// Text typed through the phone's key map: ASCII and what its keyboard
    /// layout can produce, at most 300 bytes.
    pub fn text(text: &str) -> Vec<u8> {
        let mut m = vec![1];
        m.extend_from_slice(&(text.len() as u32).to_be_bytes());
        m.extend_from_slice(text.as_bytes());
        m
    }

    /// Put `text` on the phone's clipboard and paste it into the focused
    /// field: how anything a key map cannot type gets there.
    pub fn paste(sequence: u64, text: &str) -> Vec<u8> {
        let mut m = vec![9];
        m.extend_from_slice(&sequence.to_be_bytes());
        m.push(1);
        m.extend_from_slice(&(text.len() as u32).to_be_bytes());
        m.extend_from_slice(text.as_bytes());
        m
    }

    fn position(m: &mut Vec<u8>, x: i32, y: i32, (w, h): (u32, u32)) {
        m.extend_from_slice(&x.to_be_bytes());
        m.extend_from_slice(&y.to_be_bytes());
        m.extend_from_slice(&(w.min(u16::MAX as u32) as u16).to_be_bytes());
        m.extend_from_slice(&(h.min(u16::MAX as u32) as u16).to_be_bytes());
    }

    /// Android keycodes for the keys a viewer has buttons for.
    pub fn keycode(name: &str) -> Option<u32> {
        Some(match name {
            "back" | "Escape" => 4,
            "home" | "Home" => 3,
            "recents" => 187,
            "Enter" => 66,
            "Backspace" => 67,
            "Delete" => 112,
            "Tab" => 61,
            "ArrowUp" => 19,
            "ArrowDown" => 20,
            "ArrowLeft" => 21,
            "ArrowRight" => 22,
            "power" => 26,
            "volume_up" => 24,
            "volume_down" => 25,
            "End" => 123,
            "PageUp" => 92,
            "PageDown" => 93,
            " " => 62,
            _ => return None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headers_as_the_phone_sent_them() {
        // Recorded from a Pixel 2 XL on scrcpy 5.0.1: the session, the
        // codec configuration, the first key frame.
        let session = [0x80, 0, 0, 0, 0, 0, 2, 0x80, 0, 0, 5, 0];
        assert_eq!(
            parse_header(&session),
            Header::Session {
                width: 640,
                height: 1280
            }
        );
        let config = [0x40, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 29];
        assert_eq!(
            parse_header(&config),
            Header::Packet {
                config: true,
                key: false,
                pts: 0,
                size: 29
            }
        );
        let key = [0x20, 0, 0, 0, 0, 0, 0x30, 0x39, 0, 1, 0xb0, 0x56];
        assert_eq!(
            parse_header(&key),
            Header::Packet {
                config: false,
                key: true,
                pts: 12345,
                size: 110678
            }
        );
    }

    #[test]
    fn control_messages_in_scrcpys_layout() {
        // Sizes from ControlMessageReader: type, action, pointer id, x, y,
        // width, height, pressure, action button, buttons.
        let t = msg::touch(msg::DOWN, 100, 200, (640, 1280));
        assert_eq!(t.len(), 1 + 1 + 8 + 4 + 4 + 2 + 2 + 2 + 4 + 4);
        assert_eq!(&t[..2], &[2, 0]);
        assert_eq!(&t[10..14], &100i32.to_be_bytes());
        assert_eq!(&t[18..20], &640u16.to_be_bytes());
        assert_eq!(&t[22..24], &[0xff, 0xff], "pressed");
        assert_eq!(
            msg::key(true, 4),
            [0, 0, 0, 0, 0, 4, 0, 0, 0, 0, 0, 0, 0, 0]
        );
        assert_eq!(msg::text("hi"), [1, 0, 0, 0, 2, b'h', b'i']);
        let p = msg::paste(7, "ü");
        assert_eq!(p[0], 9);
        assert_eq!(p[9], 1, "paste");
        assert_eq!(
            &p[10..14],
            &2u32.to_be_bytes(),
            "length in bytes, not chars"
        );
        let s = msg::scroll(1, 2, (640, 1280), 0.0, -1.0);
        assert_eq!(s.len(), 1 + 12 + 2 + 2 + 4);
    }

    #[test]
    fn control_changes_hands_and_counts() {
        let hub = Hub::new(PathBuf::from("adb"));
        assert_eq!(hub.holder("A"), Holder::Agent);
        assert_eq!(hub.epoch("A"), 0);
        hub.take("A", 5);
        hub.take("A", 5);
        assert_eq!(hub.holder("A"), Holder::Human { viewer: 5 });
        assert_eq!(hub.epoch("A"), 1, "taking twice is one change of hands");
        assert!(hub.release("A").is_some());
        assert!(hub.release("A").is_none());
        assert_eq!(hub.epoch("A"), 2);
        assert_eq!(hub.holder("B"), Holder::Agent);
    }
}
