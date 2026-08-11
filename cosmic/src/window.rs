// SPDX-License-Identifier: GPL-3.0-only

use std::sync::LazyLock;
use std::time::Duration;

use cosmic::{
    Application, Element, Task, app,
    applet::{cosmic_panel_config::PanelAnchor, menu_button, padded_control},
    cctk::sctk::reexports::calloop,
    cosmic_theme::Spacing,
    iced::{
        Alignment, Length, Subscription, stream,
        futures::{SinkExt, StreamExt, channel::mpsc},
        platform_specific::shell::wayland::commands::popup::{destroy_popup, get_popup},
        widget::{column, row},
        window,
    },
    theme,
    widget::{
        Id, autosize, button, container, divider, icon, scrollable, secure_input, settings, text,
        text_input, toggler,
    },
};

use cosmic::applet::token::subscription::{
    TokenRequest, TokenUpdate, activation_token_subscription,
};
use cosmic::cosmic_config::{self, ConfigGet, ConfigSet};

use crate::backend::{self, Connection, UpdateItem, UpdatesReport};
use crate::updater;

static AUTOSIZE_MAIN_ID: LazyLock<Id> = LazyLock::new(|| Id::new("ha-updates-autosize-main"));

/// Bump if the persisted config layout ever changes incompatibly.
const CONFIG_VERSION: u64 = 1;
/// Config keys for the Home Assistant connection.
const SERVER_URL_KEY: &str = "server-url";
const TOKEN_KEY: &str = "access-token";
const ACCEPT_INVALID_CERTS_KEY: &str = "accept-invalid-certs";
/// Config key for the "back up add-ons before updating" toggle.
const BACKUP_KEY: &str = "backup-before-update";
/// Config key for the "automatically update the applet" toggle.
const AUTO_UPDATE_KEY: &str = "auto-update";
/// The release tag we last auto-installed. Prevents an endless update loop when
/// a release is mis-versioned (its binary reports an older version than its tag,
/// so it always looks "newer"): we only auto-apply a given tag once.
const LAST_AUTO_UPDATE_KEY: &str = "last-auto-update";

/// Where the applet's own version sits relative to the latest GitHub release.
#[derive(Debug, Clone)]
enum ReleaseStatus {
    /// No check has completed yet.
    Unknown,
    Checking,
    UpToDate,
    /// A newer release exists; holds its tag (e.g. "v0.2.0").
    Available(String),
    Error(String),
}

// Status badges with the colour baked in: a house in Home Assistant blue with
// an up-arrow when updates are pending, and a muted slate-blue one with a
// checkmark when everything is up to date — deliberately unlike the
// yellow/green seal of the system-updates applet.
const ICON_AVAILABLE_SVG: &[u8] = include_bytes!("../icons/updates-available.svg");
const ICON_UP_TO_DATE_SVG: &[u8] = include_bytes!("../icons/updates-ok.svg");

pub struct Window {
    core: app::Core,
    popup: Option<window::Id>,
    token_tx: Option<calloop::channel::Sender<TokenRequest>>,
    checking: bool,
    report: UpdatesReport,
    last_checked: Option<String>,
    /// The saved Home Assistant connection currently in use.
    conn: Connection,
    /// In-progress edits of the connection fields in the settings panel.
    edit_url: String,
    edit_token: String,
    edit_insecure: bool,
    /// Whether the token field shows its text. Off whenever a token is
    /// already saved; the field's eye button toggles it.
    show_token: bool,
    /// Set while updates are being applied; `install_progress` is the overall
    /// fraction (None until the first progress event arrives).
    installing: bool,
    install_progress: Option<f32>,
    install_error: Option<String>,
    /// True while a "Dismiss" (`update.skip`) call is in flight.
    skipping: bool,
    /// Persisted settings handle (None if the config backend is unavailable).
    config: Option<cosmic_config::Config>,
    /// Ask Home Assistant to back up add-ons (that support it) before updating.
    backup: bool,
    /// Whether to auto-install newer releases of the applet itself.
    auto_update: bool,
    /// True while the settings panel is showing instead of the updates list.
    show_settings: bool,
    /// Latest-release status for the applet's own version.
    release: ReleaseStatus,
    /// True while a self-update download is in progress.
    self_updating: bool,
    /// True when the in-flight check came from the "Check for updates"
    /// button — its failures always show, unlike automatic checks.
    last_check_manual: bool,
    /// Whether any updates check has succeeded since launch.
    ever_succeeded: bool,
    /// Consecutive quiet retries after transient "server unreachable"
    /// failures of automatic checks (e.g. Wi-Fi not up yet after login).
    silent_retries: u32,
    /// The server is persistently unreachable (off the home network, HA
    /// box down…). A normal state for a laptop — shown as a neutral banner,
    /// not an error, while background retries continue.
    offline: bool,
    /// The release tag we've already auto-installed (persisted), so a
    /// mis-versioned release can't loop us into re-applying it forever.
    last_auto_update: Option<String>,
}

