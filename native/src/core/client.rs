//! Syncthing's REST API for one selected target (Syncshell
//! `internal/syncthing`: client.go, mutations.go, events.go, wire.go,
//! errors.go). The API key lives only in [`Client`] and goes out only as the
//! `X-API-Key` header of authenticated requests on the selected
//! connection; it is never formatted, logged or returned.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde::de::{DeserializeOwned, Deserializer};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::gocompat::{path_escape, query_escape};
use super::http::{self, Transport};

const MAX_RESPONSE_BYTES: usize = 8 << 20;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const EVENT_TIMEOUT: Duration = Duration::from_secs(70);
/// Go's `CheckRedirect` refuses the third redirect.
const MAX_REDIRECTS: usize = 2;

/// A shared deadline and REST request limit. Each redirect costs one request;
/// the transport can retry a GET once when an idle connection closes.
pub(super) struct RequestBudget {
    deadline: Instant,
    remaining: usize,
}

impl RequestBudget {
    pub fn new(deadline: Instant, remaining: usize) -> Self {
        Self {
            deadline,
            remaining,
        }
    }

    fn single(timeout: Duration) -> Self {
        Self::new(Instant::now() + timeout, MAX_REDIRECTS + 1)
    }

    pub fn time_left(&self) -> Duration {
        if self.remaining == 0 {
            Duration::ZERO
        } else {
            self.deadline.saturating_duration_since(Instant::now())
        }
    }

    fn take(&mut self) -> Result<Duration, Error> {
        let left = self.time_left();
        if left.is_zero() {
            return Err(Error::new(Code::Timeout, "request timed out"));
        }
        self.remaining -= 1;
        Ok(left)
    }
}

/// Syncshell's stable failure classes (`ErrorCode`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Code {
    Config,
    Credential,
    Ambiguity,
    Dns,
    Disconnected,
    Connection,
    Timeout,
    Tls,
    Http,
    Unauthorized,
    Schema,
    Identity,
    /// The plain-HTTP listener failed the listener check.
    Unverified,
}

impl Code {
    pub fn is_outage(self) -> bool {
        matches!(self, Code::Disconnected | Code::Dns | Code::Timeout)
    }

    /// Whether the error is evidence that the endpoint is not the
    /// authenticated daemon (which latches the lifecycle as external). Not
    /// an outage, and not an unverified listener: nothing was sent to it,
    /// so nothing answered.
    pub fn distrusts(self) -> bool {
        !self.is_outage() && self != Code::Unverified
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Code::Config => "config",
            Code::Credential => "credential",
            Code::Ambiguity => "ambiguity",
            Code::Dns => "dns",
            Code::Disconnected | Code::Connection => "connection",
            Code::Timeout => "timeout",
            Code::Tls => "tls",
            Code::Http => "http",
            Code::Unauthorized => "unauthorized",
            Code::Schema => "schema",
            Code::Identity => "identity",
            Code::Unverified => "unverified",
        }
    }
}

/// A sanitized failure: a class and a fixed message, never the cause.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Error {
    pub code: Code,
    pub message: String,
    /// The HTTP status for [`Code::Http`].
    pub status: u16,
}

