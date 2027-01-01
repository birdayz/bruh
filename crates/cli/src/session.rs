use std::{
    collections::BTreeMap,
    ffi::OsString,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use bruh_core::{
    messaging::{Kind, Outcome, OutcomeStatus, Receipt, SessionMessenger},
    session_store::{SessionQuery, SessionStore},
};
use bruh_web::session_messaging::Directory;
use serde::Serialize;

const USAGE: &str = "\
Usage:
  bruh session list [--json]
  bruh session send <id-or-name> <message> [--request|--wait] [--json]
  bruh session wait <request-id> [--json]
  bruh session atif <journal> [--out <path>]

Options:
      --storage <backend>  sqlite-jsonl (default) | jsonl
      --json               Emit one JSON result on stdout
      --request            Request the final reply, without waiting
      --wait               Request and wait for this message's final reply
      --timeout-ms <N>     Limit waiting only; the recipient keeps working
      --out <path>         atif: write the trajectory there (atomically), not stdout
  -h, --help               Show this help

Send queues a note by default, not human input or a plugin command.
Use an exact session id or unique exact name from `bruh session list`.
A queued receipt is not a read receipt. Waits observe only the named request.
Timeout, Ctrl-C or disconnect detaches the waiter; it never stops the recipient.
The queued receipt is printed on stderr before waiting so it can be waited on later.
JSON uses snake_case: request_id identifies receipts and receipt.request_id outcomes.
With --wait, stdout contains only the final outcome, not the queued receipt.
Use `--` before positional arguments that begin with a hyphen.
atif exports a journal file, and the agents it created, as one ATIF
trajectory (Harbor's format), offline and read-only.
";

#[derive(Debug, PartialEq, Eq)]
enum Command {
    List,
    Send {
        target: String,
        message: String,
        request: bool,
        wait: bool,
    },
    Wait {
        request_id: String,
    },
    Atif {
        journal: PathBuf,
        out: Option<PathBuf>,
    },
    Help,
}

struct Args {
    command: Command,
    storage: crate::Storage,
    json: bool,
    timeout: Option<Duration>,
}

impl Args {
    fn parse(args: impl IntoIterator<Item = OsString>) -> Result<Self> {
        let mut args = args.into_iter();
        let mut positional = Vec::new();
        let mut storage = crate::Storage::SqliteJsonl;
        let mut json = false;
        let mut request = false;
        let mut wait = false;
        let mut timeout = None;
        let mut out: Option<PathBuf> = None;
        let mut literal = false;
        while let Some(arg) = args.next() {
            if literal {
                positional.push(
                    arg.into_string()
                        .map_err(|_| anyhow::anyhow!("session arguments must be UTF-8"))?,
                );
                continue;
            }
            let Some(arg) = arg.to_str() else {
                bail!("session arguments must be UTF-8");
            };
            match arg {
                "--" => literal = true,
                "-h" | "--help" => {
                    return Ok(Self {
                        command: Command::Help,
                        storage,
                        json,
                        timeout,
                    });
                }
                "--storage" => {
                    storage = match args.next().context("--storage needs a backend")?.to_str() {
                        Some("jsonl") => crate::Storage::Jsonl,
                        Some("sqlite-jsonl") => crate::Storage::SqliteJsonl,
                        _ => bail!("--storage needs jsonl or sqlite-jsonl"),
                    };
                }
                "--json" => json = true,
                "--out" => {
                    ensure!(out.is_none(), "--out may only be supplied once");
                    out = Some(PathBuf::from(args.next().context("--out needs a path")?));
                }
                "--request" => request = true,
                "--wait" => wait = true,
                "--timeout-ms" => {
                    ensure!(timeout.is_none(), "--timeout-ms may only be supplied once");
                    let millis = args
                        .next()
                        .context("--timeout-ms needs a positive integer")?;
                    let millis: u64 = millis
                        .to_str()
                        .context("--timeout-ms needs a positive integer")?
                        .parse()
                        .context("--timeout-ms needs a positive integer")?;
                    ensure!(millis > 0, "--timeout-ms must be positive");
                    timeout = Some(Duration::from_millis(millis));
                }
                option if option.starts_with('-') => bail!("unknown session option `{option}`"),
                value => positional.push(value.to_owned()),
            }
        }
        let command = match positional.as_slice() {
            [command] if command == "list" => {
                ensure!(
                    !request && !wait && timeout.is_none(),
                    "list does not accept --request, --wait or --timeout-ms"
                );
                Command::List
            }
            [command, target, message] if command == "send" => {
                ensure!(!target.trim().is_empty(), "session target cannot be empty");
                ensure!(
                    !message.trim().is_empty(),
                    "session message cannot be empty"
                );
                ensure!(
                    timeout.is_none() || wait,
                    "--timeout-ms requires --wait or session wait"
                );
                Command::Send {
                    target: target.clone(),
                    message: message.clone(),
                    request: request || wait,
                    wait,
                }
            }
            [command, request_id] if command == "wait" => {
                ensure!(
                    !request && !wait,
                    "session wait does not accept --request or --wait"
                );
                ensure!(!request_id.trim().is_empty(), "request id cannot be empty");
                Command::Wait {
                    request_id: request_id.clone(),
                }
            }
            [command, journal] if command == "atif" => {
                ensure!(
                    !request && !wait && !json && timeout.is_none(),
                    "session atif accepts only --out"
                );
                Command::Atif {
                    journal: PathBuf::from(journal),
                    out: out.take(),
                }
            }
            _ => bail!("{USAGE}"),
        };
        ensure!(out.is_none(), "--out is only for session atif");
        Ok(Self {
            command,
            storage,
            json,
            timeout,
        })
    }
}

#[derive(Clone, Debug, Serialize)]
struct Entry {
    id: String,
    name: Option<String>,
    path: Option<PathBuf>,
    cwd: Option<String>,
    online: bool,
}

fn journal_identity(path: &Path) -> PathBuf {
    match (path.parent(), path.file_name()) {
        (Some(parent), Some(name)) => parent
            .canonicalize()
            .map_or_else(|_| path.to_path_buf(), |parent| parent.join(name)),
        _ => path.to_path_buf(),
    }
}

fn catalog(store: &dyn SessionStore, directory: &Directory) -> Result<Vec<Entry>> {
    for diagnostic in store.reconcile()? {
        eprintln!(
            "session catalog: {}",
            crate::render::diagnostic_text(&diagnostic)
        );
    }
    let mut journals = BTreeMap::<PathBuf, (bool, Entry)>::new();
    let mut after = None;
    loop {
        let page = store.list(&SessionQuery {
            project: None,
            after,
            limit: 100,
        })?;
        for session in page.sessions {
            let path = journal_identity(&session.path);
            let canonical = session.path == path;
            let entry = Entry {
                id: path
                    .file_stem()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned(),
                name: session.name,
                path: Some(path.clone()),
                cwd: Some(session.meta.cwd),
                online: false,
            };
            if let Some((known_canonical, known)) = journals.get_mut(&path) {
                if canonical && !*known_canonical {
                    *known_canonical = true;
                    *known = entry;
                }
            } else {
                journals.insert(path, (canonical, entry));
            }
        }
        after = page.next;
        if after.is_none() {
            break;
        }
    }
    let mut entries: Vec<Entry> = journals.into_values().map(|(_, entry)| entry).collect();
    for owner in directory.owners()? {
        let path = owner.identity.session.as_deref().map(journal_identity);
        if let Some(entry) = entries.iter_mut().find(|entry| entry.path == path) {
            entry.online = true;
        } else {
            entries.push(Entry {
                id: owner.id,
                name: None,
                path,
                cwd: None,
                online: true,
            });
        }
    }
    entries.sort_by(|a, b| a.id.cmp(&b.id).then(a.path.cmp(&b.path)));
    Ok(entries)
}

fn resolve<'a>(entries: &'a [Entry], target: &str) -> Result<&'a Entry> {
    let path = Path::new(target)
        .is_absolute()
        .then(|| journal_identity(Path::new(target)));
    let candidates: Vec<_> = entries
        .iter()
        .filter(|entry| {
            entry.id == target
                || entry.name.as_deref() == Some(target)
                || path
                    .as_ref()
                    .is_some_and(|path| entry.path.as_ref() == Some(path))
        })
        .collect();
    match candidates.as_slice() {
        [] => bail!(
            "unknown session `{}`; use `bruh session list`",
            crate::render::diagnostic_text(target)
        ),
        [entry] => {
            ensure!(
                entry.online,
                "session `{}` is offline; messages cannot resume or reopen it",
                crate::render::diagnostic_text(&entry.id)
            );
            Ok(entry)
        }
        _ => bail!(
            "ambiguous session `{}`; use its exact journal path from `bruh session list --json`",
            crate::render::diagnostic_text(target)
        ),
    }
}