/// Quiet 20-second retries before an unreachable server is reported —
/// roughly five minutes of grace after login.
const MAX_SILENT_RETRIES: u32 = 15;

#[derive(Debug, Clone)]
pub enum Message {
    TogglePopup,
    CloseRequested(window::Id),
    /// Run an updates check. `refresh` asks Home Assistant to re-poll its
    /// update entities first; when false we only read the current state.
    Check {
        refresh: bool,
    },
    Checked(UpdatesReport),
    /// Apply all pending (installable) updates.
    Install,
    /// Dismiss a notification-only update (`update.skip` on the entity).
    Skip(String),
    Skipped(Result<(), String>),
    InstallProgress(f32),
    Installed(Result<(), String>),
    /// Open Home Assistant's Updates page in the browser.
    OpenWebUi,
    /// Show/hide the settings panel.
    ToggleSettings,
    /// Edits to the connection fields in the settings panel.
    EditUrl(String),
    EditToken(String),
    EditInsecure(bool),
    /// The eye button on the token field.
    ToggleShowToken,
    /// Persist the edited connection and re-check against it.
    SaveConnection,
    SetBackup(bool),
    /// Check GitHub for a newer release of the applet.
    CheckRelease,
    ReleaseChecked(Result<String, String>),
    SetAutoUpdate(bool),
    /// Download and install the given release tag of the applet, then relaunch.
    SelfUpdate(String),
    /// Carries the tag that was installed and the path of the replaced binary.
    SelfUpdated(String, Result<std::path::PathBuf, String>),
    Token(TokenUpdate),
}

impl Window {
    fn run_check(&mut self, refresh: bool) -> app::Task<Message> {
        if self.checking || !self.conn.is_configured() {
            return Task::none();
        }
        self.checking = true;
        let conn = self.conn.clone();
        cosmic::task::future(async move {
            let report = backend::check_updates(conn, refresh).await;
            cosmic::Action::App(Message::Checked(report))
        })
    }

    /// Query GitHub for the latest release tag in the background.
    fn check_release() -> app::Task<Message> {
        cosmic::task::future(async move {
            cosmic::Action::App(Message::ReleaseChecked(updater::latest_release().await))
        })
    }

    /// Download and install the given release tag in the background.
    fn do_self_update(tag: String) -> app::Task<Message> {
        cosmic::task::future(async move {
            let result = updater::self_update(&tag).await;
            cosmic::Action::App(Message::SelfUpdated(tag, result))
        })
    }

    /// Launch a command using an activation token so it is focused correctly.
    fn spawn_with_token(&self, exec: &str) {
        if let Some(tx) = self.token_tx.as_ref() {
            let _ = tx.send(TokenRequest {
                app_id: Self::APP_ID.to_string(),
                exec: exec.to_string(),
            });
        } else {
            tracing::error!("activation token channel unavailable");
        }
    }

    /// The coloured status badge, sized for the given pixel size. Only
    /// *installable* updates light it up — notification-only entities would
    /// otherwise pin the badge on with nothing to do about it.
    fn status_icon(&self, size: u16) -> cosmic::widget::icon::Icon {
        let bytes: &'static [u8] = if self.report.installable() > 0 || !self.conn.is_configured() {
            ICON_AVAILABLE_SVG
        } else {
            ICON_UP_TO_DATE_SVG
        };
        icon::from_svg_bytes(bytes).icon().size(size)
    }

    fn section(&self, title: &str, items: &[UpdateItem]) -> Option<Element<'_, Message>> {
        if items.is_empty() {
            return None;
        }
        let Spacing { space_xxs, .. } = theme::active().cosmic().spacing;

        let mut col = column![text::heading(format!("{title} ({})", items.len()))].spacing(space_xxs);
        for item in items {
            let mut info = column![text::body(item.title.clone())];
            let secondary = Self::versions_line(item);
            if !secondary.is_empty() {
                info = info.push(text::caption(secondary));
            }
            col = col.push(padded_control(info).padding([space_xxs, 0]));
        }
        Some(col.into())
    }

    fn versions_line(item: &UpdateItem) -> String {
        if item.current.is_empty() {
            item.latest.clone()
        } else if item.latest.is_empty() {
            item.current.clone()
        } else {
            format!("{} → {}", item.current, item.latest)
        }
    }

    /// Notification-only updates: entities without `update.install` support.
    /// They don't count toward the badge and can't be applied — each row gets
    /// a Dismiss button instead (`update.skip`, mirrored in HA's own UI).
    fn manual_section(&self, items: &[UpdateItem]) -> Option<Element<'_, Message>> {
        if items.is_empty() {
            return None;
        }
        let Spacing { space_xxs, .. } = theme::active().cosmic().spacing;

        let mut col = column![
            text::heading(format!("Info only ({})", items.len())),
            text::caption("Not installable through Home Assistant — Dismiss hides a version until a newer one appears."),
        ]
        .spacing(space_xxs);
        for item in items {
            let mut info = column![text::body(item.title.clone())];
            let secondary = Self::versions_line(item);
            if !secondary.is_empty() {
                info = info.push(text::caption(secondary));
            }
            let dismiss = button::text("Dismiss").on_press_maybe(
                (!self.skipping).then(|| Message::Skip(item.entity_id.clone())),
            );
            col = col.push(
                padded_control(
                    row![info.width(Length::Fill), dismiss]
                        .spacing(space_xxs)
                        .align_y(Alignment::Center),
                )
                .padding([space_xxs, 0]),
            );
        }
        Some(col.into())
    }
}

