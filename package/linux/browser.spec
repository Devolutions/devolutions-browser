Name: devolutions-browser
Version: %{browser_version}
Release: 1
Summary: Devolutions Browser
License: MIT OR Apache-2.0
URL: https://github.com/Devolutions/devolutions-browser
AutoReqProv: no
Requires: gtk3, nss, mesa-libgbm, alsa-lib, atk, at-spi2-atk, cups-libs, libdrm, libX11, libX11-xcb, libxcb, libXcomposite, libXdamage, libXext, libXfixes, libXrandr, libXrender, libxkbcommon, libXScrnSaver, libXtst, libxshmfence, dejavu-sans-fonts
# Keep the built CEF bundle intact and do not generate a separate debug package.
%global debug_package %{nil}
%global __os_install_post %{nil}

%description
A desktop browser with a local Chromium server isolated over RDP.

%install
mkdir -p "%{buildroot}"
cp -a "%{browser_root}/." "%{buildroot}/"

%files
/opt/devolutions-browser
%{_bindir}/devolutions-browser
%{_datadir}/applications/devolutions-browser.desktop
%{_datadir}/icons/hicolor/scalable/apps/devolutions-browser.svg
