//! Child processes for Node's suite (`conformance.rs`): the natives
//! `install_node` in lib.rs gives the realm (`__child`, `__childSync`,
//! `__execSync`), running every process locally in the worker's working
//! directory, ungated, on a runtime of the worker's own.
use bruh_core::process_run::{self, Event};
use rquickjs::{Ctx, Function, Value};
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, mpsc};
use std::time::Duration;

/// What the worker loop delivers: a request's answer, or a child's event.
pub(super) enum Message {
    Answer(u32, bool, String),
    Event(u32, Event),
}

type Stdin = Arc<tokio::sync::Mutex<Option<tokio::process::ChildStdin>>>;

struct Shared {
    runtime: tokio::runtime::Runtime,
    cwd: PathBuf,
    sender: mpsc::Sender<Message>,
    receiver: mpsc::Receiver<Message>,
    received: RefCell<VecDeque<Message>>,
    children: RefCell<HashMap<u32, (Stdin, process_run::Spawned)>>,
    next: Cell<u32>,
}

#[derive(Clone)]
pub(super) struct Children(Rc<Shared>);

impl Children {
    /// The next message, waiting at most `wait` for one.
    pub(super) fn next(&self, wait: Duration) -> Option<Message> {
        if let Some(message) = self.0.received.borrow_mut().pop_front() {
            return Some(message);
        }
        if wait.is_zero() {
            return self.0.receiver.try_recv().ok();
        }
        self.0.receiver.recv_timeout(wait).ok()
    }

    fn id(&self) -> u32 {
        let id = self.0.next.get();
        self.0.next.set(id.wrapping_add(1));
        id
    }

    /// Carry out `op` as call `id`; the answer of a synchronous one is
    /// returned, an asynchronous one's is sent.
    fn run(&self, id: u32, op: crate::child::Op, data: Option<Vec<u8>>) -> Option<(bool, String)> {
        use serde_json::json;
        let shared = &self.0;
        match op {
            crate::child::Op::Spawn { request, pipes, .. } => {
                let _entered = shared.runtime.enter();
                Some(
                    match process_run::spawn(&request, pipes, &shared.cwd, None) {
                        Err(errno) => (false, json!({"errno": -errno}).to_string()),
                        Ok(mut spawned) => {
                            let pid = spawned.pid;
                            let stdin = Arc::new(tokio::sync::Mutex::new(spawned.stdin.take()));
                            let mut events = std::mem::replace(
                                &mut spawned.events,
                                tokio::sync::mpsc::channel(1).1,
                            );
                            let sender = shared.sender.clone();
                            shared.runtime.spawn(async move {
                                while let Some(event) = events.recv().await {
                                    let exit = matches!(event, Event::Exit { .. });
                                    let _ = sender.send(Message::Event(id, event));
                                    if exit {
                                        break;
                                    }
                                }
                            });
                            shared.children.borrow_mut().insert(id, (stdin, spawned));
                            (true, json!({"pid": pid, "handle": id}).to_string())
                        }
                    },
                )
            }
            crate::child::Op::Kill { handle, signal } => {
                let killed = shared
                    .children
                    .borrow()
                    .get(&handle)
                    .is_some_and(|(_, spawned)| spawned.signal_group(signal));
                Some(match killed {
                    true => (true, "{}".into()),
                    false => (false, json!({"errno": -libc::ESRCH}).to_string()),
                })
            }
            crate::child::Op::Write { handle } | crate::child::Op::End { handle } => {
                let Some(stdin) = shared
                    .children
                    .borrow()
                    .get(&handle)
                    .map(|(stdin, _)| stdin.clone())
                else {
                    return Some((false, json!({"errno": -libc::EBADF}).to_string()));
                };
                let sender = shared.sender.clone();
                shared.runtime.spawn(async move {
                    use tokio::io::AsyncWriteExt;
                    let mut stdin = stdin.lock().await;
                    let (ok, meta) = match (data, stdin.as_mut()) {
                        (Some(data), Some(pipe)) => match pipe.write_all(&data).await {
                            Ok(()) => (true, json!({"count": data.len()})),
                            Err(e) => (
                                false,
                                json!({"errno": -e.raw_os_error().unwrap_or(libc::EPIPE)}),
                            ),
                        },
                        (None, _) => {
                            stdin.take();
                            (true, json!({}))
                        }
                        (Some(_), None) => (false, json!({"errno": -libc::EPIPE})),
                    };
                    let _ = sender.send(Message::Answer(id, ok, meta.to_string()));
                });
                None
            }
        }
    }

