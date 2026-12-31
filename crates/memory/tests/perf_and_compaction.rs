use std::time::Instant;

use komet_memory::{
    ClaimMode, CompactionPolicy, FactKind, FactScope, FactSource, MemoryItem, MemoryRecord,
    MemoryService, NewAgentMessage, NewMemoryFact, PersistedClaim, RetrievalOptions,
    overlapping_paths,
};
use tempfile::TempDir;

const DAY_MS: i64 = 24 * 60 * 60 * 1000;
const HOUR_MS: i64 = 60 * 60 * 1000;

fn open_store() -> (TempDir, MemoryService) {
    let dir = TempDir::new().unwrap();
    let svc = MemoryService::open(dir.path()).unwrap();
    (dir, svc)
}

fn wait_for_events(svc: &MemoryService, project_id: &str, expected: i64) {
    let deadline = Instant::now() + std::time::Duration::from_secs(5);
    while Instant::now() < deadline {
        if svc.stats(project_id).unwrap().events >= expected {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    panic!(
        "timed out waiting for {expected} events; got {}",
        svc.stats(project_id).unwrap().events
    );
}

#[test]
fn compaction_rolls_up_redundant_events_and_preserves_essential_facts() {
    let (_dir, svc) = open_store();
    let project = "proj-compact";
    let now = 100 * DAY_MS;

    // 40 redundant read_file events older than 1 hour + 1 error + 1 session_end.
    for seq in 1..=40 {
        svc.enqueue(MemoryItem::Record(Box::new(MemoryRecord {
            project_id: project.into(),
            chat_id: "chat-1".into(),
            source_seq: seq,
            agent: "codex".into(),
            model: Some("gpt-5".into()),
            kind: "tool_call",
            occurred_at_ms: now - 3 * HOUR_MS + seq as i64 * 1000,
            tool_name: Some("read_file".into()),
            relative_path: Some("crates/memory/src/store.rs".into()),
            outcome: Some("ok".into()),
            input_tokens: Some(100),
            cached_input_tokens: None,
            output_tokens: Some(20),
            reasoning_tokens: None,
            duration_ms: Some(15),
        })))
        .unwrap();
    }
    svc.enqueue(MemoryItem::Record(Box::new(MemoryRecord {
        project_id: project.into(),
        chat_id: "chat-1".into(),
        source_seq: 41,
        agent: "codex".into(),
        model: None,
        kind: "tool_result",
        occurred_at_ms: now - 2 * HOUR_MS,
        tool_name: Some("exec".into()),
        relative_path: Some("build.sh".into()),
        outcome: Some("error".into()),
        input_tokens: None,
        cached_input_tokens: None,
        output_tokens: None,
        reasoning_tokens: None,
        duration_ms: Some(500),
    })))
    .unwrap();
    svc.enqueue(MemoryItem::Record(Box::new(MemoryRecord {
        project_id: project.into(),
        chat_id: "chat-1".into(),
        source_seq: 42,
        agent: "codex".into(),
        model: None,
        kind: "session_end",
        occurred_at_ms: now - 2 * HOUR_MS + 1000,
        tool_name: None,
        relative_path: None,
        outcome: Some("completed".into()),
        input_tokens: None,
        cached_input_tokens: None,
        output_tokens: None,
        reasoning_tokens: None,
        duration_ms: None,
    })))
    .unwrap();
    wait_for_events(&svc, project, 42);

    // Essential facts that MUST survive compaction.
    let decision_id = svc
        .create_fact(&NewMemoryFact {
            project_id: project.into(),
            chat_id: None,
            kind: FactKind::Decision,
            scope: FactScope::Project,
            content: "Use SQLite WAL with bounded writer".into(),
            source: FactSource::Observed,
            source_agent: Some("codex".into()),
            source_model: None,
            source_event_seq: None,
            source_path: Some("crates/memory/src/store.rs".into()),
            confidence: 0.9,
            user_confirmed: false,
            valid_from_ms: now - 30 * DAY_MS,
        })
        .unwrap();
    let confirmed_stale_id = svc
        .create_fact(&NewMemoryFact {
            project_id: project.into(),
            chat_id: None,
            kind: FactKind::Convention,
            scope: FactScope::Project,
            content: "Keep user-confirmed convention forever".into(),
            source: FactSource::UserConfirmed,
            source_agent: None,
            source_model: None,
            source_event_seq: None,
            source_path: None,
            confidence: 1.0,
            user_confirmed: true,
            valid_from_ms: now - 60 * DAY_MS,
        })
        .unwrap();
    svc.mark_fact_stale(confirmed_stale_id, now - 40 * DAY_MS)
        .unwrap();

    // Ephemeral stale fact past TTL MUST be removed.
    let stale_id = svc
        .create_fact(&NewMemoryFact {
            project_id: project.into(),
            chat_id: None,
            kind: FactKind::State,
            scope: FactScope::Project,
            content: "Temporary state long obsolete".into(),
            source: FactSource::AgentAssertion,
            source_agent: Some("codex".into()),
            source_model: None,
            source_event_seq: None,
            source_path: None,
            confidence: 0.3,
            user_confirmed: false,
            valid_from_ms: now - 40 * DAY_MS,
        })
        .unwrap();
    svc.mark_fact_stale(stale_id, now - 30 * DAY_MS).unwrap();

    let report = svc
        .compact_project(project, &CompactionPolicy::default(), now)
        .unwrap();
    assert_eq!(report.events_before, 42);
    // 39 redundant reads rolled up; latest read + error + session_end survive.
    assert_eq!(report.events_compacted, 39);
    assert_eq!(report.events_after, 3);
    assert_eq!(report.facts_removed, 1);
    assert_eq!(report.facts_kept, 2);

    let rollups = svc.rollups(project, 10).unwrap();
    assert_eq!(rollups.len(), 1);
    assert_eq!(rollups[0].count, 39);

    let remaining_ids: Vec<i64> = svc
        .facts(project, None, true, 20)
        .unwrap()
        .into_iter()
        .map(|f| f.id)
        .collect();
    assert!(remaining_ids.contains(&decision_id));
    assert!(remaining_ids.contains(&confirmed_stale_id));
    assert!(!remaining_ids.contains(&stale_id));
}

#[test]
fn retrieve_and_project_index_are_fast_compact_and_budgeted() {
    let (_dir, svc) = open_store();
    let project = "proj-retrieve";
    let now = chrono::Utc::now().timestamp_millis();

    // Seed 200 events + 30 facts.
    for seq in 1..=200 {
        svc.enqueue(MemoryItem::Record(Box::new(MemoryRecord {
            project_id: project.into(),
            chat_id: format!("chat-{}", seq % 5),
            source_seq: seq,
            agent: if seq % 2 == 0 { "codex" } else { "opencode" }.into(),
            model: None,
            kind: "tool_call",
            occurred_at_ms: now - (200 - seq as i64) * 60_000,
            tool_name: Some("edit_file".into()),
            relative_path: Some(format!("crates/engine/src/mod_{}.rs", seq % 12)),
            outcome: Some("ok".into()),
            input_tokens: Some(250),
            cached_input_tokens: None,
            output_tokens: Some(60),
            reasoning_tokens: None,
            duration_ms: Some(30),
        })))
        .unwrap();
    }
    wait_for_events(&svc, project, 200);

    for i in 0..30 {
        svc.create_fact(&NewMemoryFact {
            project_id: project.into(),
            chat_id: None,
            kind: if i % 3 == 0 {
                FactKind::Decision
            } else {
                FactKind::Convention
            },
            scope: FactScope::Project,
            content: format!(
                "Memory compaction decision {i} keeps durable project facts in SQLite WAL"
            ),
            source: FactSource::Observed,
            source_agent: Some("codex".into()),
            source_model: None,
            source_event_seq: None,
            source_path: Some(format!("crates/engine/src/mod_{}.rs", i % 12)),
            confidence: 0.85,
            user_confirmed: i == 0,
            valid_from_ms: now - (30 - i as i64) * HOUR_MS,
        })
        .unwrap();
    }

    let opts = RetrievalOptions {
        max_tokens: 240,
        limit: 12,
        include_events: true,
        include_facts: true,
        include_symbols: true,
        include_claims: true,
        active_paths: vec!["crates/engine/src/mod_0.rs".into()],
    };
    let start = Instant::now();
    let res = svc.retrieve(project, None, "compaction", &opts).unwrap();
    let retrieve_us = start.elapsed().as_micros();

    assert!(!res.hits.is_empty());
    assert!(res.tokens_used <= res.max_tokens);
    assert!(res.truncated, "30 facts should be trimmed to 240 tokens");

    let start_idx = Instant::now();
    let index = svc
        .project_index(
            project,
            None,
            Some(300),
            &["crates/engine/src/mod_0.rs".into()],
        )
        .unwrap();
    let index_us = start_idx.elapsed().as_micros();

    assert!(!index.hot_files.is_empty());
    assert!(!index.active_decisions.is_empty());
    assert!(index.tokens_used <= index.max_tokens);

    eprintln!(
        "perf: retrieve={}µs ({} tokens, {} hits), index={}µs ({} tokens, {} hot files)",
        retrieve_us,
        res.tokens_used,
        res.hits.len(),
        index_us,
        index.tokens_used,
        index.hot_files.len()
    );
}

#[test]
fn claims_and_agent_messages_survive_reopen_and_detect_overlaps() {
    let dir = TempDir::new().unwrap();
    let project = "proj-coord";
    let now = 100 * DAY_MS;

    {
        let svc = MemoryService::open(dir.path()).unwrap();
        assert!(svc.try_upsert_claim(&PersistedClaim {
            project_id: project.into(),
            run_id: "run-a".into(),
            chat_id: "chat-a".into(),
            agent: "codex".into(),
            key: "ui-refactor".into(),
            paths: vec!["crates/ui/src/state.rs".into()],
            intent: "Refactor state updates".into(),
            mode: ClaimMode::Exclusive,
            created_at_ms: now,
            updated_at_ms: now,
            expires_at_ms: now + HOUR_MS,
        }));
        svc.enqueue(MemoryItem::Checkpoint {
            chat_id: "writer-sync".into(),
            seq: 1,
        })
        .unwrap();
        let deadline = Instant::now() + std::time::Duration::from_secs(5);
        while svc.chat_cursor("writer-sync").unwrap().last_seq < 1 {
            assert!(Instant::now() < deadline, "queued claim did not flush");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        svc.post_agent_message(&NewAgentMessage {
            project_id: project.into(),
            from_run_id: "run-a".into(),
            from_agent: "codex".into(),
            to_agent: Some("opencode".into()),
            to_run_id: None,
            kind: "handoff".into(),
            paths: vec!["crates/ui/src/state.rs".into()],
            body: "I am editing state.rs; wait 2 min before touching WatchDocMessages.".into(),
            created_at_ms: now + 100,
            expires_at_ms: now + HOUR_MS,
        })
        .unwrap();
    }

    // Reopen fresh instance — claims & messages must persist.
    let svc = MemoryService::open(dir.path()).unwrap();
    let claims = svc.list_claims(project, now + 200).unwrap();
    assert_eq!(claims.len(), 1);
    assert_eq!(claims[0].agent, "codex");
    assert!(!overlapping_paths(&["crates/ui/src".into()], &claims[0].paths).is_empty());

    let msgs = svc
        .list_agent_messages_since(project, now, now + 200, 10)
        .unwrap();
    assert_eq!(msgs.len(), 1);
    assert_eq!(msgs[0].to_agent.as_deref(), Some("opencode"));
    assert!(msgs[0].body.contains("state.rs"));

    assert_eq!(svc.release_run_claims("run-a").unwrap(), 1);
    assert!(svc.list_claims(project, now + 200).unwrap().is_empty());
}