impl cosmic::Application for Window {
    type Message = Message;
    type Executor = cosmic::SingleThreadExecutor;
    type Flags = ();
    const APP_ID: &'static str = "com.github.davidboulay.CosmicAppletHomeAssistantUpdates";

    fn init(core: app::Core, _flags: Self::Flags) -> (Self, app::Task<Self::Message>) {
        let config = cosmic_config::Config::new(Self::APP_ID, CONFIG_VERSION).ok();
        let get_string = |key: &str| {
            config
                .as_ref()
                .and_then(|c| c.get::<String>(key).ok())
                .unwrap_or_default()
        };
        let conn = Connection {
            base_url: get_string(SERVER_URL_KEY),
            token: get_string(TOKEN_KEY),
            // Home Assistant is plain http out of the box; the toggle is for
            // https behind a proxy with a self-signed certificate.
            accept_invalid_certs: config
                .as_ref()
                .and_then(|c| c.get::<bool>(ACCEPT_INVALID_CERTS_KEY).ok())
                .unwrap_or(false),
        };
        // Mirror Home Assistant's own updates dialog, which pre-ticks
        // "create a backup" for add-ons.
        let backup = config
            .as_ref()
            .and_then(|c| c.get::<bool>(BACKUP_KEY).ok())
            .unwrap_or(true);
        let auto_update = config
            .as_ref()
            .and_then(|c| c.get::<bool>(AUTO_UPDATE_KEY).ok())
            .unwrap_or(false);
        let last_auto_update = config
            .as_ref()
            .and_then(|c| c.get::<String>(LAST_AUTO_UPDATE_KEY).ok());

        let mut window = Self {
            core,
            popup: None,
            token_tx: None,
            checking: false,
            report: UpdatesReport::default(),
            last_checked: None,
            edit_url: conn.base_url.clone(),
            edit_token: conn.token.clone(),
            edit_insecure: conn.accept_invalid_certs,
            // Only show token text while none is saved yet (first setup).
            show_token: conn.token.is_empty(),
            conn,
            installing: false,
            install_progress: None,
            install_error: None,
            skipping: false,
            config,
            backup,
            auto_update,
            // Until a connection is configured, open straight into settings.
            show_settings: false,
            release: ReleaseStatus::Unknown,
            self_updating: false,
            last_check_manual: false,
            ever_succeeded: false,
            silent_retries: 0,
            offline: false,
            last_auto_update,
        };
        window.show_settings = !window.conn.is_configured();
        // Populate counts on startup (plain query, no entity re-poll), and learn
        // whether a newer applet release exists (auto-updating if enabled).
        let task = Task::batch([window.run_check(false), Self::check_release()]);
        (window, task)
    }

    fn core(&self) -> &app::Core {
        &self.core
    }

    fn core_mut(&mut self) -> &mut app::Core {
        &mut self.core
    }

    fn style(&self) -> Option<cosmic::iced::theme::Style> {
        Some(cosmic::applet::style())
    }

    fn subscription(&self) -> Subscription<Message> {
        // Re-query the server periodically so the badge stays current. Home
        // Assistant re-polls its update entities on its own schedule, so a
        // plain state query is enough to pick up newly published versions.
        fn periodic_check() -> Subscription<Message> {
            const INTERVAL: Duration = Duration::from_secs(30 * 60); // every 30 min
            Subscription::run_with("ha-updates-periodic-check", |_| {
                stream::channel(1, |mut output: mpsc::Sender<Message>| async move {
                    let mut timer = tokio::time::interval(INTERVAL);
                    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                    // The first tick is immediate; skip it since init() already
                    // ran a check on startup.
                    timer.tick().await;
                    loop {
                        timer.tick().await;
                        if output.send(Message::Check { refresh: false }).await.is_err() {
                            break;
                        }
                    }
                })
            })
        }

        // Periodically check whether a newer applet release is out (and auto-
        // update if the user enabled it). Far less frequent than the updates
        // check since releases are rare.
        fn periodic_release_check() -> Subscription<Message> {
            const INTERVAL: Duration = Duration::from_secs(6 * 60 * 60); // 6 hours
            Subscription::run_with("ha-updates-release-check", |_| {
                stream::channel(1, |mut output: mpsc::Sender<Message>| async move {
                    let mut timer = tokio::time::interval(INTERVAL);
                    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                    // First tick is immediate; skip it since init() already checked.
                    timer.tick().await;
                    loop {
                        timer.tick().await;
                        if output.send(Message::CheckRelease).await.is_err() {
                            break;
                        }
                    }
                })
            })
        }

        Subscription::batch([
            activation_token_subscription(0).map(Message::Token),
            periodic_check(),
            periodic_release_check(),
        ])
    }

