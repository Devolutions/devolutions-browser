# Devolutions Browser

Remote browser isolation over RDP: the browser runs in a server, and clients show its pages.

| Directory | Contents |
|---|---|
| [`server/`](server/README.md) | The browser server: Chromium (CEF) served over RDP by `ironrdp-server`, with the NOW-BROWSER virtual channel for clients that draw the browser's interface themselves |
| [`client/`](client/README.md) | Devolutions Browser, a desktop browser window for the server built on IronRDP's cross-platform client crates and Rustolonia, which draws the tabs and toolbar itself and redirects the local clipboard, audio, cameras, drives, printers, passkeys and location |
| [`chrome/`](chrome/src/lib.rs) | The tab strip, toolbar and address field both draw, so the client's chrome looks like the server's |
| [`container/`](container/README.md) | Linux container packaging (`container/Dockerfile`, `build.sh`/`build.ps1`), Chromium-compatible seccomp profile, and Docker Compose setup for packaging a prebuilt `devolutions-browser-server` into Docker/Podman |

Each is its own Cargo workspace with its own lock file, so the client does not build CEF and the server does not build the client's window toolkit.

## Distribution

CI uploads unsigned packages for x64 and ARM64 on pushes to `master`, manual dispatches, and when a pull request has the `full-package` label. Other pull requests run cross-platform client/server checks instead. Packages include the client, the Rustolonia native host, and the server with the pinned patched CEF distribution: Windows ZIP and MSI, macOS DMG (ad-hoc signed), and Linux tar.gz, DEB and RPM. The Linux packages target Ubuntu 24.04 or compatible systems (DEB), and recent RPM distributions with glibc 2.39 or newer. For a portable Linux install, install the system libraries listed in [the server requirements](server/README.md) before starting the extracted `devolutions-browser`.

To prepare a release, dispatch **Release** with a numeric `X.Y.Z` version. Leave **dry run** enabled to build without production signing or publishing a GitHub release. CI's macOS DMGs are ad-hoc signed; Linux packages are unsigned. To publish, dispatch from `master` with dry run disabled; Windows binaries and MSI must pass Authenticode verification, the macOS DMGs must be signed and notarized, and the release includes SHA-256 checksums.

Before enabling production releases, restrict `artifact-signing-prod`, `macos-signing-prod`, and `release-prod` GitHub environments to `master` only and configure required reviewers. `release-prod` needs no secrets; it prevents a manually dispatched workflow on another branch from publishing. Leave `package-build` unprotected and without secrets. The packaging workflow receives OIDC permission to support Trusted Signing; limit Azure federated credentials strictly to the `artifact-signing-prod` environment subject, never a repository- or branch-wide subject. Configure these environment secrets (not repository-wide secrets):

| Environment | Required configuration |
|---|---|
| `artifact-signing-prod` | `AZURE_CLIENT_ID`, `AZURE_TENANT_ID`, `AZURE_SUBSCRIPTION_ID`, `TRUSTED_SIGNING_ENDPOINT`, `TRUSTED_SIGNING_ACCOUNT_NAME`, `TRUSTED_SIGNING_PROFILE_NAME`. Configure the Azure application's GitHub OIDC subject for this repository and environment and grant its principal the certificate profile signer role. |
| `macos-signing-prod` | `APPLE_CERTIFICATE_BASE64` (base64 Developer ID Application P12), `APPLE_CERTIFICATE_PASSWORD`, `APPLE_DEVELOPER_ID` (certificate identity), `APPLE_ID`, `APPLE_TEAM_ID`, `APPLE_APP_PASSWORD` (app-specific password for notarization). |

## IronRDP

The server and the client use [IronRDP](https://github.com/Devolutions/IronRDP) crates that are not released yet, so they depend on IronRDP's `master` branch through git.
`cargo update --manifest-path server/Cargo.toml` (or `client/Cargo.toml`) moves a lock file to IronRDP's latest `master`.
The browser suites drive the server with `ironrdp-agent`, which they install from IronRDP's `master`; see [`server/README.md`](server/README.md).

## License

Licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE) or <http://www.apache.org/licenses/LICENSE-2.0>)
- MIT license ([LICENSE-MIT](LICENSE-MIT) or <http://opensource.org/licenses/MIT>)

at your option.

### Contribution

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in the work by you, as defined in the Apache-2.0 license, shall be dual licensed as above, without any additional terms or conditions.
