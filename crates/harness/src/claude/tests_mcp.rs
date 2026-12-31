use std::path::PathBuf;

use komet_proto::{
    HarnessId, McpInjection, McpServerConfig, McpTransport, ResolvedMcpServer, RunRequest,
};
use serde_json::Value;

use crate::capabilities::supports_dynamic_mcp;
use crate::claude::ClaudeHarness;

fn resolved_github() -> ResolvedMcpServer {
    ResolvedMcpServer {
        config: McpServerConfig {
            id: "github".into(),
            name: "GitHub".into(),
            enabled: true,
            transport: McpTransport::Http,
            url: Some("https://mcp.github.com/mcp".into()),
            headers: Default::default(),
            env: Default::default(),
            command: None,
            args: vec![],
            always_load: false,
        },
        resolved_headers: [("Authorization".into(), "Bearer gh-secret".into())].into(),
        resolved_env: Default::default(),
    }
}

fn resolved_notion() -> ResolvedMcpServer {
    ResolvedMcpServer {
        config: McpServerConfig {
            id: "notion".into(),
            name: "Notion".into(),
            enabled: true,
            transport: McpTransport::Sse,
            url: Some("https://mcp.notion.com/sse".into()),
            headers: Default::default(),
            env: Default::default(),
            command: None,
            args: vec![],
            always_load: false,
        },
        resolved_headers: Default::default(),
        resolved_env: Default::default(),
    }
}

fn base_request_with_mcp(externals: Vec<ResolvedMcpServer>) -> RunRequest {
    RunRequest {
        prompt: "hi".into(),
        harness: Some(HarnessId::ClaudeCode),
        model: None,
        reasoning: None,
        model_options: serde_json::Map::new(),
        cwd: String::new(),
        sandbox: komet_proto::SandboxLevel::DangerFullAccess,
        sandbox_options: None,
        auto_approve: true,
        attachments: vec![],
        permission_timeout_ms: None,
        worktree: None,
        resume: None,
        use_mcp: true,
        mcp: Some(McpInjection {
            server_name: "komet".into(),
            url: "http://127.0.0.1:9/mcp".into(),
            auth_token: "tok".into(),
        }),
        mcp_external: externals,
    }
}

fn extract_mcp_config(cmd: &tokio::process::Command) -> Value {
    let std_cmd = cmd.as_std();
    let args: Vec<String> = std_cmd
        .get_args()
        .map(|a| a.to_string_lossy().to_string())
        .collect();
    let idx = args
        .iter()
        .position(|a| a == "--mcp-config")
        .expect("--mcp-config present");
    let json_str = &args[idx + 1];
    serde_json::from_str(json_str).expect("valid mcp json")
}

#[test]
fn claude_mcp_config_merges_without_duplicate() {
    let req = base_request_with_mcp(vec![resolved_github(), resolved_notion()]);
    let h = ClaudeHarness::new();
    let cmd = h.build_command(&PathBuf::from("claude"), &req);
    let cfg = extract_mcp_config(&cmd);
    assert_eq!(cfg["mcpServers"].as_object().unwrap().len(), 3); // komet + gh + notion
}

#[test]
fn composio_secret_is_not_serialized_into_claude_process_arguments() {
    let mut composio = resolved_github();
    composio.config.id = "composio".into();
    composio.config.name = "Composio".into();
    composio.config.url = Some("https://connect.composio.dev/mcp".into());
    composio.resolved_headers =
        [("x-consumer-api-key".into(), "secret-consumer-key".into())].into();
    let cmd = ClaudeHarness::new().build_command(
        &PathBuf::from("claude"),
        &base_request_with_mcp(vec![composio]),
    );
    let args: Vec<String> = cmd
        .as_std()
        .get_args()
        .map(|arg| arg.to_string_lossy().to_string())
        .collect();
    assert!(!args.iter().any(|arg| arg.contains("secret-consumer-key")));
    assert!(!args.iter().any(|arg| arg.contains("connect.composio.dev")));
}

/// The 1M context window rides the model id as a `[1m]` suffix. Ids discovered
/// from the CLI's own `list_models` can already carry it (`opus[1m]`), so the
/// suffix must never be doubled on the wire.
#[test]
fn claude_model_suffix_is_not_doubled_for_live_alias_ids() {
    let model_arg = |model: &str, one_m: bool| -> String {
        let mut req = base_request_with_mcp(vec![]);
        req.model = Some(model.to_owned());
        if one_m {
            req.model_options
                .insert("contextWindow".into(), Value::String("1m".into()));
        }
        let cmd = ClaudeHarness::new().build_command(&PathBuf::from("claude"), &req);
        let args: Vec<String> = cmd
            .as_std()
            .get_args()
            .map(|a| a.to_string_lossy().to_string())
            .collect();
        let idx = args
            .iter()
            .position(|a| a == "--model")
            .expect("--model present");
        args[idx + 1].clone()
    };

    assert_eq!(model_arg("sonnet", true), "sonnet[1m]");
    assert_eq!(model_arg("sonnet", false), "sonnet");
    assert_eq!(model_arg("opus[1m]", true), "opus[1m]");
}

