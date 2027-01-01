use super::*;
use crate::configuration::plugins::ProcessPlugins;
use crate::{Extensions, NativePlugin, ProcessPluginHost, ProviderKind, ProviderSetup};
use bruh_config::{ConfigHub, FileLoader};
use bruh_core::provider::{Request, Response};
use bruh_web::ProviderSetup as _;
use std::sync::Arc;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

/// Its key decides how listing its models goes.
struct Shop {
    kind: &'static str,
    key: Option<String>,
    address: String,
}

#[async_trait]
impl Provider for Shop {
    fn name(&self) -> &str {
        self.kind
    }
    fn default_model(&self) -> &str {
        "small"
    }
    fn ready(&self) -> Result<()> {
        ensure!(
            self.kind == "den" || self.key.is_some(),
            "{}: no key",
            self.kind
        );
        Ok(())
    }
    async fn models(&self) -> Vec<String> {
        match self.key.as_deref() {
            Some("slow") => std::future::pending().await,
            Some("others") => vec!["one".into(), "two".into()],
            Some("other") => vec!["one".into()],
            _ => vec!["big".into(), "small".into()],
        }
    }
    fn catalog_error(&self) -> Option<String> {
        let key = self
            .key
            .as_deref()
            .filter(|key| key.starts_with("sk-bad"))?;
        Some(format!("401: {key} refused by {}", self.address))
    }
    async fn stream(&self, _: Request<'_>, _: &bruh_core::event::EventTx) -> Result<Response> {
        panic!("setup sends no inference request")
    }
}

#[derive(serde::Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
struct Settings {
    token: Option<String>,
    url: Option<String>,
}

struct Kinds {
    calls: Arc<std::sync::Mutex<Vec<bool>>>,
    /// What `den` uses when nobody says otherwise.
    den: &'static str,
}

impl NativePlugin for Kinds {
    fn namespace(&self) -> &str {
        "setup-fixture"
    }
    fn register(&self, host: &mut ProcessPluginHost<'_>) -> Result<()> {
        let den = self.den;
        let build = move |kind: &'static str| {
            move |_: &ProviderId, settings: Settings| {
                Ok(Shop {
                    kind,
                    key: settings.token,
                    address: settings.url.unwrap_or_else(|| den.to_string()),
                })
            }
        };
        let key = |setup: ProviderSetup| setup.key("token", "BRUH_TEST_UNSET_KEY", "https://k");
        let shop = ProviderSetup::new("Shop", "by use", Pay::Key);
        let club = ProviderSetup::new("Club", "by month", Pay::Subscription);
        let server = ProviderSetup::new("Den", "a server", Pay::Server);
        for (kind, setup) in [
            ("den", server.server("url", "BRUH_TEST_UNSET_URL", den)),
            ("shop", shop),
            ("club", club),
        ] {
            let kind = ProviderKind::new(kind, build(kind)).with_setup(key(setup));
            host.register_provider(kind.with_default_instance())?;
        }
        // Its key is in a variable that is always set.
        let home = ProviderKind::new("home", |_: &ProviderId, _: Settings| {
            Ok(Shop {
                kind: "home",
                key: Some("sk-bad".into()),
                address: std::env::var("PATH")?,
            })
        });
        let declared = ProviderSetup::new("Home", "", Pay::Key).key("token", "PATH", "");
        host.register_provider(home.with_setup(declared).with_default_instance())?;
        let calls = self.calls.clone();
        let plain = ProviderKind::new("plain", build("plain"))
            .with_default_instance()
            .with_setup(key(ProviderSetup::default()))
            .with_requirements(move |settings, install| {
                let mut calls = calls.lock().unwrap();
                calls.push(install);
                let attempt = calls.len();
                async move {
                    if settings.url.as_deref() == Some("slow") {
                        return std::future::pending().await;
                    }
                    let secret = settings.token.unwrap_or_default();
                    if settings.url.as_deref() == Some("broken") {
                        bail!("invalid {secret}");
                    }
                    let met = install && attempt > 3;
                    Ok(vec![
                        pb::SetupRequirement {
                            text: "Platform".into(),
                            met: true,
                            ..Default::default()
                        },
                        pb::SetupRequirement {
                            text: format!("Local tool {secret}"),
                            met,
                            installable: !met,
                            action: format!("Download {secret}"),
                            error: if install && !met {
                                format!("failed {secret}")
                            } else {
                                String::new()
                            },
                            ..Default::default()
                        },
                    ])
                }
            });
        host.register_provider(plain)
    }
}

struct Fixture {
    calls: Arc<std::sync::Mutex<Vec<bool>>>,
    dir: tempfile::TempDir,
    setup: Setup,
    live: LiveProviders,
    hub: ConfigHub<Config>,
    _following: super::super::live::Following,
}

