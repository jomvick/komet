import ael
import ael.impl
import ael.ref

ael.Component("komet_proto") {
    title = "Shared protocol types"
    statement = "Defines the serialized domain and RPC types shared by Komet's engine, UI, and adapters."
}

ael.Component("komet_doc") {
    title = "Collaborative document model"
    statement = "Defines Komet's Loro session and workspace-registry schemas, mirrors, and command ledger."
    uses = [ael.Use(ref.component("komet_proto")) { purpose = "Uses shared domain types in the Loro document schema." }]
}

ael.Component("komet_sync") {
    title = "Sync client"
    statement = "Connects local document state to optional self-hosted Loro rooms and persists local snapshots."
    uses = [ael.Use(ref.component("komet_doc")) { purpose = "Synchronizes Komet's Loro document model and snapshots." }]
}

ael.Component("komet_harness") {
    title = "Agent harnesses"
    statement = "Adapts supported agent protocols and capabilities to Komet's shared harness contract."
    uses = [ael.Use(ref.component("komet_proto")) { purpose = "Maps provider protocol events to shared agent types." }]
    forbids = [
        ael.Forbid(ref.component("komet_engine")) { reason = "Agent adapters implement the harness contract; engine session policy belongs in the engine." }
        ael.Forbid(ref.component("komet_ui")) { reason = "Agent adapters expose capabilities as data and do not depend on presentation code." }
    ]
}

ael.Component("komet_engine") {
    title = "Local engine"
    statement = "Owns sessions, agent execution, workspace resources, doc hosting, and local device services."
    uses = [
        ael.Use(ref.component("komet_proto")) { purpose = "Uses shared domain and RPC types." }
        ael.Use(ref.component("komet_doc")) { purpose = "Hosts session documents and executes their durable command queue." }
        ael.Use(ref.component("komet_sync")) { purpose = "Persists local documents and optionally joins sync rooms." }
        ael.Use(ref.component("komet_harness")) { purpose = "Runs agents through the common harness interface." }
        ael.Use(ref.component("komet_rpc")) { purpose = "Serves typed UI and control requests." }
        ael.Use(ref.component("komet_update")) { purpose = "Coordinates application update and restart operations." }
        ael.Use(ref.component("komet_term")) { purpose = "Pumps PTY output through the shared terminal emulator." }
        ael.Use(ref.component("komet_memory")) { purpose = "Builds local-only project-memory context and tools." }
        ael.Use(ref.component("komet_syntax")) { purpose = "Uses syntax services for engine-side workspace operations." }
    ]
    forbids = [ael.Forbid(ref.component("komet_ui")) { reason = "The engine is a headless backend and must not depend on the gpui viewport." }]
}

ael.Component("komet_memory") {
    title = "Project memory"
    statement = "Stores and retrieves privacy-filtered project activity and facts locally on each device."
    forbids = [
        ael.Forbid(ref.component("komet_sync")) { reason = "Project memory is per-device local data and is never session/workspace synced." }
        ael.Forbid(ref.component("komet_sync_server")) { reason = "Project memory is per-device local data and is never session/workspace synced." }
    ]
}

ael.Component("komet_rpc") {
    title = "Engine RPC"
    statement = "Transports typed UI and control requests over local sockets, in-process channels, and device rooms."
    uses = [ael.Use(ref.component("komet_sync")) { purpose = "Carries device-room relay traffic through the shared sync client." }]
}

ael.Component("komet_term") {
    title = "Terminal core"
    statement = "Provides a UI-independent terminal emulator and text projection shared by the engine and UI."
    forbids = [ael.Forbid(ref.component("komet_ui")) { reason = "The terminal emulator core is explicitly gpui-free and shared by UI and engine." }]
}

ael.Component("komet_ui") {
    title = "Desktop UI"
    statement = "Renders and controls Komet through gpui, using the typed engine RPC boundary."
    uses = [
        ael.Use(ref.component("komet_proto")) { purpose = "Renders shared domain and request types." }
        ael.Use(ref.component("komet_doc")) { purpose = "Renders mirrored session and workspace document state." }
        ael.Use(ref.component("komet_engine")) { purpose = "Uses local engine capabilities and state models." }
        ael.Use(ref.component("komet_harness")) { purpose = "Displays the capability and interaction surfaces of agent harnesses." }
        ael.Use(ref.component("komet_rpc")) { purpose = "Sends commands and subscribes to engine streams." }
        ael.Use(ref.component("komet_update")) { purpose = "Presents update status and apply actions." }
        ael.Use(ref.component("komet_term")) { purpose = "Renders terminal state produced by the shared terminal core." }
        ael.Use(ref.component("komet_syntax")) { purpose = "Highlights code with the UI-independent syntax contract." }
    ]
}

