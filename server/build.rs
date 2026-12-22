fn main() {
    println!("cargo:rerun-if-env-changed=DEVOLUTIONS_BROWSER_VERSION");
    let version = std::env::var("DEVOLUTIONS_BROWSER_VERSION")
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_owned());
    println!("cargo:rustc-env=DEVOLUTIONS_BROWSER_BUILD_VERSION={version}");

    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("linux") {
        println!("cargo:rustc-link-arg=-Wl,-rpath,$ORIGIN");
    }
}
