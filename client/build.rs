//! Stamps the build version and embeds Windows application resources.

fn main() {
    println!("cargo:rerun-if-changed=assets/icon.ico");
    println!("cargo:rerun-if-env-changed=DEVOLUTIONS_BROWSER_VERSION");

    let version = std::env::var("DEVOLUTIONS_BROWSER_VERSION")
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_owned());
    println!("cargo:rustc-env=DEVOLUTIONS_BROWSER_BUILD_VERSION={version}");

    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let mut resource = winresource::WindowsResource::new();
    resource
        .set_icon("assets/icon.ico")
        .set("ProductName", "Devolutions Browser")
        .set("FileDescription", "Devolutions Browser")
        .set("CompanyName", "Devolutions Inc.")
        .set("LegalCopyright", "Copyright (c) Devolutions Inc.")
        .set("OriginalFilename", "devolutions-browser.exe")
        .set("InternalName", "devolutions-browser")
        .set("ProductVersion", &version);

    if let Some((major, minor, patch)) = parse_numeric_version(&version) {
        let packed = (u64::from(major) << 48) | (u64::from(minor) << 32) | (u64::from(patch) << 16);
        resource
            .set_version_info(winresource::VersionInfo::FILEVERSION, packed)
            .set_version_info(winresource::VersionInfo::PRODUCTVERSION, packed)
            .set("FileVersion", &format!("{major}.{minor}.{patch}.0"));
    }

    resource.compile().expect("failed to embed the Windows resources");
}

fn parse_numeric_version(version: &str) -> Option<(u16, u16, u16)> {
    let mut parts = version.split('.');
    let major = parts.next()?.parse::<u16>().ok()?;
    let minor = parts.next()?.parse::<u16>().ok()?;
    let patch = parts.next()?.parse::<u16>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}