ael.Component("komet_syntax") {
    title = "Syntax highlighting"
    statement = "Provides tree-sitter highlighting contracts without depending on UI, RPC, or engine layers."
    forbids = [
        ael.Forbid(ref.component("komet_engine")) { reason = "Syntax highlighting is a pure leaf library and has no engine policy." }
        ael.Forbid(ref.component("komet_rpc")) { reason = "Syntax highlighting is a pure leaf library and has no transport responsibilities." }
        ael.Forbid(ref.component("komet_ui")) { reason = "The tree-sitter highlighting contract is independent of gpui rendering." }
    ]
}

ael.Component("komet_update") {
    title = "Self-updater"
    statement = "Stages versioned application updates and coordinates platform service or bundle restarts."
}

ael.Component("komet_sync_server") {
    title = "Self-hosted sync server"
    statement = "Serves authenticated Loro rooms and blob storage for explicitly configured Komet devices."
    uses = [
        ael.Use(ref.component("komet_doc")) { purpose = "Validates and materializes Loro document room state." }
        ael.Use(ref.component("komet_sync")) { purpose = "Shares the client room frame and wire protocol implementation." }
        ael.Use(ref.component("komet_rpc")) { purpose = "Uses typed device-room relay frame handling." }
    ]
}

ael.Component("komet") {
    title = "Komet executable"
    statement = "Composes the headed application, headless engine, daemon, and standalone sync-server entrypoints."
    uses = [
        ael.Use(ref.component("komet_engine")) { purpose = "Runs the local engine behind headed and headless entrypoints." }
        ael.Use(ref.component("komet_proto")) { purpose = "Uses shared request and domain types in CLI entrypoints." }
        ael.Use(ref.component("komet_rpc")) { purpose = "Connects the executable to engine RPC services." }
        ael.Use(ref.component("komet_ui")) { purpose = "Composes the headed desktop interface." }
        ael.Use(ref.component("komet_update")) { purpose = "Exposes update and restart behavior from the executable." }
        ael.Use(ref.component("komet_sync_server")) { purpose = "Hosts the standalone self-hosted sync server binary." }
    ]
}

ael.Component("site") {
    title = "Komet public website"
    statement = "Publishes Komet product, feature, and download information as a Next.js site."
}

ael.Component("tooling") {
    title = "Build and development tooling"
    statement = "Provides repository-local demos, smoke tests, probes, and platform packaging scripts."
}

ael.Interface("session_document") {
    mechanism = "format"
    compatibility = "Preserve Loro container names and shapes consumed by the sync tail materializer."
    title = "Session document format"
    statement = "Defines the durable Loro session document schema shared by local storage and optional sync."
}

ael.Interface("rpc_frames") {
    mechanism = "wire"
    compatibility = "The in-process and WebSocket transports carry the same typed Komet RPC messages."
    title = "Engine RPC frames"
    statement = "Carries typed request, response, and stream messages between the UI and engine."
}

ael.Interface("loro_room_frames") {
    mechanism = "wire"
    compatibility = "The Komet sync client and self-hosted server are controlled implementations of one protocol."
    title = "Loro room frames"
    statement = "Exchanges Loro document updates, version vectors, acknowledgements, and presence over WebSocket rooms."
}

ael.Invariant("command_claim_before_execution") {
    category = "consistency"
    scope = [ref.component("komet_doc"), ref.component("komet_engine")]
    title = "Claim commands before execution"
    statement = "The host deduplicates each durable command and records it as processed before dispatch; only the host writes command outcomes."
}

ael.Invariant("session_doc_converges") {
    category = "consistency"
    scope = [ref.component("komet_doc"), ref.component("komet_sync")]
    title = "Session documents converge"
    statement = "Concurrent session-document edits merge through Loro and peers converge after room updates are exchanged."
}

ael.Invariant("access_policy_is_explicit") {
    category = "security"
    scope = [ref.component("komet_harness"), ref.component("komet_engine"), ref.component("komet_proto")]
    title = "Access policy is explicit"
    statement = "Every harness access control uses a declared native mechanism, an explicit ACP permission fallback, or rejects/hides unsupported behavior; dropped permission resolvers deny rather than allow."
}

