// SPDX-License-Identifier: GPL-3.0-only
//
// Home Assistant backend.
//
// Talks to the Home Assistant REST API (`/api`) with a long-lived access
// token. Pending updates are Home Assistant's own `update.*` entities —
// core, operating system, supervisor, add-ons, HACS components and device
// firmware all surface there — and installing one is the
// `update.install` service. Unlike TrueNAS there are no job ids: the
// service call blocks until done, and we poll the entity in parallel for
// progress (core/OS updates restart the API out from under the call, so
// the entity is the only reliable signal).

use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};

/// How to reach Home Assistant. Persisted via cosmic-config and editable
/// from the applet's settings panel.
#[derive(Debug, Clone, Default)]
pub struct Connection {
    /// Host or URL, e.g. "homeassistant.local:8123" or "https://ha.example.com".
    pub base_url: String,
    /// A long-lived access token (Profile → Security in Home Assistant).
    pub token: String,
    /// Accept self-signed TLS certificates (for https behind a local proxy).
    pub accept_invalid_certs: bool,
}

impl Connection {
    pub fn is_configured(&self) -> bool {
        !self.base_url.trim().is_empty() && !self.token.trim().is_empty()
    }

    /// Base with a scheme and no trailing slash. Bare hosts default to plain
    /// http (Home Assistant's out-of-the-box transport), and a bare http host
    /// without a port gets HA's default 8123 — https is left alone since that
    /// normally means a reverse proxy on 443.
    pub fn normalized_base(&self) -> String {
        let b = self.base_url.trim().trim_end_matches('/');
        let with_scheme = if b.starts_with("http://") || b.starts_with("https://") {
            b.to_string()
        } else {
            format!("http://{b}")
        };
        if let Some(rest) = with_scheme.strip_prefix("http://") {
            let host = rest.split('/').next().unwrap_or(rest);
            if !host.is_empty() && !host.contains(':') {
                return format!("http://{host}:8123{}", &rest[host.len()..]);
            }
        }
        with_scheme
    }

    fn client(&self, timeout: Duration) -> Result<reqwest::Client, String> {
        reqwest::Client::builder()
            .danger_accept_invalid_certs(self.accept_invalid_certs)
            .timeout(timeout)
            .build()
            .map_err(|e| format!("HTTP client: {e}"))
    }

    async fn request(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
        timeout: Duration,
    ) -> Result<Value, String> {
        let url = format!("{}{path}", self.normalized_base());
        let mut req = self
            .client(timeout)?
            .request(method, &url)
            .bearer_auth(self.token.trim());
        if let Some(b) = body {
            req = req.json(&b);
        }
        let resp = req
            .send()
            .await
            .map_err(|e| format!("Could not reach Home Assistant ({e})"))?;
        let status = resp.status();
        let text = resp.text().await.map_err(|e| format!("{path}: {e}"))?;
        if !status.is_success() {
            let snippet: String = text.chars().take(200).collect();
            return Err(match status.as_u16() {
                401 | 403 => "Authentication failed — check the access token".to_string(),
                _ => format!("{path}: HTTP {status}: {snippet}"),
            });
        }
        serde_json::from_str(&text).map_err(|e| format!("{path}: invalid JSON ({e})"))
    }

    async fn get(&self, path: &str) -> Result<Value, String> {
        self.request(reqwest::Method::GET, path, None, QUERY_TIMEOUT)
            .await
    }

    async fn post(&self, path: &str, body: Value, timeout: Duration) -> Result<Value, String> {
        self.request(reqwest::Method::POST, path, Some(body), timeout)
            .await
    }
}

const QUERY_TIMEOUT: Duration = Duration::from_secs(30);

/// `update.install` blocks until the update lands; add-on and firmware
/// installs can legitimately take a long while.
const INSTALL_CALL_TIMEOUT: Duration = Duration::from_secs(30 * 60);
/// Give each item this long overall — an OS update reboots the whole host.
const ITEM_TIMEOUT: Duration = Duration::from_secs(30 * 60);
const POLL_INTERVAL: Duration = Duration::from_secs(5);

/// Which popup section an update belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Section {
    /// Core, Supervisor, Operating System.
    System,
    /// Add-ons, HACS components, integrations…
    Addon,
    /// `device_class: firmware` — ESPHome nodes, Zigbee sticks, …
    Firmware,
}

