# Devolutions Browser

A desktop browser window whose pages run in the [IronRDP browser server](../server/README.md). It is an IronRDP
client built on the cross-platform client crates (`ironrdp-client`), with a [Rustolonia](https://crates.io/crates/rustolonia)
(Avalonia) window. The remote desktop fills the window and is updated by dirty rectangles; keyboard and pointer input
goes back as RDP input, keys as scancodes typed with the client's keyboard layout on the server.

The window draws the tab strip, toolbar and address field itself when the server agrees over the NOW-BROWSER virtual
channel, with the server's own chrome (`chrome`), and the remote desktop below it is the page alone. Ctrl+L,
Alt+D, Ctrl+T, Ctrl+W, Ctrl+Tab, Ctrl+R, F5 and Alt+Left/Right stay with the window's chrome. A server that does not
agree within five seconds of connecting, or `--client-chrome=false`, leaves the chrome to the server, which draws it
inside the remote desktop as for any RDP client.

With the chrome, the window also draws over the page:

- the questions pages ask (JavaScript dialogs, leave-page confirmations, permission requests and HTTP sign-in), in a
  card below the chrome; `--client-prompts=false` leaves them to the server, which refuses sign-in;
- the status text, such as a hovered link's target, at the bottom left;
- find in page (Ctrl+F, then Enter or F3 for the next match, Shift for the previous one, Escape to close), at the top
  right;
- the downloads, below the find bar: progress, Pause and Resume, Cancel while one runs or waits for a location, Remove
  and Clear once they end;
- the history of the back and forward buttons, in a menu on a right click;
- a tab's menu on a right click: reload, duplicate, mute or unmute, close;
- a speaker on tabs that play sound, which mutes them, the zoom in the address field while it is not 100%, which resets
  it, the lock or information icon, which shows the page's connection, and a load progress line under the toolbar;
- a page going fullscreen takes the window fullscreen without the chrome, with a note that Escape leaves it.

The server's file panel, where a page's files are chosen (or where a download is saved when the restricted `DL`
download directory is unavailable), and its printing and passkey offers stay in the remote desktop.

## Profiles

A profile directory stores client-managed browser data (`settings.json`, `bookmarks.json`, `history.json`,
`downloads.json`, `session.json`, and `site_prefs.json` for per-origin zoom levels and remembered site permissions),
and for locally spawned servers also holds the CEF profile data (cookies, site storage, and cache). Profiles live in
`Devolutions\Browser\Profiles` under the user's local data directory (`--data-dir` changes the root):

```powershell
devolutions-browser --profile Work
```

```powershell
devolutions-browser --list-profiles
```

One local server uses a profile at a time. Opening a local profile starts a server on it, or joins the server already
using it, which `ironrdp-browser.host.json` in the profile names. A server started this way keeps its pages for two
minutes after the last window closes, so reopening the profile brings them back.

## Local connections

On Windows a local server listens on a named pipe whose security descriptor admits only the user who started it, and
which refuses remote clients. TLS and NLA still run inside the pipe: the server generates a password and a self-signed
certificate in its run directory (`Devolutions\Browser\Runs\run-*`), which only that user can read, and the client pins
the certificate instead of trusting it. Stale inactive run directories are pruned automatically on launch.

On macOS and Linux the client crates have no Unix socket transport yet, so a local server listens on a loopback port the
system picks, with the same generated credentials and pinned certificate.

## Redirected devices

The client offers the server everything the browser uses, as mstsc does with its local resources:

| Device | What pages get |
| --- | --- |
| Clipboard | Copy and paste of text, HTML, images and files in both directions |
| Speakers and microphone | Page sound plays locally; the microphone feeds pages allowed to use it |
| Cameras | Every camera, for pages allowed to use it |
| Downloads (`DL`) | Restricted write-only RDPDR download directory mapped to the user's Downloads folder; browser downloads and Save as PDF save there automatically without prompting, appending ` (1)`, ` (2)`, etc. on filename conflicts |
| Drives | Every drive, including drives connected later, and the Downloads folder as its own drive, in the file panel for page uploads and saves; saves start in the Downloads folder |
| Printers | Every printer, through Easy Print, for Ctrl+P |
| Passkeys and security keys | Web Authentication goes to Windows Hello and the local authenticators |
| Location | The location from Windows location services, for pages allowed to read it |
| Time zone and keyboard layout | Pages see the local time zone; keys type with the local layout |

The server lets no website use the camera, microphone or location without asking unless it is named with `--allow-media` / `--allow-location` (or `*` for every website). For local profiles and containers launched by the desktop client, interactive camera, microphone, and location prompts are enabled automatically (`--prompt-media=true`, `--prompt-location=true`), and saved decisions or custom per-origin zoom levels can be inspected, revoked, or reset in **Settings** (`Ctrl+,`) under **Saved site permissions & zoom**.

```powershell
devolutions-browser --allow-media https://meet.example.com --allow-location https://maps.example.com
```

The location is only read while `--allow-location` is given, `--share-location` is set, or the local profile has a saved `"location"` allow preference, and Windows must let desktop apps use it (**Settings** >
**Privacy & security** > **Location**). These options take effect when the profile's server starts; a server already
running for the profile keeps the websites it started with. With `--connect`, the remote server decides.

Address-bar Cut, Copy, Paste, and Paste and go work on Windows via the native clipboard API and on macOS/Linux via Rustolonia's async clipboard APIs.
Full drives, printers, cameras, passkeys and location are redirected from Windows only; the restricted `DL` download
directory is redirected on Windows, macOS and Linux. Touch and pen reach pages as mouse input, because the window
toolkit does not tell them apart.

## Remote servers and containers

Connect to an externally managed server (such as a standalone Linux container):

```powershell
devolutions-browser --connect rbi.example.com:3399 --username browser --password-file password.txt --certificate server.pem
```

When connecting to a server whose artifact directory is reachable locally (for example a container's mounted artifacts directory), `--artifacts-dir` reads `server.pem` and `server.password` automatically and defaults `--username` to `browser`:

```powershell
devolutions-browser --connect 127.0.0.1:3399 --artifacts-dir container/data/artifacts
```

To let Devolutions Browser start and manage the `devolutions-browser` Linux container automatically instead of spawning a local server subprocess (see [`container/README.md`](../container/README.md)):

```powershell
devolutions-browser --container
```

Both `--connect` and `--container` (including `--container --guest`) default to redirecting only the restricted write-only `DL` download sink (`DownloadSinkOnly`) so disposable containers cannot browse local drives; pass `--redirect-drives=true` to opt in to full drive and printer redirection. Container runs also add `--security-opt no-new-privileges:true` and `--pids-limit=512`, persist their named Docker/Podman volume across profile renames in `container.volume`, and remove the volume when deleting the profile.

By default, `--connect` uses a local client profile (`Default`, or `--profile <name>`) so settings, bookmarks,
browsing history, download history, open tabs (session restore), per-origin zoom levels, and remembered site
permissions persist locally even when the remote server is ephemeral. Cookies, web storage, and caches remain on the
remote server. Pass `--guest` with `--connect` to disable all local profile reads and writes.

## Build

The client is its own Cargo workspace, like the server:

```powershell
cargo build --manifest-path client/Cargo.toml
```

The first build downloads Rustolonia's prebuilt host for the target and verifies its checksum. `--server-bin` points at
the server executable when it is not next to the client, such as the server's bundle:

```powershell
cargo run --manifest-path client/Cargo.toml -- --server-bin server/artifacts/bundle/devolutions-browser-server.exe
```

## Logo

`assets/icon.svg` is the circular Devolutions Browser spiral application icon. `assets/logo.svg` includes the
outlined wordmark, and `assets/logo-dark.svg` is the variant for dark backgrounds. `assets/icon.ico` holds 16 to
256 pixel renderings of `icon.svg` (embedded in the Windows executable and loaded by the window from the data
directory), and `assets/icon.icns` holds the 16 to 1024 pixel icon set for the macOS application bundle.
