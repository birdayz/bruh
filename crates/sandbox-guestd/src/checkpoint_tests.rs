use super::*;
const FIRST: &str = "00000000-0000-0000-0000-000000000001";
const SECOND: &str = "00000000-0000-0000-0000-000000000002";

async fn fixture() -> (tempfile::TempDir, Access, HeaderMap) {
    let dir = tempfile::tempdir().unwrap();
    tokio::fs::write(dir.path().join("uid"), "source")
        .await
        .unwrap();
    let access = Access::new("secret".into(), Some(dir.path().join("uid")));
    let mut headers = HeaderMap::new();
    headers.insert("authorization", "Bearer secret".parse().unwrap());
    headers.insert("bruh-actor-uid", "source".parse().unwrap());
    (dir, access, headers)
}
async fn take(access: &Access, headers: &HeaderMap, id: &str) -> StatusCode {
    acquire(State(access.clone()), Path(id.into()), headers.clone()).await
}
async fn give(access: &Access, headers: &HeaderMap, id: &str) -> StatusCode {
    release(State(access.clone()), Path(id.into()), headers.clone()).await
}
#[tokio::test]
async fn busy_does_not_close_sessions_and_fence_blocks_new_ones() {
    let (_dir, access, headers) = fixture().await;
    let session = access
        .checkpoint
        .admit(&headers, &access.capacity, &access.calls)
        .await
        .unwrap();
    assert_eq!(take(&access, &headers, FIRST).await, StatusCode::CONFLICT);
    assert_eq!(access.capacity.available_permits(), 15);
    drop(session);
    assert_eq!(take(&access, &headers, FIRST).await, StatusCode::NO_CONTENT);
    assert_eq!(
        access
            .checkpoint
            .admit(&headers, &access.capacity, &access.calls)
            .await
            .unwrap_err(),
        StatusCode::LOCKED
    );
    assert_eq!(take(&access, &headers, FIRST).await, StatusCode::NO_CONTENT);
    assert_eq!(take(&access, &headers, SECOND).await, StatusCode::LOCKED);
    assert_eq!(give(&access, &headers, SECOND).await, StatusCode::CONFLICT);
    assert_eq!(access.capacity.available_permits(), 0);
    assert_eq!(give(&access, &headers, FIRST).await, StatusCode::NO_CONTENT);
    assert!(
        access
            .checkpoint
            .admit(&headers, &access.capacity, &access.calls)
            .await
            .is_ok()
    );
    assert_eq!(give(&access, &headers, FIRST).await, StatusCode::NO_CONTENT);
}
#[tokio::test]
async fn authentication_identity_and_missing_projection_fail_closed() {
    let (dir, access, headers) = fixture().await;
    assert_eq!(
        take(&access, &HeaderMap::new(), FIRST).await,
        StatusCode::UNAUTHORIZED
    );
    let mut wrong = headers.clone();
    wrong.insert("bruh-actor-uid", "different".parse().unwrap());
    assert_eq!(
        take(&access, &wrong, FIRST).await,
        StatusCode::PRECONDITION_FAILED
    );
    assert_eq!(
        take(&access, &headers, "bad").await,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(take(&access, &headers, FIRST).await, StatusCode::NO_CONTENT);
    assert_eq!(
        give(&access, &HeaderMap::new(), FIRST).await,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        give(&access, &wrong, FIRST).await,
        StatusCode::PRECONDITION_FAILED
    );
    tokio::fs::remove_file(dir.path().join("uid"))
        .await
        .unwrap();
    assert_eq!(
        take(&access, &headers, FIRST).await,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        access
            .checkpoint
            .admit(&headers, &access.capacity, &access.calls)
            .await
            .unwrap_err(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    tokio::fs::write(dir.path().join("uid"), "source")
        .await
        .unwrap();
    assert_eq!(access.capacity.available_permits(), 0);
    assert_eq!(give(&access, &headers, FIRST).await, StatusCode::NO_CONTENT);
    let legacy = Access {
        checkpoint: Arc::new(Gate::new(None)),
        ..access
    };
    assert_eq!(
        take(&legacy, &headers, FIRST).await,
        StatusCode::NOT_IMPLEMENTED
    );
}
#[tokio::test(start_paused = true)]
async fn source_fence_never_times_out_but_clone_drops_inherited_fence() {
    let (dir, access, headers) = fixture().await;
    assert_eq!(take(&access, &headers, FIRST).await, StatusCode::NO_CONTENT);
    tokio::time::advance(std::time::Duration::from_secs(3600)).await;
    assert_eq!(
        access
            .checkpoint
            .admit(&headers, &access.capacity, &access.calls)
            .await
            .unwrap_err(),
        StatusCode::LOCKED
    );
    assert_eq!(
        status(State(access.clone()), headers.clone())
            .await
            .status(),
        StatusCode::OK
    );
    tokio::fs::write(dir.path().join("uid"), "clone")
        .await
        .unwrap();
    let mut clone_headers = headers.clone();
    clone_headers.insert("bruh-actor-uid", "clone".parse().unwrap());
    assert!(
        access
            .checkpoint
            .admit(&clone_headers, &access.capacity, &access.calls)
            .await
            .is_ok()
    );
    assert_eq!(access.capacity.available_permits(), 16);
    assert_eq!(
        take(&access, &clone_headers, SECOND).await,
        StatusCode::NO_CONTENT
    );
    // A stale source handle cannot unlock a new clone checkpoint.
    assert_eq!(
        give(&access, &headers, FIRST).await,
        StatusCode::PRECONDITION_FAILED
    );
    assert_eq!(
        give(&access, &clone_headers, FIRST).await,
        StatusCode::CONFLICT
    );
    assert_eq!(
        give(&access, &clone_headers, SECOND).await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        status(State(access), clone_headers).await.status(),
        StatusCode::NO_CONTENT
    );
}
#[tokio::test]
async fn calls_still_cleaning_up_after_their_session_block_capture() {
    let (_dir, access, headers) = fixture().await;
    let call = access.calls.admit().unwrap();
    assert_eq!(take(&access, &headers, FIRST).await, StatusCode::CONFLICT);
    assert_eq!(
        access
            .checkpoint
            .idle(&headers, &access.capacity, &access.calls)
            .await,
        StatusCode::CONFLICT
    );
    assert_eq!(access.capacity.available_permits(), 16);
    drop(call);
    assert_eq!(take(&access, &headers, FIRST).await, StatusCode::NO_CONTENT);
    // The fence also closes the call gate, and releasing reopens it.
    assert!(access.calls.admit().is_err());
    assert_eq!(give(&access, &headers, FIRST).await, StatusCode::NO_CONTENT);
    drop(access.calls.admit().unwrap());
}
#[tokio::test]
async fn admission_and_capture_have_one_atomic_winner() {
    let (_dir, access, headers) = fixture().await;
    for _ in 0..50 {
        let (permit, capture) = tokio::join!(
            access
                .checkpoint
                .admit(&headers, &access.capacity, &access.calls),
            take(&access, &headers, FIRST),
        );
        match permit {
            Ok(permit) => {
                assert_eq!(capture, StatusCode::CONFLICT);
                drop(permit);
            }
            Err(status) => {
                assert_eq!(status, StatusCode::LOCKED);
                assert_eq!(capture, StatusCode::NO_CONTENT);
                assert_eq!(give(&access, &headers, FIRST).await, StatusCode::NO_CONTENT);
            }
        }
        assert_eq!(access.capacity.available_permits(), 16);
    }
}