    fn update(&mut self, message: Self::Message) -> app::Task<Self::Message> {
        match message {
            Message::TogglePopup => {
                if let Some(p) = self.popup.take() {
                    destroy_popup(p)
                } else {
                    // Always reopen on the main view, not wherever the popup
                    // was left (e.g. the settings panel) — except while
                    // unconfigured, where settings is the only useful view.
                    self.show_settings = !self.conn.is_configured();
                    let new_id = window::Id::unique();
                    self.popup = Some(new_id);
                    let popup_settings = self.core.applet.get_popup_settings(
                        self.core.main_window_id().unwrap(),
                        new_id,
                        None,
                        None,
                        None,
                    );
                    get_popup(popup_settings)
                }
            }
            Message::CloseRequested(id) => {
                if Some(id) == self.popup {
                    self.popup = None;
                    // Same reset as on open, so a click-away close doesn't
                    // leave the settings panel armed for next time.
                    self.show_settings = !self.conn.is_configured();
                }
                Task::none()
            }
            Message::Check { refresh } => {
                self.last_check_manual = refresh;
                self.run_check(refresh)
            }
            Message::Checked(report) => {
                self.checking = false;
                if report.unreachable {
                    // Keep whatever we last knew instead of clobbering it.
                    // Automatic checks retry quietly first — right after
                    // login the network is often not up yet, and a red
                    // "no internet" flash helps nobody. Once the retries run
                    // out this is the off-the-home-network case: flag it
                    // (neutral banner) and keep retrying at a slower pace so
                    // it recovers by itself.
                    if !self.last_check_manual && self.silent_retries < MAX_SILENT_RETRIES {
                        self.silent_retries += 1;
                        return cosmic::task::future(async move {
                            tokio::time::sleep(Duration::from_secs(20)).await;
                            cosmic::Action::App(Message::Check { refresh: false })
                        });
                    }
                    self.offline = true;
                    if !self.last_check_manual {
                        return cosmic::task::future(async move {
                            tokio::time::sleep(Duration::from_secs(120)).await;
                            cosmic::Action::App(Message::Check { refresh: false })
                        });
                    }
                    return Task::none();
                }
                self.ever_succeeded = true;
                self.silent_retries = 0;
                self.offline = false;
                self.report = report;
                self.last_checked = Some(
                    jiff::Zoned::now()
                        .strftime("%H:%M")
                        .to_string(),
                );
                Task::none()
            }
            Message::Install => {
                if self.installing
                    || self.checking
                    || self.offline
                    || self.report.installable() == 0
                {
                    return Task::none();
                }
                self.installing = true;
                self.install_progress = None;
                self.install_error = None;
                let items = self.report.pending();
                let conn = self.conn.clone();
                let backup = self.backup;
                cosmic::task::stream(backend::apply_updates(conn, backup, items).map(|ev| {
                    cosmic::Action::App(match ev {
                        backend::InstallEvent::Progress(p) => Message::InstallProgress(p),
                        backend::InstallEvent::Done(r) => Message::Installed(r),
                    })
                }))
            }
            Message::Skip(entity_id) => {
                if self.skipping || !self.conn.is_configured() {
                    return Task::none();
                }
                self.skipping = true;
                let conn = self.conn.clone();
                cosmic::task::future(async move {
                    cosmic::Action::App(Message::Skipped(
                        backend::skip_update(conn, entity_id).await,
                    ))
                })
            }
            Message::Skipped(result) => {
                self.skipping = false;
                match result {
                    // Re-query so the dismissed item drops out immediately.
                    Ok(()) => {
                        self.last_check_manual = false;
                        self.run_check(false)
                    }
                    Err(e) => {
                        self.install_error = Some(format!("Dismiss failed: {e}"));
                        Task::none()
                    }
                }
            }
            Message::InstallProgress(p) => {
                self.install_progress = Some(p);
                Task::none()
            }
            Message::Installed(result) => {
                self.installing = false;
                self.install_progress = None;
                self.install_error = result.err();
                // Re-query so the counts/badge drop immediately.
                self.last_check_manual = false;
                self.run_check(false)
            }
            Message::OpenWebUi => {
                if self.conn.is_configured() {
                    let url = format!("{}/config/updates", self.conn.normalized_base());
                    self.spawn_with_token(&format!("xdg-open {url}"));
                }
                Task::none()
            }
            Message::ToggleSettings => {
                self.show_settings = !self.show_settings;
                if self.show_settings {
                    // Refresh the edit fields from the saved state and the
                    // release status each time the panel opens.
                    self.edit_url = self.conn.base_url.clone();
                    self.edit_token = self.conn.token.clone();
                    self.edit_insecure = self.conn.accept_invalid_certs;
                    // A saved token comes back hidden each time the panel opens.
                    self.show_token = self.conn.token.is_empty();
                    if !matches!(self.release, ReleaseStatus::Checking) {
                        self.release = ReleaseStatus::Checking;
                        return Self::check_release();
                    }
                }
                Task::none()
            }
            Message::EditUrl(v) => {
                self.edit_url = v;
                Task::none()
            }
            Message::EditToken(v) => {
                self.edit_token = v;
                Task::none()
            }
            Message::EditInsecure(on) => {
                self.edit_insecure = on;
                Task::none()
            }
            Message::ToggleShowToken => {
                self.show_token = !self.show_token;
                Task::none()
            }
            Message::SaveConnection => {
                self.conn = Connection {
                    base_url: self.edit_url.trim().to_string(),
                    token: self.edit_token.trim().to_string(),
                    accept_invalid_certs: self.edit_insecure,
                };
                if let Some(cfg) = &self.config {
                    let results = [
                        cfg.set(SERVER_URL_KEY, self.conn.base_url.clone()),
                        cfg.set(TOKEN_KEY, self.conn.token.clone()),
                        cfg.set(ACCEPT_INVALID_CERTS_KEY, self.conn.accept_invalid_certs),
                    ];
                    for r in results {
                        if let Err(e) = r {
                            tracing::warn!("could not persist connection setting: {e}");
                        }
                    }
                }
                // Try the new connection right away; the summary line and any
                // error captions on the main view show the outcome.
                self.report = UpdatesReport::default();
                self.ever_succeeded = false;
                self.silent_retries = 0;
                self.offline = false;
                self.show_settings = false;
                self.last_check_manual = false;
                self.run_check(false)
            }
            Message::SetBackup(on) => {
                self.backup = on;
                if let Some(cfg) = &self.config
                    && let Err(e) = cfg.set(BACKUP_KEY, on)
                {
                    tracing::warn!("could not persist backup setting: {e}");
                }
                Task::none()
            }
            Message::CheckRelease => {
                if matches!(self.release, ReleaseStatus::Checking) || self.self_updating {
                    return Task::none();
                }
                self.release = ReleaseStatus::Checking;
                Self::check_release()
            }
            Message::ReleaseChecked(Ok(tag)) => {
                if updater::is_newer(&tag, updater::CURRENT_VERSION) {
                    self.release = ReleaseStatus::Available(tag.clone());
                    // Auto-install the new version if the user opted in — but
                    // only once per tag. If we already auto-applied this exact
                    // tag and it still looks newer, the release is mis-versioned
                    // (its binary reports an older version than its tag); applying
                    // again would loop forever, so we stop and leave it shown as
                    // available for a manual decision.
                    let already_applied =
                        self.last_auto_update.as_deref() == Some(tag.as_str());
                    if self.auto_update && !self.self_updating && !already_applied {
                        self.self_updating = true;
                        return Self::do_self_update(tag);
                    }
                    if already_applied {
                        tracing::warn!(
                            "release {tag} still reports newer than {} after updating \
                             — skipping auto-update to avoid a loop (mis-versioned release?)",
                            updater::CURRENT_VERSION
                        );
                    }
                } else {
                    self.release = ReleaseStatus::UpToDate;
                }
                Task::none()
            }
            Message::ReleaseChecked(Err(e)) => {
                self.release = ReleaseStatus::Error(e);
                Task::none()
            }
            Message::SetAutoUpdate(on) => {
                self.auto_update = on;
                if let Some(cfg) = &self.config
                    && let Err(e) = cfg.set(AUTO_UPDATE_KEY, on)
                {
                    tracing::warn!("could not persist auto-update setting: {e}");
                }
                // If switching on while an update is already pending, apply it now.
                if on
                    && !self.self_updating
                    && let ReleaseStatus::Available(tag) = &self.release
                {
                    let tag = tag.clone();
                    self.self_updating = true;
                    return Self::do_self_update(tag);
                }
                Task::none()
            }
            Message::SelfUpdate(tag) => {
                if self.self_updating {
                    return Task::none();
                }
                self.self_updating = true;
                Self::do_self_update(tag)
            }
            Message::SelfUpdated(tag, Ok(exe)) => {
                // Record the tag we just installed so that if the new binary
                // still reports an older version (mis-versioned release), the
                // next check won't re-apply it and loop.
                self.last_auto_update = Some(tag.clone());
                if let Some(cfg) = &self.config
                    && let Err(e) = cfg.set(LAST_AUTO_UPDATE_KEY, tag)
                {
                    tracing::warn!("could not persist last-auto-update tag: {e}");
                }
                // The binary has been replaced — now run the new version.
                //
                // Under cosmic-panel, exec-ing ourselves can't re-attach to
                // the panel slot: the panel hands each applet a private
                // Wayland session when *it* spawns them, and that session
                // died with the old process image — the exec'd binary falls
                // back to the regular compositor socket and opens as a
                // floating window while the panel keeps a dead slot. Exit
                // instead: cosmic-panel respawns exited applets, and the
                // respawn runs the replaced binary properly in the panel.
                if std::env::var_os("COSMIC_PANEL_NAME").is_some() {
                    tracing::info!(
                        "self-update installed; exiting so the panel respawns the new version"
                    );
                    // Non-zero on purpose: cosmic-panel respawns applets that
                    // die abnormally but treats a clean exit 0 as an
                    // intentional quit and leaves the slot dead.
                    std::process::exit(1);
                }
                // Standalone (e.g. launched from a terminal): exec in place.
                // This only returns if the exec itself fails.
                let err = updater::relaunch(&exe);
                tracing::error!("relaunch after self-update failed: {err}");
                self.self_updating = false;
                self.release =
                    ReleaseStatus::Error(format!("Updated, but relaunch failed: {err}"));
                Task::none()
            }
            Message::SelfUpdated(_, Err(e)) => {
                self.self_updating = false;
                self.release = ReleaseStatus::Error(e);
                Task::none()
            }
            Message::Token(u) => {
                match u {
                    TokenUpdate::Init(tx) => self.token_tx = Some(tx),
                    TokenUpdate::Finished => self.token_tx = None,
                    TokenUpdate::ActivationToken { token, exec, .. } => {
                        let mut cmd = std::process::Command::new("sh");
                        cmd.arg("-c").arg(&exec);
                        if let Some(token) = token {
                            cmd.env("XDG_ACTIVATION_TOKEN", &token);
                            cmd.env("DESKTOP_STARTUP_ID", &token);
                        }
                        tokio::spawn(cosmic::process::spawn(cmd));
                    }
                }
                Task::none()
            }
        }
    }

