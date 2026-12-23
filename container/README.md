# Devolutions Browser Linux Container

Runs `devolutions-browser-server` (Chromium/CEF over IronRDP) inside an unprivileged Linux container with Chromium's full user-namespace + seccomp-bpf renderer sandbox enabled.

## 1. Build the image

From the repository root:

```sh
docker build -t devolutions-browser .
```

The multi-stage [Dockerfile](../Dockerfile) builds on `ubuntu:24.04` for the host architecture (`linux/amd64` or `linux/arm64`), downloads and SHA-256 verifies the pinned patched CEF release from [`server/cef-distro.json`](../server/cef-distro.json), bundles `devolutions-browser-server` and `devolutions-browser-server-helper`, and verifies all runtime shared libraries with `ldd`.

## 2. Quick start with test credentials (any RDP client)

Start the container on loopback port `3399` with a test username and password:

```sh
docker run --rm --init --name devolutions-browser \
  -p 127.0.0.1:3399:3399 \
  --shm-size=1g \
  --cap-drop=ALL \
  --security-opt seccomp=container/seccomp.json \
  -e IRONRDP_BROWSER_USERNAME=browser \
  -e IRONRDP_BROWSER_PASSWORD=testpass \
  -e IRONRDP_BROWSER_URL=https://devolutions.net/ \
  devolutions-browser
```

On PowerShell (Windows):

```powershell
docker run --rm --init --name devolutions-browser `
  -p 127.0.0.1:3399:3399 `
  --shm-size=1g `
  --cap-drop=ALL `
  --security-opt "seccomp=$PWD\container\seccomp.json" `
  -e IRONRDP_BROWSER_USERNAME=browser `
  -e IRONRDP_BROWSER_PASSWORD=testpass `
  -e IRONRDP_BROWSER_URL=https://devolutions.net/ `
  devolutions-browser
```

Wait for `Browser RDP server ready addr=0.0.0.0:3399` in the logs, then connect with any RDP client that supports NLA (CredSSP):

- **Windows (`mstsc`)**:
  ```powershell
  mstsc /v:127.0.0.1:3399
  ```
  Log in as `browser` / `testpass` and accept the self-signed certificate prompt (for test runs; pass `--tls-cert` and `--tls-key` for a trusted certificate).
- **IronRDP Viewer (`ironrdp-viewer`)**:
  ```sh
  ironrdp-viewer 127.0.0.1:3399 -u browser -p testpass
  ```
  *(If you do not have `ironrdp-viewer` installed yet: `cargo install --locked --git https://github.com/Devolutions/IronRDP --branch master ironrdp-viewer`.)*
- **Devolutions Browser client** (pins the container's `server.pem` instead of prompting on the self-signed certificate — see Section 3 or Section 4 below).

Press **Ctrl-C** or run `docker stop devolutions-browser` for an orderly shutdown.

> **Note:** Setting `IRONRDP_BROWSER_PASSWORD` via `-e` is convenient for local testing, but environment variables are visible to `docker inspect`. For non-test setups, either let the server generate a per-run password in the artifacts directory or mount a secret file and pass `IRONRDP_BROWSER_PASSWORD_FILE=/run/secrets/browser-password`.

## 3. Connect Devolutions Browser automatically (`--container`)

Instead of launching `devolutions-browser-server` as a local subprocess, the desktop client can start and manage the `devolutions-browser` container for you:

```sh
devolutions-browser --container
```

With a custom image name or Podman:

```sh
devolutions-browser --container my-registry/devolutions-browser:latest --container-runtime podman
```

Guest (ephemeral) window:

```sh
devolutions-browser --container --guest
```

In `--container` mode, the client:
- starts the container with `--cap-drop=ALL`, `--shm-size=1g`, `--init`, and the embedded Chromium seccomp profile,
- publishes port `3399` on an ephemeral `127.0.0.1` loopback port only,
- uses a Docker/Podman named volume for each persistent profile's Chromium data (keeping client bookmarks, history, settings, and saved sessions on the host) and an ephemeral in-container profile for `--guest`,
- automatically reads the generated `server.password` and pins `server.pem`, and
- reuses the running container if you reopen the same profile before the idle timeout expires.

## 4. Standalone container with Docker Compose + `devolutions-browser --connect`

Start a persistent standalone container with [compose.yml](compose.yml):

```sh
docker compose -f container/compose.yml up -d
```

Connect the Devolutions Browser client directly to the container's artifacts directory (automatically picking up the latest run's `server.pem` and `server.password` and defaulting the username to `browser`):

```sh
devolutions-browser --connect 127.0.0.1:3399 --artifacts-dir container/data/artifacts
```

Or pass credentials and certificate explicitly:

```sh
devolutions-browser --connect 127.0.0.1:3399 \
  --username browser \
  --password-file path/to/server.password \
  --certificate path/to/server.pem
```

Stop the Compose stack cleanly:

```sh
docker compose -f container/compose.yml down
```

## Environment variables

The container's `ENTRYPOINT` is `devolutions-browser-server`, so every server CLI option can be configured via environment variables (CLI arguments passed after the image name take precedence).

