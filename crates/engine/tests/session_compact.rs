//! Komet-native session compaction (`CompactSession` RPC).
//!
//! The behaviour under test: compacting a chat (a) records a completed manual
//! compaction boundary in the chat doc, (b) snapshots the session's durable
//! state into `komet-memory` before the window is dropped, and (c) makes the
//! next turn start from a fresh harness session seeded by a `<komet-memory>`
//! briefing instead of replaying the old provider session id.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use futures::stream::BoxStream;
use tokio::sync::Mutex;

use komet_doc::{MessagePart, SessionMessageEntry};
use komet_engine::{EngineCore, HarnessRegistry};
use komet_harness::{Harness, HarnessError, RunControls};
use komet_proto::{
    AgentEvent, DoneStatus, HarnessId, Model, ReasoningLevel, RunRequest, SandboxLevel,
    SteeringMode, ToolCall,
};

const CHAT: &str = "chat-compact";

fn run_request(prompt: &str, cwd: &str) -> RunRequest {
    RunRequest {
        prompt: prompt.into(),
        harness: None,
        model: None,
        reasoning: None,
        model_options: Default::default(),
        cwd: cwd.into(),
        sandbox: SandboxLevel::WorkspaceWrite,
        sandbox_options: None,
        auto_approve: true,
        attachments: Vec::new(),
        permission_timeout_ms: None,
        use_mcp: false,
        worktree: None,
        resume: None,
        mcp: None,
        mcp_external: Vec::new(),
    }
}

fn session_started(session_id: &str, cwd: &str) -> AgentEvent {
    AgentEvent::SessionStarted {
        harness: HarnessId::Mock,
        model: "mock-1".into(),
        tools: vec![],
        cwd: cwd.into(),
        session_id: session_id.into(),
        assistant_message_id: "a-compact".into(),
    }
}

fn done(status: DoneStatus, session_id: &str) -> AgentEvent {
    AgentEvent::Done {
        status,
        result: None,
        error: None,
        session_id: Some(session_id.into()),
        reason: None,
    }
}

/// Holds the run open until interrupted, so compaction can be attempted
/// against a live session.
struct BlockingHarness;

#[async_trait]
impl Harness for BlockingHarness {
    fn id(&self) -> HarnessId {
        HarnessId::Mock
    }
    fn display_name(&self) -> &str {
        "Blocking"
    }
    fn supports_steering(&self) -> bool {
        false
    }
    fn steering_mode(&self) -> SteeringMode {
        SteeringMode::TurnBoundary
    }
    fn reasoning_levels(&self) -> &[ReasoningLevel] {
        &[ReasoningLevel::Medium]
    }
    async fn models(&self) -> Result<Vec<Model>, HarnessError> {
        Ok(vec![])
    }
    async fn run(
        &self,
        _request: RunRequest,
        controls: RunControls,
    ) -> Result<BoxStream<'static, Result<AgentEvent, HarnessError>>, HarnessError> {
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<AgentEvent, HarnessError>>(8);
        let interrupt = controls.interrupt.clone();
        tokio::spawn(async move {
            interrupt.cancelled().await;
            let _ = tx.send(Ok(done(DoneStatus::Interrupted, "hs-block"))).await;
        });
        Ok(futures::stream::unfold(rx, |mut rx| async move {
            rx.recv().await.map(|event| (event, rx))
        })
        .boxed())
    }
}

/// Records the `resume` and prompt of every run it receives, then completes
/// the turn. The auto-titler also calls this harness; it is ignored here
/// (it sends a short prompt with no project cwd).
struct RecordingHarness {
    seen: Mutex<Vec<(Option<String>, String)>>,
    cwd: String,
    script_session: String,
}

impl RecordingHarness {
    fn new(cwd: &str) -> Self {
        Self {
            seen: Mutex::new(Vec::new()),
            cwd: cwd.to_string(),
            script_session: "hs-first".into(),
        }
    }
}

#[async_trait]
impl Harness for RecordingHarness {
    fn id(&self) -> HarnessId {
        HarnessId::Mock
    }
    fn display_name(&self) -> &str {
        "Recording"
    }
    fn supports_steering(&self) -> bool {
        false
    }
    fn steering_mode(&self) -> SteeringMode {
        SteeringMode::StepBoundary
    }
    fn reasoning_levels(&self) -> &[ReasoningLevel] {
        &[ReasoningLevel::Medium]
    }
    async fn models(&self) -> Result<Vec<Model>, HarnessError> {
        Ok(vec![])
    }
    async fn run(
        &self,
        request: RunRequest,
        _controls: RunControls,
    ) -> Result<BoxStream<'static, Result<AgentEvent, HarnessError>>, HarnessError> {
        // Auto-titler probes arrive with a different cwd; only the test chat
        // runs through the recording path.
        let tracked = request.cwd == self.cwd;
        if tracked {
            self.seen
                .lock()
                .await
                .push((request.resume.clone(), request.prompt.clone()));
        }
        let events = vec![
            Ok(session_started(&self.script_session, &self.cwd)),
            Ok(AgentEvent::ToolCall {
                id: "t1".into(),
                call: ToolCall::EditFile {
                    path: format!("{}/src/lib.rs", self.cwd),
                    old_string: None,
                    new_string: None,
                },
            }),
            Ok(AgentEvent::ToolResult {
                id: "t1".into(),
                is_error: false,
                output: None,
                diff: None,
            }),
            Ok(done(DoneStatus::Completed, &self.script_session)),
        ];
        Ok(futures::stream::iter(events).boxed())
    }
}