ael.Invariant("protected_uploads_require_bearer") {
    category = "security"
    scope = [ref.component("komet_sync_server")]
    title = "Protected uploads require bearer auth"
    statement = "Protected chat2 upload handlers require the configured bearer token before accepting upload content."
}

ael.Invariant("blob_paths_stay_rooted") {
    category = "security"
    scope = [ref.component("komet_sync_server")]
    title = "Blob paths stay rooted"
    statement = "Blob read and write paths cannot escape the configured blob directory."
}

ael.State(ref.component("komet_doc"), "session_document_state") {
    form = "model"
    persistence = "disk"
    access = "shared_write"
    consistency = "Loro CRDT merge; peers converge after sync updates are exchanged."
    title = "Session document state"
    statement = "Local durable Loro session state, optionally replicated through configured sync rooms."
    preserves = [ref.invariant("command_claim_before_execution"), ref.invariant("session_doc_converges")]
}

ael.State(ref.component("komet_engine"), "run_journal") {
    form = "log"
    persistence = "disk"
    access = "owner_only"
    concurrency = "single_owner"
    title = "Run journal"
    statement = "Per-session durable event log used for sequence replay and crash recovery."
    preserves = [ref.invariant("command_claim_before_execution")]
}

ael.State(ref.component("komet_sync_server"), "room_log") {
    form = "log"
    persistence = "disk"
    access = "owner_only"
    title = "Room log"
    statement = "SQLite-backed ordered room history and checkpoint metadata for self-hosted sync."
    preserves = [ref.invariant("protected_uploads_require_bearer"), ref.invariant("blob_paths_stay_rooted")]
}

ael.Operation(ref.component("komet_doc"), "evaluate_command") {
    title = "Evaluate durable command"
    statement = "Classifies a pending command as executable, duplicate, expired, or superseded against the host's current context."
    reads = [ref.component("komet_doc").state("session_document_state")]
    pre = ["The caller supplies the processed-command ledger, command entries, and current session context."]
    post = ["Duplicate commands are skipped; expired or superseded commands are not executed."]
    preserves = [ref.invariant("command_claim_before_execution")]
}

ael.Operation(ref.component("komet_engine"), "drain_doc_commands") {
    title = "Drain document commands"
    statement = "The host evaluates pending document commands, records a processed claim before dispatch, and writes the outcome back to the document."
    calls = [ref.component("komet_doc").operation("evaluate_command")]
    effects = ["io"]
    reads = [ref.component("komet_doc").state("session_document_state")]
    writes = [ref.component("komet_doc").state("session_document_state")]
    post = ["A previously claimed command is not executed a second time after replay or restart."]
    preserves = [ref.invariant("command_claim_before_execution")]
}

ael.Operation(ref.component("komet_engine"), "recover_stale_runs") {
    title = "Recover stale runs"
    statement = "Finds eligible crashed sessions, resumes them within the bounded retry policy, and records unrecoverable interruptions."
    effects = ["io"]
    reads = [ref.component("komet_engine").state("run_journal")]
    writes = [ref.component("komet_engine").state("run_journal")]
    post = ["Recovered output resumes from the durable sequence; interrupted segments are marked aborted when recovery cannot continue."]
    preserves = [ref.invariant("command_claim_before_execution")]
}

ael.Operation(ref.component("komet_harness"), "map_access_policy") {
    title = "Map agent access policy"
    statement = "Maps declared Komet access levels to each harness's native permission control or the explicit ACP fallback."
    preserves = [ref.invariant("access_policy_is_explicit")]
}

ael.Operation(ref.component("komet_harness"), "declare_interaction_surface") {
    title = "Declare interaction surface"
    statement = "Reports the questions, compaction, subagent, plan, and tool-progress behavior an adapter actually maps."
    preserves = [ref.invariant("access_policy_is_explicit")]
}

ael.Operation(ref.component("komet_sync"), "exchange_room_updates") {
    interface = ref.interface("loro_room_frames")
    title = "Exchange room updates"
    statement = "Joins a Loro room, backfills missing state, and sends or applies document updates with acknowledgements."
    effects = ["io"]
    reads = [ref.component("komet_doc").state("session_document_state")]
    writes = [ref.component("komet_doc").state("session_document_state")]
    preserves = [ref.invariant("session_doc_converges")]
}