#[test]
fn capability_matrix_reports_codex_status() {
    assert_eq!(supports_dynamic_mcp(HarnessId::ClaudeCode), (true, ""));
    assert_eq!(supports_dynamic_mcp(HarnessId::Opencode), (true, ""));
    assert_eq!(supports_dynamic_mcp(HarnessId::Grok), (true, ""));
    assert_eq!(supports_dynamic_mcp(HarnessId::Hermes), (true, ""));
    assert_eq!(supports_dynamic_mcp(HarnessId::Pi), (true, ""));
    // Cline's native ACP server accepts `mcpServers` at `session/new` like
    // the other ACP agents (verified live against `cline --acp` 3.0.62).
    assert_eq!(supports_dynamic_mcp(HarnessId::Cline), (true, ""));
    // Qoder's ACP server exposes the CLI's MCP servers at `session/new`.
    assert_eq!(supports_dynamic_mcp(HarnessId::Qoder), (true, ""));
    // Devin's ACP server advertises HTTP/SSE MCP support at `initialize`.
    assert_eq!(supports_dynamic_mcp(HarnessId::Devin), (true, ""));
    assert_eq!(supports_dynamic_mcp(HarnessId::Mock), (true, ""));
    assert_eq!(
        supports_dynamic_mcp(HarnessId::Codex),
        (
            false,
            "Ce provider ne supporte pas l'injection MCP dynamique"
        )
    );
    assert_eq!(
        supports_dynamic_mcp(HarnessId::Cursor),
        (
            false,
            "Ce provider ne supporte pas l'injection MCP dynamique"
        )
    );
    assert_eq!(
        supports_dynamic_mcp(HarnessId::Antigravity),
        (
            false,
            "Ce provider ne supporte pas l'injection MCP dynamique"
        )
    );
    for harness in [HarnessId::Copilot, HarnessId::Muse] {
        assert_eq!(
            supports_dynamic_mcp(harness),
            (
                false,
                "Ce provider ne supporte pas l'injection MCP dynamique"
            )
        );
    }
}

#[test]
fn claude_mcp_dedup_by_id_and_url() {
    // Duplicate github twice — should dedup to 1 + komet + notion = 3
    let req = base_request_with_mcp(vec![
        resolved_github(),
        resolved_github(),
        resolved_notion(),
    ]);
    let h = ClaudeHarness::new();
    let cmd = h.build_command(&PathBuf::from("claude"), &req);
    let cfg = extract_mcp_config(&cmd);
    assert_eq!(cfg["mcpServers"].as_object().unwrap().len(), 3);
}

#[test]
fn claude_mcp_dedup_by_url_suppresses_duplicate_url() {
    let mut gh2 = resolved_github();
    gh2.config.id = "github2".into();
    // same url as github, different id — url dedup should suppress
    let req = base_request_with_mcp(vec![resolved_github(), gh2]);
    let h = ClaudeHarness::new();
    let cmd = h.build_command(&PathBuf::from("claude"), &req);
    let cfg = extract_mcp_config(&cmd);
    // komet + only one of the github ids
    assert_eq!(cfg["mcpServers"].as_object().unwrap().len(), 2);
}

#[test]
fn strict_mcp_config_only_when_overlay_touches_claude_mcp() {
    use crate::ext::{ExtKind, ExtOverlay, Origin};

    let dir = tempfile::tempdir().unwrap();
    let mut overlay = ExtOverlay::empty(dir.path().join("overlay.json"));
    let mut komet = serde_json::Map::new();
    komet.insert(
        "komet".into(),
        serde_json::json!({"type": "http", "url": "http://127.0.0.1:9/mcp"}),
    );

    // No overlay entries → legacy path, no strict document.
    assert!(super::strict_mcp_config(&overlay, "/tmp", &komet).is_none());

    // Any explicit Claude MCP entry activates strict mode; the komet-injected
    // server always survives the merge.
    overlay
        .set_enabled(
            ExtKind::McpServer,
            Origin::External,
            HarnessId::ClaudeCode,
            "native-x",
            false,
        )
        .unwrap();
    let (document, count) = super::strict_mcp_config(&overlay, "/tmp", &komet).unwrap();
    let value: Value = serde_json::from_str(&document).expect("valid mcp json");
    assert!(value["mcpServers"]["komet"].is_object());
    assert!(count >= 1);
}