    fn view(&self) -> Element<'_, Message> {
        let horizontal = matches!(
            self.core.applet.anchor,
            PanelAnchor::Top | PanelAnchor::Bottom
        );

        // Notification-only updates don't count: the badge is a call to
        // action, and there's no action to take on those.
        let total = self.report.installable();
        let suggested = self.core.applet.suggested_size(true);
        let icon = self.status_icon(suggested.0);

        let content: Element<'_, Message> = if total > 0 {
            let count = self.core.applet.text(total.to_string());
            if horizontal {
                row![icon, count]
                    .spacing(2)
                    .align_y(Alignment::Center)
                    .into()
            } else {
                column![icon, count]
                    .spacing(2)
                    .align_x(Alignment::Center)
                    .into()
            }
        } else {
            icon.into()
        };

        // Match stock applets: give the button a fixed cross-axis size and
        // centre the content, so the hover highlight covers the full panel
        // height (rather than just the icon). Use the regular — not the larger
        // "shrinkable" — padding on the long axis to keep the sides compact.
        let (_pad_shrinkable, pad_regular) = self.core.applet.suggested_padding(true);
        let button = if horizontal {
            button::custom(container(content).center_y(Length::Fill))
                .height(Length::Fixed((suggested.1 + 2 * pad_regular) as f32))
                .padding([0, pad_regular])
        } else {
            button::custom(container(content).center_x(Length::Fill))
                .width(Length::Fixed((suggested.0 + 2 * pad_regular) as f32))
                .padding([pad_regular, 0])
        }
        .on_press_down(Message::TogglePopup)
        .class(cosmic::theme::Button::AppletIcon);

        autosize::autosize(button, AUTOSIZE_MAIN_ID.clone()).into()
    }

    fn view_window(&self, _id: window::Id) -> Element<'_, Message> {
        let Spacing {
            space_xxs,
            space_s,
            space_m,
            ..
        } = theme::active().cosmic().spacing;

        if self.show_settings {
            return self.settings_view();
        }

        let total = self.report.total();
        let installable = self.report.installable();

        // Header / summary line.
        let summary = if !self.conn.is_configured() {
            text::body("Not connected to Home Assistant")
        } else if !self.ever_succeeded && !self.offline {
            // First contact after launch hasn't landed yet (quiet retries
            // may be running while the network comes up) — stay neutral.
            text::body("Connecting to Home Assistant…")
        } else if self.offline && total == 0 && self.report.total_entities == 0 {
            text::body("Home Assistant not reachable")
        } else if self.checking {
            text::body("Checking for updates…")
        } else if installable > 0 {
            text::body(format!(
                "{installable} update{} available",
                if installable == 1 { "" } else { "s" }
            ))
        } else if total > 0 {
            // Only notification-only updates are pending — nothing actionable,
            // so the badge stays calm and the summary says why.
            text::body(format!(
                "Nothing to install — {total} info-only update{}",
                if total == 1 { "" } else { "s" }
            ))
        } else {
            text::body(match self.report.total_entities {
                0 => "No update entities found".to_string(),
                n => format!("All {n} watched items are up to date"),
            })
        };

        let header = padded_control(
            row![
                self.status_icon(28),
                column![text::title4("Home Assistant Updates"), summary]
                    .spacing(2)
                    .width(Length::Fill),
                button::icon(icon::from_name("emblem-system-symbolic").symbolic(true))
                    .on_press(Message::ToggleSettings),
            ]
            .spacing(space_s)
            .align_y(Alignment::Center),
        );

        let mut content = column![header].spacing(space_xxs);

        if !self.conn.is_configured() {
            content = content.push(
                padded_control(text::caption(
                    "Open Settings (⚙) and enter your Home Assistant address and a \
                     long-lived access token.",
                ))
                .padding([space_xxs, space_m]),
            );
            return self
                .core
                .applet
                .popup_container(
                    container(content.spacing(space_xxs).padding([space_s, 0]))
                        .width(Length::Fixed(360.0)),
                )
                .into();
        }

        // Check button. A manual check also asks Home Assistant to re-poll
        // every update entity, so brand-new releases show up immediately.
        let check_label = if self.checking {
            "Checking…"
        } else {
            "Check for updates"
        };
        let check_button = button::standard(check_label)
            .leading_icon(icon::from_name("view-refresh-symbolic").symbolic(true))
            .on_press_maybe(
                (!self.checking && !self.installing).then_some(Message::Check { refresh: true }),
            )
            .width(Length::Fill);
        content = content.push(padded_control(check_button));

        // Off the home network (or the HA box is down) — a normal state, not
        // an error. Background retries keep running.
        if self.offline {
            content = content.push(
                padded_control(text::caption(
                    "Home Assistant not reachable — retrying automatically",
                ))
                .padding([space_xxs, space_m]),
            );
        }

        // Errors, if any.
        let mut error_lines: Vec<String> = self.report.errors.clone();
        if let Some(e) = &self.install_error {
            error_lines.push(e.clone());
        }
        for err in &error_lines {
            content = content.push(
                padded_control(
                    text::caption(err.clone()).class(cosmic::theme::Text::Color(
                        theme::active().cosmic().destructive_color().into(),
                    )),
                )
                .padding([space_xxs, space_m]),
            );
        }

        // Update sections. Installable updates get the three themed groups;
        // notification-only ones are pooled under "Info only" with their
        // per-item Dismiss buttons.
        let by_install = |items: &[UpdateItem], want: bool| -> Vec<UpdateItem> {
            items.iter().filter(|i| i.installable == want).cloned().collect()
        };
        let manual: Vec<UpdateItem> = [
            &self.report.system,
            &self.report.addons,
            &self.report.firmware,
        ]
        .into_iter()
        .flat_map(|items| by_install(items, false))
        .collect();

        let mut sections = column![].spacing(space_s);
        let mut any = false;
        if let Some(s) = self.section("Home Assistant", &by_install(&self.report.system, true)) {
            sections = sections.push(s);
            any = true;
        }
        if let Some(s) =
            self.section("Add-ons & integrations", &by_install(&self.report.addons, true))
        {
            sections = sections.push(s);
            any = true;
        }
        if let Some(s) = self.section("Device firmware", &by_install(&self.report.firmware, true))
        {
            sections = sections.push(s);
            any = true;
        }
        if let Some(s) = self.manual_section(&manual) {
            sections = sections.push(s);
            any = true;
        }

        if any {
            content = content.push(padded_control(divider::horizontal::default()));
            content = content.push(
                container(scrollable(padded_control(sections)).height(Length::Shrink))
                    .max_height(320.0),
            );
            content = content.push(padded_control(divider::horizontal::default()));

            if self.installing {
                // Show progress in place of the action buttons while updating.
                let bar: Element<'_, Message> = match self.install_progress {
                    Some(p) => cosmic::widget::progress_bar::determinate_linear(p)
                        .width(Length::Fill)
                        .into(),
                    None => cosmic::widget::progress_bar::indeterminate_linear()
                        .width(Length::Fill)
                        .into(),
                };
                let label = match self.install_progress {
                    Some(p) => format!("Installing updates… {:.0}%", p * 100.0),
                    None => "Installing updates…".to_string(),
                };
                content = content.push(padded_control(
                    column![text::body(label), bar].spacing(space_xxs),
                ));
            } else if installable > 0 {
                // Primary action: apply everything installable. Disabled
                // while unreachable — the list is stale data from the last
                // successful check and the calls would just time out.
                let install_button = button::suggested(format!(
                    "Apply {installable} update{}",
                    if installable == 1 { "" } else { "s" }
                ))
                .leading_icon(
                    icon::from_name("system-software-install-symbolic").symbolic(true),
                )
                .on_press_maybe((!self.offline).then_some(Message::Install))
                .width(Length::Fill);
                content = content.push(padded_control(install_button));
            }
        }

        // Secondary: review in the Home Assistant web UI.
        content = content.push(
            menu_button(row![
                icon::from_name("web-browser-symbolic").symbolic(true).size(16),
                text::body("Open updates in Home Assistant"),
            ]
            .spacing(space_s)
            .align_y(Alignment::Center))
            .on_press(Message::OpenWebUi),
        );

        if let Some(checked) = &self.last_checked {
            content = content.push(
                padded_control(text::caption(format!("Last checked at {checked}")))
                    .padding([space_xxs, space_m]),
            );
        }

        self.core
            .applet
            .popup_container(
                container(content.spacing(space_xxs).padding([space_s, 0]))
                    .width(Length::Fixed(360.0)),
            )
            .into()
    }

    fn on_close_requested(&self, id: window::Id) -> Option<Message> {
        Some(Message::CloseRequested(id))
    }
}