/// A single entity with a pending update.
#[derive(Debug, Clone)]
pub struct UpdateItem {
    /// e.g. "update.home_assistant_core_update".
    pub entity_id: String,
    /// Human title ("Home Assistant Core"); falls back to the friendly name.
    pub title: String,
    pub current: String,
    pub latest: String,
    pub section: Section,
    /// Whether the entity supports `update.install` (feature bit 1). Update
    /// entities that are notification-only must be applied elsewhere.
    pub installable: bool,
    /// Whether `update.install` accepts `backup: true` (feature bit 8;
    /// supervisor add-ons do).
    pub supports_backup: bool,
}

/// `supported_features` bits of the update entity platform.
const FEATURE_INSTALL: u64 = 1;
const FEATURE_BACKUP: u64 = 8;

/// Progress events emitted while applying updates.
#[derive(Debug, Clone)]
pub enum InstallEvent {
    /// Overall completion fraction in `0.0..=1.0`.
    Progress(f32),
    /// All updates finished; `Err` carries a human-readable failure summary.
    Done(Result<(), String>),
}

/// The result of a check: pending updates plus any non-fatal errors so the UI
/// can show partial results.
#[derive(Debug, Clone, Default)]
pub struct UpdatesReport {
    pub system: Vec<UpdateItem>,
    pub addons: Vec<UpdateItem>,
    pub firmware: Vec<UpdateItem>,
    /// Number of update entities being watched, for the "all up to date" line.
    pub total_entities: usize,
    pub errors: Vec<String>,
    /// The query failed at the transport level (server or network down) —
    /// automatic checks treat this as transient and retry quietly rather
    /// than alarming (e.g. Wi-Fi not up yet right after login).
    pub unreachable: bool,
}

impl UpdatesReport {
    pub fn total(&self) -> usize {
        self.system.len() + self.addons.len() + self.firmware.len()
    }

    /// Everything pending, in a safe apply order: add-ons and firmware first
    /// (they need a running core), then Supervisor → Core → OS. Core restarts
    /// Home Assistant and the OS update reboots the host, so they go last.
    pub fn pending(&self) -> Vec<UpdateItem> {
        let mut system = self.system.clone();
        system.sort_by_key(|i| {
            if i.entity_id.contains("supervisor") {
                0
            } else if i.entity_id.contains("operating_system") {
                2
            } else {
                1 // core (and anything unrecognised) between the two
            }
        });
        self.addons
            .iter()
            .chain(self.firmware.iter())
            .cloned()
            .chain(system)
            .collect()
    }

    pub fn installable(&self) -> usize {
        self.pending().iter().filter(|i| i.installable).count()
    }

    fn from_error(e: String) -> Self {
        Self {
            errors: vec![e],
            ..Self::default()
        }
    }
}

// The subset of an entity state the applet cares about.
#[derive(Deserialize)]
struct RawState {
    entity_id: String,
    state: String,
    #[serde(default)]
    attributes: RawAttributes,
}

#[derive(Deserialize, Default)]
struct RawAttributes {
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    friendly_name: Option<String>,
    #[serde(default)]
    installed_version: Option<String>,
    #[serde(default)]
    latest_version: Option<String>,
    #[serde(default)]
    device_class: Option<String>,
    #[serde(default)]
    supported_features: Option<u64>,
    /// Bool on current HA; some older versions reported a percent number here.
    #[serde(default)]
    in_progress: Option<Value>,
    /// Completion percent (0–100) on HA 2024.11+, when the update reports one.
    #[serde(default)]
    update_percentage: Option<f64>,
}

impl RawAttributes {
    fn is_in_progress(&self) -> bool {
        match &self.in_progress {
            Some(Value::Bool(b)) => *b,
            Some(Value::Number(_)) => true,
            _ => false,
        }
    }
}

/// The core / supervisor / OS update entities Home Assistant itself creates.
fn is_system_entity(entity_id: &str) -> bool {
    matches!(
        entity_id,
        "update.home_assistant_core_update"
            | "update.home_assistant_supervisor_update"
            | "update.home_assistant_operating_system_update"
    )
}