ael.Operation(ref.component("komet_sync_server"), "append_room_rows") {
    title = "Append room rows"
    statement = "Appends bounded room updates in monotonic sequence order and deduplicates retried batches."
    effects = ["io"]
    writes = [ref.component("komet_sync_server").state("room_log")]
}

ael.Operation(ref.component("komet_sync_server"), "authorize_protected_uploads") {
    title = "Authorize protected uploads"
    statement = "Requires bearer authentication for protected chat2 uploads and confines blob paths to the configured storage directory."
    effects = ["io"]
    preserves = [ref.invariant("protected_uploads_require_bearer"), ref.invariant("blob_paths_stay_rooted")]
}

ael.Operation(ref.component("komet_rpc"), "dispatch_rpc") {
    interface = ref.interface("rpc_frames")
    title = "Dispatch RPC"
    statement = "Routes typed requests to their service and returns typed replies or streams over the selected transport."
    effects = ["io"]
}

impl.Bind(ref.interface("session_document")) {
    code = [impl.symbol("SessionDoc")]
    verified_by = [impl.symbol("two_peers_converge_on_concurrent_inserts", file="crates/doc/src/schema.rs")]
}

impl.Bind(ref.interface("rpc_frames")) {
    code = [impl.symbol("ClientFrame", file="crates/rpc/src/lib.rs"), impl.symbol("ServerFrame", file="crates/rpc/src/lib.rs")]
    verified_by = [impl.symbol("websocket_round_trip", file="crates/rpc/src/lib.rs")]
}

impl.Bind(ref.interface("loro_room_frames")) {
    code = [impl.symbol("RoomClient", file="crates/sync/src/room.rs")]
    verified_by = [impl.symbol("join_backfills_server_state_into_fresh_doc", file="crates/sync/src/room/tests.rs")]
}

impl.Bind(ref.invariant("command_claim_before_execution")) {
    verified_by = [
        impl.symbol("processed_commands_are_skipped", file="crates/doc/src/commands.rs")
        impl.symbol("queued_run_command_executes_end_to_end", file="crates/engine/tests/e2e.rs")
    ]
}

impl.Bind(ref.invariant("session_doc_converges")) {
    verified_by = [
        impl.symbol("two_peers_converge_on_concurrent_inserts", file="crates/doc/src/schema.rs")
        impl.symbol("local_updates_push_ack_and_broadcast_to_peer", file="crates/sync/src/room/tests.rs")
    ]
}

impl.Bind(ref.invariant("access_policy_is_explicit")) {
    verified_by = [
        impl.symbol("sandbox_surface_declares_a_native_first_branch_per_harness", file="crates/harness/tests/acp.rs")
        impl.symbol("other_provider_with_options_rejected", file="crates/engine/tests/sandbox_validation.rs")
        impl.symbol("acp_access_level_auto_resolves_permissions", file="crates/harness/src/acp/mod.rs")
    ]
}

impl.Bind(ref.invariant("protected_uploads_require_bearer")) {
    verified_by = [impl.symbol("chat2_uploads_require_the_bearer", file="crates/sync-server/src/lib.rs")]
}

impl.Bind(ref.invariant("blob_paths_stay_rooted")) {
    verified_by = [
        impl.symbol("blob_put_rejects_paths_outside_the_blob_directory", file="crates/sync-server/src/lib.rs")
        impl.symbol("blob_get_rejects_paths_outside_the_blob_directory", file="crates/sync-server/src/lib.rs")
    ]
}

impl.Bind(ref.component("komet_doc").operation("evaluate_command")) {
    code = [impl.symbol("evaluate_command", file="crates/doc/src/commands.rs")]
    verified_by = [impl.symbol("processed_commands_are_skipped", file="crates/doc/src/commands.rs")]
}

impl.Bind(ref.component("komet_engine").operation("drain_doc_commands")) {
    code = [impl.symbol("DocHost::drain_commands", file="crates/engine/src/doc_host.rs")]
    verified_by = [impl.symbol("queued_run_command_executes_end_to_end", file="crates/engine/tests/e2e.rs")]
}

impl.Bind(ref.component("komet_engine").operation("recover_stale_runs")) {
    code = [impl.symbol("SessionsEngine::recover_stale", file="crates/engine/src/sessions.rs")]
    verified_by = [
        impl.symbol("fresh_crash_auto_resumes_and_notes_the_interruption", file="crates/engine/tests/restart_resume.rs")
        impl.symbol("kill_crash_recovers_resume_from_journal_and_stamps_aborted", file="crates/engine/tests/restart_resume.rs")
    ]
}

