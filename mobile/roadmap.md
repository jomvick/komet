# Komet Mobile — roadmap

> **Status: beta / dev.** This app is exposed on purpose while it stabilizes.
> Expect breaking changes, rough edges, and protocol drift. Do not treat it as
> a supported product surface yet.

Phone viewport over a headless Komet engine, via `komet-sync-server`'s
device-room relay. The agent always runs on the host machine — the phone only
renders state and queues commands.

## Done

- Device-room transport: frame codec (`uleb128 ‖ JSON header ‖ payload`),
  ndjson RPC, 15s `ping` keepalive, reconnect + watch resubscribe, host-offline
  probing.
- Typed client surface: `watchChats/Spaces/Devices/Sessions`,
  `watchDocMessages` (TranscriptFrame delta folding), `queueCommand`
  (run/steer/interrupt/respondInput/permit), `mutate`, `listHarnesses`.
- Screens: connect (edge URL + token + device id, secure-store persistence),
  chat list grouped by space with status dots and unseen badges, chat view
  with composer (run vs steer), stop button, permission cards
  (allow/deny/always), interactive agent questions.
- Verified end-to-end against `komet headless` + `komet-sync-server` (mock
  harness): create chat → run → streamed transcript → idle.

## Known gaps / next

- **UI rework** — current screens are functional placeholders; needs a real
  design pass (tokens, typography, empty/loading/error states, native feel).
- Attachments (image upload path: `UploadChunk`/`UploadCommit`).
- Per-chat model / reasoning / sandbox picker (`setChatConfig`, `ListModels`).
- Diffs / file changes view, tool output detail (`GetToolDetail`, `WatchReasoning`,
  `WatchActivity`).
- Archived chats section, chat rename/pin/delete, space management.
- Multi-device: today the app targets one device id; add a device picker
  (`WatchDevices` already streams them).
- Push notifications (needs real auth — see below).
- Auth: shared `KOMET_SYNC_TOKEN` only. Multi-user or per-device revocation
  requires token scoping in `komet-sync-server` (see ARCHITECTURE.md deferred
  work). Mobile stores the bearer in `expo-secure-store`.

## Run

```bash
cd komet/mobile
npm install
npm start          # Expo dev server
npx tsc --noEmit   # typecheck
```

Engine side: `komet headless` with `KOMET_EDGE_URL` + `KOMET_SYNC_TOKEN`.
