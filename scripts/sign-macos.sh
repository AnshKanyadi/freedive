#!/bin/sh
# Builds a universal macOS binary, signs it with a Developer ID and notarizes it.
#
#   scripts/sign-macos.sh "Developer ID Application: Name (TEAMID)" notary-profile
#
# The notary profile is one you stored once with
#   xcrun notarytool store-credentials notary-profile --apple-id you@example.com --team-id TEAMID
# so no password ever appears on the command line or in this script.
set -eu

identity=${1:?pass the signing identity}
profile=${2:?pass the notarytool keychain profile}
version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -n 1)
out=dist
name=freedive-$version-macos-universal

rustup target add aarch64-apple-darwin x86_64-apple-darwin >/dev/null
cargo build --release --locked --target aarch64-apple-darwin
cargo build --release --locked --target x86_64-apple-darwin

rm -rf "$out"
mkdir -p "$out/$name"
lipo -create -output "$out/$name/freedive" \
  target/aarch64-apple-darwin/release/freedive \
  target/x86_64-apple-darwin/release/freedive
cp README.md LICENSE "$out/$name/"

codesign --force --options runtime --timestamp \
  --entitlements crates/cli/entitlements.plist \
  --sign "$identity" "$out/$name/freedive"
codesign --verify --strict --verbose=2 "$out/$name/freedive"

# A bare binary cannot be stapled, so Gatekeeper checks the ticket online on first run.
ditto -c -k "$out/$name/freedive" "$out/notarize.zip"
xcrun notarytool submit "$out/notarize.zip" --keychain-profile "$profile" --wait
rm "$out/notarize.zip"

tar -C "$out" -czf "$out/$name.tar.gz" "$name"
(cd "$out" && shasum -a 256 "$name.tar.gz" > "$name.tar.gz.sha256")
echo "$out/$name.tar.gz"
