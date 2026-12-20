# Komet Mobile

Expo (React Native) client that drives a headless Komet engine through the
`komet-sync-server` device-room relay — the phone is a viewport; agents run on
the host machine.

## Connect

The engine must run headless with sync enabled:

```bash
KOMET_EDGE_URL=http://<sync-server> \
KOMET_SYNC_TOKEN=<shared token> \
KOMET_HARNESS=mock \          # or your real harness
komet headless
```

Then in the app enter:

- **Sync server URL** — the `komet-sync-server` base (`https://…` or `http://…`)
- **Sync token** — the `KOMET_SYNC_TOKEN` bearer
- **Device ID** — contents of `{KOMET_DATA_DIR}/device-id` on the host

The connection config (including the token) is stored in the platform secure
store (`expo-secure-store`).

## Layout

- `src/lib/komet/frames.ts` — device-frame codec (`uleb128 ‖ JSON header ‖ payload`)
- `src/lib/komet/rpc.ts` — ndjson RPC client (`{id, method, params}` / `item`/`done`)
- `src/lib/komet/transport.ts` — device-room WebSocket + 15s `ping` keepalive
- `src/lib/komet/client.ts` — `KometClient`: reconnect, watch resubscribe,
  host-offline probing, typed surface (`watchChats`, `watchDocMessages`,
  `queueCommand`, `mutate`, …)
- `src/lib/komet/types.ts` — wire types mirroring `komet-proto`/`komet-doc`,
  incl. the `TranscriptFrame` delta folder (`applyTranscriptFrame`)
- `src/screens/` — Connect / Sessions / Chat

## Develop

```bash
npm install
npm start          # Expo dev server (press a / w for web)
npx tsc --noEmit   # typecheck
```

Web export for a quick smoke test: `npx expo export --platform web`.