| Variable | Default | Description |
|---|---|---|
| `IRONRDP_BROWSER_BIND_ADDR` | `0.0.0.0:3399` | TCP address the RDP listener binds to inside the container |
| `IRONRDP_BROWSER_USERNAME` | `browser` | NLA logon username |
| `IRONRDP_BROWSER_PASSWORD` | *(generated)* | NLA logon password (mutually exclusive with `IRONRDP_BROWSER_PASSWORD_FILE`; cleared from env before CEF spawns helpers) |
| `IRONRDP_BROWSER_PASSWORD_FILE` | *(unset)* | Path to a file containing the NLA password |
| `IRONRDP_BROWSER_TLS_CERT` | *(self-signed)* | Path to PEM certificate chain, leaf first (requires `IRONRDP_BROWSER_TLS_KEY`) |
| `IRONRDP_BROWSER_TLS_KEY` | *(self-signed)* | Path to PEM private key: PKCS#8, PKCS#1, or SEC1 (requires `IRONRDP_BROWSER_TLS_CERT`) |
| `IRONRDP_BROWSER_URL` | `about:blank` | Initial tab URL (`http://`, `https://`, or `about:blank`) |
| `IRONRDP_BROWSER_WIDTH` / `IRONRDP_BROWSER_HEIGHT` | `1280` / `800` | Initial remote desktop size |
| `IRONRDP_BROWSER_ARTIFACTS_ROOT` | `/var/lib/devolutions-browser/artifacts` *(via `CMD`)* | Root directory where each run creates `run-<unix-secs>-<random>` |
| `IRONRDP_BROWSER_ARTIFACTS` | *(unset)* | Single-run artifact directory (override `CMD`, as it conflicts with `--artifacts-root`) |
| `IRONRDP_BROWSER_PROFILE_DIR` | *(ephemeral)* | Persistent Chromium profile directory (use a Linux filesystem or named volume, not a slow Windows/macOS bind mount) |
| `IRONRDP_BROWSER_EXIT_ON_DISCONNECT` | `false` | Stop the server when a logged-on client disconnects (one container per session) |
| `IRONRDP_BROWSER_IDLE_TIMEOUT_SECONDS` | *(unset)* | Stop the server after `N` seconds with no logged-on client |
| `IRONRDP_BROWSER_EXIT_AFTER_SECONDS` | *(unset)* | Maximum server lifetime in seconds |
| `IRONRDP_BROWSER_PROXY_SERVER` | *(unset)* | Chromium `--proxy-server` value (e.g. `http://proxy:3128`) |
| `IRONRDP_BROWSER_PROXY_BYPASS_LIST` | *(unset)* | Chromium `--proxy-bypass-list` value (requires `IRONRDP_BROWSER_PROXY_SERVER`) |
| `IRONRDP_BROWSER_ALLOW_MEDIA` | *(none)* | Comma-separated origins (or `*`) allowed camera/microphone without prompt |
| `IRONRDP_BROWSER_ALLOW_LOCATION` | *(none)* | Comma-separated origins (or `*`) allowed geolocation without prompt |
| `IRONRDP_BROWSER_CLIPBOARD` | `true` | Enable CLIPRDR clipboard redirection (`1`/`0`, `true`/`false`) |
| `IRONRDP_BROWSER_AUDIO` | `true` | Enable RDPSND audio redirection |
| `IRONRDP_BROWSER_DOWNLOADS` | `true` | Enable redirected downloads (`DL` / client drives) |
| `IRONRDP_BROWSER_UPLOADS` | `true` | Enable file/folder uploads from client drives |
| `IRONRDP_BROWSER_PRINTERS` | `true` | Enable redirected printing |
| `IRONRDP_BROWSER_WEBAUTHN` | `true` | Enable WebAuthn redirection |
| `IRONRDP_BROWSER_CLIENT_CHROME` | `true` | Allow NOW-BROWSER client-drawn chrome |
| `IRONRDP_BROWSER_CLIENT_PROMPTS` | `true` | Allow NOW-BROWSER client-drawn prompts/dialogs |
| `IRONRDP_BROWSER_LOG_FORMAT` | `text` | `text` or `json` |
| `RUST_LOG` | `info` | Log filter (e.g. `info,frame_stats=debug`) |

Run `docker run --rm devolutions-browser --help` to see all options and limits.

## Sandbox and security notes

- **Chromium renderer sandbox**: Docker's default seccomp profile blocks `clone`/`clone3`/`unshare`/`setns`/`chroot`, which Chromium's unprivileged user-namespace sandbox requires. Passing `--security-opt seccomp=container/seccomp.json` enables Chromium's sandbox while keeping `--cap-drop=ALL` and a non-root container user (`browser`, UID 1000)—without `--privileged`, `--cap-add=SYS_ADMIN`, or `--no-sandbox`.
- **Shared memory**: Chromium requires more than Docker's 64 MiB `/dev/shm` default; pass `--shm-size=1g`.
- **Loopback binding**: Publish `-p 127.0.0.1:3399:3399` rather than `0.0.0.0:3399` unless placed behind an authorized gateway.
- **Ubuntu 24.04+ Linux hosts**: If the Linux host enforces `kernel.apparmor_restrict_unprivileged_userns=1` on container runtimes and Chromium reports namespace creation failure inside the container, ensure Docker/Podman's AppArmor profile permits `userns` (or adjust host AppArmor policy for the container runtime).
