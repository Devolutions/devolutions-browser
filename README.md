# Devolutions Browser

Remote browser isolation over RDP: the browser runs in a server, and clients show its pages.

| Directory | Contents |
|---|---|
| [`server/`](server/README.md) | The browser server: Chromium (CEF) served over RDP by `ironrdp-server`, with the NOW-BROWSER virtual channel for clients that draw the browser's interface themselves |
| [`client/`](client/README.md) | Devolutions Browser, a desktop browser window for the server built on IronRDP's cross-platform client crates and Rustolonia, which draws the tabs and toolbar itself and redirects the local clipboard, audio, cameras, drives, printers, passkeys and location |
| [`chrome/`](chrome/src/lib.rs) | The tab strip, toolbar and address field both draw, so the client's chrome looks like the server's |

Each is its own Cargo workspace with its own lock file, so the client does not build CEF and the server does not build the client's window toolkit.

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
