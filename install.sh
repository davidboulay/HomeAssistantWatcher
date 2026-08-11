#!/usr/bin/env bash
# Home Assistant Updates Watcher installer — installs the COSMIC panel applet
# (prebuilt binary, or built from source when no release matches).
#
#   curl -fsSL https://raw.githubusercontent.com/davidboulay/HomeAssistantWatcher/main/install.sh | bash
set -euo pipefail

REPO="davidboulay/HomeAssistantWatcher"

msg() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
err() { printf '\033[1;31merror:\033[0m %s\n' "$*" >&2; }

latest_tag() {
    # The releases/latest web endpoint 302s to .../releases/tag/<tag>; unlike
    # api.github.com it isn't subject to the anonymous API rate limit.
    curl -fsI "https://github.com/$REPO/releases/latest" 2>/dev/null \
        | tr -d '\r' | grep -i '^location:' | head -1 | sed 's|.*/tag/||; s|/$||'
}

install_linux() {
    local APP_ID="com.github.davidboulay.CosmicAppletHomeAssistantUpdates"
    local BIN="cosmic-applet-homeassistant-updates"

    local PREFIX="${PREFIX:-$HOME/.local}"
    local BIN_DIR="$PREFIX/bin"
    local APP_DIR="$PREFIX/share/applications"
    mkdir -p "$BIN_DIR" "$APP_DIR"

    install_prebuilt() {
        # Prebuilt binaries are published for x86_64 only.
        [ "$(uname -m)" = "x86_64" ] || return 1

        local tag
        tag=$(latest_tag)
        [ -n "$tag" ] || return 1

        msg "Found release $tag — downloading prebuilt binary…"
        local base="https://github.com/$REPO/releases/download/$tag"
        local tmp
        tmp=$(mktemp -d)
        trap 'rm -rf "$tmp"' RETURN
        if curl -fsSL "$base/$BIN" -o "$tmp/$BIN" \
            && curl -fsSL "$base/$APP_ID.desktop" -o "$tmp/$APP_ID.desktop"; then
            install -Dm755 "$tmp/$BIN" "$BIN_DIR/$BIN"
            install -Dm644 "$tmp/$APP_ID.desktop" "$APP_DIR/$APP_ID.desktop"
            return 0
        fi
        return 1
    }

    build_from_source() {
        if ! command -v cargo >/dev/null; then
            err "A prebuilt binary isn't available and 'cargo' was not found."
            err "Install Rust from https://rustup.rs and re-run, or use an x86_64 machine."
            exit 1
        fi

        local src cleanup=""
        if [ -f "cosmic/Cargo.toml" ] && grep -q "name = \"$BIN\"" cosmic/Cargo.toml 2>/dev/null; then
            src="$(pwd)"            # already inside a checkout
        else
            command -v git >/dev/null || { err "git is required to fetch the source."; exit 1; }
            msg "Cloning $REPO…"
            src=$(mktemp -d)
            cleanup="$src"
            git clone --depth 1 "https://github.com/$REPO.git" "$src"
        fi

        msg "Building from source (this takes a few minutes the first time)…"
        cargo build --release --locked --manifest-path "$src/cosmic/Cargo.toml"
        install -Dm755 "$src/cosmic/target/release/$BIN" "$BIN_DIR/$BIN"
        install -Dm644 "$src/cosmic/data/$APP_ID.desktop" "$APP_DIR/$APP_ID.desktop"
        # Plain `[ -n ... ] &&` would return 1 here when there is nothing to
        # clean up (a checkout build), and `set -e` would abort the script.
        if [ -n "$cleanup" ]; then rm -rf "$cleanup"; fi
    }

    msg "Installing Home Assistant Updates Watcher to $PREFIX"
    if install_prebuilt; then
        msg "Installed prebuilt binary."
    else
        msg "No prebuilt binary for this system — building from source."
        build_from_source
    fi

    # Refresh the desktop database so the panel sees the new applet promptly.
    command -v update-desktop-database >/dev/null 2>&1 && \
        update-desktop-database "$APP_DIR" >/dev/null 2>&1 || true

    cat <<EOF

✅ Home Assistant Updates Watcher installed to $BIN_DIR/$BIN

Add it to the panel:
  Settings → Desktop → Panel (or Dock) → Add Applet → "Home Assistant Updates"

Then click the applet, open Settings (⚙) and enter your Home Assistant
address and a long-lived access token (HA → your profile → Security →
Long-lived access tokens).
EOF
}

case "$(uname -s)" in
    Linux)  install_linux ;;
    *)      err "unsupported platform: $(uname -s) (COSMIC/Linux only for now)"; exit 1 ;;
esac
