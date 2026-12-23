#!/usr/bin/env bash
# Packages a prebuilt Linux devolutions-browser-server bundle (directory or
# release .tar.gz archive) into the `devolutions-browser` Linux container image.
set -euo pipefail

usage() {
    cat >&2 <<'EOF'
Usage: container/build.sh [OPTIONS] <BUNDLE_DIR | RELEASE_TAR_GZ>

Packages a prebuilt Linux server bundle into a container image without
compiling inside Docker.

Options:
  -t, --tag <IMAGE>          Image tag (default: devolutions-browser)
  --platform <OS/ARCH>       Target platform, e.g. linux/amd64 or linux/arm64
                             (inferred from release archive name when omitted)
  --version <VERSION>        OCI version label (default: 0.0.0)
  --runtime <PROGRAM>        Container CLI to invoke (default: docker)
  -h, --help                 Show this help
EOF
}

tag="devolutions-browser"
platform=""
version="0.0.0"
runtime="docker"
source_path=""

while [ "$#" -gt 0 ]; do
    case "$1" in
        -t|--tag)
            tag="$2"
            shift 2
            ;;
        --platform)
            platform="$2"
            shift 2
            ;;
        --version)
            version="$2"
            shift 2
            ;;
        --runtime)
            runtime="$2"
            shift 2
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        -*)
            echo "Unknown option: $1" >&2
            usage
            exit 1
            ;;
        *)
            if [ -n "$source_path" ]; then
                echo "Unexpected extra argument: $1" >&2
                usage
                exit 1
            fi
            source_path="$1"
            shift
            ;;
    esac
done

if [ -z "$source_path" ]; then
    usage
    exit 1
fi

repo=$(cd -- "$(dirname -- "$0")/.." && pwd)
stage=$(mktemp -d)
trap 'rm -rf -- "$stage"' EXIT

context="$stage/context"
mkdir -p "$context"

if [ -d "$source_path" ]; then
    cp -a "$source_path/." "$context/"
elif [ -f "$source_path" ]; then
    case "$source_path" in
        *.tar.gz|*.tgz)
            extract="$stage/extract"
            mkdir -p "$extract"
            tar -xzf "$source_path" -C "$extract"
            if [ -f "$extract/devolutions-browser-server" ]; then
                cp -a "$extract/." "$context/"
            else
                server_bin=$(find "$extract" -maxdepth 2 -type f -name devolutions-browser-server | head -n 1)
                if [ -z "$server_bin" ]; then
                    echo "Archive does not contain devolutions-browser-server: $source_path" >&2
                    exit 1
                fi
                cp -a "$(dirname -- "$server_bin")/." "$context/"
            fi
            if [ -z "$platform" ]; then
                case "$(basename -- "$source_path")" in
                    *-linux-arm64.*) platform="linux/arm64" ;;
                    *-linux-x64.*)   platform="linux/amd64" ;;
                esac
            fi
            ;;
        *)
            echo "Unsupported source file (expected a bundle directory or .tar.gz archive): $source_path" >&2
            exit 1
            ;;
    esac
else
    echo "Source path not found: $source_path" >&2
    exit 1
fi

# Strip client-only and build-only files so the build context stays small.
rm -rf \
    "$context/devolutions-browser" \
    "$context/librustolonia_host.so" \
    "$context/libSkiaSharp.so" \
    "$context/libHarfBuzzSharp.so" \
    "$context/rustolonia-notices" \
    "$context/CMakeLists.txt" \
    "$context/archive.json" \
    "$context/libcef.lib"

for required in devolutions-browser-server devolutions-browser-server-helper libcef.so; do
    if [ ! -f "$context/$required" ]; then
        echo "Missing required server file in $source_path: $required" >&2
        exit 1
    fi
done

# Include license/notice files when packaging directly from `package-cef`.
[ -f "$context/LICENSE-MIT" ] || cp "$repo/LICENSE-MIT" "$context/"
[ -f "$context/LICENSE-APACHE" ] || cp "$repo/LICENSE-APACHE" "$context/"
[ -f "$context/THIRD_PARTY_NOTICES" ] || cp "$repo/server/THIRD_PARTY_NOTICES" "$context/"
[ -f "$context/cursors-LICENSE" ] || cp "$repo/server/assets/cursors/LICENSE" "$context/cursors-LICENSE"

build_args=(
    build
    -f "$repo/container/Dockerfile"
    -t "$tag"
    --build-arg "DEVOLUTIONS_BROWSER_VERSION=$version"
)
if [ -n "$platform" ]; then
    build_args+=(--platform "$platform")
fi
build_args+=("$context")

"$runtime" "${build_args[@]}"