fn print_receipt(receipt: &Receipt, json: bool) -> Result<()> {
    if json {
        println!("{}", serde_json::to_string(receipt)?);
    } else {
        println!(
            "queued {}",
            crate::render::diagnostic_text(&receipt.request_id)
        );
    }
    Ok(())
}

async fn await_outcome(
    messenger: &dyn SessionMessenger,
    request_id: &str,
    timeout: Option<Duration>,
) -> Result<Outcome> {
    let mut signals = crate::lifecycle::Signals::install()?;
    let wait = async {
        match timeout {
            Some(timeout) => tokio::time::timeout(timeout, messenger.wait(request_id)).await.with_context(|| format!("wait timed out; request {request_id} is still owned by its recipient; use `bruh session wait {request_id}`"))?,
            None => messenger.wait(request_id).await,
        }.map_err(anyhow::Error::msg)
    };
    tokio::pin!(wait);
    if let std::task::Poll::Ready(result) = futures_util::poll!(&mut wait) {
        return result;
    }
    eprintln!("waiting {}", crate::render::diagnostic_text(request_id));
    tokio::select! {
        result = &mut wait => result,
        signal = signals.recv() => {
            crate::lifecycle::record(signal);
            bail!("wait detached; request {request_id} was not stopped; use `bruh session wait {request_id}`");
        }
    }
}