fn assemble(dir: &std::path::Path, harness: Arc<dyn Harness>) -> EngineCore {
    let registry = HarnessRegistry::new();
    registry.register(harness);
    EngineCore::assemble(dir, Arc::new(registry), HarnessId::Mock, None)
        .expect("engine core assembles")
}

async fn wait_for<F>(mut predicate: F, what: &str)
where
    F: FnMut() -> bool,
{
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !predicate() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for {what}"
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
}

fn entries(core: &EngineCore) -> Vec<SessionMessageEntry> {
    core.doc_host
        .open(CHAT)
        .expect("open chat")
        .doc()
        .read_entries()
        .expect("read entries")
}

#[tokio::test(flavor = "multi_thread")]
async fn compact_session_records_boundary_and_resets_the_next_turn() {
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path().join("project");
    std::fs::create_dir_all(project.join("src")).unwrap();
    std::fs::write(project.join("src/lib.rs"), "pub fn hello() {}\n").unwrap();
    let cwd = project.to_string_lossy().to_string();

    let harness = Arc::new(RecordingHarness::new(&cwd));
    let core = assemble(dir.path(), harness.clone());

    // Turn one: a normal fresh session (no resume token yet).
    core.sessions
        .dispatch(CHAT, HarnessId::Mock, run_request("first turn", &cwd), None)
        .await
        .expect("dispatch first turn");
    wait_for(
        || core.sessions.session_status(CHAT).is_some(),
        "first turn to register",
    )
    .await;
    wait_for(|| !core.sessions.is_running(CHAT), "first turn to finish").await;

    let first = harness.seen.lock().await.clone();
    assert_eq!(first.len(), 1, "one recorded run: {first:?}");
    assert_eq!(first[0].0, None, "first turn has no resume token");

    // Compacting while idle succeeds and reports what it captured.
    let reply = core
        .sessions
        .compact_session(CHAT)
        .expect("compact succeeds");
    assert_eq!(reply["status"], "ok");
    assert!(
        reply["compactionId"]
            .as_str()
            .is_some_and(|id| id.starts_with("komet-compact-")),
        "unexpected compaction id: {reply}"
    );

    // The boundary is in the doc as a completed manual compaction part.
    let compaction = entries(&core)
        .into_iter()
        .flat_map(|entry| entry.parts)
        .find_map(|part| match part {
            MessagePart::Compaction {
                status,
                trigger,
                compaction_id,
                ..
            } => Some((status, trigger, compaction_id)),
            _ => None,
        })
        .expect("compaction boundary recorded in the doc");
    assert_eq!(compaction.0, komet_proto::CompactionStatus::Completed);
    assert_eq!(compaction.1.as_deref(), Some("manual"));
    assert!(compaction.2.starts_with("komet-compact-"));

    // Turn two must NOT resume the old provider session, and must be seeded
    // with a `<komet-memory>` briefing instead.
    core.sessions
        .dispatch(
            CHAT,
            HarnessId::Mock,
            run_request("after compact", &cwd),
            None,
        )
        .await
        .expect("dispatch second turn");
    wait_for(|| !core.sessions.is_running(CHAT), "second turn to finish").await;

    let seen = harness.seen.lock().await.clone();
    assert_eq!(seen.len(), 2, "two recorded runs: {seen:?}");
    assert_eq!(
        seen[1].0, None,
        "the post-compaction turn must drop the provider resume token"
    );
    assert!(
        seen[1].1.contains("<komet-memory>"),
        "post-compaction prompt must carry the memory briefing: {}",
        seen[1].1
    );
    assert!(
        !seen[1].1.contains("<komet-memory-delta>"),
        "a freshly compacted session gets a briefing, not a delta"
    );

    // The snapshot fact survived into the store.
    let indexer = core.memory.as_ref().expect("memory indexer wired");
    let project_id = komet_memory::project_id_for(&cwd);
    let facts = indexer
        .service()
        .facts(&project_id, None, true, 50)
        .expect("facts");
    assert!(
        facts
            .iter()
            .any(|f| f.content.contains("src/lib.rs") && f.content.contains("compacted snapshot")),
        "compaction snapshot missing from memory: {facts:?}"
    );
}

/// The popover's disabled state can lag the engine, so the engine itself
/// must refuse to compact underneath a live run — and must not leave a
/// compaction boundary in the doc when it refuses.
#[tokio::test(flavor = "multi_thread")]
async fn compact_session_refuses_while_a_run_is_live() {
    let dir = tempfile::tempdir().unwrap();
    let core = assemble(dir.path(), Arc::new(BlockingHarness));

    core.sessions
        .dispatch(
            CHAT,
            HarnessId::Mock,
            run_request("hold the run open", "/tmp"),
            None,
        )
        .await
        .expect("dispatch");

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !core.sessions.is_running(CHAT) {
        assert!(tokio::time::Instant::now() < deadline, "run never started");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let err = core
        .sessions
        .compact_session(CHAT)
        .expect_err("compaction must be refused while a run is live");
    assert!(
        err.contains("active run"),
        "unexpected refusal reason: {err}"
    );

    // No boundary was recorded by the refused attempt.
    assert!(
        core.doc_host
            .open(CHAT)
            .ok()
            .and_then(|h| h.doc().read_entries().ok())
            .unwrap_or_default()
            .iter()
            .all(|entry| !entry
                .parts
                .iter()
                .any(|p| matches!(p, MessagePart::Compaction { .. }))),
        "a refused compaction must not write a boundary part"
    );

    // Once the run is gone, compaction is allowed again.
    core.sessions.interrupt(CHAT).await.expect("interrupt");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while core.sessions.is_running(CHAT) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "run never settled after interrupt"
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    core.sessions
        .compact_session(CHAT)
        .expect("compaction succeeds once the run is gone");
}