impl Error {
    pub fn new(code: Code, message: impl Into<String>) -> Error {
        Error {
            code,
            message: message.into(),
            status: 0,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

/// A transport failure as the panel shows it. On a CPU without the
/// instructions the TLS cryptography needs, the kit's message names them.
fn transport_error(failure: http::Failure) -> Error {
    match failure {
        http::Failure::Tls => Error::new(Code::Tls, "Syncthing TLS verification failed"),
        http::Failure::TlsUnsupported => Error::new(Code::Tls, foamy_helper::tls::UNSUPPORTED),
        http::Failure::Timeout => Error::new(Code::Timeout, "request timed out"),
        http::Failure::Dns => Error::new(Code::Dns, "target name could not be resolved"),
        http::Failure::Connection => {
            Error::new(Code::Disconnected, "could not connect to Syncthing")
        }
        http::Failure::Malformed => Error::new(Code::Connection, "could not connect to Syncthing"),
        http::Failure::Unverified | http::Failure::Stale => {
            Error::new(Code::Unverified, "Syncthing endpoint could not be verified")
        }
    }
}

/// The API key; deliberately without `Debug` output of its value.
pub struct ApiKey(String);

impl ApiKey {
    pub fn new(value: String) -> ApiKey {
        ApiKey(value)
    }
}

impl fmt::Debug for ApiKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ApiKey(redacted)")
    }
}

#[derive(Clone)]
pub struct Client {
    transport: Arc<Transport>,
    api_key: Arc<ApiKey>,
    deadline: Option<Instant>,
    superseded: Option<Arc<AtomicBool>>,
    /// `http` or `https`, for same-origin redirect checks.
    scheme: &'static str,
    /// The sanitized target endpoint (`http://…`, `https://…`, `unix://…`).
    endpoint: String,
}

impl fmt::Debug for Client {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Client{{Endpoint:{:?}}}", self.endpoint)
    }
}

/// `null` (or a missing field) decodes as the zero value, as in Go.
fn nullable<'de, D: Deserializer<'de>, T: Default + Deserialize<'de>>(d: D) -> Result<T, D::Error> {
    Ok(Option::<T>::deserialize(d)?.unwrap_or_default())
}

/// A present value, `null` included (absent stays `None`).
fn present<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Value>, D::Error> {
    Value::deserialize(d).map(Some)
}

#[derive(Deserialize, Default, Debug)]
pub struct SystemStatus {
    #[serde(rename = "myID", default, deserialize_with = "nullable")]
    pub my_id: String,
    #[serde(default, deserialize_with = "nullable")]
    pub tilde: String,
    /// When this Syncthing process started; a restart changes it.
    #[serde(rename = "startTime", default, deserialize_with = "nullable")]
    pub start_time: String,
}

#[derive(Deserialize, Default)]
pub struct SystemVersion {
    #[serde(default, deserialize_with = "nullable")]
    pub version: String,
}

#[derive(Deserialize, Default, Clone)]
pub struct Device {
    #[serde(rename = "deviceID", default, deserialize_with = "nullable")]
    pub device_id: String,
    #[serde(default, deserialize_with = "nullable")]
    pub name: String,
    #[serde(default, deserialize_with = "nullable")]
    pub untrusted: bool,
}

/// One folder-sharing relationship; a missing or empty `deviceID` makes the
/// whole response invalid (Syncshell `FolderDevice.UnmarshalJSON`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FolderDevice {
    pub device_id: String,
}

impl<'de> Deserialize<'de> for FolderDevice {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let fields = Option::<Map<String, Value>>::deserialize(d)?;
        match fields.as_ref().and_then(|f| f.get("deviceID")) {
            Some(Value::String(id)) if !id.is_empty() => Ok(FolderDevice {
                device_id: id.clone(),
            }),
            _ => Err(serde::de::Error::custom("folder device ID is invalid")),
        }
    }
}

impl Serialize for FolderDevice {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let mut map = BTreeMap::new();
        map.insert("deviceID", &self.device_id);
        map.serialize(s)
    }
}

#[derive(Deserialize, Default, Clone)]
pub struct Folder {
    #[serde(default, deserialize_with = "nullable")]
    pub id: String,
    #[serde(default, deserialize_with = "nullable")]
    pub label: String,
    #[serde(default, deserialize_with = "nullable")]
    pub path: String,
    #[serde(default, deserialize_with = "nullable")]
    pub paused: bool,
    #[serde(rename = "markerName", default, deserialize_with = "nullable")]
    pub marker_name: String,
    #[serde(default, deserialize_with = "nullable")]
    pub devices: Vec<FolderDevice>,
}