/// Query all states and sort the `update.*` domain into a report. Also
/// returns every update entity id (pending or not) so a manual refresh can
/// poke them all.
async fn query_updates(conn: &Connection) -> Result<(UpdatesReport, Vec<String>), String> {
    let raw: Vec<RawState> = serde_json::from_value(conn.get("/api/states").await?)
        .map_err(|e| format!("/api/states: unexpected response ({e})"))?;

    let mut report = UpdatesReport::default();
    let mut all_ids = Vec::new();
    for entity in raw {
        if !entity.entity_id.starts_with("update.") {
            continue;
        }
        if matches!(entity.state.as_str(), "unavailable" | "unknown") {
            continue;
        }
        all_ids.push(entity.entity_id.clone());
        report.total_entities += 1;
        if entity.state != "on" {
            continue;
        }
        let a = &entity.attributes;
        let features = a.supported_features.unwrap_or(0);
        let item = UpdateItem {
            title: a
                .title
                .clone()
                .or_else(|| a.friendly_name.clone())
                .unwrap_or_else(|| entity.entity_id.clone()),
            current: a.installed_version.clone().unwrap_or_default(),
            latest: a.latest_version.clone().unwrap_or_default(),
            section: if is_system_entity(&entity.entity_id) {
                Section::System
            } else if a.device_class.as_deref() == Some("firmware") {
                Section::Firmware
            } else {
                Section::Addon
            },
            installable: features & FEATURE_INSTALL != 0,
            supports_backup: features & FEATURE_BACKUP != 0,
            entity_id: entity.entity_id,
        };
        match item.section {
            Section::System => report.system.push(item),
            Section::Addon => report.addons.push(item),
            Section::Firmware => report.firmware.push(item),
        }
    }
    let by_title =
        |a: &UpdateItem, b: &UpdateItem| a.title.to_lowercase().cmp(&b.title.to_lowercase());
    report.system.sort_by(by_title);
    report.addons.sort_by(by_title);
    report.firmware.sort_by(by_title);
    Ok((report, all_ids))
}

/// Check Home Assistant for pending updates. With `refresh`, first ask it to
/// re-poll every update entity (`homeassistant.update_entity`) so the answer
/// reflects the latest published versions rather than the last scheduled
/// check. Never fails as a whole — errors are collected in the report.
pub async fn check_updates(conn: Connection, refresh: bool) -> UpdatesReport {
    if !conn.is_configured() {
        return UpdatesReport::from_error(
            "Not configured — set the server address and access token in Settings".to_string(),
        );
    }

    let mut errors = Vec::new();
    if refresh {
        // A refresh failure shouldn't hide the updates we can still read from
        // the current state, so log it and carry on.
        match query_updates(&conn).await {
            Ok((_, ids)) if !ids.is_empty() => {
                if let Err(e) = conn
                    .post(
                        "/api/services/homeassistant/update_entity",
                        json!({ "entity_id": ids }),
                        Duration::from_secs(60),
                    )
                    .await
                {
                    tracing::warn!("update_entity refresh failed: {e}");
                    errors.push(format!("Refresh failed: {e}"));
                }
            }
            Ok(_) => {}
            Err(e) => {
                let unreachable = e.starts_with("Could not reach");
                return UpdatesReport {
                    errors: vec![e],
                    unreachable,
                    ..UpdatesReport::default()
                };
            }
        }
    }

    match query_updates(&conn).await {
        Ok((mut report, _)) => {
            report.errors.extend(errors);
            report
        }
        Err(e) => {
            let unreachable = e.starts_with("Could not reach");
            errors.push(e);
            UpdatesReport {
                errors,
                unreachable,
                ..UpdatesReport::default()
            }
        }
    }
}

/// Dismiss a pending update: `update.skip` marks the offered version as
/// skipped, flipping the entity to "off" (in Home Assistant's own UI too)
/// until a newer version is published. HA's `update.clear_skipped` undoes it.
pub async fn skip_update(conn: Connection, entity_id: String) -> Result<(), String> {
    conn.post(
        "/api/services/update/skip",
        json!({ "entity_id": entity_id }),
        QUERY_TIMEOUT,
    )
    .await
    .map(|_| ())
}

