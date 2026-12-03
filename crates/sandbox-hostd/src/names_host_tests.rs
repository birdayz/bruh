//! Required names apply only to new identities; frozen reservations, including
//! legacy unnamed records, remain replayable by UUID without backfilling names.
use super::*;

async fn submit(host: &mut Host, create: bool, request: Intent) -> Result<pb::Sandbox> {
    if create {
        host.create(request).await
    } else {
        host.reserve(request).await
    }
}

fn named(id: &str, name: &str, spec: Spec) -> Intent {
    Intent {
        name: name.into(),
        ..intent(id, spec)
    }
}

#[tokio::test]
async fn new_reserve_and_create_require_names_with_generated_or_explicit_ids() {
    for create in [false, true] {
        for id in ["", A] {
            let mut h = Harness::new();
            let mut host = h.host("{}");
            let error = submit(&mut host, create, named(id, "", plain()))
                .await
                .unwrap_err();
            assert_eq!(code_of(&error), Code::InvalidArgument, "{error:#}");
            assert!(error.to_string().contains("name is required"), "{error:#}");
            assert!(host.list(&BTreeMap::new(), true).unwrap().is_empty());
            assert!(host.catalog.pending_operations().unwrap().is_empty());
            if !id.is_empty() {
                for action in ["reserve", "create"] {
                    assert!(
                        host.catalog
                            .operation(&operation_id(action, id))
                            .unwrap()
                            .is_none()
                    );
                }
            }
            assert!(h.images.resolved().is_empty());
            assert!(h.storage.calls().is_empty());
            assert!(h.runtime.calls().is_empty());
        }
    }
}

#[tokio::test]
async fn names_preserve_generated_uuids_explicit_ids_and_list_get_lookup() {
    for create in [false, true] {
        let mut h = Harness::new();
        let mut host = h.host("{}");
        let mut request = named("", "generated-id", plain());
        request.labels.insert("project".into(), "names".into());
        let generated = submit(&mut host, create, request).await.unwrap();
        validate_id(&generated.id).unwrap();
        assert_eq!(
            uuid::Uuid::parse_str(&generated.id)
                .unwrap()
                .get_version_num(),
            4
        );
        assert_eq!(generated.name, "generated-id");
        assert_eq!(host.get(&generated.id).unwrap(), generated);
        assert_eq!(host.get("generated-id").unwrap(), generated);
        assert_eq!(
            host.list(&BTreeMap::from([("project".into(), "names".into())]), false)
                .unwrap(),
            vec![generated.clone()]
        );

        // A name without its UUID is a new reservation, never adoption.
        for id in ["", B] {
            let error = submit(&mut host, create, named(id, "generated-id", plain()))
                .await
                .unwrap_err();
            assert_eq!(code_of(&error), Code::AlreadyExists);
        }
        let explicit = submit(&mut host, create, named(B, "explicit-id", plain()))
            .await
            .unwrap();
        assert_eq!(explicit.id, B);
        assert_eq!(explicit.name, "explicit-id");
        assert_ne!(generated.id, explicit.id);
        assert_eq!(host.get(B).unwrap(), explicit);
        assert_eq!(host.get("explicit-id").unwrap(), explicit);
        let listed: BTreeSet<_> = host
            .list(&BTreeMap::new(), false)
            .unwrap()
            .into_iter()
            .map(|sandbox| (sandbox.id, sandbox.name))
            .collect();
        assert_eq!(
            listed,
            BTreeSet::from([
                (generated.id, "generated-id".into()),
                (B.into(), "explicit-id".into())
            ])
        );
        let resolved = h.images.resolved();
        let replay = submit(&mut host, create, named(B, "", Spec::default()))
            .await
            .unwrap();
        assert_eq!(replay, explicit);
        assert_eq!(h.images.resolved(), resolved);
    }
}

#[tokio::test]
async fn named_and_legacy_unnamed_reservations_replay_by_id_without_renaming() {
    for legacy_unnamed in [false, true] {
        let mut h = Harness::new();
        let mut host = h.host("{}");
        let mut request = named(A, "frozen-name", plain());
        request.labels.insert("project".into(), "frozen".into());
        host.reserve(request).await.unwrap();
        if legacy_unnamed {
            // An on-disk record from before new reservations required names.
            let mut record = serde_json::to_value(host.find(A).unwrap()).unwrap();
            record.as_object_mut().unwrap().remove("name");
            host.catalog.put_record("sandboxes", A, &record).unwrap();
        }
        drop(host);

        let mut host = h.host("{}");
        host.recover().await.unwrap();
        let expected_name = if legacy_unnamed { "" } else { "frozen-name" };
        let frozen = host.get(A).unwrap();
        assert_eq!(frozen.name, expected_name);
        let frozen_record = serde_json::to_value(host.find(A).unwrap()).unwrap();
        let reservation = host.catalog.operation(&operation_id("reserve", A)).unwrap();
        let resolved = h.images.resolved();
        for _ in 0..2 {
            assert_eq!(
                host.reserve(named(A, "", Spec::default())).await.unwrap(),
                frozen
            );
            assert_eq!(
                serde_json::to_value(host.find(A).unwrap()).unwrap(),
                frozen_record
            );
            assert_eq!(
                host.catalog.operation(&operation_id("reserve", A)).unwrap(),
                reservation
            );
        }
        assert_eq!(h.images.resolved(), resolved);
        let accepted = host.create(named(A, "", Spec::default())).await.unwrap();
        assert_eq!(accepted.id, A);
        assert_eq!(accepted.name, expected_name);
        assert_eq!(accepted.labels, frozen.labels);
        assert_eq!(host.find(A).unwrap().spec, plain());
        host.reconcile(A).await.unwrap();
        let running = host.get(A).unwrap();
        assert_eq!(running.name, expected_name);
        assert!(host.find(A).unwrap().admits());
        for _ in 0..2 {
            let replay = host.create(named(A, "", Spec::default())).await.unwrap();
            assert_eq!(replay.id, A);
            assert_eq!(replay.name, expected_name);
            assert_eq!(host.get(A).unwrap(), running);
        }
        for create in [false, true] {
            let error = submit(&mut host, create, named(A, "another-name", Spec::default()))
                .await
                .unwrap_err();
            assert_eq!(code_of(&error), Code::AlreadyExists);
            assert_eq!(host.get(A).unwrap(), running);
        }
        assert_eq!(host.list(&BTreeMap::new(), false).unwrap(), vec![running]);
        if legacy_unnamed {
            assert_eq!(host.find(A).unwrap().name, None);
            assert!(host.gates.id_of("frozen-name").is_none());
        } else {
            assert_eq!(host.get("frozen-name").unwrap().id, A);
        }
        host.delete_converged(A).await.unwrap();
        let deleted = host.get(A).unwrap();
        assert_eq!(deleted.name, expected_name);
        assert_eq!(
            deleted.state.as_known(),
            Some(pb::SandboxState::SANDBOX_STATE_DELETED)
        );
        assert!(host.list(&BTreeMap::new(), false).unwrap().is_empty());
        assert_eq!(host.list(&BTreeMap::new(), true).unwrap(), vec![deleted]);
    }
}
