# Extension logos and empty Komet skills section — design

## Intent

Make the Extensions screen easier to scan by showing authentic brand marks for MCP servers and Composio catalog apps, and make the Komet-managed skills destination discoverable before and after installing a skill.

## Goals

- Resolve known MCP server names/IDs to authentic locally embedded brand SVGs, including Browser Use / Chrome DevTools and Composio.
- Use the authentic logo assets already available for Composio catalog applications, and add local static assets only where needed.
- Keep a neutral plug mark for user-defined servers that cannot be identified reliably; never imply an incorrect brand.
- Always show the “Installed in Komet” skills section when the Skills tab or All tab is active, including an explicit empty state when there are no Komet-installed skills.
- Keep the existing Add skill action and refresh behavior so a successful installation appears under “Installed in Komet”.

## Non-goals

- Changing connector execution, external agent MCP configuration, authentication, or catalog behavior.
- Loading icons from a runtime CDN or adding React to the Rust/GPUI application.
- Reorganizing the Extensions screen or changing the “Your skills” grouping.

## Approaches

1. **Selected — local static brand assets and explicit resolver.** Bundle trusted SVG marks with the app, resolve known server IDs/names deterministically, and use the existing generic plug for unknown names. This works offline and preserves GPUI's current embedded-asset model.
2. **Runtime favicon/CDN discovery.** This could cover arbitrary servers, but requires network access, introduces privacy and reliability concerns, and cannot consistently infer a correct brand from arbitrary MCP configurations.
3. **React `@lobehub/icons` package.** The library's static SVG assets are suitable, but its React components and peer dependencies do not fit the Rust/GPUI UI. Use only its official static SVG assets where a relevant brand exists.

## Constraints and implementation calls

- Follow the official Lobe Icons static asset guidance at https://lobehub.com/only-ai/skills/icons; use locally embedded SVG assets, not React components or runtime CDN requests.
- Use official brand assets for recognizable services. A generic fallback is preferable to a guessed logo.
- Preserve current uncommitted changes and all existing connector/skill behavior.
- Place the Komet-installed skills section before the agent-native “Your skills” section and keep it visible even at count zero; show clear empty-state guidance and retain the existing Add skill control.
