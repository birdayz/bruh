//! Prototype B of a full-screen terminal for bruh: `--renderer
//! fullscreen-iocraft`.
//!
//! The same client of `BruhService` the inline terminal is (RFC 0037): it
//! is handed the connection's `link` handles and reads the protocol's
//! messages, nothing else. It draws on the alternate screen with iocraft:
//! an `App` component whose hooks pump the conversation's news and the
//! terminal's events into a [`model::Model`], and which lays out only the
//! blocks in view each frame.

mod blocks;
mod composer;
mod model;
mod rows;
mod ui;

#[cfg(test)]
mod tests;

use std::io::Write as _;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use base64::Engine as _;
use bruh_tui::link::{self, News};
use bruh_tui::{FinalSession, Options};
use iocraft::prelude::*;
use tokio::sync::{mpsc, oneshot, watch};

use model::{Links, Model, Page};

/// The full-screen terminal on a conversation its own process hosts (RFC
/// 0037): owned, so quitting stops or suspends a running turn.
pub async fn run_embedded(
    start: link::Start,
    root: link::Root,
    opts: Options,
) -> Result<FinalSession> {
    run(start, root, opts, true).await
}

/// The full-screen terminal on a daemon's conversation: quitting detaches.
pub async fn run_attached(start: link::Start, root: link::Root, opts: Options) -> Result<()> {
    run(start, root, opts, false).await.map(|_| ())
}

/// What the pump future takes once: the receivers.
struct Pump {
    news: mpsc::UnboundedReceiver<News>,
    recoveries: Option<mpsc::UnboundedReceiver<link::Recovery>>,
    task_news: mpsc::UnboundedReceiver<bruh_proto::pb::TaskUpdate>,
    earlier: Option<oneshot::Receiver<Vec<bruh_proto::pb::Entry>>>,
    exit: Option<watch::Receiver<Option<bruh_tui::ExitRequest>>>,
    pages: mpsc::UnboundedReceiver<Page>,
    notices: Option<mpsc::UnboundedReceiver<String>>,
}

/// What the components share.
pub struct Shared {
    model: Mutex<Model>,
    pump: Mutex<Option<Pump>>,
    /// Wakes the pump to look again at what is animating: a drag that left
    /// the transcript starts scrolling without any news.
    wake: tokio::sync::Notify,
}

async fn run(
    mut start: link::Start,
    mut root: link::Root,
    mut opts: Options,
    owned: bool,
) -> Result<FinalSession> {
    let news = std::mem::replace(&mut root.news, mpsc::unbounded_channel().1);
    let palette = opts.palette.borrow().clone();
    let daemon = match &opts.daemon {
        Some(probe) if owned => probe().await,
        _ => false,
    };
    let links = Links {
        inbox: start.inbox.clone(),
        commands: start.commands.clone(),
        tasks: start.tasks.clone(),
        connection: start.connection.clone(),
        execution_calls: opts.execution_calls.clone(),
        root: Some(root),
        owned,
        daemon,
    };
    let (model, pages) = Model::new(&start, palette, links);
    let task_news = std::mem::replace(&mut start.task_news, mpsc::unbounded_channel().1);
    let shared = Arc::new(Shared {
        model: Mutex::new(model),
        pump: Mutex::new(Some(Pump {
            news,
            recoveries: start.recoveries.take(),
            task_news,
            earlier: start.earlier.take().map(|earlier| earlier.items),
            exit: opts.exit.take(),
            pages,
            notices: opts.notices.take(),
        })),
        wake: tokio::sync::Notify::new(),
    });

    let result = element!(App(shared: Some(shared.clone())))
        .fullscreen()
        .ignore_ctrl_c()
        .enable_bracketed_paste()
        .await;

    let mut model = shared.model.lock().unwrap();
    let final_session = model.final_session();
    // The transcript's end goes to the normal screen, into native scrollback.
    let rows = std::env::var("BRUH_FULLSCREEN_PRINT_ROWS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(400usize);
    if rows > 0 {
        let width = crossterm_width();
        let blocks = model.tail_blocks(width, rows);
        let mut element = ui::printed(blocks, width);
        let canvas = element.render(Some(width));
        let mut out = std::io::stdout().lock();
        let _ = canvas.write_ansi(&mut out);
        let _ = out.flush();
    }
    // Dropping the root handle stops a running turn the human asked to stop
    // (or detaches); a suspended one was given up above.
    let root = model.links.root.take();
    drop(model);
    drop(root);
    result?;
    Ok(final_session)
}

fn crossterm_width() -> usize {
    crossterm::terminal::size().map_or(80, |(w, _)| w as usize)
}

#[derive(Default, Props)]
pub struct AppProps {
    pub shared: Option<Arc<Shared>>,
}

/// The terminal: hooks in, a frame out.
#[component]
fn App(props: &AppProps, mut hooks: Hooks) -> impl Into<AnyElement<'static>> {
    let shared = props.shared.clone().expect("the app is given its state");
    let (width, height) = hooks.use_terminal_size();
    let mut revision = hooks.use_state(|| 0u64);
    let system = hooks.use_context::<SystemContext>();

    hooks.use_future({
        let shared = shared.clone();
        async move { pump(shared, revision).await }
    });

    hooks.use_terminal_events({
        let shared = shared.clone();
        move |event| {
            let mut model = shared.model.lock().unwrap();
            model.event(event);
            clipboard(&mut model);
            if model.drag_edge != 0 {
                shared.wake.notify_one();
            }
            if model.take_dirty() {
                revision += 1;
            }
        }
    });

    let mut model = shared.model.lock().unwrap();
    let frame = model.frame(width as usize, height as usize);
    if frame.exit {
        system.exit();
    }
    system.set_mouse_capture(frame.mouse);
    // What was queued is about to be on screen: later changes may come.
    model.links.inbox.frame_boundary();
    drop(model);
    ui::screen(frame)
}

