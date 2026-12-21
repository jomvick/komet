# SSH administration

The CLI can discover existing OpenSSH aliases, diagnose a remote Linux host,
and install the signed Komet server release:

```sh
komet ssh hosts
komet ssh resolve my-vps
komet ssh diagnose my-vps
komet ssh status my-vps
komet ssh restart my-vps --yes
komet ssh update my-vps --yes
komet ssh install my-vps --public-url https://sync.example.com --yes
```

`diagnose` is read-only. It uses the host's existing OpenSSH configuration,
requires key-based non-interactive authentication, and relies on OpenSSH's
`known_hosts` database with `StrictHostKeyChecking=yes`. An unknown or changed
host key is never accepted automatically. Verify the fingerprint through an
independent trusted channel before updating `~/.ssh/known_hosts`; when
verification fails, `diagnose` displays the candidate fingerprint when OpenSSH
provides it. A displayed fingerprint is not proof of identity by itself.

Installation currently supports Linux `x86_64` and `aarch64` hosts with an
available `systemd --user` manager. Komet downloads the latest Linux artifact
locally, verifies the release manifest's Ed25519 signature and the artifact's
SHA-256, then transfers it through the same strict OpenSSH host-key policy.
The remote install creates a versioned directory under `~/.komet/app/` and
starts `komet serve` as the user's persistent `komet.service`. It requires an
HTTPS `--public-url` so the generated pairing invitation is usable without
sending its bearer over plain HTTP.

`--yes` is required because installation writes remote files and starts a
service. If `komet.service` is loaded, installation stops unless
`--replace-service` is also supplied; other systemd states are refused rather
than rewritten. A versioned install directory is never overwritten. The
one-time pairing link is printed to the invoking terminal; treat it as a secret
and do not copy it into shell history, tickets, or logs.
For a service that must survive logout on a VPS, enable user lingering on that
host (`loginctl enable-linger <user>`).

`status` reports systemd state without changing the host. `restart`, `repair`,
`update`, and `uninstall` require `--yes`. `repair` reloads the existing unit
and restarts it; it does not recreate a missing unit or invent lost settings.
`update` downloads and verifies the newest signed release locally, then changes
only the executable path in an SSH-managed unit, preserving its environment and
other service settings. The previous versioned executable remains available.
`uninstall` removes the service and SSH-managed application binaries but keeps
`~/.komet` data by default. Add `--remove-data` to explicitly delete that data
directory as well; this cannot be undone.

Komet does not edit either machine's SSH configuration or accept host keys. The
current installer does not support Windows, macOS remote servers, or Linux
hosts without systemd user services; configure those hosts manually until a
verified platform-specific service backend is available.