#[derive(Deserialize, Default, Clone)]
pub struct FolderStatus {
    #[serde(default, deserialize_with = "nullable")]
    pub state: String,
    #[serde(default, deserialize_with = "nullable")]
    pub error: String,
    #[serde(rename = "pullErrors", default, deserialize_with = "nullable")]
    pub pull_errors: i64,
    #[serde(rename = "needTotalItems", default, deserialize_with = "nullable")]
    pub need_total_items: i64,
    #[serde(rename = "needBytes", default, deserialize_with = "nullable")]
    pub need_bytes: i64,
    #[serde(rename = "globalFiles", default, deserialize_with = "nullable")]
    pub global_files: i64,
    #[serde(rename = "globalBytes", default, deserialize_with = "nullable")]
    pub global_bytes: i64,
}

#[derive(Deserialize, Default)]
pub struct Connections {
    #[serde(default, deserialize_with = "nullable")]
    pub connections: BTreeMap<String, Connection>,
}

#[derive(Deserialize, Default, Clone)]
pub struct Connection {
    #[serde(default, deserialize_with = "nullable")]
    pub connected: bool,
    /// The remote device's Syncthing version (remote, untrusted text).
    #[serde(rename = "clientVersion", default, deserialize_with = "nullable")]
    pub client_version: String,
}

#[derive(Deserialize, Default, Clone)]
pub struct PendingFolder {
    #[serde(rename = "offeredBy", default, deserialize_with = "nullable")]
    pub offered_by: BTreeMap<String, FolderOffer>,
}

#[derive(Deserialize, Default, Clone)]
pub struct FolderOffer {
    #[serde(default, deserialize_with = "nullable")]
    pub label: String,
    #[serde(rename = "receiveEncrypted", default, deserialize_with = "nullable")]
    pub receive_encrypted: bool,
    #[serde(rename = "remoteEncrypted", default, deserialize_with = "nullable")]
    pub remote_encrypted: bool,
}

pub type PendingFolders = BTreeMap<String, PendingFolder>;

#[derive(Deserialize, Default, Clone)]
pub struct PendingDevice {
    #[serde(default, deserialize_with = "nullable")]
    pub name: String,
    #[serde(default, deserialize_with = "nullable")]
    pub address: String,
}

#[derive(Deserialize, Default, Clone)]
pub struct DiscoveryEntry {
    #[serde(default, deserialize_with = "nullable")]
    pub addresses: Vec<String>,
}

#[derive(Deserialize, Default)]
pub struct GuiConfig {
    #[serde(default, deserialize_with = "nullable")]
    pub theme: String,
}

#[derive(Deserialize, Default)]
pub struct SystemPaths {
    #[serde(default, deserialize_with = "nullable")]
    pub config: String,
    #[serde(rename = "lockFile", default, deserialize_with = "nullable")]
    pub lock_file: String,
    #[serde(rename = "guiAssets", default, deserialize_with = "nullable")]
    pub gui_assets: String,
}

#[derive(Deserialize, Default)]
pub struct FolderErrors {
    #[serde(default, deserialize_with = "nullable")]
    pub errors: Vec<FolderError>,
}

#[derive(Deserialize, Default, Clone)]
pub struct FolderError {
    #[serde(default, deserialize_with = "nullable")]
    pub path: String,
    #[serde(default, deserialize_with = "nullable")]
    pub error: String,
}

#[derive(Deserialize, Default)]
struct RandomString {
    #[serde(default, deserialize_with = "nullable")]
    random: String,
}

#[derive(Deserialize, Default)]
pub struct FileInfo {
    #[serde(default)]
    pub local: Option<FileEntry>,
    #[serde(default)]
    pub global: Option<FileEntry>,
}

#[derive(Deserialize, Default, Clone)]
pub struct FileEntry {
    #[serde(rename = "type", default)]
    pub kind: Value,
    #[serde(default, deserialize_with = "nullable")]
    pub deleted: bool,
}

#[derive(Deserialize, Clone, Debug)]
pub struct Event {
    #[serde(default, deserialize_with = "nullable")]
    pub id: i64,
    #[serde(rename = "type", default, deserialize_with = "nullable")]
    pub kind: String,
    #[serde(default, deserialize_with = "present")]
    pub data: Option<Value>,
}

/// Whether a scan request finished or outlived its request (Syncshell
/// `RescanDisposition`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rescan {
    Completed,
    Running,
}

