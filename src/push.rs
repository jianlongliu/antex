//! Mobile push notifications, as the opencode v2 experimental push API.
//!
//! The phone registers a relay callback URL and its own P-256 public key. The
//! shim keeps that key agreement and seals every notification for that phone
//! with AES-256-GCM; the relay only sees an opaque box and the phone's token.
//! Shapes and the wire protocol follow opencode's `push/{schema,list,sender,
//! crypto}.ts` in `vendor/opencode`, so the official Android client works
//! unchanged.
//!
//! The state lives in `$XDG_STATE_HOME/antex/push.json` (0600): devices, their
//! per-session bells, the shared session bells, the global pause, and the
//! records needed to withdraw a notification the phone already got.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use aes_gcm::{
    Aes256Gcm, KeyInit, Nonce,
    aead::{Aead, Payload},
};
use axum::{
    Json, Router,
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, put},
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use hkdf::Hkdf;
use p256::{PublicKey, SecretKey, ecdh::diffie_hellman, elliptic_curve::sec1::ToEncodedPoint};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::Sha256;

use crate::Store;

/// The key-derivation and AEAD domain, byte-for-byte as opencode's crypto.ts.
const CONTEXT: &str = "OpenCode mobile notifications v2";
/// The only relay origins a phone may name; the phone owns the token in the
/// path and the relay owns delivery from there.
const RELAYS: &[&str] = &[
    "https://opencode-notify-relay.anomalyco.workers.dev",
    "https://notify.dev.opencode.ai",
];
/// The relay drops a box above this size; stay under it.
const MAX_MESSAGE_BYTES: usize = 2600;
const MAX_BODY_CHARS: usize = 200;
const SEND_ATTEMPTS: usize = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    All,
    Attention,
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Platform {
    Android,
    Ios,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Bell {
    pub level: Level,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceSettings {
    pub default: Level,
}

impl Default for DeviceSettings {
    fn default() -> Self {
        Self { default: Level::All }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Settings {
    #[serde(default)]
    pub paused: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until: Option<i64>,
}

impl Default for Settings {
    fn default() -> Self {
        Self { paused: false, until: None }
    }
}

/// What we keep per phone. The two key fields never leave this file or the
/// wire; `GET /api/experimental/push` reports only the public identity.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StoredDevice {
    id: String,
    name: String,
    platform: Platform,
    #[serde(rename = "callbackURL")]
    callback_url: String,
    expires_at: i64,
    phone_key: String,
    server_key: String,
    /// Base64 of the 32-byte HKDF output shared with this phone.
    secret: String,
    #[serde(default)]
    settings: DeviceSettings,
    #[serde(default)]
    sessions: BTreeMap<String, Bell>,
    #[serde(default)]
    paused: bool,
    created_at: i64,
    updated_at: i64,
}

/// Which phones got a notification under one id, so a later clear reaches
/// exactly those and nobody else.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SentEntry {
    session_id: String,
    kind: String,
    devices: BTreeSet<String>,
    at: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Data {
    #[serde(default)]
    settings: Settings,
    #[serde(default)]
    devices: BTreeMap<String, StoredDevice>,
    #[serde(default)]
    sessions: BTreeMap<String, Bell>,
    #[serde(default)]
    sent: BTreeMap<String, SentEntry>,
}

pub struct PushState {
    path: Option<PathBuf>,
    data: Mutex<Data>,
}

impl PushState {
    /// Production state is loaded once at process start; tests get a private
    /// in-memory copy. `ANTEX_PUSH_STATE=off` also disables persistence.
    pub fn from_env() -> Self {
        if cfg!(test) {
            return Self::memory();
        }
        let path = std::env::var_os("ANTEX_PUSH_STATE")
            .map(PathBuf::from)
            .or_else(|| Some(crate::state_dir().join("push.json")));
        match path {
            Some(path) if path.to_string_lossy() != "off" => Self::load(path),
            _ => Self::memory(),
        }
    }

    pub fn memory() -> Self {
        Self { path: None, data: Mutex::new(Data::default()) }
    }

    fn load(path: PathBuf) -> Self {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
        }
        let data = std::fs::read(&path)
            .ok()
            .and_then(|bytes| match serde_json::from_slice(&bytes) {
                Ok(data) => Some(data),
                Err(err) => {
                    crate::log_line(&format!("push: cannot read {}: {err}", path.display()));
                    None
                }
            })
            .unwrap_or_default();
        Self { path: Some(path), data: Mutex::new(data) }
    }

    fn save(&self, data: &Data) {
        let Some(path) = &self.path else { return };
        if let Some(parent) = path.parent()
            && let Err(err) = std::fs::create_dir_all(parent)
        {
            crate::log_line(&format!("push: cannot create {}: {err}", parent.display()));
            return;
        }
        let tmp = path.with_extension(format!("json.tmp.{}", std::process::id()));
        let bytes = match serde_json::to_vec_pretty(data) {
            Ok(bytes) => bytes,
            Err(err) => {
                crate::log_line(&format!("push: cannot serialize state: {err}"));
                return;
            }
        };
        if let Err(err) = std::fs::write(&tmp, bytes) {
            crate::log_line(&format!("push: cannot write {}: {err}", tmp.display()));
            return;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
        }
        if let Err(err) = std::fs::rename(&tmp, path) {
            crate::log_line(&format!("push: cannot replace {}: {err}", path.display()));
            let _ = std::fs::remove_file(&tmp);
        }
    }

    fn locked(&self) -> Result<std::sync::MutexGuard<'_, Data>, ApiError> {
        self.data.lock().map_err(|_| ApiError::internal("push state lock is poisoned"))
    }

    /// Drop expired phones, bells and pauses. Returns whether anything changed.
    fn clean(data: &mut Data, now: i64) -> bool {
        let before = serde_json::to_vec(data).map(|bytes| bytes.len()).unwrap_or(0);
        data.devices.retain(|_, device| device.expires_at > now);
        for device in data.devices.values_mut() {
            device.sessions.retain(|_, bell| bell.until.is_none_or(|until| until > now));
        }
        data.sessions.retain(|_, bell| bell.until.is_none_or(|until| until > now));
        if data.settings.paused && data.settings.until.is_some_and(|until| until <= now) {
            data.settings = Settings::default();
        }
        // Sent entries only exist to withdraw a notification; a day is long
        // enough for any reply to arrive, and keeps the file bounded.
        data.sent.retain(|_, sent| sent.at > now - 86_400_000);
        serde_json::to_vec(data).map(|bytes| bytes.len()).unwrap_or(0) != before
    }

    fn info(&self, now: i64) -> Value {
        let Ok(mut data) = self.locked() else {
            return json!({ "settings": Settings::default(), "devices": [], "sessions": {} });
        };
        if Self::clean(&mut data, now) {
            self.save(&data);
        }
        json!({
            "settings": &data.settings,
            "devices": data.devices.values().map(device_json).collect::<Vec<_>>(),
            "sessions": &data.sessions,
        })
    }

    pub fn has_devices(&self, now: i64) -> bool {
        self.data
            .lock()
            .map(|data| data.devices.values().any(|device| device.expires_at > now))
            .unwrap_or(false)
    }

    fn targets(&self, now: i64) -> (Settings, Vec<StoredDevice>, BTreeMap<String, Bell>) {
        let Ok(mut data) = self.locked() else {
            return (Settings::default(), Vec::new(), BTreeMap::new());
        };
        if Self::clean(&mut data, now) {
            self.save(&data);
        }
        (data.settings.clone(), data.devices.values().cloned().collect(), data.sessions.clone())
    }

    fn register(&self, id: &str, body: Value, now: i64) -> Result<Value, ApiError> {
        let body: RegisterBody = serde_json::from_value(body)
            .map_err(|err| ApiError::bad(format!("invalid push registration: {err}")))?;
        if body.expires_at <= now {
            return Err(ApiError::bad("expiresAt must be in the future"));
        }
        if !valid_callback_url(&body.callback_url) {
            return Err(ApiError::bad("callbackURL must be a /v2/notify/ URL on a notification relay"));
        }
        if !valid_phone_key(&body.public_key) {
            return Err(ApiError::bad("publicKey must be a base64 uncompressed P-256 public key"));
        }
        let mut data = self.locked()?;
        Self::clean(&mut data, now);
        let existing = data.devices.get(id).cloned();
        let settings = body
            .settings
            .clone()
            .or_else(|| existing.as_ref().map(|device| device.settings.clone()))
            .unwrap_or_default();
        if let Some(mut device) = existing.clone()
            && device.phone_key == body.public_key
        {
            // A renewal keeps the old key agreement, pause and per-session
            // bells; only the relay address and the phone's own facts move.
            device.name = body.name;
            device.platform = body.platform;
            device.callback_url = body.callback_url;
            device.expires_at = body.expires_at;
            device.settings = settings;
            device.updated_at = now;
            let server_key = device.server_key.clone();
            data.devices.insert(id.to_string(), device);
            self.save(&data);
            return Ok(json!({ "publicKey": server_key }));
        }
        let Some(agreement) = agree_phone_key(&body.public_key, id) else {
            return Err(ApiError::bad("publicKey is not a P-256 point"));
        };
        let stored = StoredDevice {
            id: id.to_string(),
            name: body.name,
            platform: body.platform,
            callback_url: body.callback_url,
            expires_at: body.expires_at,
            phone_key: body.public_key,
            server_key: agreement.server_key,
            secret: agreement.secret,
            settings,
            sessions: existing.as_ref().map(|device| device.sessions.clone()).unwrap_or_default(),
            paused: existing.as_ref().is_some_and(|device| device.paused),
            created_at: existing.as_ref().map(|device| device.created_at).unwrap_or(now),
            updated_at: now,
        };
        let server_key = stored.server_key.clone();
        data.devices.insert(id.to_string(), stored);
        self.save(&data);
        Ok(json!({ "publicKey": server_key }))
    }

    fn remove(&self, id: &str) {
        let Ok(mut data) = self.locked() else { return };
        if data.devices.remove(id).is_some() {
            self.save(&data);
        }
    }

    fn remove_gone(&self, id: &str, callback_url: &str) {
        let Ok(mut data) = self.locked() else { return };
        if data
            .devices
            .get(id)
            .is_some_and(|device| device.callback_url == callback_url)
            && data.devices.remove(id).is_some()
        {
            self.save(&data);
        }
    }

    fn update(&self, id: &str, body: Value, now: i64) -> Result<Value, ApiError> {
        let body: DevicePatch = serde_json::from_value(body)
            .map_err(|err| ApiError::bad(format!("invalid push device patch: {err}")))?;
        let mut data = self.locked()?;
        Self::clean(&mut data, now);
        let Some(mut device) = data.devices.get(id).cloned() else {
            return Err(ApiError::not_found(id));
        };
        device.paused = body.paused.unwrap_or(device.paused);
        device.settings = body.settings.unwrap_or(device.settings);
        device.updated_at = now;
        data.devices.insert(id.to_string(), device.clone());
        self.save(&data);
        Ok(device_json(&device))
    }

    fn set_device_bell(&self, id: &str, session: &str, body: Value, now: i64) -> Result<Value, ApiError> {
        let bell: Bell = serde_json::from_value(body)
            .map_err(|err| ApiError::bad(format!("invalid push bell: {err}")))?;
        check_bell(&bell, now)?;
        let mut data = self.locked()?;
        Self::clean(&mut data, now);
        let Some(mut device) = data.devices.get(id).cloned() else {
            return Err(ApiError::not_found(id));
        };
        device.sessions.insert(session.to_string(), bell.clone());
        device.updated_at = now;
        data.devices.insert(id.to_string(), device);
        self.save(&data);
        Ok(json!(bell))
    }

    fn remove_device_bell(&self, id: &str, session: &str, now: i64) -> Result<(), ApiError> {
        let mut data = self.locked()?;
        Self::clean(&mut data, now);
        let Some(mut device) = data.devices.get(id).cloned() else {
            return Err(ApiError::not_found(id));
        };
        if device.sessions.remove(session).is_some() {
            device.updated_at = now;
            data.devices.insert(id.to_string(), device);
            self.save(&data);
        }
        Ok(())
    }

    fn set_session_bell(&self, session: &str, body: Value, now: i64) -> Result<Value, ApiError> {
        let bell: Bell = serde_json::from_value(body)
            .map_err(|err| ApiError::bad(format!("invalid push bell: {err}")))?;
        check_bell(&bell, now)?;
        let mut data = self.locked()?;
        data.sessions.insert(session.to_string(), bell.clone());
        self.save(&data);
        Ok(json!(bell))
    }

    fn remove_session_bell(&self, session: &str) {
        let Ok(mut data) = self.locked() else { return };
        if data.sessions.remove(session).is_some() {
            self.save(&data);
        }
    }

    fn set_settings(&self, body: Value, now: i64) -> Result<Value, ApiError> {
        let input: Settings = serde_json::from_value(body)
            .map_err(|err| ApiError::bad(format!("invalid push settings: {err}")))?;
        if input.paused && input.until.is_some_and(|until| until <= now) {
            return Err(ApiError::bad("until must be in the future"));
        }
        let saved = if input.paused { input } else { Settings::default() };
        let mut data = self.locked()?;
        data.settings = saved.clone();
        self.save(&data);
        Ok(json!(saved))
    }

    /// Send one notification to every phone whose level accepts it.
    fn dispatch(self: &Arc<Self>, notification: Notification) {
        let now = notification.time;
        let (settings, devices, shared) = self.targets(now);
        if settings.paused || devices.is_empty() {
            return;
        }
        let wanted: Vec<StoredDevice> = devices
            .into_iter()
            .filter(|device| {
                if device.paused {
                    return false;
                }
                let level = device
                    .sessions
                    .get(&notification.session_id)
                    .map(|bell| bell.level)
                    .or_else(|| shared.get(&notification.session_id).map(|bell| bell.level))
                    .unwrap_or(device.settings.default);
                match level {
                    Level::All => true,
                    Level::Attention => notification.attention,
                    Level::None => false,
                }
            })
            .collect();
        if wanted.is_empty() {
            return;
        }
        if let Ok(mut data) = self.locked() {
            let entry = data.sent.entry(notification.id.clone()).or_default();
            entry.session_id = notification.session_id.clone();
            entry.kind = notification.kind.clone();
            entry.at = now;
            entry.devices.extend(wanted.iter().map(|device| device.id.clone()));
            self.save(&data);
        }
        let text = notification_message(&notification);
        for device in wanted {
            spawn_push(self.clone(), device, text.clone(), false);
        }
    }

    fn clear_ids(self: &Arc<Self>, ids: &[String], time: i64) {
        if ids.is_empty() {
            return;
        }
        let mut cleared: Vec<(String, Vec<String>)> = Vec::new();
        if let Ok(mut data) = self.locked() {
            let mut changed = false;
            for id in ids {
                if let Some(sent) = data.sent.remove(id) {
                    changed = true;
                    let devices: Vec<String> = sent
                        .devices
                        .into_iter()
                        .filter(|device| data.devices.contains_key(device))
                        .collect();
                    if !devices.is_empty() {
                        cleared.push((id.clone(), devices));
                    }
                }
            }
            if changed {
                self.save(&data);
            }
        }
        for (id, devices) in cleared {
            let text = json!({ "v": 1, "type": "clear", "ids": [id], "time": time }).to_string();
            let by_id: BTreeMap<String, StoredDevice> =
                self.data.lock().map(|data| data.devices.clone()).unwrap_or_default();
            for device_id in devices {
                if let Some(device) = by_id.get(&device_id) {
                    spawn_push(self.clone(), device.clone(), text.clone(), true);
                }
            }
        }
    }

    fn clear_session(self: &Arc<Self>, session: &str, kind: Option<&str>, time: i64) {
        let ids: Vec<String> = self
            .data
            .lock()
            .map(|data| {
                data.sent
                    .iter()
                    .filter(|(_, sent)| sent.session_id == session && kind.is_none_or(|kind| sent.kind == kind))
                    .map(|(id, _)| id.clone())
                    .collect()
            })
            .unwrap_or_default();
        self.clear_ids(&ids, time);
    }

    #[cfg(test)]
    fn seal_for_test(&self, id: &str, plaintext: &str) -> Option<String> {
        let data = self.data.lock().ok()?;
        seal(&data.devices.get(id)?.secret, id, plaintext).ok()
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RegisterBody {
    #[serde(rename = "callbackURL")]
    callback_url: String,
    expires_at: i64,
    public_key: String,
    platform: Platform,
    name: String,
    #[serde(default)]
    settings: Option<DeviceSettings>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DevicePatch {
    #[serde(default)]
    paused: Option<bool>,
    #[serde(default)]
    settings: Option<DeviceSettings>,
}

pub fn router() -> Router<Store> {
    Router::new()
        .route("/api/experimental/push", get(get_push))
        .route(
            "/api/experimental/push/device/{device}",
            put(register_push).delete(remove_push).patch(update_push),
        )
        .route(
            "/api/experimental/push/device/{device}/session/{session}",
            put(set_device_bell).delete(remove_device_bell),
        )
        .route(
            "/api/experimental/push/session/{session}",
            put(set_session_bell).delete(remove_session_bell),
        )
        .route("/api/experimental/push/settings", put(set_settings))
}

async fn get_push(State(store): State<Store>) -> Json<Value> {
    Json(json!({ "data": store.push.info(crate::now_ms()) }))
}

async fn register_push(
    State(store): State<Store>,
    Path(device): Path<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    if !valid_device_id(&device) {
        return Err(ApiError::bad("device ID must be a lowercase canonical UUID"));
    }
    let out = store.push.register(&device, body, crate::now_ms())?;
    changed(&store);
    Ok(Json(json!({ "data": out })))
}

async fn remove_push(State(store): State<Store>, Path(device): Path<String>) -> Result<StatusCode, ApiError> {
    if !valid_device_id(&device) {
        return Err(ApiError::bad("device ID must be a lowercase canonical UUID"));
    }
    store.push.remove(&device);
    changed(&store);
    Ok(StatusCode::NO_CONTENT)
}

async fn update_push(
    State(store): State<Store>,
    Path(device): Path<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    if !valid_device_id(&device) {
        return Err(ApiError::bad("device ID must be a lowercase canonical UUID"));
    }
    let out = store.push.update(&device, body, crate::now_ms())?;
    changed(&store);
    Ok(Json(json!({ "data": out })))
}

async fn set_device_bell(
    State(store): State<Store>,
    Path((device, session)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    if !valid_device_id(&device) {
        return Err(ApiError::bad("device ID must be a lowercase canonical UUID"));
    }
    let out = store.push.set_device_bell(&device, &session, body, crate::now_ms())?;
    changed(&store);
    Ok(Json(json!({ "data": out })))
}

async fn remove_device_bell(
    State(store): State<Store>,
    Path((device, session)): Path<(String, String)>,
) -> Result<StatusCode, ApiError> {
    if !valid_device_id(&device) {
        return Err(ApiError::bad("device ID must be a lowercase canonical UUID"));
    }
    store.push.remove_device_bell(&device, &session, crate::now_ms())?;
    changed(&store);
    Ok(StatusCode::NO_CONTENT)
}

async fn set_session_bell(
    State(store): State<Store>,
    Path(session): Path<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    let out = store.push.set_session_bell(&session, body, crate::now_ms())?;
    changed(&store);
    Ok(Json(json!({ "data": out })))
}

async fn remove_session_bell(State(store): State<Store>, Path(session): Path<String>) -> StatusCode {
    store.push.remove_session_bell(&session);
    changed(&store);
    StatusCode::NO_CONTENT
}

async fn set_settings(
    State(store): State<Store>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    let out = store.push.set_settings(body, crate::now_ms())?;
    changed(&store);
    Ok(Json(json!({ "data": out })))
}

fn changed(store: &Store) {
    // The same ephemeral event opencode publishes after a push-list mutation;
    // other clients redraw their notification settings instead of polling.
    store.publish("experimental.push.updated", json!({}));
}

#[derive(Debug)]
pub struct ApiError {
    status: StatusCode,
    body: Value,
}

impl ApiError {
    fn bad(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            body: json!({ "type": "InvalidRequestError", "message": message.into() }),
        }
    }

    fn not_found(id: &str) -> Self {
        Self {
            status: StatusCode::NOT_FOUND,
            body: json!({ "type": "PushDeviceNotFoundError", "deviceID": id, "message": format!("No phone registered with ID {id}.") }),
        }
    }

    fn internal(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            body: json!({ "type": "InternalError", "message": message.into() }),
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.status, Json(self.body)).into_response()
    }
}

struct Notification {
    id: String,
    kind: String,
    session_id: String,
    time: i64,
    title: String,
    body: String,
    data: Value,
    attention: bool,
    directory: String,
}

/// Called from `Store::publish_inner` for every event. Most events are
/// irrelevant; the match below is the whole trigger surface.
pub fn observe(store: &Store, event: &Value) {
    let now = crate::now_ms();
    let push = store.push.clone();
    let Some(kind) = event["type"].as_str() else { return };
    match kind {
        "session.execution.succeeded" | "session.execution.failed" => {
            if !push.has_devices(now) {
                return;
            }
            let Some(session) = event["data"]["sessionID"].as_str() else { return };
            let session = store.canonical_session(session);
            let failed = kind == "session.execution.failed";
            // A permission or form notification is stale as soon as the turn
            // settles; withdraw it before announcing the end.
            push.clear_session(&session, Some("permission"), now);
            push.clear_session(&session, Some("form"), now);
            let mut data = json!({
                "outcome": if failed { "failed" } else { "succeeded" },
                "idleMessageID": event["id"],
            });
            if failed {
                let error = &event["data"]["error"];
                if let Some(message) = error["message"].as_str() {
                    data["error"] = json!({
                        "type": error["type"].as_str().unwrap_or("unknown"),
                        "message": message,
                    });
                }
            }
            push.dispatch(Notification {
                id: session.clone(),
                kind: "turn".to_string(),
                session_id: session.clone(),
                time: now,
                title: session_title(store, &session),
                body: if failed { "Failed" } else { "Finished" }.to_string(),
                data,
                attention: false,
                directory: session_directory(store, &session),
            });
        }
        "permission.asked" => {
            if !push.has_devices(now) {
                return;
            }
            let Some(session) = event["data"]["sessionID"].as_str() else { return };
            let Some(request_id) = event["data"]["id"].as_str() else { return };
            let session = store.canonical_session(session);
            let action = event["data"]["action"].as_str().unwrap_or("a tool");
            let resources = event["data"]["resources"].clone();
            let save = event["data"]["save"].as_array().cloned().unwrap_or_default();
            let mut data = json!({
                "requestID": request_id,
                "replySessionID": session,
                "action": action,
                "resources": resources,
                // Only offer "Always allow" when the server can name the scope
                // it covers; the app shows it from `save`.
                "decisions": if save.is_empty() {
                    json!(["once", "reject"])
                } else {
                    json!(["once", "always", "reject"])
                },
            });
            if !save.is_empty() {
                data["save"] = json!(save);
            }
            let source = event["data"]["source"].clone();
            if !source.is_null() {
                data["source"] = source;
            }
            if let Some(message) = event["data"]["message"].as_str().filter(|text| !text.is_empty()) {
                data["message"] = json!(message);
            }
            push.dispatch(Notification {
                id: request_id.to_string(),
                kind: "permission".to_string(),
                session_id: session.clone(),
                time: now,
                title: session_title(store, &session),
                body: format!("Needs permission: {action}"),
                data,
                attention: true,
                directory: session_directory(store, &session),
            });
        }
        "form.created" => {
            if !push.has_devices(now) {
                return;
            }
            let Some(form) = event["data"]["form"].as_object() else { return };
            if form.get("metadata").and_then(|m| m.get("kind")).and_then(Value::as_str) != Some("question") {
                return;
            }
            let Some(form_id) = form.get("id").and_then(Value::as_str) else { return };
            let Some(session) = form.get("sessionID").and_then(Value::as_str) else { return };
            let session = store.canonical_session(session);
            let fields = form.get("fields").and_then(Value::as_array).cloned().unwrap_or_default();
            let first = fields.first().cloned().unwrap_or(json!({}));
            let body = first
                .get("description")
                .and_then(Value::as_str)
                .or_else(|| first.get("title").and_then(Value::as_str))
                .or_else(|| form.get("title").and_then(Value::as_str))
                .unwrap_or("A question is waiting");
            let inline = fields.len() == 1
                && first.get("options").and_then(Value::as_array).is_some_and(|options| !options.is_empty());
            let mut data = json!({
                "formID": form_id,
                "replySessionID": session,
                "kind": "question",
                "fieldCount": fields.len(),
                "fields": [push_field(&first)],
            });
            if inline {
                data["inlineReply"] = json!(true);
            }
            if let Some(source) = form.get("metadata").and_then(|m| m.get("tool")).and_then(Value::as_object) {
                data["source"] = json!({
                    "type": "tool",
                    "messageID": source.get("messageID").cloned().unwrap_or(Value::Null),
                    "id": source.get("id").cloned().unwrap_or(Value::Null),
                });
            }
            push.dispatch(Notification {
                id: form_id.to_string(),
                kind: "form".to_string(),
                session_id: session.clone(),
                time: now,
                title: session_title(store, &session),
                body: body.to_string(),
                data,
                attention: true,
                directory: session_directory(store, &session),
            });
        }
        "permission.replied" => {
            if let Some(request_id) = event["data"]["requestID"].as_str() {
                push.clear_ids(&[request_id.to_string()], now);
            }
        }
        "form.replied" | "form.cancelled" => {
            if let Some(form_id) = event["data"]["id"].as_str() {
                push.clear_ids(&[form_id.to_string()], now);
            }
        }
        "session.inbox.enqueued" => {
            if let Some(session) = event["data"]["sessionID"].as_str() {
                push.clear_session(session, Some("turn"), now);
            }
        }
        "session.execution.interrupted" => {
            if let Some(session) = event["data"]["sessionID"].as_str() {
                push.clear_session(session, Some("permission"), now);
                push.clear_session(session, Some("form"), now);
            }
        }
        "session.deleted" => {
            if let Some(session) = event["data"]["sessionID"].as_str() {
                push.clear_session(session, None, now);
            }
        }
        _ => {}
    }
}

fn push_field(input: &Value) -> Value {
    let options: Vec<Value> = input
        .get("options")
        .and_then(Value::as_array)
        .map(|options| {
            options
                .iter()
                .filter_map(|option| {
                    let label = option.get("label").and_then(Value::as_str)?;
                    let value = option.get("value").and_then(Value::as_str).unwrap_or(label);
                    let mut item = serde_json::Map::new();
                    item.insert("label".to_string(), json!(label));
                    item.insert("value".to_string(), json!(value));
                    if let Some(description) =
                        option.get("description").and_then(Value::as_str).filter(|text| !text.is_empty())
                    {
                        item.insert("description".to_string(), json!(description));
                    }
                    Some(Value::Object(item))
                })
                .collect()
        })
        .unwrap_or_default();
    let mut field = serde_json::Map::new();
    field.insert(
        "key".to_string(),
        json!(input.get("key").and_then(Value::as_str).unwrap_or("q0")),
    );
    field.insert(
        "type".to_string(),
        json!(input.get("type").and_then(Value::as_str).unwrap_or("string")),
    );
    if let Some(title) = input.get("title").and_then(Value::as_str).filter(|text| !text.is_empty()) {
        field.insert("title".to_string(), json!(title));
    }
    if let Some(description) =
        input.get("description").and_then(Value::as_str).filter(|text| !text.is_empty())
    {
        field.insert("description".to_string(), json!(description));
    }
    if input.get("custom").and_then(Value::as_bool) == Some(true) {
        field.insert("custom".to_string(), json!(true));
    }
    if !options.is_empty() {
        field.insert("options".to_string(), json!(options));
    }
    Value::Object(field)
}

fn session_title(store: &Store, session: &str) -> String {
    let archive = store.ante.archive_of(session).unwrap_or_else(|| session.to_string());
    let title = crate::derived_title(&archive);
    if title == "untitled" { "Ante".to_string() } else { title }
}

fn session_directory(_store: &Store, session: &str) -> String {
    crate::session_directory(session).unwrap_or_else(crate::default_directory)
}

fn notification_message(notification: &Notification) -> String {
    let body: String = notification.body.chars().take(MAX_BODY_CHARS).collect();
    let mut data = notification.data.clone();
    let mut value = json!({
        "v": 1,
        "type": notification.kind,
        "id": notification.id,
        "time": notification.time,
        "sessionID": notification.session_id,
        "directory": notification.directory,
        "title": notification.title,
        "body": body,
        "data": data.clone(),
    });
    if notification.attention {
        value["attention"] = json!(true);
    }
    if serde_json::to_vec(&value).map(|bytes| bytes.len() <= MAX_MESSAGE_BYTES).unwrap_or(true) {
        return value.to_string();
    }
    if let Some(object) = data.as_object_mut() {
        object.remove("text");
        object.remove("resources");
        object.insert("truncated".to_string(), json!(true));
    }
    value["data"] = data;
    if serde_json::to_vec(&value).map(|bytes| bytes.len() <= MAX_MESSAGE_BYTES).unwrap_or(true) {
        return value.to_string();
    }
    value["data"] = json!({ "truncated": true });
    value.to_string()
}

fn spawn_push(state: Arc<PushState>, device: StoredDevice, text: String, silent: bool) {
    let Ok(handle) = tokio::runtime::Handle::try_current() else { return };
    handle.spawn(async move {
        send_to_device(&state, &device, &text, silent).await;
    });
}

async fn send_to_device(state: &Arc<PushState>, device: &StoredDevice, text: &str, silent: bool) {
    let Some(boxed) = seal(&device.secret, &device.id, text).ok() else {
        crate::log_line(&format!("push: cannot seal for {}", device.id));
        return;
    };
    for attempt in 1..=SEND_ATTEMPTS {
        let status = post_box(&device.callback_url, &boxed, silent).await;
        match status {
            Some(status) if status == 404 || status == 410 => {
                state.remove_gone(&device.id, &device.callback_url);
                return;
            }
            Some(status) if status < 300 => return,
            Some(status) if status < 500 => {
                crate::log_line(&format!("push: relay rejected {} with HTTP {status}", device.id));
                return;
            }
            _ if attempt < SEND_ATTEMPTS => {
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            _ => {
                crate::log_line(&format!("push: gave up sending to {} after {SEND_ATTEMPTS} attempts", device.id));
            }
        }
    }
}

async fn post_box(url: &str, boxed: &str, silent: bool) -> Option<u16> {
    static HTTP: std::sync::LazyLock<reqwest::Client> = std::sync::LazyLock::new(|| {
        reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("push http client")
    });
    let body = if silent {
        json!({ "box": boxed, "silent": true })
    } else {
        json!({ "box": boxed })
    };
    HTTP.post(url).json(&body).send().await.ok().map(|response| response.status().as_u16())
}

fn check_bell(bell: &Bell, now: i64) -> Result<(), ApiError> {
    if bell.until.is_some_and(|until| until <= now) {
        return Err(ApiError::bad("until must be in the future"));
    }
    Ok(())
}

fn device_json(device: &StoredDevice) -> Value {
    json!({
        "id": device.id,
        "name": device.name,
        "platform": device.platform,
        "expiresAt": device.expires_at,
        "settings": &device.settings,
        "paused": device.paused,
        "sessions": &device.sessions,
        "time": { "created": device.created_at, "updated": device.updated_at },
    })
}

fn valid_device_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    bytes.iter().enumerate().all(|(index, byte)| {
        if matches!(index, 8 | 13 | 18 | 23) {
            *byte == b'-'
        } else {
            matches!(byte, b'0'..=b'9' | b'a'..=b'f')
        }
    })
}

fn valid_callback_url(callback: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(callback) else { return false };
    if url.as_str() != callback || url.scheme() != "https" {
        return false;
    }
    if !url.username().is_empty() || url.password().is_some() || url.query().is_some() || url.fragment().is_some() {
        return false;
    }
    if !RELAYS.contains(&url.origin().ascii_serialization().as_str()) {
        return false;
    }
    let Some(token) = url.path().strip_prefix("/v2/notify/") else { return false };
    !token.is_empty() && token.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

fn valid_phone_key(public_key: &str) -> bool {
    let Ok(bytes) = STANDARD.decode(public_key) else { return false };
    bytes.len() == 65 && bytes[0] == 4 && PublicKey::from_sec1_bytes(&bytes).is_ok()
}

struct Agreement {
    server_key: String,
    secret: String,
}

/// The server half of the phone handshake: a fresh P-256 key, the shared
/// secret, and the two base64 strings the state stores.
fn agree_phone_key(phone_key: &str, id: &str) -> Option<Agreement> {
    let phone_bytes = STANDARD.decode(phone_key).ok()?;
    let phone = PublicKey::from_sec1_bytes(&phone_bytes).ok()?;
    for _ in 0..16 {
        let mut scalar = [0u8; 32];
        getrandom::fill(&mut scalar).ok()?;
        let Ok(server) = SecretKey::from_slice(&scalar) else { continue };
        let shared = diffie_hellman(server.to_nonzero_scalar(), phone.as_affine());
        let hk = Hkdf::<Sha256>::new(Some(id.as_bytes()), shared.raw_secret_bytes().as_slice());
        let mut secret = [0u8; 32];
        hk.expand(CONTEXT.as_bytes(), &mut secret).ok()?;
        let server_key = STANDARD.encode(server.public_key().to_encoded_point(false).as_bytes());
        return Some(Agreement { server_key, secret: STANDARD.encode(secret) });
    }
    None
}

fn seal(secret: &str, id: &str, plaintext: &str) -> Result<String, ()> {
    let key = STANDARD.decode(secret).map_err(|_| ())?;
    let cipher = Aes256Gcm::new_from_slice(&key).map_err(|_| ())?;
    let mut nonce = [0u8; 12];
    getrandom::fill(&mut nonce).map_err(|_| ())?;
    let aad = format!("{CONTEXT}:{id}");
    let ciphertext = cipher
        .encrypt(Nonce::from_slice(&nonce), Payload { msg: plaintext.as_bytes(), aad: aad.as_bytes() })
        .map_err(|_| ())?;
    let mut boxed = nonce.to_vec();
    boxed.extend(ciphertext);
    Ok(STANDARD.encode(boxed))
}

#[cfg(test)]
mod tests {
    use super::*;
    use aes_gcm::aead::Aead;

    const ID: &str = "12345678-1234-1234-1234-123456789abc";
    const CALLBACK: &str = "https://opencode-notify-relay.anomalyco.workers.dev/v2/notify/token";

    fn phone_key() -> (SecretKey, String) {
        let scalar = [7u8; 32];
        let secret = SecretKey::from_slice(&scalar).expect("test scalar");
        let public = STANDARD.encode(secret.public_key().to_encoded_point(false).as_bytes());
        (secret, public)
    }

    fn register(state: &PushState, phone_public: &str) {
        let out = state
            .register(
                ID,
                json!({
                    "callbackURL": CALLBACK,
                    "expiresAt": crate::now_ms() + 86_400_000,
                    "publicKey": phone_public,
                    "platform": "android",
                    "name": "Pixel",
                }),
                crate::now_ms(),
            )
            .expect("register");
        assert!(out["publicKey"].as_str().is_some_and(|key| STANDARD.decode(key).is_ok()));
    }

    #[test]
    fn a_registered_phone_can_open_the_box() {
        let state = PushState::memory();
        let (phone_secret, phone_public) = phone_key();
        register(&state, &phone_public);
        let server_key = {
            let data = state.data.lock().unwrap();
            data.devices.get(ID).unwrap().server_key.clone()
        };
        let server = PublicKey::from_sec1_bytes(&STANDARD.decode(server_key).unwrap()).unwrap();
        let shared = diffie_hellman(phone_secret.to_nonzero_scalar(), server.as_affine());
        let hk = Hkdf::<Sha256>::new(Some(ID.as_bytes()), shared.raw_secret_bytes().as_slice());
        let mut secret = [0u8; 32];
        hk.expand(CONTEXT.as_bytes(), &mut secret).unwrap();
        let boxed = state.seal_for_test(ID, "hello phone").unwrap();
        let bytes = STANDARD.decode(boxed).unwrap();
        let cipher = Aes256Gcm::new_from_slice(&secret).unwrap();
        let aad = format!("{CONTEXT}:{ID}");
        let plain = cipher
            .decrypt(Nonce::from_slice(&bytes[..12]), Payload { msg: &bytes[12..], aad: aad.as_bytes() })
            .unwrap();
        assert_eq!(plain, b"hello phone");
    }

    #[test]
    fn only_official_relays_are_accepted() {
        assert!(valid_callback_url(CALLBACK));
        assert!(!valid_callback_url("https://relay.example.com/v2/notify/token"));
        assert!(!valid_callback_url("http://opencode-notify-relay.anomalyco.workers.dev/v2/notify/token"));
        assert!(!valid_callback_url("https://opencode-notify-relay.anomalyco.workers.dev/v2/notify/"));
        assert!(!valid_callback_url("https://opencode-notify-relay.anomalyco.workers.dev/v2/notify/token?x=1"));
    }

    #[test]
    fn device_ids_are_strict_lowercase_uuids() {
        assert!(valid_device_id(ID));
        assert!(!valid_device_id("NOT-A-UUID"));
        assert!(!valid_device_id("12345678-1234-1234-1234-123456789ABC"));
    }

    #[test]
    fn bells_prefer_the_device_then_the_shared_bell_then_the_default() {
        let state = PushState::memory();
        let (_, phone_public) = phone_key();
        register(&state, &phone_public);
        state.set_settings(json!({ "paused": false }), crate::now_ms()).unwrap();
        state
            .set_device_bell(ID, "ses_a", json!({ "level": "none" }), crate::now_ms())
            .unwrap();
        state.set_session_bell("ses_a", json!({ "level": "all" }), crate::now_ms()).unwrap();
        state
            .set_session_bell("ses_b", json!({ "level": "attention", "until": 1_000_000 }), crate::now_ms())
            .unwrap_err();
        let now = crate::now_ms();
        let (_, devices, shared) = state.targets(now);
        let device = &devices[0];
        assert_eq!(device.sessions.get("ses_a").unwrap().level, Level::None);
        assert_eq!(shared.get("ses_a").unwrap().level, Level::All);
        assert_eq!(device.settings.default, Level::All);
    }

    #[test]
    fn past_bells_and_pauses_are_dropped() {
        let state = PushState::memory();
        let (_, phone_public) = phone_key();
        register(&state, &phone_public);
        state
            .set_settings(json!({ "paused": true, "until": 1 }), crate::now_ms())
            .unwrap_err();
        let now = crate::now_ms();
        let info = state.info(now);
        assert_eq!(info["settings"]["paused"], json!(false));
    }
}