impl Window {
    /// The settings panel: Home Assistant connection details, plus the
    /// applet's own version / self-update controls.
    fn settings_view(&self) -> Element<'_, Message> {
        let Spacing {
            space_xxs,
            space_s,
            space_m,
            ..
        } = theme::active().cosmic().spacing;

        // Header with a back button.
        let header = padded_control(
            row![
                button::icon(icon::from_name("go-previous-symbolic").symbolic(true))
                    .on_press(Message::ToggleSettings),
                text::title4("Settings"),
            ]
            .spacing(space_s)
            .align_y(Alignment::Center),
        );

        // --- Home Assistant connection ---
        let url_input =
            text_input("homeassistant.local:8123 or https://ha.example.com", &self.edit_url)
                .on_input(Message::EditUrl)
                .width(Length::Fill);
        let token_input = secure_input(
            "Long-lived access token (Profile → Security)",
            &self.edit_token,
            Some(Message::ToggleShowToken),
            !self.show_token,
        )
        .on_input(Message::EditToken)
        .width(Length::Fill);
        let insecure_row = settings::item(
            "Accept self-signed certificate",
            toggler(self.edit_insecure).on_toggle(Message::EditInsecure),
        );
        let backup_row = settings::item(
            "Back up add-ons before updating",
            toggler(self.backup).on_toggle(Message::SetBackup),
        );