impl Client {
    pub fn new(
        transport: Transport,
        api_key: ApiKey,
        scheme: &'static str,
        endpoint: String,
    ) -> Client {
        Client {
            transport: transport.into(),
            api_key: api_key.into(),
            deadline: None,
            superseded: None,
            scheme,
            endpoint,
        }
    }

    /// Verification shares the connection pool and key but has one deadline across all reads.
    pub fn until(&self, deadline: Instant) -> Self {
        Self {
            deadline: Some(
                self.deadline
                    .map_or(deadline, |current| current.min(deadline)),
            ),
            ..self.clone()
        }
    }

    /// All network reads in an ordinary refresh share the normal request deadline.
    /// A superseded refresh finishes at most its already-started HTTP exchange.
    pub fn for_refresh(&self, superseded: Arc<AtomicBool>) -> Self {
        Self {
            deadline: Some(Instant::now() + REQUEST_TIMEOUT),
            superseded: Some(superseded),
            ..self.clone()
        }
    }

    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    /// Hands the verified Syncthing process to the listener check.
    pub fn verified_owner(&self, owner: super::listener::Owner) {
        self.transport.verified_owner(owner);
    }

    fn request<T: DeserializeOwned + Default>(
        &self,
        method: &str,
        path: &str,
        body: Option<&[u8]>,
        authenticated: bool,
        budget: &mut RequestBudget,
    ) -> Result<Option<T>, Error> {
        self.request_raw(method, path, body, authenticated, budget, true)
            .and_then(|contents| contents.map(|bytes| decode::<T>(&bytes)).transpose())
    }

    /// The body (`None` when `want_body` is false), following same-origin
    /// redirects like Go's `http.Client`.
    fn request_raw(
        &self,
        method: &str,
        path: &str,
        body: Option<&[u8]>,
        authenticated: bool,
        budget: &mut RequestBudget,
        want_body: bool,
    ) -> Result<Option<Vec<u8>>, Error> {
        let mut method = method.to_string();
        let mut target = path.to_string();
        let mut body = body.map(<[u8]>::to_vec);
        for redirects in 0..=MAX_REDIRECTS + 1 {
            let mut headers: Vec<(&str, &str)> = vec![("Accept", "application/json")];
            if body.is_some() {
                headers.push(("Content-Type", "application/json"));
            }
            if authenticated {
                headers.push(("X-API-Key", &self.api_key.0));
            }
            if self
                .superseded
                .as_ref()
                .is_some_and(|flag| flag.load(Ordering::Acquire))
            {
                return Err(Error::new(Code::Timeout, "request superseded"));
            }
            let mut left = budget.take()?;
            if let Some(deadline) = self.deadline {
                left = left.min(deadline.saturating_duration_since(Instant::now()));
                if left.is_zero() {
                    return Err(Error::new(Code::Timeout, "request timed out"));
                }
            }
            let response = self
                .transport
                .request(
                    &method,
                    &target,
                    &headers,
                    body.as_deref(),
                    left,
                    MAX_RESPONSE_BYTES,
                )
                .map_err(transport_error)?;
            if matches!(response.status, 301 | 302 | 303 | 307 | 308)
                && let Some(location) = response.location.as_deref()
            {
                if redirects == MAX_REDIRECTS {
                    // "redirect limit exceeded"
                    return Err(Error::new(
                        Code::Connection,
                        "could not connect to Syncthing",
                    ));
                }
                target = self.same_origin(location, &target).ok_or_else(|| {
                    Error::new(Code::Connection, "could not connect to Syncthing")
                })?;
                if matches!(response.status, 301..=303) && method != "GET" && method != "HEAD" {
                    method = "GET".into();
                    body = None;
                }
                continue;
            }
            if response.status == 401 || response.status == 403 {
                return Err(Error::new(
                    Code::Unauthorized,
                    "Syncthing authorization failed",
                ));
            }
            if !(200..300).contains(&response.status) {
                return Err(Error {
                    code: Code::Http,
                    message: format!("Syncthing returned HTTP {}", response.status),
                    status: response.status,
                });
            }
            let Some(contents) = response.body else {
                return Err(Error::new(Code::Schema, "Syncthing response is too large"));
            };
            return Ok(want_body.then_some(contents));
        }
        Err(Error::new(
            Code::Connection,
            "could not connect to Syncthing",
        ))
    }