fn print_outcome(outcome: &Outcome, json: bool) -> Result<()> {
    if json {
        println!("{}", serde_json::to_string(outcome)?);
    } else if outcome.receipt.kind == Kind::Note && outcome.status == OutcomeStatus::Completed {
        println!("Note accepted.");
    } else {
        println!("{}", crate::render::diagnostic_text(&outcome.text));
    }
    ensure!(
        outcome.status == OutcomeStatus::Completed,
        "{} {} ended {:?}",
        match outcome.receipt.kind {
            Kind::Note => "note",
            Kind::Request => "request",
        },
        outcome.receipt.request_id,
        outcome.status
    );
    Ok(())
}

pub(crate) async fn run(args: impl IntoIterator<Item = OsString>) -> Result<()> {
    let args = Args::parse(args)?;
    if args.command == Command::Help {
        print!("{USAGE}");
        return Ok(());
    }
    if let Command::Atif { journal, out } = &args.command {
        return crate::atif::emit(journal, out.as_deref(), &mut std::io::stdout().lock());
    }
    let directory = Directory::new(crate::default_sessions_dir())?;
    let messenger = directory.external();
    if let Command::Wait { request_id } = &args.command {
        return print_outcome(
            &await_outcome(&messenger, request_id, args.timeout).await?,
            args.json,
        );
    }
    let storage = args.storage;
    let directory_for_catalog = directory.clone();
    let entries = tokio::task::spawn_blocking(move || {
        let root = crate::default_sessions_dir()
            .parent()
            .context("session directory has no parent")?
            .to_path_buf();
        let store = storage.open(&root, None)?;
        catalog(&*store, &directory_for_catalog)
    })
    .await??;
    match args.command {
        Command::List => {
            if args.json {
                println!("{}", serde_json::to_string(&entries)?);
            } else {
                println!("ID\tSTATE\tNAME\tDIRECTORY");
                for entry in entries {
                    println!(
                        "{}\t{}\t{}\t{}",
                        crate::render::diagnostic_text(&entry.id),
                        if entry.online { "online" } else { "offline" },
                        crate::render::diagnostic_text(entry.name.as_deref().unwrap_or("-")),
                        crate::render::diagnostic_text(entry.cwd.as_deref().unwrap_or("-"))
                    );
                }
            }
        }
        Command::Send {
            target,
            message,
            request,
            wait,
        } => {
            let target = resolve(&entries, &target)?;
            let id = target.path.as_ref().map_or_else(
                || target.id.clone(),
                |path| path.to_string_lossy().into_owned(),
            );
            let request_id = uuid::Uuid::new_v4().to_string();
            if request {
                eprintln!("request_id {request_id}");
            }
            let receipt = messenger.send_with_id(&request_id, &id, &message, request).await.with_context(|| format!("send failed for request {request_id}; if admission was uncertain, inspect it with `bruh session wait {request_id}`; do not resend automatically"))?;
            if wait {
                eprintln!("queued {}", serde_json::to_string(&receipt)?);
                print_outcome(
                    &await_outcome(&messenger, &receipt.request_id, args.timeout).await?,
                    args.json,
                )?;
            } else {
                print_receipt(&receipt, args.json)?;
            }
        }
        Command::Wait { .. } | Command::Atif { .. } | Command::Help => unreachable!(),
    }
    Ok(())
}

