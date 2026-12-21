# Environments — run Komet on a VPS

An **environment** is a workspace backed by its own sync server. Sessions started
in it execute on that machine, and its sidebar is separate from your local one:
no shared registry, room, token, or chat list. Your desktop is only a controller
there, never a device.

Status: shipped — the server, the engine runtime, `komet serve`, and the desktop
side that pastes the link (Settings → Sync → **Add device**) and switches to the
environment from the **Devices** picker at the top of the sidebar. In an
environment's workspace you can also enable and manage that machine's agents
(Settings → Providers targets the device you are looking at).

## One command on the VPS

```bash
komet serve --public-url https://sync.your-domain.com --install-service
```

`your-domain.com` is a placeholder — replace it with a domain you control
(`example.com` and the reserved TLDs are rejected: the link would point
nowhere). No domain? A tunnel URL works the same way: `instabox port publish
<box> 8787` or `cloudflared tunnel` prints an `https://` origin — pass that as
`--public-url`.

Or install the machine from scratch, in one line — useful on a VM you have only
an SSH shell on. It installs the CLI, registers the service, and prints the link:

```bash
curl -fsSL https://raw.githubusercontent.com/jomvick/komet/main/install.sh \
  | sh -s -- --serve --lan
```

This generates separate server/admin credentials and a namespace once
(`~/.komet/serve.json`, mode `0600`), installs a `systemd --user` (or launchd)
service, starts the sync server on `:8787`, starts the engine that will run this
environment's sessions, and prints a temporary, single-use pairing invitation:

```
komet://pair/eyJ2IjoyLCJsYWJlbCI6...
```

The invitation expires after 15 minutes and can be redeemed only once. It
exchanges for a separate, revocable credential for that controller; the
reusable server/admin credentials are never put in the link. Treat the
invitation as a secret until it is redeemed. Paste it in Komet (Settings → Sync
→ **Add device**) to add the environment; the desktop walks through decode,
reachability probe, and pairing, and reports which step failed.

### Requirements

`--serve` installs the same `komet` binary as the desktop app. No window is
opened, but the binary still loads gpui's Linux shared libraries, so a minimal
server image needs them before `komet` can start (no display server is needed):

```bash
# Debian/Ubuntu
sudo apt install libxcb1 libxkbcommon0 libxkbcommon-x11-0 libdbus-1-3
# Fedora
sudo dnf install libxcb libxkbcommon libxkbcommon-x11 dbus-libs
```

On a VPS, also run `loginctl enable-linger $USER` so the `systemd --user` unit
keeps running after you log out.

Without `--install-service`, the same command runs in the foreground (useful
under Docker or your own supervisor). Without `--public-url` or `--lan`, no invitation is printed: expose the server
behind TLS first, then run `komet serve --public-url https://… --print-link`.

### Flags

| Flag | Meaning |
| --- | --- |
| `--public-url URL` | Public HTTPS origin your proxy serves. Baked into the link. |
| `--lan` | No proxy yet: serve plain HTTP on this machine's private address, and say so loudly. |
| `--port N` | Sync server port (default `8787`; saved on first run). |
| `--label NAME` | Name shown in the desktop switcher (default: hostname). |
| `--install-service` | Write + start the user service, then exit. |
| `--print-link` | Create and print a fresh 15-minute, single-use invitation. |

Everything is persisted, so `komet daemon restart` needs no environment variable.
`--public-url` wins over `--lan` and replaces a saved URL. A URL already saved in
`serve.json` wins over `--lan` — re-running with `--lan` never rewrites an address
you chose (a `--lan` address does follow `--port`).

## TLS (required for public pairing)

The invitation travels in the pairing link and the redeemed client credential
is sent in the HTTP `Authorization` header, not a WebSocket query parameter.
Use TLS on the internet. Caddy on the same machine:

```
sync.your-domain.com {
    reverse_proxy 127.0.0.1:8787
}
```

Any reverse proxy works: forward WebSocket upgrades for `/session`, `/chat2`,
`/registry`, `/device`, and the blob routes.

No domain at all? Point a tunnel at `127.0.0.1:8787` instead of running your
own proxy — `instabox port publish <box> 8787` prints an `https://` URL that
already terminates TLS, and `--public-url` accepts it as-is.

`--lan` is the deliberate exception to this rule, for a network you already
control: it prints the warning next to the invitation, and the desktop pairing
dialog makes you confirm the same thing before it connects. A LAN invitation is
still single-use and expires after 15 minutes.

## What runs where

```
Desktop (controller)                     VPS (environment)
┌──────────────────┐   ws://…/registry  ┌──────────────────────────────┐
│ local engine     │◄──────────────────►│ komet-sync-server (:8787)    │
│  ├ local chats   │                    │ komet serve's engine         │
│  └ env connection│   RPC over relay   │  ├ registry (chats/spaces)   │
└──────────────────┘◄──────────────────►│  └ agent runs / terminals    │
                                        └──────────────────────────────┘
```

- `~/.komet/orgs/{org}/{user}/` — the VPS engine's own docs store.
- `~/.komet/rooms/` — the sync server's rooms (registry rows are SQLite, durable).
- `~/.komet/serve.json` — server/admin credentials, namespace, port, public URL. Secret.
- `~/.komet/client-access.sqlite` — hashed invitations and client credentials,
  plus client names and activity timestamps.
- The desktop keeps one background connection per environment, so the online dot,
  live statuses and notifications keep working while you look at another one.

## Managing

```bash
komet daemon status          # is the service up?
komet daemon restart         # after editing ~/.komet/serve.json
komet daemon start           # service installed but not running → start it now
komet daemon uninstall       # stop and remove the unit
komet access invite "Laptop" # create a fresh invitation for another controller
komet access list            # list paired controllers
komet access revoke <id>     # disconnect and revoke one controller
```

`--serve` already starts the service, so nothing extra is needed after
install — `komet daemon status` confirms it. Re-run the same `install.sh`
one-liner to update: it installs the latest release over the managed
`~/.komet/app/current` symlink and keeps `serve.json` (token, URL, label).
`komet update` does the same swap and restarts `komet.service` by itself.

For an existing `serve.json` that used the shared bearer, migrate once before
restarting the service:

```bash
komet access migrate
```

Migration immediately rotates the old bearer into separate server/admin
credentials and requires every controller to pair again. It restarts an
installed Komet service automatically; if `komet serve` is running in the
foreground, stop and restart that process when prompted. Version-1 pairing
links are rejected; there is no legacy-link fallback.

Data lives in `KOMET_DATA_DIR` (default `~/.komet`). Removing the desktop-side
environment forgets it by default and can delete its local mirror on request.

To retire the machine entirely — the service, its bearer, and every document it
served (this is the only copy of this environment's sessions, so remove the
desktop side first if you want to keep the mirror):

```bash
systemctl --user disable --now komet.service
rm -rf ~/.komet ~/.local/bin/komet
```

## Troubleshooting

```bash
journalctl --user -u komet.service -f
```

- `unauthorized` while pairing: the invitation may be expired or already used.
  Create a new one with `komet access invite "Device name"` or
  `komet serve --print-link`.
- The environment shows no chats: the desktop must join `/registry/{orgId}/ws`.
  Check the server logs for a `registry room joined` line.
- Port already in use: another komet process owns `8787` — `komet daemon stop`,
  or pass `--port`.