    /// The request target of a same-origin `Location`, or `None` (Go's
    /// "cross-origin redirect rejected").
    fn same_origin(&self, location: &str, current: &str) -> Option<String> {
        if let Some((scheme, rest)) = location.split_once("://") {
            if !scheme.eq_ignore_ascii_case(self.scheme) {
                return None;
            }
            let (host, path) = rest.split_at(rest.find(['/', '?']).unwrap_or(rest.len()));
            if host != self.transport.host() {
                return None;
            }
            return Some(if path.is_empty() {
                "/".into()
            } else if path.starts_with('?') {
                format!("/{path}")
            } else {
                path.into()
            });
        }
        if location.starts_with("//") {
            return None;
        }
        if location.starts_with('/') {
            return Some(location.into());
        }
        let base = current.split('?').next().unwrap_or("/");
        let directory = &base[..base.rfind('/').map_or(0, |i| i + 1)];
        Some(format!("{directory}{location}"))
    }

    fn get<T: DeserializeOwned + Default>(&self, path: &str) -> Result<T, Error> {
        Ok(self
            .request(
                "GET",
                path,
                None,
                true,
                &mut RequestBudget::single(REQUEST_TIMEOUT),
            )?
            .unwrap_or_default())
    }

    fn send_json(&self, method: &str, path: &str, value: &impl Serialize) -> Result<(), Error> {
        let body = serde_json::to_vec(value)
            .map_err(|_| Error::new(Code::Schema, "could not encode Syncthing request"))?;
        self.request_raw(
            method,
            path,
            Some(&body),
            true,
            &mut RequestBudget::single(REQUEST_TIMEOUT),
            false,
        )
        .map(|_| ())
    }

    /// Transport without the credential.
    pub fn health(&self) -> Result<(), Error> {
        #[derive(Deserialize, Default)]
        struct Health {
            #[serde(default, deserialize_with = "nullable")]
            status: String,
        }
        let health: Health = self
            .request(
                "GET",
                "/rest/noauth/health",
                None,
                false,
                &mut RequestBudget::single(REQUEST_TIMEOUT),
            )?
            .unwrap_or_default();
        if health.status != "OK" {
            return Err(Error::new(
                Code::Schema,
                "Syncthing health response is invalid",
            ));
        }
        Ok(())
    }

    pub fn status(&self) -> Result<SystemStatus, Error> {
        let status: SystemStatus = self.get("/rest/system/status")?;
        if status.my_id.trim().is_empty() {
            return Err(Error::new(Code::Schema, "Syncthing identity is missing"));
        }
        Ok(status)
    }

    pub fn version(&self) -> Result<SystemVersion, Error> {
        self.get("/rest/system/version")
    }

    pub fn devices(&self) -> Result<Vec<Device>, Error> {
        self.get("/rest/config/devices")
    }

    pub fn folders(&self) -> Result<Vec<Folder>, Error> {
        self.get("/rest/config/folders")
    }

    pub fn connections(&self) -> Result<Connections, Error> {
        self.get("/rest/system/connections")
    }

    pub fn folder_status(&self, folder_id: &str) -> Result<FolderStatus, Error> {
        self.get(&format!(
            "/rest/db/status?folder={}",
            query_escape(folder_id)
        ))
    }

    /// A new folder can be configured before its model serves errors: 404 is
    /// "no errors".
    pub fn folder_errors(&self, folder_id: &str) -> Result<FolderErrors, Error> {
        match self.get(&format!(
            "/rest/folder/errors?folder={}&page=1&perpage=100",
            query_escape(folder_id)
        )) {
            Err(Error {
                code: Code::Http,
                status: 404,
                ..
            }) => Ok(FolderErrors::default()),
            other => other,
        }
    }

    pub fn pending_folders(&self) -> Result<PendingFolders, Error> {
        self.get("/rest/cluster/pending/folders")
    }