        let dirty = self.edit_url.trim() != self.conn.base_url
            || self.edit_token.trim() != self.conn.token
            || self.edit_insecure != self.conn.accept_invalid_certs;
        let can_save = !self.edit_url.trim().is_empty() && !self.edit_token.trim().is_empty();
        let save_button = button::suggested(if dirty { "Save & connect" } else { "Saved" })
            .on_press_maybe((dirty && can_save).then_some(Message::SaveConnection))
            .width(Length::Fill);

        // --- Applet self-update ---
        let version_row = settings::item("Version", text::body(updater::CURRENT_VERSION));

        // Manual "check GitHub" button (disabled mid-check / mid-update).
        // Labelled distinctly from the main popup's updates check so the
        // two aren't mistaken for each other.
        let busy = matches!(self.release, ReleaseStatus::Checking) || self.self_updating;
        let check_button = button::standard("Check for new version")
            .leading_icon(icon::from_name("software-update-available-symbolic").symbolic(true))
            .on_press_maybe((!busy).then_some(Message::CheckRelease))
            .width(Length::Fill);

        // Status line + (when an update is available) an "Update now" action.
        let (status, update_now): (String, Option<Element<'_, Message>>) = match &self.release {
            ReleaseStatus::Unknown => ("Not checked yet".to_string(), None),
            ReleaseStatus::Checking => ("Checking GitHub…".to_string(), None),
            ReleaseStatus::UpToDate => {
                (format!("Up to date (v{})", updater::CURRENT_VERSION), None)
            }
            ReleaseStatus::Available(tag) => (
                format!("{tag} is available"),
                (!self.self_updating).then(|| {
                    button::suggested("Update now")
                        .on_press(Message::SelfUpdate(tag.clone()))
                        .into()
                }),
            ),
            ReleaseStatus::Error(e) => (format!("Check failed: {e}"), None),
        };

