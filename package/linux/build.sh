#!/usr/bin/env bash
set -euo pipefail

payload=$(realpath "$1")
output=$(realpath "$2")
version=$3
arch=$4
repo=$(cd -- "$(dirname -- "$0")/../.." && pwd)
stage=$(mktemp -d)
trap 'rm -rf -- "$stage"' EXIT

name=devolutions-browser
root=$stage/root
mkdir -p "$root/opt/$name" "$root/usr/bin"
cp -a "$payload/." "$root/opt/$name/"
ln -s "/opt/$name/$name" "$root/usr/bin/$name"
install -Dm644 "$repo/package/linux/$name.desktop" "$root/usr/share/applications/$name.desktop"
install -Dm644 "$repo/client/assets/icon.svg" "$root/usr/share/icons/hicolor/scalable/apps/$name.svg"
if command -v desktop-file-validate >/dev/null 2>&1; then
    desktop-file-validate "$root/usr/share/applications/$name.desktop"
fi

base=$name-$version-linux-$arch
tar -czf "$output/$base.tar.gz" --transform="s,^$name,$base," -C "$root/opt" "$name"
tar -tzf "$output/$base.tar.gz" > "$stage/archive.txt"
grep -Fx "$base/$name-server-helper" "$stage/archive.txt"
grep -Fx "$base/THIRD_PARTY_NOTICES" "$stage/archive.txt"

rpmbuild -bb "$repo/package/linux/browser.spec" \
    --define "_topdir $stage/rpm" --define "browser_root $root" --define "browser_version $version"
rpm_arch=$(rpm --eval '%{_arch}')
cp "$stage/rpm/RPMS/$rpm_arch/$name-$version-1.$rpm_arch.rpm" "$output/$base.rpm"
rpm -qlp "$output/$base.rpm" | grep -Fx "/opt/$name/$name-server"
if rpm -qPp "$output/$base.rpm" | grep -q '\.so'; then
    echo "RPM unexpectedly provides bundled shared libraries" >&2
    exit 1
fi

install -Dm644 "$repo/package/linux/$name.apparmor" "$root/etc/apparmor.d/$name"
installed_size=$(du -sk "$root" | cut -f1)
mkdir "$root/DEBIAN"
deb_arch=$(dpkg --print-architecture)
cat > "$root/DEBIAN/control" <<EOF
Package: $name
Version: $version
Section: web
Priority: optional
Architecture: $deb_arch
Installed-Size: $installed_size
Maintainer: Devolutions Inc. <infos@devolutions.net>
Homepage: https://github.com/Devolutions/devolutions-browser
Depends: libc6 (>= 2.39), libasound2t64 | libasound2, libatk-bridge2.0-0t64 | libatk-bridge2.0-0, libatspi2.0-0t64 | libatspi2.0-0, libcups2t64 | libcups2, libdrm2, libgtk-3-0t64 | libgtk-3-0, libgbm1, libnss3, libx11-6, libx11-xcb1, libxcb-dri3-0, libxcb1, libxcomposite1, libxdamage1, libxext6, libxfixes3, libxrandr2, libxrender1, libxkbcommon0, libxss1, libxtst6, libxshmfence1, fonts-dejavu-core
Description: Devolutions Browser
 A desktop browser with a local Chromium server isolated over RDP.
EOF
cat > "$root/DEBIAN/conffiles" <<EOF
/etc/apparmor.d/$name
EOF
cat > "$root/DEBIAN/postinst" <<'EOF'
#!/bin/sh
set -e
if [ "$1" = "configure" ] && [ -e /etc/apparmor.d/abi/4.0 ] && command -v apparmor_parser >/dev/null 2>&1; then
    if aa-enabled --quiet 2>/dev/null; then
        apparmor_parser -r -T -W /etc/apparmor.d/devolutions-browser || true
    fi
fi
EOF
chmod 0755 "$root/DEBIAN/postinst"
dpkg-deb --root-owner-group --build "$root" "$output/$base.deb"
dpkg-deb --fsys-tarfile "$output/$base.deb" | tar -tf - > "$stage/deb.txt"
grep -Fx "./opt/$name/$name-server" "$stage/deb.txt"
grep -Fx "./etc/apparmor.d/$name" "$stage/deb.txt"
