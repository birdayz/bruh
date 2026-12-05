use super::*;
use connectrpc::ErrorCode;
use std::sync::atomic::{AtomicUsize, Ordering};

struct FakeLogin {
    url: &'static str,
    dropped: Arc<AtomicUsize>,
}

impl Default for FakeLogin {
    fn default() -> Self {
        Self {
            url: "https://identity.example/authorize?state=private",
            dropped: Arc::default(),
        }
    }
}

struct OnDrop(Arc<AtomicUsize>);
impl Drop for OnDrop {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

impl ProviderLogin for FakeLogin {
    fn supports(&self, _: &ProviderId) -> bool {
        true
    }

    fn login(
        &self,
        _: &ProviderId,
        url: oneshot::Sender<String>,
        manual: oneshot::Receiver<String>,
    ) -> Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send>> {
        let link = self.url.to_string();
        let guard = OnDrop(self.dropped.clone());
        Box::pin(async move {
            let _guard = guard;
            url.send(link).unwrap();
            anyhow::ensure!(manual.await? == "expected", "secret provider error");
            Ok(())
        })
    }
}

fn start(
    attempts: &Attempts,
    login: &FakeLogin,
    shutdown: &CancellationToken,
) -> Result<ServiceStream<pb::StartProviderLoginResponse>, ConnectError> {
    attempts.start(
        login,
        &ProviderId::new("built-in", "work"),
        false,
        shutdown.clone(),
    )
}

async fn authorization(
    stream: &mut ServiceStream<pb::StartProviderLoginResponse>,
) -> Box<pb::ProviderLoginAuthorization> {
    let Some(Update::Authorization(auth)) = stream.next().await.unwrap().unwrap().update else {
        panic!("expected authorization");
    };
    auth
}

#[tokio::test]
async fn only_the_owner_can_submit_once() {
    let attempts = Attempts::default();
    let login = FakeLogin::default();
    let shutdown = CancellationToken::new();
    let mut stream = start(&attempts, &login, &shutdown).unwrap();
    let rejected = start(&attempts, &login, &shutdown).err().unwrap();
    assert_eq!(rejected.code, ErrorCode::ResourceExhausted);
    let auth = authorization(&mut stream).await;
    assert_eq!(auth.url, login.url);
    let other_handle = Uuid::new_v4().simple().to_string();
    for (handle, native) in [(other_handle.as_str(), false), (&auth.input_handle, true)] {
        assert_eq!(
            attempts.submit(handle, "wrong", native).unwrap_err().code,
            ErrorCode::NotFound
        );
    }
    assert_eq!(
        attempts
            .submit(&auth.input_handle, " ", false)
            .unwrap_err()
            .code,
        ErrorCode::InvalidArgument
    );
    let oversized = "z".repeat(MAX_VALUE + 1);
    assert_eq!(
        attempts
            .submit(&auth.input_handle, &oversized, false)
            .unwrap_err()
            .code,
        ErrorCode::InvalidArgument
    );
    attempts
        .submit(&auth.input_handle, " expected ", false)
        .unwrap();
    assert_eq!(
        attempts
            .submit(&auth.input_handle, "wrong", false)
            .unwrap_err()
            .code,
        ErrorCode::FailedPrecondition
    );
    assert!(matches!(
        stream.next().await.unwrap().unwrap().update,
        Some(Update::Completed(_))
    ));
    assert_eq!(login.dropped.load(Ordering::SeqCst), 1);
    assert_eq!(
        attempts
            .submit(&auth.input_handle, "wrong", false)
            .unwrap_err()
            .code,
        ErrorCode::NotFound
    );
    assert!(stream.next().await.is_none());
    assert!(start(&attempts, &login, &shutdown).is_ok());
}

#[tokio::test(start_paused = true)]
async fn timeout_disconnect_and_shutdown_release_the_attempt() {
    let attempts = Attempts::default();
    let login = FakeLogin::default();
    let shutdown = CancellationToken::new();
    let mut stream = start(&attempts, &login, &shutdown).unwrap();
    let expired = authorization(&mut stream).await;
    tokio::time::advance(LIFETIME).await;
    assert_eq!(
        attempts
            .submit(&expired.input_handle, "expected", false)
            .unwrap_err()
            .code,
        ErrorCode::NotFound
    );
    assert_eq!(
        stream.next().await.unwrap().unwrap_err().code,
        ErrorCode::DeadlineExceeded
    );
    assert_eq!(login.dropped.load(Ordering::SeqCst), 1);

    let mut abandoned = start(&attempts, &login, &shutdown).unwrap();
    let auth = authorization(&mut abandoned).await;
    drop(abandoned);
    assert_eq!(login.dropped.load(Ordering::SeqCst), 2);
    let mut next = start(&attempts, &login, &shutdown).unwrap();
    assert_eq!(
        attempts
            .submit(&auth.input_handle, "expected", false)
            .unwrap_err()
            .code,
        ErrorCode::NotFound
    );
    let auth = authorization(&mut next).await;
    shutdown.cancel();
    assert_eq!(
        attempts
            .submit(&auth.input_handle, "expected", false)
            .unwrap_err()
            .code,
        ErrorCode::NotFound
    );
    assert_eq!(
        next.next().await.unwrap().unwrap_err().code,
        ErrorCode::Canceled
    );
    assert_eq!(login.dropped.load(Ordering::SeqCst), 3);
    assert_eq!(
        start(&attempts, &login, &shutdown).err().unwrap().code,
        ErrorCode::Unavailable
    );
}

#[tokio::test]
async fn provider_errors_do_not_surface_secrets() {
    let attempts = Attempts::default();
    let mut stream = start(&attempts, &FakeLogin::default(), &CancellationToken::new()).unwrap();
    let auth = authorization(&mut stream).await;
    attempts.submit(&auth.input_handle, "bad", false).unwrap();
    let error = stream.next().await.unwrap().unwrap_err();
    assert_eq!(error.code, ErrorCode::FailedPrecondition);
    assert_eq!(error.message.as_deref(), Some("Provider sign-in failed"));
}

#[test]
fn only_safe_authorization_links_are_shown() {
    for allowed in [
        "https://identity.example/authorize?state=private",
        "http://127.0.0.1:1234/auth",
        "http://[::1]:1234/",
        "http://localhost:1234/",
    ] {
        assert!(allowed_url(allowed), "{allowed}");
    }
    for rejected in [
        "javascript:alert(1)",
        "data:text/html,test",
        "/authorize",
        "//identity.example/",
        "http://identity.example/",
        "https://user@identity.example/",
        "https://identity.example\\@evil.example/",
        "https://identity.example/\n",
    ] {
        assert!(!allowed_url(rejected), "{rejected}");
    }
}