const REGISTRATION_RETRY_INITIAL: Duration = Duration::from_millis(100);
const REGISTRATION_RETRY_MAX: Duration = Duration::from_secs(5);

pub(crate) struct Owner {
    scope: bruh_web::session_messaging::Scope,
    messenger: Arc<dyn SessionMessenger>,
    registration: Arc<Mutex<Option<bruh_web::session_messaging::Registration>>>,
    monitor: tokio::task::JoinHandle<()>,
}

impl Owner {
    pub(crate) async fn start(
        inbox: bruh_core::inbox::Inbox,
        notice: Arc<dyn Fn(String) + Send + Sync>,
    ) -> Result<Option<Self>> {
        if inbox.snapshot().session_path.is_none() {
            return Ok(None);
        }
        let directory = Directory::new(crate::default_sessions_dir())?;
        if !directory.supports(inbox.recipient().identity()) {
            return Ok(None);
        }
        Self::start_in(inbox, directory, notice).await.map(Some)
    }

    async fn start_in(
        inbox: bruh_core::inbox::Inbox,
        directory: Directory,
        notice: Arc<dyn Fn(String) + Send + Sync>,
    ) -> Result<Self> {
        let mut changes = inbox.subscribe_changes();
        let recipient = inbox.recipient();
        let identity = recipient.identity().clone();
        let scope = directory.scope(inbox.clone());
        let registration = directory.register(recipient).await?;
        let messenger: Arc<dyn SessionMessenger> = Arc::new(scope.grant()?);
        let registration = Arc::new(Mutex::new(Some(registration)));
        let active = registration.clone();
        let authority = messenger.clone();
        let monitor = tokio::spawn(async move {
            let mut registered = Some(identity);
            let mut failed = None;
            let mut retry_at = None;
            let mut backoff = REGISTRATION_RETRY_INITIAL;
            loop {
                tokio::select! {
                    changed = changes.changed() => if changed.is_err() { return; },
                    _ = async { tokio::time::sleep_until(retry_at.unwrap()).await },
                        if retry_at.is_some() => {},
                }
                let recipient = inbox.recipient();
                let identity = recipient.identity().clone();
                let valid = recipient.validate().is_ok();
                if registered.as_ref() == Some(&identity) && valid {
                    continue;
                }
                if registered.take().is_some() {
                    drop(active.lock().unwrap().take());
                }
                if !valid || !directory.supports(&identity) {
                    failed = None;
                    retry_at = None;
                    backoff = REGISTRATION_RETRY_INITIAL;
                    continue;
                }
                if failed.as_ref() != Some(&identity) {
                    retry_at = None;
                    backoff = REGISTRATION_RETRY_INITIAL;
                }
                if retry_at.is_some_and(|deadline| tokio::time::Instant::now() < deadline) {
                    continue;
                }
                if authority.snapshot().is_none() {
                    return;
                }
                let result = directory.register(recipient).await;
                let current = inbox.recipient();
                if current.identity() != &identity
                    || current.validate().is_err()
                    || !directory.supports(current.identity())
                {
                    drop(result);
                    failed = None;
                    retry_at = None;
                    backoff = REGISTRATION_RETRY_INITIAL;
                    continue;
                }
                if authority.snapshot().is_none() {
                    drop(result);
                    return;
                }
                match result {
                    Ok(registration) => {
                        *active.lock().unwrap() = Some(registration);
                        registered = Some(identity);
                        failed = None;
                        retry_at = None;
                        backoff = REGISTRATION_RETRY_INITIAL;
                    }
                    Err(error) => {
                        if failed.as_ref() != Some(&identity) {
                            notice(format!("session messaging unavailable: {error:#}"));
                        }
                        failed = Some(identity);
                        retry_at = Some(tokio::time::Instant::now() + backoff);
                        backoff = backoff.saturating_mul(2).min(REGISTRATION_RETRY_MAX);
                    }
                }
            }
        });
        Ok(Self {
            scope,
            messenger,
            registration,
            monitor,
        })
    }