/// Put copied text on the clipboard with OSC 52: the terminal's, so it
/// works over ssh too.
fn clipboard(model: &mut Model) {
    for text in model.copied.drain(..) {
        let encoded = base64::engine::general_purpose::STANDARD.encode(text.as_bytes());
        let mut out = std::io::stdout().lock();
        let _ = write!(out, "\x1b]52;c;{encoded}\x07");
        let _ = out.flush();
    }
}

/// The shortest time between two frames the news asks for: 60 a second.
const FRAME: Duration = Duration::from_millis(16);
/// The spinner's pace.
const TICK: Duration = Duration::from_millis(80);

/// The conversation's news, applied to the model and gathered into frames.
async fn pump(shared: Arc<Shared>, mut revision: State<u64>) {
    let Some(mut pump) = shared.pump.lock().unwrap().take() else {
        return;
    };
    let mut last_frame = Instant::now();
    let mut news_open = true;
    loop {
        let animating = shared.model.lock().unwrap().animating();
        let tick = if animating {
            let drag = shared.model.lock().unwrap().drag_edge != 0;
            Some(if drag {
                Duration::from_millis(40)
            } else {
                TICK
            })
        } else {
            None
        };
        tokio::select! {
            news = pump.news.recv(), if news_open => match news {
                Some(news) => shared.model.lock().unwrap().news(news),
                None => news_open = false,
            },
            Some(recovery) = recv(&mut pump.recoveries) => {
                shared.model.lock().unwrap().recover(recovery);
            }
            Some(_) = pump.task_news.recv() => {}
            _ = shared.wake.notified() => {}
            Some(page) = pump.pages.recv() => shared.model.lock().unwrap().page(page),
            Some(notice) = recv(&mut pump.notices) => {
                let mut model = shared.model.lock().unwrap();
                model.message = Some(notice);
                model.mark();
            }
            items = earlier(&mut pump.earlier) => {
                shared.model.lock().unwrap().prepend_history(items);
            }
            Some(request) = next_exit(&mut pump.exit) => {
                shared.model.lock().unwrap().exit_request(request);
            }
            _ = sleep(tick) => {
                let mut model = shared.model.lock().unwrap();
                model.frame = model.frame.wrapping_add(1);
                model.drag_tick();
                model.mark();
            }
        }
        // Gather what else is waiting, and what arrives within the frame.
        let since = last_frame.elapsed();
        if since < FRAME {
            tokio::time::sleep(FRAME - since).await;
        }
        {
            // What else is waiting, within a budget: a flood of news must not
            // keep the next frame from being drawn.
            let budget = Instant::now() + Duration::from_millis(8);
            let mut model = shared.model.lock().unwrap();
            while Instant::now() < budget {
                let Ok(news) = pump.news.try_recv() else {
                    break;
                };
                model.news(news);
            }
            if !model.take_dirty() {
                continue;
            }
        }
        last_frame = Instant::now();
        revision += 1;
    }
}

async fn recv<T>(rx: &mut Option<mpsc::UnboundedReceiver<T>>) -> Option<T> {
    match rx {
        Some(rx) => match rx.recv().await {
            Some(value) => Some(value),
            None => std::future::pending().await,
        },
        None => std::future::pending().await,
    }
}

async fn earlier(
    rx: &mut Option<oneshot::Receiver<Vec<bruh_proto::pb::Entry>>>,
) -> Vec<bruh_proto::pb::Entry> {
    let Some(inner) = rx else {
        return std::future::pending().await;
    };
    let items = inner.await.unwrap_or_default();
    *rx = None;
    items
}

async fn next_exit(
    watch: &mut Option<watch::Receiver<Option<bruh_tui::ExitRequest>>>,
) -> Option<bruh_tui::ExitRequest> {
    let Some(watch) = watch else {
        return std::future::pending().await;
    };
    loop {
        if let Some(request) = *watch.borrow_and_update() {
            return Some(request);
        }
        if watch.changed().await.is_err() {
            return std::future::pending().await;
        }
    }
}

async fn sleep(duration: Option<Duration>) {
    match duration {
        Some(d) => tokio::time::sleep(d).await,
        None => std::future::pending().await,
    }
}
