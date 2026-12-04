# Composio key and catalog refresh — design

## Intent

Make a valid Composio Platform key visibly remain configured when catalog loading fails, and prevent the empty initial search from being sent as a search filter. Preserve the current Komet-only connector architecture and Extensions layout.

## Goals

- Omit the optional `search` parameter when the query is blank.
- Keep the setup form from reappearing after the key is accepted just because listing integrations fails; show a useful retryable error instead.
- Preserve safe Composio error details (message/request ID) without logging or returning credentials.
- Keep Composio credentials and MCP tools scoped to Komet; do not alter external agent MCP configuration.

## Non-goals

- Redesigning the Composio setup screen, connector sections, categories, or OAuth flow.
- Changing key types, API versions, Composio user identity, or connector execution permissions.

## Approaches

1. **Selected — targeted API + refresh-state fix.** Omit blank search, retain the configured state independently of catalog results, and expose sanitized API diagnostics. This addresses the observed failure without replacing the existing UI or connector architecture.
2. **Move the full catalog flow into Extensions.** This would create a wider UI and navigation change and is unnecessary to fix the failed key flow.
3. **Retry or ignore HTTP 400.** This hides the invalid request and can leave the catalog misleadingly empty, so it is rejected.

## Constraints and implementation calls

- Follow the current Composio REST v3.1 toolkit-list contract: `search` is optional; an omitted search returns the catalog.
- Never expose the Platform API key in error messages, logs, or UI.
- Existing workspace changes must be preserved; edit only the Composio request/error handling and refresh state needed for this behavior.
- Add regression tests for blank/nonblank toolkit search parameters and configured-state retention on catalog failure.