/// Wait for the API to answer again — core updates restart Home Assistant and
/// OS updates reboot the host, so between items the server may be down for a
/// while. Gives up quietly after `limit`; the next install reports the error.
async fn wait_api(conn: &Connection, limit: Duration) {
    let deadline = tokio::time::Instant::now() + limit;
    loop {
        if conn.get("/api/").await.is_ok() {
            return;
        }
        if tokio::time::Instant::now() >= deadline {
            return;
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

/// Install one update and wait until its entity reports done, streaming the
/// item's own completion fraction (`0.0..=1.0`) when the entity provides one.
///
/// The `update.install` service call and the entity are watched *together*:
/// the call blocks for the whole install (that's our progress-free fallback),
/// but for core/OS updates the restart kills the connection mid-call, and
/// then the entity flipping back to "off" is the only signal left.
async fn install_one(
    conn: &Connection,
    item: &UpdateItem,
    backup: bool,
    on_progress: impl Fn(f32),
) -> Result<(), String> {
    let mut body = json!({ "entity_id": item.entity_id });
    if backup && item.supports_backup {
        body["backup"] = json!(true);
    }

    let call_conn = conn.clone();
    let mut call = Box::pin(tokio::spawn(async move {
        call_conn
            .post("/api/services/update/install", body, INSTALL_CALL_TIMEOUT)
            .await
    }));

    let deadline = tokio::time::Instant::now() + ITEM_TIMEOUT;
    let mut call_done = false;
    // Consecutive polls where the service call has returned but the entity
    // still claims a pending update with nothing in progress — either the
    // install never started or a new version appeared mid-flight; give up
    // rather than sit out the full timeout.
    let mut idle_polls = 0u32;

    loop {
        if tokio::time::Instant::now() >= deadline {
            return Err("timed out waiting for the update to finish".to_string());
        }

        tokio::select! {
            res = &mut call, if !call_done => {
                call_done = true;
                match res {
                    // An immediate HTTP error (bad entity, not installable,
                    // supervisor busy…) is a real failure; a transport error
                    // usually just means HA restarted under the call, which
                    // the entity polling below sorts out.
                    Ok(Err(e)) if !e.starts_with("Could not reach") => return Err(e),
                    Ok(_) => {}
                    Err(e) => return Err(format!("install task failed: {e}")),
                }
            }
            _ = tokio::time::sleep(POLL_INTERVAL) => {
                let path = format!("/api/states/{}", item.entity_id);
                match conn.get(&path).await {
                    Ok(v) => {
                        let Ok(state) = serde_json::from_value::<RawState>(v) else {
                            continue;
                        };
                        let in_progress = state.attributes.is_in_progress();
                        if state.state != "on" && !in_progress {
                            return Ok(());
                        }
                        if let Some(pct) = state.attributes.update_percentage
                            && (0.0..=100.0).contains(&pct)
                        {
                            on_progress((pct / 100.0) as f32);
                        }
                        if call_done && !in_progress {
                            idle_polls += 1;
                            if idle_polls >= 6 {
                                return Err("update did not finish (still pending)".to_string());
                            }
                        } else {
                            idle_polls = 0;
                        }
                    }
                    // Unreachable mid-update (restart/reboot) — keep waiting.
                    Err(_) => {}
                }
            }
        }
    }
}

/// Apply the given updates in the background, one at a time (the supervisor
/// serialises installs anyway, and core/OS restarts would orphan anything
/// running in parallel), streaming overall progress. `backup` asks Home
/// Assistant to snapshot add-ons that support it before updating them.
/// Partial failures are collected and reported together so one item failing
/// doesn't stop the rest.
pub fn apply_updates(
    conn: Connection,
    backup: bool,
    items: Vec<UpdateItem>,
) -> futures::channel::mpsc::UnboundedReceiver<InstallEvent> {
    let (tx, rx) = futures::channel::mpsc::unbounded();
    tokio::spawn(async move {
        let items: Vec<UpdateItem> = items.into_iter().filter(|i| i.installable).collect();
        let n = items.len().max(1) as f32;
        let mut errors = Vec::new();

        for (i, item) in items.iter().enumerate() {
            let base = i as f32 / n;
            let _ = tx.unbounded_send(InstallEvent::Progress(base));
            // A previous core/OS item may have taken the API down; wait for
            // it to come back before declaring this one unreachable.
            if i > 0 {
                wait_api(&conn, Duration::from_secs(10 * 60)).await;
            }
            let tx_p = tx.clone();
            let result = install_one(&conn, item, backup, move |f| {
                let _ = tx_p.unbounded_send(InstallEvent::Progress(base + f / n));
            })
            .await;
            if let Err(e) = result {
                errors.push(format!("{}: {e}", item.title));
            }
        }

        let _ = tx.unbounded_send(InstallEvent::Progress(1.0));
        let result = if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("\n"))
        };
        let _ = tx.unbounded_send(InstallEvent::Done(result));
    });
    rx
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_bare_host_to_http_8123() {
        let conn = Connection {
            base_url: "homeassistant.local".into(),
            ..Connection::default()
        };
        assert_eq!(conn.normalized_base(), "http://homeassistant.local:8123");
    }

    #[test]
    fn keeps_explicit_port_and_scheme() {
        let with_port = Connection {
            base_url: "192.168.1.5:8124/".into(),
            ..Connection::default()
        };
        assert_eq!(with_port.normalized_base(), "http://192.168.1.5:8124");

        let https = Connection {
            base_url: "https://ha.example.com".into(),
            ..Connection::default()
        };
        assert_eq!(https.normalized_base(), "https://ha.example.com");
    }

    #[test]
    fn sorts_states_into_report() {
        let states = serde_json::json!([
            { "entity_id": "light.kitchen", "state": "on", "attributes": {} },
            {
                "entity_id": "update.home_assistant_core_update",
                "state": "on",
                "attributes": {
                    "title": "Home Assistant Core",
                    "installed_version": "2026.7.1",
                    "latest_version": "2026.8.0",
                    "supported_features": 11
                }
            },
            {
                "entity_id": "update.mosquitto_broker_update",
                "state": "on",
                "attributes": {
                    "title": "Mosquitto broker",
                    "installed_version": "6.5.0",
                    "latest_version": "6.5.1",
                    "supported_features": 25
                }
            },
            {
                "entity_id": "update.bedroom_sensor_firmware",
                "state": "on",
                "attributes": {
                    "friendly_name": "Bedroom sensor Firmware",
                    "device_class": "firmware",
                    "installed_version": "1.0",
                    "latest_version": "1.1",
                    "supported_features": 0
                }
            },
            { "entity_id": "update.up_to_date_thing", "state": "off", "attributes": {} },
            { "entity_id": "update.gone_thing", "state": "unavailable", "attributes": {} }
        ]);
        let raw: Vec<RawState> = serde_json::from_value(states).unwrap();

        // Re-run the sorting logic query_updates() applies.
        let mut report = UpdatesReport::default();
        for entity in raw {
            if !entity.entity_id.starts_with("update.")
                || matches!(entity.state.as_str(), "unavailable" | "unknown")
            {
                continue;
            }
            report.total_entities += 1;
            if entity.state != "on" {
                continue;
            }
            let a = &entity.attributes;
            let features = a.supported_features.unwrap_or(0);
            let section = if is_system_entity(&entity.entity_id) {
                Section::System
            } else if a.device_class.as_deref() == Some("firmware") {
                Section::Firmware
            } else {
                Section::Addon
            };
            let item = UpdateItem {
                title: a
                    .title
                    .clone()
                    .or_else(|| a.friendly_name.clone())
                    .unwrap_or_else(|| entity.entity_id.clone()),
                current: a.installed_version.clone().unwrap_or_default(),
                latest: a.latest_version.clone().unwrap_or_default(),
                section,
                installable: features & FEATURE_INSTALL != 0,
                supports_backup: features & FEATURE_BACKUP != 0,
                entity_id: entity.entity_id,
            };
            match item.section {
                Section::System => report.system.push(item),
                Section::Addon => report.addons.push(item),
                Section::Firmware => report.firmware.push(item),
            }
        }

        assert_eq!(report.total_entities, 4);
        assert_eq!(report.total(), 3);
        assert_eq!(report.system.len(), 1);
        assert_eq!(report.addons.len(), 1);
        assert_eq!(report.firmware.len(), 1);
        assert!(report.system[0].installable);
        // Feature bits 11 = INSTALL | SPECIFIC_VERSION | BACKUP.
        assert!(report.system[0].supports_backup);
        assert!(report.addons[0].supports_backup);
        assert!(!report.firmware[0].installable);
        assert_eq!(report.installable(), 2);
    }

    #[test]
    fn pending_orders_system_last() {
        let item = |entity_id: &str, section: Section| UpdateItem {
            entity_id: entity_id.to_string(),
            title: entity_id.to_string(),
            current: String::new(),
            latest: String::new(),
            section,
            installable: true,
            supports_backup: false,
        };
        let report = UpdatesReport {
            system: vec![
                item("update.home_assistant_operating_system_update", Section::System),
                item("update.home_assistant_core_update", Section::System),
                item("update.home_assistant_supervisor_update", Section::System),
            ],
            addons: vec![item("update.mosquitto_broker_update", Section::Addon)],
            firmware: vec![item("update.sensor_firmware", Section::Firmware)],
            ..UpdatesReport::default()
        };
        let order: Vec<String> = report
            .pending()
            .into_iter()
            .map(|i| i.entity_id)
            .collect();
        assert_eq!(
            order,
            [
                "update.mosquitto_broker_update",
                "update.sensor_firmware",
                "update.home_assistant_supervisor_update",
                "update.home_assistant_core_update",
                "update.home_assistant_operating_system_update",
            ]
        );
    }
}