impl Fixture {
    async fn new(config: &str, keys: &str, den: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths {
            config: dir.path().join("config.yaml"),
            credentials: dir.path().join("credentials.json"),
        };
        for (path, text) in [(&paths.config, config), (&paths.credentials, keys)] {
            if !text.is_empty() {
                std::fs::write(path, text).unwrap();
            }
        }
        let mut extensions = Extensions::default();
        let den = Box::leak(den.to_string().into_boxed_str());
        let calls = Arc::default();
        extensions
            .register_plugin(Kinds {
                den,
                calls: Arc::clone(&calls),
            })
            .unwrap();
        let mut process = extensions.initialize().unwrap();
        // Never probe the developer’s configured or default loopback server.
        process
            .providers
            .providers
            .retain(|kind| matches!(kind.name(), "den" | "shop" | "club" | "home" | "plain"));
        let process: Arc<ProcessPlugins> = Arc::new(process);
        let startup = bruh_config::load(&paths.config).unwrap();
        let keys = bruh_config::load_keys(&paths.credentials).unwrap();
        let live = LiveProviders::start(process, &startup, Vec::new(), Some(keys)).unwrap();
        let loader = FileLoader::yaml(&paths.config);
        let hub = ConfigHub::start_validated(loader, bruh_config::validate)
            .await
            .unwrap();
        let following = live.clone().follow(hub.handle(), |_| {});
        Self {
            calls,
            setup: Setup::new(live.clone(), hub.handle(), paths),
            live,
            hub,
            dir,
            _following: following,
        }
    }

    async fn save(&self, request: SetupRequest) -> Result<SetupResult> {
        tokio::time::timeout(Duration::from_secs(40), self.setup.save(request))
            .await
            .expect("setup answers")
    }

    async fn saved(&self, request: SetupRequest) -> String {
        match self.save(request).await.unwrap() {
            SetupResult::Saved(saved) => saved.model,
            SetupResult::Problem(problem) => panic!("{}", problem.message),
            SetupResult::ChooseModel(models) => panic!("{:?}", models.models),
        }
    }

    async fn problem(&self, request: SetupRequest) -> String {
        match self.save(request).await.unwrap() {
            SetupResult::Problem(problem) => problem.message,
            _ => panic!("expected a problem"),
        }
    }

    /// Every file setup may write, as it is.
    fn files(&self) -> Vec<(String, String)> {
        let mut files: Vec<_> = std::fs::read_dir(self.dir.path())
            .unwrap()
            .map(|entry| entry.unwrap())
            .map(|entry| (entry.file_name().into_string().unwrap(), entry.path()))
            .filter(|(name, _)| !name.ends_with(".lock"))
            .map(|(name, path)| (name, std::fs::read_to_string(path).unwrap()))
            .collect();
        files.sort();
        files
    }

    /// The key of `kind` the next bruh finds.
    fn stored(&self, kind: &str) -> Option<String> {
        let keys = bruh_config::load_keys(&self.dir.path().join("credentials.json")).unwrap();
        let id = ProviderId::default_instance(kind);
        let mut keys = keys.iter();
        keys.find_map(|(stored, key)| (*stored == id).then(|| key.to_string()))
    }

    fn settings(&self, kind: &str) -> Value {
        let applied = self.live.applied().current();
        let id = ProviderId::default_instance(kind);
        self.live.kinds().settings(&applied, &id).unwrap()
    }
}

fn request(kind: &str) -> SetupRequest {
    SetupRequest {
        provider: ProviderId::default_instance(kind),
        key: None,
        address: None,
        model: None,
        select: true,
        unchecked: false,
    }
}

fn with_key(kind: &str, key: &str) -> SetupRequest {
    SetupRequest {
        key: Some(key.to_string().into()),
        ..request(kind)
    }
}

/// A server on this machine that lists `models`; what it was asked.
async fn server(models: Value) -> (String, tokio::sync::mpsc::UnboundedReceiver<String>) {
    answering("200 OK", models.to_string()).await
}

async fn answering(
    status: &'static str,
    body: String,
) -> (String, tokio::sync::mpsc::UnboundedReceiver<String>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("http://{}/v1", listener.local_addr().unwrap());
    let (asked, requests) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let mut head = vec![0; 4096];
            let read = socket.read(&mut head).await.unwrap_or(0);
            let _ = asked.send(String::from_utf8_lossy(&head[..read]).into_owned());
            let answer = format!(
                "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = socket.write_all(answer.as_bytes()).await;
        }
    });
    (address, requests)
}

const NOWHERE: &str = "http://127.0.0.1:1/v1";

