#!/bin/sh
# Build Wax in release mode and install it for this user on Linux:
#   ~/.local/bin/wax, a launcher entry and icons under ~/.local/share.
# Builds and installs the plugins too (new ones start switched off).
# Run it again to update. scripts/install-linux.sh --uninstall removes the
# app and leaves your settings and mail cache.
#
# Needs: Rust (rustup), a C compiler, cmake, pkg-config, GTK 3,
# WebKitGTK 4.1, libsecret (secret-tool) with a running keyring, and
# XWayland on a Wayland desktop. jq is only needed to build in a Google client.
#   Arch: pacman -S --needed base-devel cmake gtk3 webkit2gtk-4.1 libsecret xdg-utils xorg-xwayland
set -e
cd "$(dirname "$0")/.."
bin="$HOME/.local/bin/wax"
data="${XDG_DATA_HOME:-$HOME/.local/share}"
entry="$data/applications/dev.gpui-mail.desktop"
icons="$data/icons/hicolor"

if [ "$1" = "--uninstall" ]; then
  rm -f "${XDG_CONFIG_HOME:-$HOME/.config}/autostart/dev.gpui-mail.desktop"
  rm -f "$bin" "$entry" "$icons/1024x1024/apps/dev.gpui-mail.png" "$icons/scalable/apps/dev.gpui-mail.svg"
  echo "removed Wax (settings in ~/.config/wax and mail in $data/gpui-mail are still there)"
  exit 0
fi

[ -x "$HOME/.cargo/bin/cargo" ] && PATH="$HOME/.cargo/bin:$PATH" && export PATH
for need in cargo cmake pkg-config secret-tool xdg-open; do
  command -v "$need" >/dev/null || { echo "Wax needs $need; see the top of $0" >&2; exit 1; }
done
command -v rustup >/dev/null || [ -d "$(rustc --print sysroot)/lib/rustlib/wasm32-wasip2" ] || {
  echo "Wax's plugins need Rust's wasm32-wasip2 target; the simplest way is rustup (https://rustup.rs)" >&2; exit 1; }
pkg-config --exists gtk+-3.0 webkit2gtk-4.1 || { echo "Wax needs the GTK 3 and WebKitGTK 4.1 development files; see the top of $0" >&2; exit 1; }

# Your own Google client, if you have one, is built in so Wax can offer
# "Sign in with Google" by itself. It stays out of the repo; don't publish
# a build that carries it unless you mean to.
client="$data/gpui-mail/google-client.json"
if [ -z "$GPUI_MAIL_GOOGLE_CLIENT_ID" ] && [ -f "$client" ]; then
  if command -v jq >/dev/null; then
    GPUI_MAIL_GOOGLE_CLIENT_ID=$(jq -r '.installed.client_id // empty' "$client")
    GPUI_MAIL_GOOGLE_CLIENT_SECRET=$(jq -r '.installed.client_secret // empty' "$client")
    export GPUI_MAIL_GOOGLE_CLIENT_ID GPUI_MAIL_GOOGLE_CLIENT_SECRET
    echo "building in the Google client from $client"
  else
    echo "jq isn't installed, so the Google client isn't built in (Wax still reads $client)"
  fi
fi

cargo build --release
sh scripts/build-plugins.sh
mkdir -p "$(dirname "$bin")" "$(dirname "$entry")" "$icons/scalable/apps"
# A new file swapped in, so a running Wax isn't disturbed.
install -m 755 target/release/gpui-mail "$bin.new"
mv "$bin.new" "$bin"
install -m 644 assets/brand/wax-icon.svg "$icons/scalable/apps/dev.gpui-mail.svg"
cat > "$entry" <<ENTRY
[Desktop Entry]
Type=Application
Name=Wax
GenericName=Mail
Comment=Keyboard-first Gmail client
Exec="$bin"
Icon=dev.gpui-mail
Terminal=false
Categories=Network;Email;
StartupWMClass=dev.gpui-mail
ENTRY
update-desktop-database "$data/applications" >/dev/null 2>&1 || true
echo "installed $bin (restart Wax if it was open)"