    pub fn pending_devices(&self) -> Result<BTreeMap<String, PendingDevice>, Error> {
        self.get("/rest/cluster/pending/devices")
    }

    pub fn discovery_cache(&self) -> Result<BTreeMap<String, DiscoveryEntry>, Error> {
        self.get("/rest/system/discovery")
    }

    pub fn gui_config(&self) -> Result<GuiConfig, Error> {
        self.get("/rest/config/gui")
    }

    pub fn system_paths(&self) -> Result<SystemPaths, Error> {
        self.get("/rest/system/paths")
    }

    pub fn folder(&self, folder_id: &str) -> Result<Folder, Error> {
        self.get(&format!("/rest/config/folders/{}", path_escape(folder_id)))
    }

    pub fn set_folder_paused(&self, folder_id: &str, paused: bool) -> Result<(), Error> {
        let mut patch = BTreeMap::new();
        patch.insert("paused", paused);
        self.send_json(
            "PATCH",
            &format!("/rest/config/folders/{}", path_escape(folder_id)),
            &patch,
        )
    }

    pub fn delete_folder(&self, folder_id: &str) -> Result<(), Error> {
        self.request_raw(
            "DELETE",
            &format!("/rest/config/folders/{}", path_escape(folder_id)),
            None,
            true,
            &mut RequestBudget::single(REQUEST_TIMEOUT),
            false,
        )
        .map(|_| ())
    }

    pub fn default_folder(&self) -> Result<Map<String, Value>, Error> {
        self.get("/rest/config/defaults/folder")
    }

    pub fn add_folder(&self, config: &Map<String, Value>) -> Result<(), Error> {
        self.send_json("POST", "/rest/config/folders", config)
    }

    pub fn random_string(&self, length: usize) -> Result<String, Error> {
        let response: RandomString =
            self.get(&format!("/rest/svc/random/string?length={length}"))?;
        Ok(response.random)
    }

    pub(super) fn file_info(
        &self,
        folder_id: &str,
        name: &str,
        budget: &mut RequestBudget,
    ) -> Result<FileInfo, Error> {
        let path = format!(
            "/rest/db/file?folder={}&file={}",
            query_escape(folder_id),
            query_escape(name)
        );
        Ok(self
            .request("GET", &path, None, true, budget)?
            .unwrap_or_default())
    }

    pub(super) fn rescan_subdirectory(
        &self,
        folder_id: &str,
        subdirectory: &str,
        budget: &mut RequestBudget,
    ) -> Result<(), Error> {
        let path = format!(
            "/rest/db/scan?folder={}&sub={}",
            query_escape(folder_id),
            query_escape(subdirectory)
        );
        self.request_raw("POST", &path, None, true, budget, false)
            .map(|_| ())
    }

    /// One scan; a request that timed out while the folder (or, for all
    /// folders, any unpaused folder) is now scanning is `Running`.
    pub fn rescan(&self, folder_id: &str) -> Result<Rescan, Error> {
        let mut path = "/rest/db/scan".to_string();
        if !folder_id.is_empty() {
            path.push_str(&format!("?folder={}", query_escape(folder_id)));
        }
        match self.request_raw(
            "POST",
            &path,
            None,
            true,
            &mut RequestBudget::single(REQUEST_TIMEOUT),
            false,
        ) {
            Ok(_) => Ok(Rescan::Completed),
            Err(error) if error.code == Code::Timeout && self.rescan_started(folder_id) => {
                Ok(Rescan::Running)
            }
            Err(error) => Err(error),
        }
    }

    fn rescan_started(&self, folder_id: &str) -> bool {
        if !folder_id.is_empty() {
            return self
                .folder_status(folder_id)
                .is_ok_and(|s| s.state.starts_with("scan"));
        }
        let Ok(folders) = self.folders() else {
            return false;
        };
        folders.iter().filter(|f| !f.paused).any(|f| {
            self.folder_status(&f.id)
                .is_ok_and(|s| s.state.starts_with("scan"))
        })
    }

