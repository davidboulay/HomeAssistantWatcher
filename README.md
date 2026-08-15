<div align="center">

<img src="cosmic/icons/updates-available.svg" alt="" width="104" height="104">

<h1>Home Assistant Watcher</h1>

**Home Assistant updates in your COSMIC panel** — Core, OS, add-ons and device firmware,<br>
watched from a panel badge and installed with one click.

[![Release](https://img.shields.io/github/v/release/davidboulay/HomeAssistantWatcher?style=flat-square&color=18BCF2&labelColor=1c1c1e)](https://github.com/davidboulay/HomeAssistantWatcher/releases/latest)
[![CI](https://img.shields.io/github/actions/workflow/status/davidboulay/HomeAssistantWatcher/release.yml?branch=main&style=flat-square&label=build&labelColor=1c1c1e)](https://github.com/davidboulay/HomeAssistantWatcher/actions/workflows/release.yml)
[![Platform](https://img.shields.io/badge/Linux%20%C2%B7%20COSMIC-18BCF2?style=flat-square&labelColor=1c1c1e&label=runs%20on)](#install)
[![License](https://img.shields.io/github/license/davidboulay/HomeAssistantWatcher?style=flat-square&color=6b7280&labelColor=1c1c1e)](LICENSE)

[**Install**](#install) · [Features](#features) · [Configure](#configure) · [How it works](#how-it-works) · [Building](#building-from-source)

</div>

<br>

A little house lives in your panel. It stays a muted slate blue while every
watched item in your Home Assistant is current, and turns **Home Assistant
blue with an update count** the moment something new is published — a Core
release, an OS image, an add-on, a Zigbee firmware.

Click it and the popup lists everything pending, grouped and versioned
(`2026.7.1 → 2026.8.0`). One button applies the lot, in an order that won't
saw off the branch it's sitting on — and the applet rides out the restarts
and reboots that Core and OS updates cause, watching the update entities
until they report done.

A sibling of [TrueNAS Apps Watcher](https://github.com/davidboulay/TruenasAppsWatcher),
which does the same for a TrueNAS SCALE box.

<div align="center">

<img src="docs/screenshot-cosmic.png" width="467" alt="The applet open on a COSMIC panel: the badge shows 7 pending updates, the popup lists them under Add-ons & integrations, and a progress bar reports Installing updates… 29% while they're applied">

<sub>**COSMIC** — the badge counts what's installable; one click applies the lot, with live progress.</sub>

</div>

## Features

- **Panel badge with the pending count** — only *installable* updates light it
  up, so it's always a call to action, never a nag you can't act on.
- **Grouped popup** — **Home Assistant** (Core / Supervisor / OS),
  **Add-ons & integrations**, and **Device firmware**, each item with its
  `current → latest` versions.
- **Apply all, in a safe order** — add-ons and firmware first (they need a
  running Core), then Supervisor → Core → OS. Core restarts Home Assistant and
  OS reboots the host; the applet expects the API to vanish mid-update and
  polls until it comes back, with per-item progress when Home Assistant
  reports a percentage.
- **Backup first** — optionally asks Home Assistant to snapshot add-ons that
  support it before updating them (on by default, like HA's own dialog).
- **Info-only updates can't get stuck** — update entities that don't support
  `update.install` (version monitors, HACS notifications…) never count toward
  the badge. They're listed under *Info only*, each with a **Dismiss** button
  (`update.skip`, mirrored in HA's own UI) that hides that version until a
  newer one appears.
- **Being away is not an error** — when the laptop leaves the home network the
  applet shows a neutral "not reachable — retrying" line and keeps retrying
  quietly in the background, recovering by itself.
- **Fresh answers on demand** — automatic checks every 30 minutes; a manual
  *Check for updates* first calls `homeassistant.update_entity` on every
  update entity, so brand-new releases show up immediately.
- **Keeps itself updated** — checks GitHub for new releases of the applet and
  can self-update in place (opt-in auto-update), respawning cleanly in the
  panel.

## Install

Built for the **COSMIC** desktop (Pop!_OS 24.04 and any distro running COSMIC).

**One-liner** — installs the prebuilt binary (x86_64) or builds from source
when there's no matching release:

```bash
curl -fsSL https://raw.githubusercontent.com/davidboulay/HomeAssistantWatcher/main/install.sh | bash
```

**Or the `.deb`** from the
**[Releases page](https://github.com/davidboulay/HomeAssistantWatcher/releases/latest)**:

```bash
gh release download --repo davidboulay/HomeAssistantWatcher --pattern '*.deb'
sudo apt install ./homeassistant-updates-watcher_*.deb
```

Then add it to the panel:
**Settings → Desktop → Panel** (or Dock) **→ Add Applet → "Home Assistant Updates"**.

## Configure

Click the applet → **⚙ Settings**:

- **Address** — `homeassistant.local:8123`, an IP, or an `https://…` URL.
  A bare host defaults to `http://…:8123` (Home Assistant's out-of-the-box
  transport); https is left untouched since that usually means a reverse
  proxy. A toggle accepts self-signed certificates.
- **Access token** — in Home Assistant, click your profile (bottom left) →
  **Security → Long-lived access tokens → Create token**. The token is stored
  in your cosmic-config directory.
- **Back up add-ons before updating** — on by default.

## How it works

Everything goes through the Home Assistant REST API with the long-lived
access token — no WebSocket, no custom integration to install on the HA side:

- **Watching:** pending updates are Home Assistant's own `update.*` entities,
  read from `/api/states`. Feature bits sort them out: entities with the
  INSTALL bit are actionable; BACKUP enables the snapshot option; entities
  with neither are the *Info only* pile.
- **Installing:** `POST /api/services/update/install` — a call that *blocks*
  until the update lands, and dies mid-call when a Core/OS update restarts the
  API out from under it. So the applet watches the service call and the entity
  together: whichever way the update finishes, the entity flipping off "on" is
  the signal that survives. Between items it polls `/api/` so a restart from
  the previous item doesn't fail the next one.
- **Dismissing:** `POST /api/services/update/skip` — HA's native "skip this
  version", so a dismissal here shows up in HA's UI too (and
  `update.clear_skipped` undoes it).
- **Self-update:** reads the latest release tag from the `Location:` header of
  `github.com/…/releases/latest` (no api.github.com anonymous-quota lottery),
  downloads the binary, swaps it atomically, and exits so cosmic-panel
  respawns the new version.

## Building from source

```bash
git clone https://github.com/davidboulay/HomeAssistantWatcher.git
cd HomeAssistantWatcher/cosmic
cargo build --release --locked
install -Dm755 target/release/cosmic-applet-homeassistant-updates ~/.local/bin/
install -Dm644 data/com.github.davidboulay.CosmicAppletHomeAssistantUpdates.desktop \
    ~/.local/share/applications/
```

## Project layout

```
cosmic/
  src/
    main.rs      entry point + logging
    lib.rs       module wiring
    window.rs    the applet: badge, popup, settings panel, message loop
    backend.rs   Home Assistant REST API: query, install, skip, restart-proof polling
    updater.rs   self-update from GitHub releases
  icons/         the two status badges (house + arrow / house + check)
  data/          .desktop entry for the COSMIC applet registry
install.sh       prebuilt-or-source installer
.github/         CI: build + tests on push, binary/.deb release on v* tags
```

## License

GPL-3.0-only