fn rows(list: &pb::GetProviderSetupResponse) -> Vec<(&str, &str, &str)> {
    let fixture = ["den", "shop", "club", "plain"];
    list.providers
        .iter()
        .filter(|row| fixture.contains(&row.id.as_option().unwrap().r#type.as_str()))
        .map(|row| (row.heading.as_str(), row.label.as_str(), row.found.as_str()))
        .collect()
}

#[tokio::test]
async fn checking_requirements_installs_nothing_and_a_dropped_install_releases_the_host() {
    let config = "version: 1\nproviders:\n  plain:\n    default: {}\n    other: {url: slow}\n    broken: {url: broken, token: sentinel}\n";
    let keys = r#"{"version": 1, "keys": {"plain/default": "sentinel"}}"#;
    let fixture = Fixture::new(config, keys, NOWHERE).await;
    let list = fixture.setup.list().await;
    assert!(
        list.providers
            .iter()
            .any(|row| row.label == "plain" && row.requirements)
    );
    assert!(
        list.providers
            .iter()
            .any(|row| row.label == "Shop" && !row.requirements)
    );
    assert!(fixture.calls.lock().unwrap().is_empty());
    let id = ProviderId::default_instance("plain");
    let check = fixture.setup.prepare(id.clone(), false).await.unwrap();
    assert_eq!(*fixture.calls.lock().unwrap(), [false]);
    assert!(check[0].met && !check[1].met && check[1].installable);
    {
        let slow = fixture
            .setup
            .prepare(ProviderId::new("plain", "other"), true);
        tokio::pin!(slow);
        assert!(futures_util::poll!(&mut slow).is_pending());
        assert!(fixture.setup.prepare(id.clone(), true).await.is_err());
    }
    let failed = fixture.setup.prepare(id.clone(), true).await.unwrap();
    assert_eq!(failed[1].error, "failed •••");
    assert!(!format!("{failed:?}").contains("sentinel"));
    let installed = fixture.setup.prepare(id, true).await.unwrap();
    assert!(installed[1].met);
    assert_eq!(*fixture.calls.lock().unwrap(), [false, true, true, true]);
    let error = fixture
        .setup
        .prepare(ProviderId::new("plain", "broken"), false)
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "invalid •••");
    assert!(
        fixture
            .setup
            .prepare(ProviderId::default_instance("shop"), true)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn providers_are_listed_by_how_people_pay_and_what_works_comes_first() {
    let fixture = Fixture::new("", "", NOWHERE).await;
    let list = fixture.setup.list().await;
    assert_eq!(
        rows(&list),
        [
            ("Coding subscription", "Club", ""),
            ("API key", "Shop", ""),
            ("Local or custom server", "Den", ""),
            ("Other", "plain", ""),
        ]
    );
    let home = list.providers.iter().find(|row| row.label == "Home");
    assert_eq!(home.unwrap().found, "key in PATH");
    let problem = fixture.problem(request("home")).await;
    assert_eq!(
        problem, "401: sk-bad refused by •••",
        "nor is the variable's"
    );
    let shop = list
        .providers
        .iter()
        .find(|row| row.label == "Shop")
        .unwrap();
    assert!(!shop.ready && shop.takes_key && shop.address.is_none());
    assert_eq!(
        (shop.key_url.as_str(), shop.problem.as_str()),
        ("https://k", "shop: no key")
    );

    let (address, mut asked) = server(serde_json::json!({"data": [{}, {}, {}]})).await;
    let keys = r#"{"version": 1, "keys": {"shop/default": "k", "den/default": "secret"}}"#;
    let config = "version: 1\nproviders:\n  club:\n    mine: {token: k}\n    other: {}\n";
    let fixture = Fixture::new(config, keys, &address).await;
    let list = fixture.setup.list().await;
    assert_eq!(
        rows(&list),
        [
            ("Ready", "Den", "running, 3 models"),
            ("Ready", "Shop", "stored key"),
            ("Ready", "Club (mine)", "key in config.yaml"),
            ("Coding subscription", "Club (other)", ""),
            ("Other", "plain", ""),
        ]
    );
    let mine = list.providers.iter().find(|row| row.label == "Club (mine)");
    assert!(!mine.unwrap().takes_key, "the key in config.yaml would win");
    // Looking for a server sends it nothing of anyone's.
    let asked = asked.recv().await.unwrap().to_lowercase();
    assert!(asked.starts_with("get /v1/models "), "{asked}");
    assert!(
        !asked.contains("authorization") && !asked.contains("secret"),
        "{asked}"
    );
}

#[tokio::test]
async fn a_checked_key_is_saved_and_used_at_once_without_a_question() {
    let config = "# mine\nversion: 1\n";
    let fixture = Fixture::new(config, "", NOWHERE).await;
    assert_eq!(fixture.saved(with_key("shop", "good")).await, "small");
    assert_eq!(
        fixture.settings("shop"),
        serde_json::json!({"token": "good"})
    );
    let shop = ProviderId::default_instance("shop");
    fixture.live.registry().get(&shop).unwrap().ready().unwrap();
    let selected = fixture.setup.selected().unwrap();
    assert_eq!(
        (&selected.provider, selected.model.as_str()),
        (&shop, "small")
    );
    let files = fixture.files();
    assert_eq!(fixture.stored("shop").as_deref(), Some("good"));
    assert!(files[0].1.starts_with(config), "{files:?}");
    assert!(!files[0].1.contains("good"), "{files:?}");
    assert_eq!(
        fixture.hub.handle().current().value.selection,
        Some(selected)
    );
    // One the picker saves later is the default as well.
    let picked = Selection {
        model: "big".into(),
        ..fixture.setup.selected().unwrap()
    };
    let fixture = Arc::new(fixture);
    let host = fixture.clone();
    let choice = picked.clone();
    tokio::task::spawn_blocking(move || host.setup.save_selection(choice))
        .await
        .unwrap()
        .unwrap();
    fixture.hub.handle().settle().await.unwrap();
    // No intervening default lookup to prime a cache before the next save.
    {
        let pending = fixture.setup.save(with_key("club", "slow"));
        tokio::pin!(pending);
        assert!(futures_util::poll!(&mut pending).is_pending());
        assert_eq!(fixture.setup.selected().as_ref(), Some(&picked));
    }
    assert_eq!(fixture.setup.selected(), Some(picked));
    let files = fixture.files();
    // Replaced, for a conversation that asked for this instance only.
    let again = SetupRequest {
        select: false,
        ..with_key("shop", "other")
    };
    assert_eq!(fixture.saved(again).await, "one", "the only model there is");
    assert_eq!(
        fixture.settings("shop"),
        serde_json::json!({"token": "other"})
    );
    assert_eq!(fixture.stored("shop").as_deref(), Some("other"));
    assert_eq!(fixture.files()[0], files[0], "the selection stays");
}

#[tokio::test]
async fn a_refused_key_writes_nothing_and_is_not_repeated() {
    let fixture = Fixture::new("version: 1\n", "", NOWHERE).await;
    let before = fixture.files();
    let problem = fixture.problem(with_key("shop", "sk-bad-sentinel")).await;
    assert!(problem.starts_with("401: ••• refused"), "{problem}");
    assert_eq!(fixture.problem(with_key("shop", "")).await, "shop: no key");
    assert_eq!(fixture.problem(request("shop")).await, "shop: no key");
    let named = SetupRequest {
        model: Some("big".into()),
        ..with_key("shop", "sk-bad-sentinel")
    };
    let problem = fixture.problem(named).await;
    assert!(
        problem.starts_with("401: "),
        "a named model is no check: {problem}"
    );
    assert_eq!(fixture.files(), before);
    assert!(fixture.setup.selected().is_none());
    assert!(fixture.settings("shop").is_null());
    // Offline, a person may save it all the same.
    let anyway = SetupRequest {
        unchecked: true,
        ..with_key("shop", "sk-bad-sentinel")
    };
    assert_eq!(fixture.saved(anyway).await, "small");
    // Nor is the stored one, when nobody entered it again.
    let problem = fixture.problem(request("shop")).await;
    assert!(problem.starts_with("401: ••• refused"), "{problem}");
}

#[tokio::test]
async fn a_model_is_asked_for_only_when_the_default_is_not_offered() {
    let fixture = Fixture::new("version: 1\n", "", NOWHERE).await;
    let before = fixture.files();
    let SetupResult::ChooseModel(choice) = fixture.save(with_key("shop", "others")).await.unwrap()
    else {
        panic!("expected a choice");
    };
    assert_eq!(choice.models, ["one", "two"]);
    assert_eq!(fixture.files(), before);
    let chosen = SetupRequest {
        model: Some("two".into()),
        ..with_key("shop", "others")
    };
    assert_eq!(fixture.saved(chosen).await, "two");
    assert_eq!(fixture.setup.selected().unwrap().model, "two");
    // A reconnect still checks the catalog but has no choice to make.
    let reconnect = |key| SetupRequest {
        select: false,
        ..with_key("shop", key)
    };
    assert!(
        fixture
            .problem(reconnect("sk-bad"))
            .await
            .starts_with("401:")
    );
    fixture.saved(reconnect("others")).await;
    assert_eq!(fixture.setup.selected().unwrap().model, "two");
}

#[tokio::test]
async fn an_address_is_saved_beside_comments_and_never_gets_the_old_key() {
    let config = "# mine\nversion: 1\nproviders:\n  den: # at home\n    default:\n      url: http://old.example/v1 # slow\n";
    let keys = r#"{"version": 1, "keys": {"den/default": "old"}}"#;
    let fixture = Fixture::new(config, keys, NOWHERE).await;
    let to = |address: &str, key: Option<&str>| SetupRequest {
        address: Some(address.into()),
        key: key.map(|key| key.to_string().into()),
        ..request("den")
    };
    // The one in use, unchanged: the stored key stays.
    fixture.saved(to("http://old.example/v1/", None)).await;
    assert_eq!(fixture.settings("den")["token"], "old");
    assert_eq!(fixture.stored("den").as_deref(), Some("old"));
    let new = "https://new.example/v1";
    fixture.saved(to(new, None)).await;
    assert_eq!(fixture.settings("den"), serde_json::json!({"url": new}));
    assert_eq!(fixture.stored("den"), None);
    fixture.saved(to(new, Some("fresh"))).await;
    assert_eq!(fixture.stored("den").as_deref(), Some("fresh"));
    assert_eq!(
        fixture.settings("den"),
        serde_json::json!({"url": new, "token": "fresh"})
    );
    let files = fixture.files();
    assert!(
        files[0]
            .1
            .starts_with(&config.replace("http://old.example/v1", new)),
        "{files:?}"
    );
    // Both at once.
    let third = "https://third.example/v1";
    fixture.saved(to(third, Some("third"))).await;
    let both = serde_json::json!({"url": third, "token": "third"});
    assert_eq!(fixture.settings("den"), both);
    assert_eq!(fixture.stored("den").as_deref(), Some("third"));
    let files = fixture.files();
    for bad in [
        "new.example/v1",
        "ftp://new.example",
        "https://me:pw@new.example",
    ] {
        fixture.problem(to(bad, None)).await;
    }
    assert_eq!(fixture.files(), files);
}

#[tokio::test]
async fn a_server_key_is_bound_to_the_confirmed_address_across_restarts() {
    let original = "https://first.example/v1";
    let changed = "https://second.example/v1";
    let fixture = Fixture::new("", "", original).await;
    fixture.problem(with_key("den", "new")).await;
    assert!(fixture.files().is_empty());
    let startup = bruh_config::Config::default();
    fixture
        .saved(SetupRequest {
            select: false,
            address: Some(original.into()),
            ..with_key("den", "new")
        })
        .await;
    let path = fixture.dir.path().join("config.yaml");
    // Another process read config before this host saved the key.
    assert!(bruh_config::load_startup_keys(&path, &startup).is_err());
    let config = bruh_config::load(&path).unwrap();
    let keys = bruh_config::load_startup_keys(&path, &config).unwrap();
    assert_eq!(keys.iter().next().unwrap().1, "new");
    let files = fixture.files();
    let restarted = Fixture::new(&files[0].1, &files[1].1, changed).await;
    assert_eq!(
        restarted.settings("den"),
        serde_json::json!({"url": original, "token": "new"})
    );
}

#[tokio::test]
async fn a_failed_move_never_pairs_either_server_with_the_wrong_key() {
    let config =
        "version: 1\nproviders:\n  den:\n    default:\n      url: https://old.example/v1\n";
    let keys = r#"{"version": 1, "keys": {"den/default": "old-sentinel"}}"#;
    let new = "https://new.example/v1";
    let moving = || SetupRequest {
        address: Some(new.into()),
        ..with_key("den", "fresh")
    };
    let mut fixture = Fixture::new(config, keys, NOWHERE).await;
    fixture.setup.before_replace = Some(|paths| {
        // Unlink only the staged config so its rename will fail.
        for entry in std::fs::read_dir(paths.config.parent().unwrap()).unwrap() {
            let entry = entry.unwrap();
            if entry.file_name().to_string_lossy().starts_with(".tmp") {
                std::fs::remove_file(entry.path()).unwrap();
            }
        }
    });
    let error = fixture.save(moving()).await.err().unwrap();
    assert!(error.to_string().contains("old key removed"), "{error}");
    assert_eq!(
        std::fs::read_to_string(&fixture.setup.paths.config).unwrap(),
        config
    );
    assert_eq!(fixture.stored("den"), None);

    let mut fixture = Fixture::new(config, keys, NOWHERE).await;
    fixture.saved(with_key("shop", "good")).await;
    let previous = fixture.setup.selected().unwrap();
    fixture.setup.before_replace = Some(|paths| {
        // Only the final credential write still needs this lock.
        let lock = paths.credentials.with_extension("json.lock");
        std::fs::remove_file(&lock).unwrap();
        std::fs::create_dir(lock).unwrap();
    });
    let error = fixture.save(moving()).await.err().unwrap();
    assert!(error.to_string().contains("config.yaml saved"), "{error}");
    let saved = bruh_config::load(&fixture.setup.paths.config).unwrap();
    assert_eq!(saved.providers["den"]["default"]["url"], new);
    assert_eq!(fixture.stored("den"), None);
    fixture.hub.handle().settle().await.unwrap();
    fixture.live.settle().await.unwrap();
    assert_eq!(fixture.setup.selected(), Some(previous));
    assert_eq!(fixture.settings("den")["url"], "https://old.example/v1");
    assert_eq!(fixture.settings("den")["token"], "old-sentinel");
}

#[tokio::test]
async fn an_uneditable_address_leaves_the_old_key_alone() {
    let config = "version: 1\nproviders: {den: {default: {url: 'https://old.example/v1'}}}\n";
    let keys = r#"{"version": 1, "keys": {"den/default": "old"}}"#;
    let fixture = Fixture::new(config, keys, NOWHERE).await;
    let before = fixture.files();
    fixture
        .problem(SetupRequest {
            address: Some("https://new.example/v1".into()),
            ..with_key("den", "new")
        })
        .await;
    assert_eq!(fixture.files(), before);
}

#[tokio::test]
async fn setup_refuses_what_it_did_not_offer_and_a_second_save_meanwhile() {
    let config = "version: 1\nproviders:\n  shop:\n    default: {token: k}\n  club: {}\n";
    let fixture = Fixture::new(config, "", NOWHERE).await;
    let before = fixture.files();
    for refused in [
        request("nothing"),
        request("club"),
        with_key("shop", "new"),
        SetupRequest {
            address: Some("https://new.example".into()),
            ..request("plain")
        },
    ] {
        assert!(fixture.save(refused).await.is_err());
    }
    {
        let slow = fixture.setup.save(SetupRequest {
            address: Some(NOWHERE.into()),
            ..with_key("den", "slow")
        });
        tokio::pin!(slow);
        assert!(futures_util::poll!(&mut slow).is_pending());
        let error = fixture.save(request("shop")).await.err().unwrap();
        assert!(error.to_string().contains("in progress"), "{error}");
    }
    // The caller left; nothing was written, and the next one is served.
    assert_eq!(fixture.files(), before);
    fixture.saved(request("shop")).await;
}

#[tokio::test]
async fn a_caller_who_leaves_during_the_write_leaves_no_old_key_at_the_new_address() {
    let config = "version: 1\nproviders:\n  den:\n    default:\n      url: http://old.example/v1\n";
    let keys = r#"{"version": 1, "keys": {"den/default": "old"}}"#;
    let fixture = Fixture::new(config, keys, NOWHERE).await;
    let new = "https://new.example/v1";
    let lock = std::fs::File::create(fixture.dir.path().join("config.yaml.lock")).unwrap();
    lock.lock().unwrap();
    let save = fixture.setup.save(SetupRequest {
        address: Some(new.into()),
        ..request("den")
    });
    let left = tokio::time::timeout(Duration::from_millis(200), save).await;
    assert!(left.is_err(), "the write waits for the lock");
    assert!(fixture.save(request("den")).await.is_err(), "still saving");
    drop(lock);
    let moved = async {
        while fixture.settings("den")["url"] != new {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    let moved = tokio::time::timeout(Duration::from_secs(10), moved).await;
    moved.expect("the write goes on");
    assert_eq!(fixture.settings("den"), serde_json::json!({"url": new}));
    assert_eq!(fixture.stored("den"), None);
}

#[tokio::test]
async fn a_file_that_cannot_be_edited_or_used_is_said() {
    let fixture = Fixture::new("version: 1\n", "", NOWHERE).await;
    let config = fixture.dir.path().join("config.yaml");
    // Not YAML, and YAML the host refuses.
    for broken in [
        "version: 1\nproviders: [\n",
        "version: 1\nagents: {max_live: 0}\n",
    ] {
        std::fs::write(&config, broken).unwrap();
        fixture.problem(with_key("shop", "good")).await;
        fixture
            .problem(SetupRequest {
                select: false,
                ..with_key("shop", "good")
            })
            .await;
        assert_eq!(fixture.stored("shop"), None, "no key without its selection");
        assert_eq!(std::fs::read_to_string(&config).unwrap(), broken);
    }

    // Valid YAML, but the host cannot build this other provider from it.
    let keys = r#"{"version": 1, "keys": {"shop/default": "old"}}"#;
    let fixture = Fixture::new("version: 1\n", keys, NOWHERE).await;
    fixture.saved(request("den")).await;
    let previous = fixture.setup.selected().unwrap();
    let config = fixture.dir.path().join("config.yaml");
    let broken = "version: 1\nproviders:\n  club:\n    default: {nothing: known}\n";
    std::fs::write(&config, broken).unwrap();
    fixture.hub.handle().settle().await.unwrap();
    let error = fixture.save(with_key("shop", "good")).await.err().unwrap();
    let error = format!("{error:#}");
    assert!(error.starts_with("saved, but not in use"), "{error}");
    assert!(error.contains("club"), "{error}");
    assert_eq!(fixture.settings("shop")["token"], "old");
    assert_eq!(fixture.setup.selected(), Some(previous));
}

#[tokio::test]
async fn a_selection_seen_before_its_key_keeps_the_old_server_until_commit() {
    let config = "version: 1\nproviders:\n  den:\n    default:\n      url: http://old.example/v1\n";
    let keys = r#"{"version": 1, "keys": {"den/default": "old"}}"#;
    let mut fixture = Fixture::new(config, keys, NOWHERE).await;
    fixture.saved(request("den")).await;
    let previous = fixture.setup.selected().unwrap();
    let old = fixture.live.registry().get(&previous.provider).unwrap();
    let gate = Arc::new(tokio::sync::Barrier::new(2));
    fixture.setup.before_key = Some(gate.clone());
    let new = "https://new.example/v1";
    let save = fixture.saved(SetupRequest {
        address: Some(new.into()),
        model: Some("big".into()),
        ..with_key("den", "fresh")
    });
    let watcher = async {
        gate.wait().await;
        let hub = fixture.hub.handle();
        assert_eq!(hub.current().value.selection.as_ref().unwrap().model, "big");
        fixture.live.settle().await.unwrap();
        assert_eq!(fixture.setup.selected().as_ref(), Some(&previous));
        assert!(Arc::ptr_eq(
            &old,
            &fixture.live.registry().get(&previous.provider).unwrap()
        ));
        assert_eq!(fixture.settings("den")["token"], "old");
        gate.wait().await;
    };
    tokio::join!(save, watcher);
    assert_eq!(fixture.setup.selected().unwrap().model, "big");
    assert_eq!(
        fixture.settings("den"),
        serde_json::json!({"url": new, "token": "fresh"})
    );
}

#[tokio::test]
async fn rolling_back_a_failed_move_keeps_the_active_server_key() {
    let config = "version: 1\nproviders:\n  den:\n    default:\n      url: http://old.example/v1\n";
    let keys = r#"{"version": 1, "keys": {"den/default": "old"}}"#;
    let fixture = Fixture::new(config, keys, NOWHERE).await;
    let path = &fixture.setup.paths.config;
    std::fs::write(
        path,
        format!("{config}  club:\n    default: {{nothing: known}}\n"),
    )
    .unwrap();
    fixture.hub.handle().settle().await.unwrap();
    let result = fixture
        .save(SetupRequest {
            address: Some("https://new.example/v1".into()),
            ..with_key("den", "fresh")
        })
        .await;
    assert!(result.err().unwrap().to_string().contains("club"));
    std::fs::write(path, config).unwrap();
    fixture.hub.handle().settle().await.unwrap();
    fixture.live.settle().await.unwrap();
    assert_eq!(
        fixture.settings("den"),
        serde_json::json!({"url":"http://old.example/v1", "token":"old"})
    );
}

#[tokio::test]
async fn another_host_reports_a_pending_move_and_keeps_the_previous_pair() {
    let config = "version: 1\nproviders:\n  den:\n    default:\n      url: http://old.example/v1\n";
    let keys = r#"{"version": 1, "keys": {"den/default": "old"}}"#;
    let fixture = Fixture::new(config, keys, NOWHERE).await;
    let path = fixture.dir.path().join("config.yaml");
    let config = bruh_config::load(&path).unwrap();
    let mut extensions = Extensions::default();
    extensions
        .register_plugin(Kinds {
            den: NOWHERE,
            calls: Arc::default(),
        })
        .unwrap();
    let mut process = extensions.initialize().unwrap();
    process
        .providers
        .providers
        .retain(|kind| matches!(kind.name(), "den" | "shop"));
    let (address, mut probed) = server(serde_json::json!({"data": [{}]})).await;
    let other = LiveProviders::start(
        Arc::new(process),
        &config,
        Vec::new(),
        Some(fixture.live.keys_for(&config)),
    )
    .unwrap();
    let (notices, mut notice) = tokio::sync::mpsc::unbounded_channel();
    let _following = other.clone().follow(fixture.hub.handle(), move |message| {
        notices.send(message).unwrap();
    });
    fixture
        .saved(SetupRequest {
            address: Some(address),
            ..request("den")
        })
        .await;
    other.settle().await.unwrap();
    let id = ProviderId::default_instance("den");
    let settings = other
        .kinds()
        .settings(&other.applied().current(), &id)
        .unwrap();
    assert_eq!(
        settings,
        serde_json::json!({"url": "http://old.example/v1", "token": "old"})
    );
    assert!(notice.try_recv().unwrap().contains("restart"));
    let other_setup = Setup::new(
        other.clone(),
        fixture.hub.handle(),
        fixture.setup.paths.clone(),
    );
    other_setup.save(with_key("shop", "good")).await.unwrap();
    assert_eq!(
        other.applied().current().providers["shop"]["default"]["token"],
        "good"
    );
    assert_eq!(
        other.applied().current().providers["den"]["default"]["token"],
        "old"
    );
    let list = other_setup.list().await;
    let row = list
        .providers
        .iter()
        .find(|row| row.label == "Den")
        .unwrap();
    assert!(!row.ready && !row.takes_key && row.address.is_none());
    assert_eq!(row.problem, RESTART);
    assert!(!row.requirements);
    assert_eq!(
        other_setup
            .prepare(id.clone(), true)
            .await
            .unwrap_err()
            .to_string(),
        RESTART
    );
    assert!(probed.try_recv().is_err());
    let files = fixture.files();
    for unchecked in [false, true] {
        let error = other_setup
            .save(SetupRequest {
                unchecked,
                ..request("den")
            })
            .await
            .err()
            .unwrap();
        assert_eq!(error.to_string(), RESTART);
    }
    assert_eq!(fixture.files(), files);
    let new = std::fs::read_to_string(&path).unwrap();
    for config in ["version: 1\nproviders:\n  den: {}\n", new.as_str()] {
        std::fs::write(&path, config).unwrap();
        fixture.hub.handle().settle().await.unwrap();
        other.settle().await.unwrap();
        assert!(other.registry().get(&id).is_none());
    }
}

#[tokio::test]
async fn setup_rechecks_the_file_under_lock_before_saving_a_key() {
    let fixture = Fixture::new("version: 1\n", "", NOWHERE).await;
    let path = fixture.dir.path().join("config.yaml");
    let too_large = format!("version: 1\n#{}\n", "x".repeat(1024 * 1024 - 20));
    std::fs::write(&path, &too_large).unwrap();
    assert!(
        fixture
            .problem(with_key("shop", "good"))
            .await
            .contains("larger")
    );
    assert_eq!(fixture.stored("shop"), None);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), too_large);
    let disabled = "version: 1\nproviders:\n  shop: {}\n";
    std::fs::write(&path, disabled).unwrap();
    fixture.problem(with_key("shop", "good")).await;
    assert_eq!(fixture.stored("shop"), None);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), disabled);
}

#[tokio::test]
async fn setup_neither_probes_nor_displays_an_address_with_user_info() {
    let (address, mut asked) = server(serde_json::json!({"data": []})).await;
    let address = address.replace("http://", "http://user:sentinel@");
    let fixture = Fixture::new("", "", &address).await;
    let list = fixture.setup.list().await;
    let den = list
        .providers
        .iter()
        .find(|row| row.label == "Den")
        .unwrap();
    assert!(!den.ready && !den.problem.is_empty());
    assert_eq!(den.address.as_deref(), Some(""));
    assert!(!format!("{den:?}").contains("sentinel"));
    assert!(asked.try_recv().is_err());
}

#[tokio::test]
async fn a_server_is_listed_by_what_answers_within_a_moment() {
    let silent = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let silent = format!("http://{}/v1", silent.local_addr().unwrap());
    let locked = answering("401 Unauthorized", "{}".into()).await.0;
    let config = format!(
        "version: 1\nproviders:\n  den:\n    far: {{url: https://far.example/v1}}\n    \
         locked: {{url: '{locked}', token: k}}\n    silent: {{url: '{silent}'}}\n"
    );
    let fixture = Fixture::new(&config, "", NOWHERE).await;
    let list = tokio::time::timeout(Duration::from_secs(10), fixture.setup.list()).await;
    let list = list.expect("a silent server holds nothing up");
    let found = |label: &str| {
        let mut rows = rows(&list).into_iter();
        rows.find(|row| row.1 == label).unwrap().2
    };
    assert_eq!(found("Den (far)"), "https://far.example/v1");
    assert_eq!(found("Den (locked)"), "running");
    assert_eq!(found("Den (silent)"), "");
}

#[tokio::test]
async fn a_provider_that_never_answers_is_given_up() {
    let fixture = Fixture::new("version: 1\n", "", NOWHERE).await;
    tokio::time::pause();
    let save = fixture.setup.save(with_key("shop", "slow"));
    tokio::pin!(save);
    assert!(futures_util::poll!(&mut save).is_pending());
    // The file watcher holds a blocking worker, so time cannot auto-advance.
    tokio::time::advance(LIST + Duration::from_millis(1)).await;
    let SetupResult::Problem(problem) = save.await.unwrap() else {
        panic!("expected a problem");
    };
    assert_eq!(problem.message, "no answer within 30 seconds");
}