    /// One filtered Event API long-poll.
    pub fn events(
        &self,
        since: i64,
        limit: usize,
        timeout_seconds: u64,
        types: &[&str],
    ) -> Result<Vec<Event>, Error> {
        // url.Values.Encode: keys sorted.
        let mut query = Vec::new();
        if !types.is_empty() {
            query.push(format!("events={}", query_escape(&types.join(","))));
        }
        query.push(format!("limit={limit}"));
        query.push(format!("since={since}"));
        query.push(format!("timeout={timeout_seconds}"));
        let path = format!("/rest/events?{}", query.join("&"));
        Ok(self
            .request::<Vec<Event>>(
                "GET",
                &path,
                None,
                true,
                &mut RequestBudget::single(EVENT_TIMEOUT),
            )?
            .unwrap_or_default())
    }
}

/// Go's `json.Decoder.Decode` plus the trailing-data check.
fn decode<T: DeserializeOwned + Default>(bytes: &[u8]) -> Result<T, Error> {
    let mut stream = serde_json::Deserializer::from_slice(bytes).into_iter::<Option<T>>();
    let value = match stream.next() {
        Some(Ok(value)) => value.unwrap_or_default(),
        _ => return Err(Error::new(Code::Schema, "Syncthing response is invalid")),
    };
    let rest = &bytes[stream.byte_offset()..];
    if !rest.iter().all(u8::is_ascii_whitespace) {
        return Err(Error::new(
            Code::Schema,
            "Syncthing response contains trailing data",
        ));
    }
    Ok(value)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::sync::{Arc, Mutex};

    #[test]
    fn an_unsupported_cpu_reports_the_kits_message() {
        let error = transport_error(http::Failure::TlsUnsupported);
        assert_eq!(
            (error.code, error.message.as_str()),
            (Code::Tls, foamy_helper::tls::UNSUPPORTED)
        );
    }

    #[test]
    fn decoding_is_as_lenient_as_go() {
        let status: SystemStatus = decode(br#" {"myID":"X","tilde":null,"extra":[1]} "#).unwrap();
        assert_eq!((status.my_id.as_str(), status.tilde.as_str()), ("X", ""));
        let folders: Vec<Folder> = decode(b"null").unwrap();
        assert!(folders.is_empty());
        let folders: Vec<Folder> = decode(br#"[{"id":"a","devices":null,"paused":null}]"#).unwrap();
        assert_eq!(
            (
                folders[0].id.as_str(),
                folders[0].paused,
                folders[0].devices.len()
            ),
            ("a", false, 0)
        );
        assert_eq!(
            decode::<SystemStatus>(b"").unwrap_err().message,
            "Syncthing response is invalid"
        );
        assert_eq!(
            decode::<SystemStatus>(b"{} {}").unwrap_err().message,
            "Syncthing response contains trailing data"
        );
        assert_eq!(
            decode::<SystemStatus>(br#"{"myID":5}"#).unwrap_err().code,
            Code::Schema
        );
        for bad in [
            &br#"[{"id":"a","devices":[{}]}]"#[..],
            br#"[{"devices":[{"deviceID":""}]}]"#,
            br#"[{"devices":[null]}]"#,
        ] {
            assert!(decode::<Vec<Folder>>(bad).is_err());
        }
        let events: Vec<Event> =
            decode(br#"[{"id":3,"type":"X"},{"id":4,"type":"Y","data":null}]"#).unwrap();
        assert_eq!(events[0].data, None);
        assert_eq!(events[1].data, Some(Value::Null));
    }

    pub(crate) fn reply(status: &str, extra: &str, body: &str) -> String {
        format!(
            "HTTP/1.1 {status}\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    fn redirect(to: &str) -> String {
        reply("302 Found", &format!("Location: {to}\r\n"), "")
    }

    /// A loopback peer that answers connection `n` with `answer(n, head)`
    /// (one request without a body per connection; an empty answer drops the
    /// connection) and records every request head it reads.
    pub(crate) fn peer(
        answer: impl Fn(usize, &str) -> String + Send + 'static,
    ) -> (u16, Arc<Mutex<Vec<String>>>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let heads = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&heads);
        // The thread stays blocked in `accept` until the test binary exits.
        std::thread::spawn(move || {
            for (n, stream) in listener.incoming().enumerate() {
                let Ok(mut stream) = stream else { return };
                let mut head = Vec::new();
                let mut byte = [0u8; 1];
                while !head.ends_with(b"\r\n\r\n") && stream.read(&mut byte).unwrap_or(0) == 1 {
                    head.push(byte[0]);
                }
                // Recorded before the answer, so the client has seen every
                // head once its call returns.
                let head = String::from_utf8_lossy(&head).into_owned();
                let answer = answer(n, &head);
                seen.lock().unwrap().push(head);
                let _ = stream.write_all(answer.as_bytes());
            }
        });
        (port, heads)
    }

    pub(crate) fn client_for(port: u16) -> Client {
        let address = http::Address::Tcp {
            host: "127.0.0.1".into(),
            port,
        };
        Client::new(
            Transport::new(address, None),
            ApiKey::new("redirect-Canary-9".into()),
            "http",
            format!("http://127.0.0.1:{port}"),
        )
    }

    #[test]
    fn only_same_origin_locations_are_followed() {
        let client = client_for(8384);
        let follow = |location: &str| client.same_origin(location, "/rest/db/status?folder=a");
        assert_eq!(
            follow("http://127.0.0.1:8384/rest/x?y").as_deref(),
            Some("/rest/x?y")
        );
        assert_eq!(follow("HTTP://127.0.0.1:8384").as_deref(), Some("/"));
        assert_eq!(follow("http://127.0.0.1:8384?q").as_deref(), Some("/?q"));
        assert_eq!(follow("/rest/y").as_deref(), Some("/rest/y"));
        assert_eq!(follow("other").as_deref(), Some("/rest/db/other"));
        // Another scheme, port or host is another origin: Go's
        // "cross-origin redirect rejected".
        for refused in [
            "https://127.0.0.1:8384/",
            "http://127.0.0.1:8385/",
            "http://localhost:8384/",
            "http://evil.example/",
            "//evil.example/x",
            "http://127.0.0.1:8384@evil.example/",
        ] {
            assert_eq!(follow(refused), None, "{refused}");
        }
    }

    #[test]
    fn redirects_carry_the_key_only_on_the_origin_and_stop_after_two() {
        // Same origin: followed as a GET, with the key.
        let (port, heads) = peer(|n, _| {
            if n == 0 {
                redirect("/rest/moved")
            } else {
                reply("200 OK", "", r#"{"myID":"X"}"#)
            }
        });
        assert_eq!(client_for(port).status().unwrap().my_id, "X");
        let second = heads.lock().unwrap()[1].clone();
        assert!(
            second.starts_with("GET /rest/moved HTTP/1.1\r\n"),
            "{second}"
        );
        assert!(
            second.contains("X-API-Key: redirect-Canary-9\r\n"),
            "{second}"
        );

        // Another origin (another port here) ends the request with an error.
        // The transport dials only its own address, so a followed
        // cross-origin redirect would show here as a second request to this
        // peer; the `other` listener only guards a transport that would dial
        // the Location's host.
        let other = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        other.set_nonblocking(true).unwrap();
        let away = format!("http://{}/rest/system/status", other.local_addr().unwrap());
        let (port, heads) = peer(move |_, _| redirect(&away));
        let error = client_for(port).status().unwrap_err();
        assert_eq!(
            (error.code, error.message.as_str()),
            (Code::Connection, "could not connect to Syncthing")
        );
        assert_eq!(heads.lock().unwrap().len(), 1);
        // A connection the client made would wait in the backlog by now.
        assert!(
            other
                .accept()
                .is_err_and(|e| e.kind() == std::io::ErrorKind::WouldBlock)
        );

        // The third redirect is refused: three requests, no fourth.
        let (port, heads) = peer(|_, _| redirect("/rest/again"));
        assert_eq!(
            client_for(port).status().unwrap_err().code,
            Code::Connection
        );
        assert_eq!(heads.lock().unwrap().len(), 3);
    }
}
