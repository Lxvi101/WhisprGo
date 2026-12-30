#!/bin/zsh
set -euo pipefail

# Rebuilds Vendor/TinyASR.xcframework from a pinned tinyasr commit. The result
# is committed, so building WhisprGo itself does not need Rust. Run this only
# to update the pinned commit, then review and commit the new framework.

REPOSITORY="https://github.com/dkaraush/tinyasr"
REVISION="c2e03f26442ab2e4b9e14c3919a85eede2f86d84"
TARGET="aarch64-apple-darwin"
RUST_TOOLCHAIN="${WHISPRGO_RUST_TOOLCHAIN:-stable}"
export MACOSX_DEPLOYMENT_TARGET="14.0"
export CARGO_PROFILE_RELEASE_LTO="fat"

SCRIPT_DIR="${0:A:h}"
PROJECT_DIR="${SCRIPT_DIR:h}"
OUTPUT="$PROJECT_DIR/Vendor/TinyASR.xcframework"

# llvm-objcopy ships with the swift.org toolchain that WhisprGo builds with,
# but not with Xcode.
OBJCOPY="$(xcrun -f llvm-objcopy 2>/dev/null || true)"
if [[ -z "$OBJCOPY" ]]; then
    print -u2 "llvm-objcopy is unavailable. Set TOOLCHAINS to the swift.org toolchain."
    exit 1
fi

WORK_DIR="$(mktemp -d)"
trap 'rm -rf "$WORK_DIR"' EXIT

# The repository also holds every model, about 2 GB. Fetch only the sources.
SOURCE_DIR="$WORK_DIR/tinyasr"
git init -q "$SOURCE_DIR"
cd "$SOURCE_DIR"
git remote add origin "$REPOSITORY"
git sparse-checkout set --no-cone '/src/' '/include/' '/Cargo.toml' '/LICENSE' '/README.md'
git fetch -q --depth 1 --filter=blob:none origin "$REVISION"
git checkout -q FETCH_HEAD

cargo "+$RUST_TOOLCHAIN" rustc --release --features c-api --target "$TARGET" \
    --target-dir "$WORK_DIR/target" --crate-type staticlib

# Link everything into one object that exports only the C API, so Rust's
# runtime can never collide with another library in the app. The unwinder's
# entry point must stay visible, or ld leaves references to it undefined.
HEADERS="$WORK_DIR/Headers"
mkdir -p "$HEADERS"
cp include/tinyasr.h include/tinylid.h "$HEADERS/"
cat > "$HEADERS/module.modulemap" <<'MODULEMAP'
module TinyASR {
    header "tinyasr.h"
    header "tinylid.h"
    export *
}
MODULEMAP
print -l '_tinyasr_*' '_tinylid_*' '_rust_eh_personality' > "$WORK_DIR/exports.txt"
xcrun ld -r -arch arm64 -platform_version macos "$MACOSX_DEPLOYMENT_TARGET" "$MACOSX_DEPLOYMENT_TARGET" \
    -exported_symbols_list "$WORK_DIR/exports.txt" \
    -force_load "$WORK_DIR/target/$TARGET/release/libtinyasr.a" \
    -o "$WORK_DIR/linked.o"
# Rust embeds LLVM bitcode that Apple's tools cannot read; drop it.
"$OBJCOPY" --remove-section=__LLVM,__bitcode --remove-section=__LLVM,__cmdline \
    "$WORK_DIR/linked.o" "$WORK_DIR/tinyasr.o"
xcrun strip -x -S "$WORK_DIR/tinyasr.o"
xcrun libtool -static -D -o "$WORK_DIR/libtinyasr.a" "$WORK_DIR/tinyasr.o"

rm -rf "$OUTPUT"
mkdir -p "${OUTPUT:h}"
xcrun xcodebuild -create-xcframework \
    -library "$WORK_DIR/libtinyasr.a" -headers "$HEADERS" \
    -output "$OUTPUT"
cp LICENSE "$OUTPUT/LICENSE"
print "Built from $REPOSITORY at $REVISION"