    pub(crate) fn messenger(&self) -> Arc<dyn SessionMessenger> {
        self.messenger.clone()
    }
}

impl Drop for Owner {
    fn drop(&mut self) {
        self.scope.revoke();
        self.monitor.abort();
        drop(self.registration.lock().unwrap().take());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Args> {
        Args::parse(args.iter().map(OsString::from))
    }

    #[cfg(unix)]
    fn registration_agent(
        home: &Path,
        store: &dyn SessionStore,
        name: &str,
        steps: serde_json::Value,
    ) -> bruh_core::Agent {
        let provider = bruh_core::mock::Mock::new(
            serde_json::from_value(serde_json::json!({"steps":steps})).unwrap(),
        );
        let meta = bruh_core::session::Meta {
            provider: bruh_core::provider::ProviderId::default_instance("mock"),
            model: "mock-1".into(),
            cwd: home.display().to_string(),
        };
        bruh_core::Agent::new(
            Arc::new(provider),
            bruh_core::Registry::new(),
            bruh_core::tool::ToolCtx {
                cwd: home.to_path_buf(),
            },
        )
        .with_session(
            store
                .create(&home.join(format!("sessions/{name}.jsonl")), &meta)
                .unwrap(),
        )
    }

    #[cfg(unix)]
    fn hold_registration_lease(home: &Path, name: &str) -> std::fs::File {
        use std::os::unix::fs::OpenOptionsExt as _;

        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(home.join(format!("sessions/.messaging/owners/{name}.lock")))
            .unwrap();
        file.lock().unwrap();
        file
    }

    #[cfg(unix)]
    async fn registration_published(
        directory: &Directory,
        expected: &bruh_core::messaging::Identity,
    ) {
        tokio::time::timeout(REGISTRATION_RETRY_MAX + Duration::from_secs(1), async {
            loop {
                if directory
                    .owners()
                    .unwrap()
                    .iter()
                    .any(|owner| &owner.identity == expected)
                {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("replacement registration did not recover without another inbox change");
    }

    #[tokio::test(start_paused = true)]
    #[cfg(unix)]
    async fn replacement_registration_retries_lease_failure_without_another_inbox_change() {
        let home = tempfile::Builder::new()
            .prefix("bm-retry-")
            .tempdir()
            .unwrap();
        let store = bruh_session_store::JsonlStore::new(home.path()).unwrap();
        let directory = Directory::new(home.path().join("sessions")).unwrap();
        let mut agent = registration_agent(home.path(), &store, "first", serde_json::json!([]));
        let meta = store.metadata(agent.session_path().unwrap()).unwrap().meta;
        let (notice, mut notices) = tokio::sync::mpsc::unbounded_channel();
        let owner = Owner::start_in(
            agent.inbox(),
            directory.clone(),
            Arc::new(move |message| {
                notice.send(message).unwrap();
            }),
        )
        .await
        .unwrap();
        let messenger = owner.messenger();
        let previous = messenger.snapshot().unwrap();
        let lease = hold_registration_lease(home.path(), "second");
        let path = home.path().join("sessions/second.jsonl");
        agent
            .switch_session(Vec::new(), store.create(&path, &meta).unwrap())
            .unwrap();
        let identity = agent.inbox().recipient().identity().clone();
        let failure = tokio::time::timeout(Duration::from_secs(1), notices.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(
            failure.contains("this session already has a messaging owner"),
            "{failure}"
        );
        assert!(owner.registration.lock().unwrap().is_none());
        let captured = messenger
            .snapshot()
            .expect("supported replacement keeps a live source scope");
        assert!(previous.snapshot().is_none());
        tokio::time::advance(REGISTRATION_RETRY_INITIAL).await;
        tokio::time::sleep(Duration::from_millis(1)).await;
        assert!(owner.registration.lock().unwrap().is_none());
        assert!(
            notices.try_recv().is_err(),
            "one failed generation must not spam retry notices"
        );
        lease.unlock().unwrap();
        drop(lease);
        registration_published(&directory, &identity).await;
        assert!(owner.registration.lock().unwrap().is_some());
        assert!(
            store.open(&path).is_err(),
            "registration retries must not open another journal writer"
        );
        assert!(previous.snapshot().is_none());
        tokio::time::resume();
        let mut target = registration_agent(
            home.path(),
            &store,
            "target",
            serde_json::json!([
                {"text":"native reply after registration recovery"}
            ]),
        );
        let target_registration = directory
            .register(target.inbox().recipient())
            .await
            .unwrap();
        assert!(
            previous
                .send("target", "stale native request", true)
                .await
                .is_err()
        );
        assert!(target.inbox().is_empty());
        let receipt = tokio::time::timeout(
            Duration::from_secs(5),
            captured.send("target", "native after retry", true),
        )
        .await
        .unwrap()
        .unwrap();
        let (events, _news) = bruh_core::event::channel();
        assert!(target.run_pending(&events).await.unwrap());
        let answer =
            tokio::time::timeout(Duration::from_secs(5), captured.wait(&receipt.request_id))
                .await
                .unwrap()
                .unwrap();
        assert_eq!(answer.status, OutcomeStatus::Completed);
        assert_eq!(answer.text, "native reply after registration recovery");
        assert_eq!(
            target
                .items()
                .iter()
                .filter(|item| {
                    matches!(
                        item,
                        bruh_core::Item::Message {
                            role: bruh_core::Role::User,
                            origin: Some(bruh_core::item::MessageOrigin::Agent),
                            text,
                            ..
                        } if text.contains("native after retry")
                    )
                })
                .count(),
            1
        );
        drop(target_registration);
        drop(owner);
    }

    #[tokio::test(start_paused = true)]
    #[cfg(unix)]
    async fn registration_retries_follow_replacement_and_stop_when_owner_drops() {
        let home = tempfile::Builder::new()
            .prefix("bm-retry-")
            .tempdir()
            .unwrap();
        let store = bruh_session_store::JsonlStore::new(home.path()).unwrap();
        let directory = Directory::new(home.path().join("sessions")).unwrap();
        let mut agent = registration_agent(home.path(), &store, "first", serde_json::json!([]));
        let meta = store.metadata(agent.session_path().unwrap()).unwrap().meta;
        let (notice, mut notices) = tokio::sync::mpsc::unbounded_channel();
        let owner = Owner::start_in(
            agent.inbox(),
            directory.clone(),
            Arc::new(move |message| {
                notice.send(message).unwrap();
            }),
        )
        .await
        .unwrap();
        let messenger = owner.messenger();
        let lease = hold_registration_lease(home.path(), "second");
        agent
            .switch_session(
                Vec::new(),
                store
                    .create(&home.path().join("sessions/second.jsonl"), &meta)
                    .unwrap(),
            )
            .unwrap();
        let failure = tokio::time::timeout(Duration::from_secs(1), notices.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(failure.contains("this session already has a messaging owner"));
        let abandoned = messenger.snapshot().unwrap();
        agent
            .switch_session(
                Vec::new(),
                store
                    .create(&home.path().join("sessions/third.jsonl"), &meta)
                    .unwrap(),
            )
            .unwrap();
        let third = agent.inbox().recipient().identity().clone();
        registration_published(&directory, &third).await;
        lease.unlock().unwrap();
        drop(lease);
        tokio::time::advance(REGISTRATION_RETRY_MAX * 2).await;
        tokio::time::sleep(Duration::from_millis(1)).await;
        let owners = directory.owners().unwrap();
        assert_eq!(owners.len(), 1);
        assert_eq!(owners[0].identity, third);
        assert!(messenger.snapshot().is_some());
        assert!(abandoned.snapshot().is_none());
        assert!(
            notices.try_recv().is_err(),
            "superseded retry must not keep reporting failures"
        );
        agent
            .switch_session(
                Vec::new(),
                store
                    .create(&home.path().join("outside.jsonl"), &meta)
                    .unwrap(),
            )
            .unwrap();
        tokio::time::advance(REGISTRATION_RETRY_MAX * 2).await;
        tokio::time::sleep(Duration::from_millis(1)).await;
        assert!(directory.owners().unwrap().is_empty());
        assert!(owner.registration.lock().unwrap().is_none());
        assert!(
            !owner.monitor.is_finished(),
            "an unsupported generation does not end the persistent owner scope"
        );
        assert!(messenger.snapshot().is_none());
        let lease = hold_registration_lease(home.path(), "fourth");
        agent
            .switch_session(
                Vec::new(),
                store
                    .create(&home.path().join("sessions/fourth.jsonl"), &meta)
                    .unwrap(),
            )
            .unwrap();
        let failure = tokio::time::timeout(Duration::from_secs(1), notices.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(failure.contains("this session already has a messaging owner"));
        let pending = messenger.snapshot().unwrap();
        assert!(owner.registration.lock().unwrap().is_none());
        drop(owner);
        lease.unlock().unwrap();
        drop(lease);
        tokio::time::advance(REGISTRATION_RETRY_MAX * 2).await;
        tokio::time::sleep(Duration::from_millis(1)).await;
        assert!(directory.owners().unwrap().is_empty());
        assert!(
            !home
                .path()
                .join("sessions/.messaging/owners/fourth.json")
                .exists()
        );
        assert!(messenger.snapshot().is_none());
        assert!(pending.snapshot().is_none());
    }

    #[tokio::test]
    async fn registration_follows_session_replacement_and_drop_revokes_it() {
        let home = tempfile::Builder::new().prefix("bm-").tempdir().unwrap();
        let store = bruh_session_store::JsonlStore::new(home.path()).unwrap();
        let directory = Directory::new(home.path().join("sessions")).unwrap();
        let meta = bruh_core::session::Meta {
            provider: bruh_core::provider::ProviderId::default_instance("mock"),
            model: "mock-1".into(),
            cwd: home.path().display().to_string(),
        };
        let provider = bruh_core::mock::Mock::new(
            serde_json::from_value(serde_json::json!({"steps":[]})).unwrap(),
        );
        let mut agent = bruh_core::Agent::new(
            Arc::new(provider),
            bruh_core::Registry::new(),
            bruh_core::tool::ToolCtx {
                cwd: home.path().to_path_buf(),
            },
        )
        .with_session(
            store
                .create(&home.path().join("sessions/first.jsonl"), &meta)
                .unwrap(),
        );
        let owner = Owner::start_in(
            agent.inbox(),
            directory.clone(),
            Arc::new(|message| panic!("{message}")),
        )
        .await
        .unwrap();
        let messenger = owner.messenger();
        let previous = messenger.snapshot().unwrap();
        assert_eq!(directory.owners().unwrap()[0].id, "first");
        agent.inbox().recipient().revoke();
        tokio::time::timeout(Duration::from_secs(3), async {
            while !directory.owners().unwrap().is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("revoked recipient retained its registration");
        assert!(
            messenger.snapshot().is_none(),
            "revoked recipients have no grant"
        );
        let next = store
            .create(&home.path().join("sessions/second.jsonl"), &meta)
            .unwrap();
        agent.switch_session(Vec::new(), next).unwrap();
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let owners = directory.owners().unwrap();
                if owners.len() == 1 && owners[0].id == "second" {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("replacement registration was not published");
        assert!(
            previous
                .send("second", "stale source", false)
                .await
                .is_err()
        );
        assert!(
            messenger.snapshot().is_some(),
            "new invocations get the new source grant"
        );
        let outside = store
            .create(&home.path().join("outside.jsonl"), &meta)
            .unwrap();
        agent.switch_session(Vec::new(), outside).unwrap();
        assert!(
            messenger.snapshot().is_none(),
            "unsupported generations have no grant"
        );
        tokio::time::timeout(Duration::from_secs(3), async {
            while !directory.owners().unwrap().is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("unsupported generation retained its registration");
        let next = store
            .create(&home.path().join("sessions/third.jsonl"), &meta)
            .unwrap();
        agent.switch_session(Vec::new(), next).unwrap();
        let pending = messenger
            .snapshot()
            .expect("a live supported scope can await publication");
        drop(owner);
        assert!(directory.owners().unwrap().is_empty());
        assert!(
            messenger.snapshot().is_none(),
            "owner revocation cannot refresh authority"
        );
        assert!(
            pending.snapshot().is_none(),
            "captured scopes revoke with their owner"
        );
        assert!(
            pending
                .send("third", "revoked source", false)
                .await
                .is_err()
        );
    }

    #[test]
    #[cfg(unix)]
    fn catalog_journal_identity_resolves_directory_aliases_not_journal_symlinks() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("journals");
        std::fs::create_dir(&directory).unwrap();
        let alias = root.path().join("alias");
        symlink(&directory, &alias).unwrap();
        let journal = directory.join("session.jsonl");
        std::fs::write(&journal, "journal").unwrap();
        assert_eq!(journal_identity(&alias.join("session.jsonl")), journal);
        let file_link = directory.join("linked.jsonl");
        symlink(&journal, &file_link).unwrap();
        assert_eq!(journal_identity(&alias.join("linked.jsonl")), file_link);
        assert_ne!(journal_identity(&file_link), journal);
        let missing = root.path().join("missing/offline.jsonl");
        assert_eq!(journal_identity(&missing), missing);
    }

    #[test]
    fn atif_takes_a_journal_and_an_optional_out_and_nothing_else() {
        assert_eq!(
            parse(&["atif", "j.jsonl"]).unwrap().command,
            Command::Atif {
                journal: "j.jsonl".into(),
                out: None
            }
        );
        assert_eq!(
            parse(&["atif", "j.jsonl", "--out", "t.json"])
                .unwrap()
                .command,
            Command::Atif {
                journal: "j.jsonl".into(),
                out: Some("t.json".into())
            }
        );
        for bad in [
            vec!["atif"],
            vec!["atif", "j", "--json"],
            vec!["atif", "j", "--wait"],
            vec!["atif", "j", "--out"],
            vec!["atif", "j", "--out", "a", "--out", "b"],
            vec!["list", "--out", "x"],
        ] {
            assert!(parse(&bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn sends_default_to_notes_and_wait_requests_one_reply() {
        assert_eq!(
            parse(&["send", "id", "message"]).unwrap().command,
            Command::Send {
                target: "id".into(),
                message: "message".into(),
                request: false,
                wait: false
            }
        );
        assert_eq!(
            parse(&["send", "id", "message", "--request"])
                .unwrap()
                .command,
            Command::Send {
                target: "id".into(),
                message: "message".into(),
                request: true,
                wait: false
            }
        );
        assert_eq!(
            parse(&["send", "id", "message", "--wait"]).unwrap().command,
            Command::Send {
                target: "id".into(),
                message: "message".into(),
                request: true,
                wait: true
            }
        );
    }

    #[test]
    fn exact_message_bytes_and_literal_hyphens_are_preserved() {
        let message = "  request\nwith trailing spaces  \n";
        assert!(
            matches!(parse(&["send", "id", message]).unwrap().command, Command::Send { message: actual, .. } if actual == message)
        );
        assert!(
            matches!(parse(&["send", "--", "id", "--help"]).unwrap().command, Command::Send { message, .. } if message == "--help")
        );
    }

    #[test]
    fn refuses_invalid_shapes_and_waiter_timeouts_on_queue_only_send() {
        for args in [
            vec![],
            vec!["send", "id"],
            vec!["send", "id", " "],
            vec!["list", "extra"],
            vec!["list", "--wait"],
            vec!["wait", "request", "--request"],
            vec!["send", "id", "message", "--timeout-ms", "1"],
            vec!["wait", "request", "--timeout-ms", "0"],
            vec!["wait", "request", "--timeout-ms", "-1"],
            vec!["wait", "request", "--bogus"],
        ] {
            assert!(parse(&args).is_err(), "{args:?}");
        }
        assert_eq!(
            parse(&["wait", "request", "--timeout-ms", "25"])
                .unwrap()
                .timeout,
            Some(Duration::from_millis(25))
        );
    }

    #[test]
    fn refuses_ambiguous_names_even_when_one_match_is_offline() {
        let entries = vec![
            Entry {
                id: "first".into(),
                name: Some("same".into()),
                path: Some("/sessions/first.jsonl".into()),
                cwd: None,
                online: true,
            },
            Entry {
                id: "second".into(),
                name: Some("same".into()),
                path: Some("/sessions/second.jsonl".into()),
                cwd: None,
                online: false,
            },
        ];
        assert!(
            resolve(&entries, "same")
                .unwrap_err()
                .to_string()
                .contains("ambiguous")
        );
        assert_eq!(resolve(&entries, "first").unwrap().id, "first");
        assert!(
            resolve(&entries, "second")
                .unwrap_err()
                .to_string()
                .contains("offline")
        );
        assert_eq!(
            resolve(&entries, "/sessions/first.jsonl").unwrap().id,
            "first"
        );
        assert!(resolve(&entries, "fir").is_err());
    }
}
