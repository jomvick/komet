use komet_harness::context::{
    KOMET_CONTEXT_CLOSE, KOMET_CONTEXT_OPEN, MAX_KOMET_CONTEXT_CHARS, inject_komet_environment,
    komet_environment_block,
};
use komet_proto::{HarnessId, McpInjection, RunRequest, SandboxLevel};

fn sample_request(prompt: &str, cwd: &str, with_mcp: bool) -> RunRequest {
    RunRequest {
        prompt: prompt.into(),
        harness: None,
        model: None,
        reasoning: None,
        model_options: Default::default(),
        cwd: cwd.into(),
        sandbox: SandboxLevel::WorkspaceWrite,
        sandbox_options: None,
        auto_approve: false,
        resume: None,
        attachments: vec![],
        worktree: None,
        permission_timeout_ms: None,
        use_mcp: with_mcp,
        mcp: with_mcp.then(|| McpInjection {
            url: "http://127.0.0.1:1/mcp".into(),
            server_name: "komet".into(),
            auth_token: "test-token".into(),
        }),
        mcp_external: vec![],
    }
}

#[test]
fn every_harness_receives_concise_deduplicated_komet_context() {
    let cwd = "/workspace/komet";
    for harness in HarnessId::ALL {
        let block = komet_environment_block(harness, cwd, false);
        assert!(block.starts_with(KOMET_CONTEXT_OPEN), "{harness:?}");
        assert!(block.ends_with(KOMET_CONTEXT_CLOSE), "{harness:?}");
        assert!(
            block.chars().count() <= MAX_KOMET_CONTEXT_CHARS,
            "{harness:?} block too long: {} chars",
            block.chars().count()
        );
        assert!(
            block.contains(harness.display_name()),
            "{harness:?} missing display name"
        );
        assert!(block.contains(cwd), "{harness:?} missing workspace cwd");
        assert!(
            block.contains("native identity"),
            "{harness:?} must preserve native identity"
        );
        assert!(
            !block.contains("Komet MCP tools"),
            "{harness:?} should not advertise MCP tools when disabled"
        );

        let mut req = sample_request("Explain main.rs", cwd, false);
        inject_komet_environment(&mut req, harness);
        assert_eq!(req.prompt.matches(KOMET_CONTEXT_OPEN).count(), 1);
        assert!(req.prompt.ends_with("Explain main.rs"));

        // Idempotent: injecting again does not duplicate the block.
        let once = req.prompt.clone();
        inject_komet_environment(&mut req, harness);
        assert_eq!(req.prompt, once);
        assert_eq!(req.prompt.matches(KOMET_CONTEXT_OPEN).count(), 1);

        // MCP tools are mentioned only when actually attached.
        let mut mcp_req = sample_request("Check repo", cwd, true);
        inject_komet_environment(&mut mcp_req, harness);
        assert!(mcp_req.prompt.contains("Komet MCP tools"));

        // Slash commands are left untouched.
        let mut slash_req = sample_request("/help", cwd, false);
        inject_komet_environment(&mut slash_req, harness);
        assert_eq!(slash_req.prompt, "/help");
    }
}