    /// A child exited: forget it.
    pub(super) fn exited(&self, handle: u32) {
        self.0.children.borrow_mut().remove(&handle);
    }
}

fn thrown(ctx: &Ctx<'_>, message: String) -> rquickjs::Error {
    rquickjs::Exception::throw_message(ctx, &message)
}

fn bytes(data: &Value<'_>) -> rquickjs::Result<Option<Vec<u8>>> {
    if data.is_undefined() || data.is_null() {
        return Ok(None);
    }
    let array = rquickjs::TypedArray::<u8>::from_value(data.clone())?;
    Ok(Some(
        unsafe { array.as_bytes() }.unwrap_or_default().to_vec(),
    ))
}

pub(super) fn install<'js>(ctx: &Ctx<'js>) -> rquickjs::Result<Children> {
    let (sender, receiver) = mpsc::channel();
    let children = Children(Rc::new(Shared {
        runtime: tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap(),
        cwd: std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/")),
        sender,
        receiver,
        received: RefCell::default(),
        children: RefCell::default(),
        next: Cell::new(1),
    }));
    let globals = ctx.globals();
    let sync = children.clone();
    globals.set(
        "__childSync",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>,
                  request: String,
                  data: rquickjs::function::Opt<Value<'js>>|
                  -> rquickjs::Result<rquickjs::convert::List<(bool, String)>> {
                let op = crate::child::parse(&request).map_err(|e| thrown(&ctx, e))?;
                let data = data.0.as_ref().map(bytes).transpose()?.flatten();
                let id = sync.id();
                match sync.run(id, op, data) {
                    Some(answer) => Ok(rquickjs::convert::List(answer)),
                    // A synchronous write waits for its own answer.
                    None => loop {
                        match sync.0.receiver.recv() {
                            Ok(Message::Answer(done, ok, meta)) if done == id => {
                                break Ok(rquickjs::convert::List((ok, meta)));
                            }
                            Ok(other) => sync.0.received.borrow_mut().push_back(other),
                            Err(_) => break Err(thrown(&ctx, "children closed".into())),
                        }
                    },
                }
            },
        )?,
    )?;
    let asynchronous = children.clone();
    globals.set(
        "__child",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>,
                  request: String,
                  data: rquickjs::function::Opt<Value<'js>>|
                  -> rquickjs::Result<u32> {
                let op = crate::child::parse(&request).map_err(|e| thrown(&ctx, e))?;
                let data = data.0.as_ref().map(bytes).transpose()?.flatten();
                let id = asynchronous.id();
                if let Some((ok, meta)) = asynchronous.run(id, op, data) {
                    let _ = asynchronous.0.sender.send(Message::Answer(id, ok, meta));
                }
                Ok(id)
            },
        )?,
    )?;
    let blocking = children.clone();
    globals.set(
        "__execSync",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>,
                  request: String,
                  input: Value<'js>|
                  -> rquickjs::Result<
                rquickjs::convert::List<(
                    bool,
                    String,
                    rquickjs::ArrayBuffer<'js>,
                    rquickjs::ArrayBuffer<'js>,
                )>,
            > {
                let (_, request) = crate::node::Call::parse(&request, bytes(&input)?, 1 << 30)
                    .map_err(|e| thrown(&ctx, e))?;
                let output =
                    blocking
                        .0
                        .runtime
                        .block_on(process_run::run(request, &blocking.0.cwd, None));
                Ok(rquickjs::convert::List((
                    true,
                    crate::node::meta(&output),
                    rquickjs::ArrayBuffer::new_copy(ctx.clone(), output.stdout)?,
                    rquickjs::ArrayBuffer::new_copy(ctx.clone(), output.stderr)?,
                )))
            },
        )?,
    )?;
    Ok(children)
}
