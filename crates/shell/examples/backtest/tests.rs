use super::*;
use serde_json::json;
use std::collections::HashMap;

const FIRST: &str = include_str!("fixtures/first.jsonl");
const SECOND: &str = include_str!("fixtures/second.jsonl");

fn summary(calls: &[(ProviderId, String, String)]) -> String {
    let mut totals = ProviderTotals::default();
    for (provider, command, _) in calls {
        totals.record(provider, !describe(command).actions.is_empty());
    }
    totals.render()
}

#[test]
fn imported_same_type_instances_have_separate_totals_and_output_rows() {
    let mut calls = Vec::new();
    let mut results = HashMap::new();
    import_session(SECOND, &mut calls, &mut results).unwrap();
    import_session(FIRST, &mut calls, &mut results).unwrap();
    assert_eq!(calls.len(), 5);
    assert_eq!(results["first-read"], "line one\nline two");
    assert_eq!(
        calls
            .iter()
            .map(|(provider, _, id)| (provider.clone(), id.as_str()))
            .collect::<Vec<_>>(),
        vec![
            (ProviderId::new("openai-compat", "second"), "second-list"),
            (ProviderId::new("openai-compat", "second"), "second-write"),
            (ProviderId::new("openai-compat", "first"), "first-read"),
            (ProviderId::new("openai-compat", "first"), "first-write"),
            (ProviderId::new("openai-compat", "first"), "first-search"),
        ]
    );
    let output = summary(&calls);
    assert!(output.starts_with("\nby provider (explored / calls):\n"));
    assert_eq!(
        output
            .lines()
            .skip(2)
            .map(|line| line.split_whitespace().collect::<Vec<_>>())
            .collect::<Vec<_>>(),
        vec![
            vec!["openai-compat/first", "2", "/", "3", "=", "67%"],
            vec!["openai-compat/second", "1", "/", "2", "=", "50%"],
        ]
    );
}

#[test]
fn bare_malformed_and_missing_header_identities_reject_the_session() {
    let (_, records) = FIRST.split_once('\n').unwrap();
    for meta in [
        json!({"provider": "openai-compat"}),
        json!({"provider": "openai-compat/first"}),
        json!({"provider": {"type": "openai-compat"}}),
        json!({"provider": {"name": "first"}}),
        json!({"provider": {"kind": "openai-compat", "name": "first"}}),
        json!({"provider": {"type": "openai-compat", "name": "bad/name"}}),
        json!({"provider": {"type": "openai-compat", "name": ""}}),
        json!({"provider": {"type": 7, "name": "first"}}),
        json!({"provider": null}),
        json!({}),
    ] {
        let header = json!({"format": "bruh-session", "version": 3, "meta": meta});
        // A later valid header must not rescue a file already rejected for its
        // identity, nor may any call acquire a guessed/default provider.
        let session = format!("{header}\n{records}{SECOND}");
        let mut calls = Vec::new();
        let mut results = HashMap::new();
        assert!(
            import_session(&session, &mut calls, &mut results).is_err(),
            "accepted invalid header {header}"
        );
        assert!(calls.is_empty(), "counted calls from {header}");
        assert!(results.is_empty(), "imported results from {header}");
        assert_eq!(summary(&calls), "\nby provider (explored / calls):\n");
    }
}

#[test]
fn calls_without_an_accepted_header_are_not_counted_or_assigned_an_instance() {
    let (_, records) = FIRST.split_once('\n').unwrap();
    let mut calls = Vec::new();
    let mut results = HashMap::new();
    import_session(records, &mut calls, &mut results).unwrap();
    assert!(calls.is_empty());
    assert_eq!(summary(&calls), "\nby provider (explored / calls):\n");

    import_session(SECOND, &mut calls, &mut results).unwrap();
    let accepted = calls.clone();
    // Header state belongs to one file, not to the previously imported file.
    import_session(records, &mut calls, &mut results).unwrap();
    assert_eq!(calls, accepted);

    // Within one file, calls before the valid header remain excluded, while
    // calls after it retain its exact named identity.
    let mut calls = Vec::new();
    import_session(&format!("{records}{FIRST}"), &mut calls, &mut results).unwrap();
    assert_eq!(calls.len(), 3);
    assert!(
        calls
            .iter()
            .all(|(provider, _, _)| *provider == ProviderId::new("openai-compat", "first"))
    );
}
