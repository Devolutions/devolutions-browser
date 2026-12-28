#!/usr/bin/env bash
set -euo pipefail

payload=$1
image=$2
version=$3
arch=$4
sign=$5
repo=$(cd -- "$(dirname -- "$0")/../.." && pwd)
app="$payload/Devolutions Browser.app"
server="$app/Contents/Helpers/devolutions-browser-server.app"
cef_name='Chromium Embedded Framework'
framework="$server/Contents/Frameworks/$cef_name.framework"

if [[ ! -f "$app/Contents/Resources/AppIcon.icns" ]]; then
    cp "$repo/client/assets/icon.icns" "$app/Contents/Resources/AppIcon.icns"
fi

cat > "$app/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>CFBundleDevelopmentRegion</key><string>en</string>
  <key>CFBundleDisplayName</key><string>Devolutions Browser</string>
  <key>CFBundleExecutable</key><string>devolutions-browser</string>
  <key>CFBundleIconFile</key><string>AppIcon</string>
  <key>CFBundleIdentifier</key><string>com.devolutions.browser</string>
  <key>CFBundleInfoDictionaryVersion</key><string>6.0</string>
  <key>CFBundleName</key><string>Devolutions Browser</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>$version</string>
  <key>CFBundleVersion</key><string>$version</string>
  <key>LSApplicationCategoryType</key><string>public.app-category.utilities</string>
  <key>LSMinimumSystemVersion</key><string>12.0</string>
  <key>NSHighResolutionCapable</key><true/>
  <key>NSHumanReadableCopyright</key><string>Copyright © Devolutions Inc.</string>
  <key>NSSupportsAutomaticGraphicsSwitching</key><true/>
  <key>NSCameraUsageDescription</key><string>Devolutions Browser uses the camera when you allow a website to access it.</string>
  <key>NSMicrophoneUsageDescription</key><string>Devolutions Browser uses the microphone when you allow a website to access it.</string>
  <key>NSLocationWhenInUseUsageDescription</key><string>Devolutions Browser shares your location when you allow a website to access it.</string>
</dict></plist>
EOF
plutil -lint "$app/Contents/Info.plist"
plutil -replace CFBundleShortVersionString -string "$version" "$server/Contents/Info.plist"
plutil -replace CFBundleVersion -string "$version" "$server/Contents/Info.plist"
for helper in "$server"/Contents/Frameworks/*.app; do
    plutil -replace CFBundleShortVersionString -string "$version" "$helper/Contents/Info.plist"
    plutil -replace CFBundleVersion -string "$version" "$helper/Contents/Info.plist"
done
mach_arch=$arch
[[ $arch != x64 ]] || mach_arch=x86_64
lipo "$app/Contents/MacOS/devolutions-browser" -verify_arch "$mach_arch"
lipo "$app/Contents/Frameworks/librustolonia_host.dylib" -verify_arch "$mach_arch"
lipo "$server/Contents/MacOS/devolutions-browser-server" -verify_arch "$mach_arch"
for helper_bin in "$server"/Contents/Frameworks/*.app/Contents/MacOS/*; do
    lipo "$helper_bin" -verify_arch "$mach_arch"
done

# cef-distro supplies a flat framework. Developer ID signing needs the standard versioned layout.
if [[ ! -d "$framework/Versions" ]]; then
    rm -rf "$framework/_CodeSignature"
    mkdir -p "$framework/Versions/A"
    ln -s A "$framework/Versions/Current"
    for entry in "$framework"/*; do
        name=${entry##*/}
        [[ $name != Versions ]] || continue
        mv "$entry" "$framework/Versions/A/"
        ln -s "Versions/Current/$name" "$entry"
    done
fi
lipo "$framework/Versions/A/$cef_name" -verify_arch "$mach_arch"

identity=-
sign_options=()
if [[ $sign == true ]]; then
    : "${APPLE_CERTIFICATE_BASE64:?}" "${APPLE_CERTIFICATE_PASSWORD:?}" "${APPLE_DEVELOPER_ID:?}"
    : "${APPLE_ID:?}" "${APPLE_TEAM_ID:?}" "${APPLE_APP_PASSWORD:?}"
    identity=$APPLE_DEVELOPER_ID
    signing_dir=$(mktemp -d)
    keychain="$signing_dir/browser.keychain-db"
    trap 'security delete-keychain "$keychain" || true; rm -rf -- "$signing_dir"' EXIT
    password=$(openssl rand -hex 32)
    printf '%s' "$APPLE_CERTIFICATE_BASE64" | base64 -D > "$signing_dir/certificate.p12"
    security create-keychain -p "$password" "$keychain"
    security unlock-keychain -p "$password" "$keychain"
    security set-keychain-settings -lut 7200 "$keychain"
    security import "$signing_dir/certificate.p12" -k "$keychain" -P "$APPLE_CERTIFICATE_PASSWORD" -T /usr/bin/codesign
    security set-key-partition-list -S apple-tool:,apple: -s -k "$password" "$keychain"
    sign_options=(--keychain "$keychain" --timestamp --options runtime)
fi

sign_code() {
    codesign --force ${sign_options[@]+"${sign_options[@]}"} --sign "$identity" "$@"
}
entitlements="$(dirname -- "$0")/cef.entitlements"
client_entitlements="$(dirname -- "$0")/client.entitlements"
while IFS= read -r -d '' binary; do
    if [[ $(file -b "$binary") == *Mach-O* ]]; then
        sign_code "$binary"
    fi
done < <(find "$framework/Versions/A" "$app/Contents/Frameworks" -type f -print0)
sign_code "$framework"
for helper in "$server"/Contents/Frameworks/*.app; do
    sign_code --entitlements "$entitlements" "$helper"
done
sign_code --entitlements "$entitlements" "$server"
sign_code --entitlements "$client_entitlements" "$app"
codesign --verify --deep --strict --verbose=2 "$app"

ln -sfn /Applications "$payload/Applications"
hdiutil create -ov -volname 'Devolutions Browser' -srcfolder "$payload" -format ULFO "$image"
hdiutil verify "$image"
if [[ $sign == true ]]; then
    codesign --force --keychain "$keychain" --timestamp --sign "$identity" "$image"
    xcrun notarytool submit "$image" --apple-id "$APPLE_ID" --team-id "$APPLE_TEAM_ID" \
        --password "$APPLE_APP_PASSWORD" --wait
    xcrun stapler staple "$image"
    xcrun stapler validate "$image"
fi