        let status_class = if matches!(self.release, ReleaseStatus::Error(_)) {
            cosmic::theme::Text::Color(theme::active().cosmic().destructive_color().into())
        } else {
            cosmic::theme::Text::Default
        };
        let mut status_col = column![text::caption(status).class(status_class)].spacing(space_xxs);
        if self.self_updating {
            status_col = status_col.push(text::caption("Downloading and installing…"));
        }
        if let Some(action) = update_now {
            status_col = status_col.push(action);
        }

        // Auto-update toggle.
        let auto_row = settings::item(
            "Automatically update the applet",
            toggler(self.auto_update).on_toggle(Message::SetAutoUpdate),
        );

        let content = column![
            header,
            padded_control(text::heading("Home Assistant")),
            padded_control(text::caption(
                "The token is stored in your cosmic-config directory. Create a \
                 long-lived access token under your profile → Security.",
            ))
            .padding([0, space_m]),
            padded_control(url_input),
            padded_control(token_input),
            padded_control(insecure_row),
            padded_control(backup_row),
            padded_control(save_button),
            padded_control(divider::horizontal::default()),
            padded_control(text::heading("Applet")),
            padded_control(text::caption(
                "Updates for the applet itself — separate from the Home Assistant \
                 updates it watches.",
            ))
            .padding([0, space_m]),
            padded_control(version_row),
            padded_control(check_button),
            padded_control(status_col).padding([space_xxs, space_m]),
            padded_control(auto_row),
        ]
        .spacing(space_xxs);

        self.core
            .applet
            .popup_container(
                container(content.spacing(space_xxs).padding([space_s, 0]))
                    .width(Length::Fixed(360.0)),
            )
            .into()
    }
}