impl.Bind(ref.component("komet_harness").operation("map_access_policy")) {
    code = [impl.symbol("acp_auto_permission", file="crates/harness/src/acp/mod.rs")]
    verified_by = [impl.symbol("acp_access_level_auto_resolves_permissions", file="crates/harness/src/acp/mod.rs")]
}

impl.Bind(ref.component("komet_harness").operation("declare_interaction_surface")) {
    code = [impl.symbol("interaction_surface", file="crates/harness/src/capabilities.rs")]
    verified_by = [
        impl.symbol("every_harness_id_has_a_golden_row", file="crates/harness/tests/surfaces.rs")
        impl.symbol("no_harness_is_declared_as_an_all_zero_silent_surface", file="crates/harness/tests/surfaces.rs")
    ]
}

impl.Bind(ref.component("komet_sync").operation("exchange_room_updates")) {
    code = [
        impl.symbol("RoomClient::connect", file="crates/sync/src/room.rs")
        impl.symbol("Session::handle_frame", file="crates/sync/src/room.rs")
    ]
    verified_by = [
        impl.symbol("join_backfills_server_state_into_fresh_doc", file="crates/sync/src/room/tests.rs")
        impl.symbol("local_updates_push_ack_and_broadcast_to_peer", file="crates/sync/src/room/tests.rs")
    ]
}

impl.Bind(ref.component("komet_sync_server").operation("append_room_rows")) {
    code = [impl.symbol("ChatLog::append", file="crates/sync-server/src/chat_log.rs")]
    verified_by = [impl.symbol("seq_is_monotonic_from_head_seq_and_batches_dedupe", file="crates/sync-server/src/chat_log.rs")]
}

impl.Bind(ref.component("komet_sync_server").operation("authorize_protected_uploads")) {
    code = [
        impl.symbol("require_bearer", file="crates/sync-server/src/lib.rs")
        impl.symbol("blob_path", file="crates/sync-server/src/lib.rs")
    ]
    verified_by = [
        impl.symbol("chat2_uploads_require_the_bearer", file="crates/sync-server/src/lib.rs")
        impl.symbol("blob_put_rejects_paths_outside_the_blob_directory", file="crates/sync-server/src/lib.rs")
    ]
}

impl.Bind(ref.component("komet_rpc").operation("dispatch_rpc")) {
    code = [impl.symbol("RpcService::handle", file="crates/rpc/src/lib.rs")]
    verified_by = [impl.symbol("websocket_round_trip", file="crates/rpc/src/lib.rs")]
}

impl.Bind(ref.component("site")) {
    owns = [impl.glob("komet-site/**")]
}

impl.Bind(ref.component("tooling")) {
    owns = [impl.glob("scripts/**")]
}

impl.Bind(ref.component("komet_proto")) {
    owns = [impl.glob("crates/proto/**")]
}

impl.Bind(ref.component("komet_doc")) {
    owns = [impl.glob("crates/doc/**")]
}

impl.Bind(ref.component("komet_sync")) {
    owns = [impl.glob("crates/sync/**")]
}

impl.Bind(ref.component("komet_harness")) {
    owns = [impl.glob("crates/harness/**")]
}

impl.Bind(ref.component("komet_engine")) {
    owns = [impl.glob("crates/engine/**")]
}

impl.Bind(ref.component("komet_memory")) {
    owns = [impl.glob("crates/memory/**")]
}

impl.Bind(ref.component("komet_rpc")) {
    owns = [impl.glob("crates/rpc/**")]
}

impl.Bind(ref.component("komet_term")) {
    owns = [impl.glob("crates/term/**")]
}

impl.Bind(ref.component("komet_ui")) {
    owns = [impl.glob("crates/ui/**")]
}

impl.Bind(ref.component("komet_syntax")) {
    owns = [impl.glob("crates/syntax/**")]
}

impl.Bind(ref.component("komet_update")) {
    owns = [impl.glob("crates/update/**")]
}

impl.Bind(ref.component("komet_sync_server")) {
    owns = [impl.glob("crates/sync-server/**")]
}

impl.Bind(ref.component("komet")) {
    owns = [impl.glob("apps/komet/**")]
}
