//! One selected Syncthing instance and its public state (Syncshell
//! `internal/session/session.go` and `normalize.go`): refresh (hydration),
//! revisioned publishing, live configuration and lifecycle probes.

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use super::client::{self, Client, Code};
use super::systemd::{self, Binding, Inspection, Revocation};
use super::types::*;

/// Live, nonsecret host intent (`configure`).
#[derive(Clone, Debug)]
pub struct Operational {
    pub probe_interval: Duration,
    pub refresh_interval: Duration,
}

#[derive(Clone, Default)]
struct Hydration {
    observation: systemd::Observation,
    /// Version reads are cached by device and start time until a disconnect.
    version: Option<(String, String)>,
}

#[derive(Default)]
pub(super) struct RefreshState {
    cache: Hydration,
    superseded: Arc<AtomicBool>,
}

/// A test's step inside `report_failure`.
#[cfg(test)]
type ReportStep = Box<dyn FnOnce(&Session) + Send>;

pub struct Session {
    pub client: Client,
    pub target: systemd::Target,
    pub expected_device_id: String,
    pub binding: Binding,
    executable: String,
    /// Ordinary refreshes share one worker slot. Only lifecycle actions can supersede them.
    ordinary_refresh: Mutex<()>,
    refresh: Mutex<RefreshState>,
    /// Snapshots lifecycle actions published so far (changed under
    /// `refresh` and `state`).
    action_results: AtomicU64,
    /// Failures reported so far (changed under `state`): a refresh that
    /// began before one holds older observations.
    failures: AtomicU64,
    /// Runs in `report_failure` between its read of `action_results` and
    /// the state lock.
    #[cfg(test)]
    pub(super) during_report: Mutex<Option<ReportStep>>,
    /// Serializes actions.
    pub action: Mutex<()>,
    state: Mutex<Published>,
    config: Mutex<Operational>,
    config_changed: AtomicBool,
    pub activity: Mutex<super::activity::Activities>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Syncshell `publicError`.
pub fn public_error(error: &client::Error) -> Error {
    Error::new(error.code.as_str(), bounded_error(&error.message))
}

impl Published {
    pub(super) fn shows_unverified(&self) -> bool {
        self.state
            .connection
            .error
            .as_ref()
            .is_some_and(|error| error.code == Code::Unverified.as_str())
    }
}

impl Session {
    pub fn new(
        client: Client,
        target: systemd::Target,
        expected_device_id: String,
        binding: Binding,
        executable: String,
        config: Operational,
    ) -> Session {
        Session {
            client,
            target,
            expected_device_id,
            binding,
            executable,
            ordinary_refresh: Mutex::new(()),
            refresh: Mutex::default(),
            action_results: AtomicU64::new(0),
            failures: AtomicU64::new(0),
            #[cfg(test)]
            during_report: Mutex::new(None),
            action: Mutex::new(()),
            state: Mutex::new(Published::default()),
            config: Mutex::new(config),
            config_changed: AtomicBool::new(false),
            activity: Mutex::new(super::activity::Activities::default()),
        }
    }

    pub fn current(&self) -> Published {
        lock(&self.state).clone()
    }

    pub fn probe_interval(&self) -> Duration {
        lock(&self.config).probe_interval
    }

    pub fn refresh_interval(&self) -> Duration {
        lock(&self.config).refresh_interval
    }

    /// True once after each `configure`.
    pub fn take_config_changed(&self) -> bool {
        self.config_changed.swap(false, Ordering::SeqCst)
    }

    /// Rebuilds the authoritative state; the error is the refresh's own.
    pub fn refresh(&self) -> (Published, Option<client::Error>) {
        self.refresh_after(None)
    }

    /// Publishes a failure another request met, as a refresh that met it
    /// first would, without a request of its own. An unverified listener
    /// is so shown from the request that found it; a refresh could pass
    /// over a connection proven earlier.
    ///
    /// The connection as that request found it goes to `shown` at once, before
    /// the refresh: a lifecycle action may hold the refresh state, and one
    /// that ends without a snapshot of its own leaves this one shown. A
    /// lifecycle action that has published since the failure takes precedence;
    /// its HTTP reads may have finished before the failure.
    pub fn report_failure(&self, error: client::Error, shown: &dyn Fn(Published)) -> Published {
        let results = self.action_results.load(Ordering::Acquire);
        #[cfg(test)]
        if let Some(step) = lock(&self.during_report).take() {
            step(self);
        }
        let mut connection = Connection {
            phase: "loading".into(),
            endpoint: self.client.endpoint().into(),
            ..Connection::default()
        };
        report_connection_error(&mut connection, &error);
        let now = {
            // `verify_lifecycle` counts its snapshot under this lock.
            let mut published = lock(&self.state);
            if self.action_results.load(Ordering::Acquire) != results {
                return published.clone();
            }
            self.failures.fetch_add(1, Ordering::AcqRel);
            // Decide whether the failure is already shown under the same lock
            // as its publication. A refresh may have changed the connection.
            if (error.code == Code::Unverified) == published.shows_unverified() {
                if published.revision != 0 && published.state.connection.fresh {
                    published.state.connection.fresh = false;
                    published.revision += 1;
                }
                return published.clone();
            }
            if published.revision != 0 && published.state.connection != connection {
                published.state.connection = connection;
                published.revision += 1;
            }
            published.clone()
        };
        shown(now);
        self.refresh_after(Some((error, results))).0
    }

    /// A refresh; with `observed`, one that starts from a failure met when
    /// lifecycle actions had published that many snapshots.
    fn refresh_after(
        &self,
        observed: Option<(client::Error, u64)>,
    ) -> (Published, Option<client::Error>) {
        let since = observed.as_ref().map(|(_, results)| *results);
        let _ordinary = lock(&self.ordinary_refresh);
        let failures = self.failures.load(Ordering::Acquire);
        let (mut cache, superseded) = self.begin_refresh();
        let client = self.client.for_refresh(superseded.clone());
        let (snapshot, error) = self.hydrate(
            &mut cache,
            &client,
            observed.map(|(error, _)| error),
            None,
            Some(&superseded),
            &|why| {
                self.revoke_current(&superseded, why);
            },
        );
        let mut state = lock(&self.refresh);
        let mut published = lock(&self.state);
        // An action since the observation published a newer state, or left
        // the observation's connection shown; a failure reported since this
        // refresh began is newer than an answer it had (a failure it met
        // itself is shown).
        if superseded.load(Ordering::Acquire)
            || since.is_some_and(|since| since != self.action_results.load(Ordering::Acquire))
        {
            return (published.clone(), error);
        }
        if snapshot.connection.online && failures != self.failures.load(Ordering::Acquire) {
            // Keep the newer connection failure. This refresh still owns the
            // unit inspection and can withdraw controls after the worker exits.
            if published.state.lifecycle.can_control && !snapshot.lifecycle.can_control {
                published.state.lifecycle = snapshot.lifecycle;
                published.revision += 1;
            }
            return (published.clone(), error);
        }
        cache.observation.definition = None;
        state.cache = cache;
        self.share_owner(&state.cache.observation);
        (Self::publish_locked(&mut published, snapshot), error)
    }

    fn begin_refresh(&self) -> (Hydration, Arc<AtomicBool>) {
        let state = lock(&self.refresh);
        (state.cache.clone(), state.superseded.clone())
    }

    /// Keep new background work behind the action, from verification through confirmation.
    /// An ordinary refresh only takes this lock to check out or commit its evidence.
    pub(super) fn begin_lifecycle(&self) -> MutexGuard<'_, RefreshState> {
        let mut state = lock(&self.refresh);
        state.superseded.store(true, Ordering::Release);
        state.superseded = Arc::default();
        state
    }

    pub(super) fn verify_lifecycle(
        &self,
        state: &mut RefreshState,
        deadline: Instant,
    ) -> Option<(Published, Option<systemd::Definition>)> {
        // Reserve time for systemd and the lock check even if an HTTP response stalls.
        let now = Instant::now();
        if now >= deadline {
            return None;
        }
        let client = self.client.until(now + (deadline - now) / 2);
        let mut cache = state.cache.clone();
        // Only conclusive negative evidence survives an expired verification.
        let revoked = Cell::new(None);
        let inspection = Inspection::until(deadline);
        let (snapshot, _) =
            self.hydrate(&mut cache, &client, None, Some(&inspection), None, &|why| {
                revoked.set(revoked.get().max(Some(why)));
            });
        let mut published = lock(&self.state);
        if inspection.timed_out() {
            if let Some(why) = revoked.get() {
                state.cache.observation.revoke(why);
            }
            return None;
        }
        let definition = cache.observation.definition.take();
        state.cache = cache;
        self.share_owner(&state.cache.observation);
        self.action_results.fetch_add(1, Ordering::AcqRel);
        Some((Self::publish_locked(&mut published, snapshot), definition))
    }

    /// New connections must then reach a listener this process holds (see
    /// `listener.rs`). Committed evidence only; a revocation keeps the last
    /// owner, whose proof ends when it exits.
    fn share_owner(&self, observation: &systemd::Observation) {
        if let Some(owner) = observation.listener_owner() {
            self.client.verified_owner(owner);
        }
    }

    fn revoke_current(&self, superseded: &AtomicBool, why: Revocation) {
        let mut state = lock(&self.refresh);
        if !superseded.load(Ordering::Acquire) {
            state.cache.observation.revoke(why);
        }
    }

    /// The state as the client shows it now; `observed`, a failure met
    /// already, stands for the first request's answer.
    fn hydrate(
        &self,
        cache: &mut Hydration,
        client: &Client,
        observed: Option<client::Error>,
        inspection: Option<&Inspection>,
        superseded: Option<&AtomicBool>,
        revoke: &dyn Fn(Revocation),
    ) -> (Snapshot, Option<client::Error>) {
        let observation = &mut cache.observation;
        let previous = self.current().state;
        let mut snapshot = Snapshot {
            connection: Connection {
                phase: "loading".into(),
                endpoint: self.client.endpoint().into(),
                ..Connection::default()
            },
            identity: previous.identity,
            devices: previous.devices,
            folders: previous.folders,
            pending_folders: previous.pending_folders,
            pending_devices: previous.pending_devices,
            nearby_devices: previous.nearby_devices,
            activity: previous.activity,
            web_ui: previous.web_ui,
            installation: Installation {
                executable_path: bounded_path(&self.executable),
                available: !self.executable.is_empty(),
            },
            truncation: previous.truncation,
            ..Snapshot::default()
        };
        // If a lifecycle action took over during HTTP, skip the remaining local I/O.
        let probe = |observation: &mut systemd::Observation, online, paths| {
            if superseded.is_some_and(|flag| flag.load(Ordering::Acquire)) {
                (Lifecycle::default(), None)
            } else {
                self.probe_lifecycle(observation, online, paths, inspection, revoke)
            }
        };
        let distrust = |observation: &mut systemd::Observation| {
            observation.revoke(Revocation::External);
            revoke(Revocation::External);
        };
        let failed = |mut snapshot: Snapshot,
                      observation: &mut systemd::Observation,
                      error: client::Error| {
            report_connection_error(&mut snapshot.connection, &error);
            if error.code.distrusts() {
                distrust(observation);
            }
            let (local, _) = probe(observation, false, None);
            // Once health answered, control through an outage (or past an unverified
            // listener) requires the previously authenticated owner. A stopped or
            // explicitly configured replacement cannot qualify.
            // A connected but unidentified GUI is not evidence of an offline
            // service. A later refused connection can still qualify for Start.
            snapshot.lifecycle = if !(local.can_start && error.code == Code::Unverified)
                && !error.code.distrusts()
                && (!snapshot.connection.healthy || observation.has_verified_daemon())
            {
                local
            } else {
                external(local)
            };
            (snapshot, Some(error))
        };
        if let Some(error) = observed.map_or_else(|| client.health().err(), Some) {
            cache.version = None;
            return failed(snapshot, observation, error);
        }
        snapshot.connection.healthy = true;
        let status = match client.status() {
            Ok(status) => status,
            Err(error) => {
                cache.version = None;
                return failed(snapshot, observation, error);
            }
        };
        snapshot.connection.authorized = true;
        if !self.expected_device_id.is_empty() && self.expected_device_id != status.my_id {
            return failed(
                snapshot,
                observation,
                client::Error::new(
                    Code::Identity,
                    "Syncthing device identity does not match the selected target",
                ),
            );
        }
        observation.discard_departed(revoke);
        if observation.conflicts_with_device(&status.my_id) {
            distrust(observation);
        }
        // Read the running paths and recheck the unit last, immediately before an action.
        let (hydrated, paths) = match Self::load_authenticated(client, &status, &mut cache.version)
            .and_then(|hydrated| Ok((hydrated, client.system_paths()?)))
        {
            Ok(complete) => complete,
            Err(error) => {
                // Retry a missing version after a partial refresh; keep a known version of this daemon.
                cache.version.take_if(|(_, version)| version.is_empty());
                return failed(snapshot, observation, error);
            }
        };
        if observation.conflicts_with_paths(&paths, &self.target) {
            distrust(observation);
        }
        let (lifecycle, error) = probe(
            observation,
            true,
            Some(systemd::AuthenticatedDaemon {
                paths: &paths,
                device: &status.my_id,
                // An action reserves the second half of its budget for inspection.
                // Ordinary refreshes keep their shared HTTP deadline and cancellation.
                client: if inspection.is_some() {
                    &self.client
                } else {
                    client
                },
            }),
        );
        snapshot.lifecycle = lifecycle;
        if let Some(error) = error {
            report_connection_error(&mut snapshot.connection, &error);
            return (snapshot, Some(error));
        }
        snapshot.counts = normalized_counts(
            &hydrated.devices,
            &hydrated.folders,
            &hydrated.identity.device_id,
        );
        snapshot.identity = hydrated.identity;
        snapshot.devices = hydrated.devices;
        snapshot.folders = hydrated.folders;
        snapshot.pending_folders = hydrated.pending_folders;
        snapshot.pending_devices = hydrated.pending_devices;
        snapshot.nearby_devices = hydrated.nearby_devices;
        snapshot.web_ui = hydrated.web_ui;
        snapshot.web_ui.gui_assets = bounded_path(&paths.gui_assets);
        snapshot.truncation = hydrated.truncation;
        snapshot.connection.phase = "ready".into();
        snapshot.connection.online = true;
        snapshot.connection.fresh = true;
        snapshot.connection.error = None;
        (snapshot, None)
    }

    /// The version is decoration: a failed read leaves it empty, never an error.
    fn syncthing_version(
        client: &Client,
        status: &client::SystemStatus,
        cached: &mut Option<(String, String)>,
    ) -> String {
        let key = format!("{}\n{}", status.my_id, status.start_time);
        if let Some((cached_key, version)) = cached.as_ref()
            && *cached_key == key
        {
            return version.clone();
        }
        let version = client
            .version()
            .map(|v| bounded_version(&v.version))
            .unwrap_or_default();
        *cached = Some((key, version.clone()));
        version
    }

    fn load_authenticated(
        client: &Client,
        status: &client::SystemStatus,
        cached: &mut Option<(String, String)>,
    ) -> Result<Hydrated, client::Error> {
        let version = Self::syncthing_version(client, status, cached);
        let devices = client.devices()?;
        let folders = client.folders()?;
        let connections = client.connections()?;
        let mut normalized_folders = Vec::with_capacity(folders.len().min(MAX_FOLDERS));
        let mut omitted_errors = 0i64;
        for folder in folders.iter().take(MAX_FOLDERS) {
            let folder_status = client.folder_status(&folder.id)?;
            let errors = client.folder_errors(&folder.id)?;
            let (normalized, omitted) = normalize_folder(folder, &folder_status, &errors);
            normalized_folders.push(normalized);
            omitted_errors += omitted;
        }
        normalized_folders.sort_by(|a, b| a.id.cmp(&b.id));
        let pending = client.pending_folders()?;
        let pending_devices = client.pending_devices()?;
        let discovery = client.discovery_cache()?;
        let gui = client.gui_config()?;
        let mut truncation = collection_truncation(&devices, &folders, &pending);
        truncation.pending_devices =
            pending_devices.len().saturating_sub(MAX_PENDING_DEVICES) as i64;
        truncation.nearby_devices = nearby_device_ids(&discovery, &devices, &status.my_id)
            .len()
            .saturating_sub(MAX_NEARBY_DEVICES) as i64;
        truncation.folder_errors = omitted_errors;
        Ok(Hydrated {
            identity: Identity {
                device_id: bounded_identifier(&status.my_id),
                version,
            },
            devices: normalize_devices(&devices, &connections),
            folders: normalized_folders,
            pending_folders: normalize_pending_folders(&pending),
            pending_devices: normalize_pending_devices(&pending_devices),
            nearby_devices: normalize_nearby_devices(&discovery, &devices, &status.my_id),
            web_ui: WebUi {
                url: web_url(client.endpoint()),
                theme: bounded_identifier(&gui.theme),
                gui_assets: String::new(),
            },
            truncation,
        })
    }

    fn probe_lifecycle(
        &self,
        observation: &mut systemd::Observation,
        online: bool,
        paths: Option<systemd::AuthenticatedDaemon<'_>>,
        inspection: Option<&Inspection>,
        revoke: &dyn Fn(Revocation),
    ) -> (Lifecycle, Option<client::Error>) {
        let (state, error) = systemd::probe(
            &self.binding,
            &self.target,
            online,
            paths,
            observation,
            inspection.unwrap_or(&Inspection::until(Instant::now() + Duration::from_secs(15))),
            revoke,
        );
        if !online && observation.external {
            (external_keep_match(state), error)
        } else {
            (state, error)
        }
    }

    /// The scheduled lifecycle probe between refreshes.
    pub fn refresh_lifecycle(&self) -> Published {
        let _ordinary = lock(&self.ordinary_refresh);
        let (mut cache, superseded) = self.begin_refresh();
        let current = self.current();
        if current.revision == 0 {
            return current;
        }
        let (mut state, _) = self.probe_lifecycle(
            &mut cache.observation,
            current.state.connection.online,
            None,
            None,
            &|why| self.revoke_current(&superseded, why),
        );
        // A local-only poll cannot resolve the partial API response.
        if (state.can_start && current.shows_unverified())
            || (current.state.connection.healthy
                && !current.state.connection.online
                && !cache.observation.has_verified_daemon())
        {
            state = external(state);
        }
        let mut refresh = lock(&self.refresh);
        if superseded.load(Ordering::Acquire) {
            return self.current();
        }
        cache.observation.definition = None;
        refresh.cache = cache;
        self.share_owner(&refresh.cache.observation);
        let mut published = lock(&self.state);
        if published.state.lifecycle != state {
            published.state.lifecycle = state;
            published.revision += 1;
        }
        published.clone()
    }

    fn publish_locked(published: &mut Published, snapshot: Snapshot) -> Published {
        if published.revision == 0 || published.state != snapshot {
            published.revision += 1;
            published.state = snapshot;
        }
        published.clone()
    }

    /// Replaces the activity rotation when it changed.
    pub fn set_activity(&self, activity: ActivityState) -> Published {
        let mut published = lock(&self.state);
        if published.revision != 0 && !published.state.activity.same(&activity) {
            published.state.activity = activity;
            published.revision += 1;
        }
        published.clone()
    }

    /// Validated operational intent, in memory only.
    pub fn configure(&self, config: &OperationalConfig) -> ActionResult {
        if let Some(rejection) = validate_operational_config(config) {
            return rejection;
        }
        {
            let mut current = lock(&self.config);
            if let Some(seconds) = config.probe_interval_seconds {
                current.probe_interval = Duration::from_secs(seconds as u64);
            }
            if let Some(seconds) = config.refresh_interval_seconds {
                current.refresh_interval = Duration::from_secs(seconds as u64);
            }
        }
        self.config_changed.store(true, Ordering::SeqCst);
        ActionResult::ok()
    }
}

/// The `configure` request's `config` (strict: unknown fields are invalid).
#[derive(serde::Deserialize, Debug, Default)]
#[serde(deny_unknown_fields)]
pub struct OperationalConfig {
    #[serde(rename = "probeIntervalSeconds", default)]
    pub probe_interval_seconds: Option<i64>,
    #[serde(rename = "refreshIntervalSeconds", default)]
    pub refresh_interval_seconds: Option<i64>,
}

fn validate_operational_config(config: &OperationalConfig) -> Option<ActionResult> {
    if let Some(seconds) = config.probe_interval_seconds
        && !(1..=3600).contains(&seconds)
    {
        return Some(ActionResult::rejected(
            "invalid_config",
            "probe interval must be between 1 and 3600 seconds",
        ));
    }
    if let Some(seconds) = config.refresh_interval_seconds
        && !(60..=3600).contains(&seconds)
    {
        return Some(ActionResult::rejected(
            "invalid_config",
            "refresh interval must be between 60 and 3600 seconds",
        ));
    }
    None
}

fn report_connection_error(connection: &mut Connection, error: &client::Error) {
    connection.phase = "error".into();
    connection.error = Some(public_error(error));
    if error.code == Code::Unauthorized {
        connection.authorized = false;
    }
}

/// An instance that answered but is not ours to control.
fn external(mut state: Lifecycle) -> Lifecycle {
    state.classification = "external".into();
    state.target_match = false;
    state.can_control = false;
    state.can_start = false;
    state
}

/// Syncshell's latched classification after an API loss: external, without
/// control, but the unit's own match stays visible.
fn external_keep_match(mut state: Lifecycle) -> Lifecycle {
    state.classification = "external".into();
    state.can_control = false;
    state.can_start = false;
    state
}

struct Hydrated {
    identity: Identity,
    devices: Vec<Device>,
    folders: Vec<Folder>,
    pending_folders: BTreeMap<String, PendingFolder>,
    pending_devices: Vec<PendingDevice>,
    nearby_devices: Vec<NearbyDevice>,
    web_ui: WebUi,
    truncation: Truncation,
}

fn normalize_devices(wire: &[client::Device], connections: &client::Connections) -> Vec<Device> {
    let mut result: Vec<Device> = wire
        .iter()
        .take(MAX_DEVICES)
        .map(|device| Device {
            id: bounded_identifier(&device.device_id),
            name: bounded_label(&device.name),
            untrusted: device.untrusted,
            connected: connections
                .connections
                .get(&device.device_id)
                .is_some_and(|c| c.connected),
            // Known only while connected; a disconnected peer shows none.
            version: connections
                .connections
                .get(&device.device_id)
                .filter(|c| c.connected)
                .map(|c| bounded_version(&c.client_version))
                .unwrap_or_default(),
        })
        .collect();
    result.sort_by(|a, b| a.id.cmp(&b.id));
    result
}

fn normalized_counts(devices: &[Device], folders: &[Folder], local_device_id: &str) -> Counts {
    let mut counts = Counts {
        folders: folders.len() as i64,
        devices: devices.len() as i64,
        ..Counts::default()
    };
    for device in devices {
        if device.id == local_device_id {
            counts.devices -= 1;
            continue;
        }
        if device.connected {
            counts.connected_devices += 1;
        }
    }
    for folder in folders {
        let status = &folder.status;
        if status.state == "error"
            || !status.error.is_empty()
            || status.pull_errors > 0
            || !status.errors.is_empty()
        {
            counts.folder_problems += 1;
        }
        if status.need_total_items > 0 {
            counts.syncing_folders += 1;
        }
    }
    counts
}

fn normalize_folder(
    folder: &client::Folder,
    status: &client::FolderStatus,
    errors: &client::FolderErrors,
) -> (Folder, i64) {
    let mut devices: Vec<FolderDevice> = folder
        .devices
        .iter()
        .take(MAX_FOLDER_DEVICES)
        .map(|d| FolderDevice {
            id: bounded_identifier(&d.device_id),
        })
        .collect();
    devices.sort_by(|a, b| a.id.cmp(&b.id));
    let mut current = errors.errors.clone();
    current.sort_by(|a, b| a.path.cmp(&b.path).then_with(|| a.error.cmp(&b.error)));
    let folder_errors = current
        .iter()
        .take(MAX_FOLDER_ERRORS)
        .map(|e| FolderError {
            path: bounded_label(&e.path),
            error: bounded_error(&e.error),
        })
        .collect();
    let omitted = (status.pull_errors.max(current.len() as i64) - MAX_FOLDER_ERRORS as i64).max(0);
    (
        Folder {
            id: bounded_identifier(&folder.id),
            label: bounded_label(&folder.label),
            path: bounded_path(&folder.path),
            paused: folder.paused,
            marker_name: bounded_identifier(&folder.marker_name),
            devices,
            status: FolderStatus {
                state: bounded_label(&status.state),
                error: bounded_error(&status.error),
                pull_errors: status.pull_errors,
                need_total_items: status.need_total_items,
                need_bytes: status.need_bytes,
                global_files: status.global_files,
                global_bytes: status.global_bytes,
                errors: folder_errors,
            },
        },
        omitted,
    )
}

fn normalize_pending_folders(pending: &client::PendingFolders) -> BTreeMap<String, PendingFolder> {
    let mut result = BTreeMap::new();
    for (folder_id, folder) in pending.iter().take(MAX_PENDING_FOLDERS) {
        let mut offers = BTreeMap::new();
        for (device_id, offer) in folder.offered_by.iter().take(MAX_PENDING_OFFERS) {
            offers.insert(
                bounded_identifier(device_id),
                FolderOffer {
                    label: bounded_label(&offer.label),
                    receive_encrypted: offer.receive_encrypted,
                    remote_encrypted: offer.remote_encrypted,
                },
            );
        }
        result.insert(
            bounded_identifier(folder_id),
            PendingFolder { offered_by: offers },
        );
    }
    result
}

fn normalize_pending_devices(
    pending: &BTreeMap<String, client::PendingDevice>,
) -> Vec<PendingDevice> {
    pending
        .iter()
        .take(MAX_PENDING_DEVICES)
        .map(|(id, device)| PendingDevice {
            id: bounded_identifier(id),
            name: bounded_label(&device.name),
            address: bounded_label(&device.address),
        })
        .collect()
}

fn nearby_device_ids<'a>(
    discovery: &'a BTreeMap<String, client::DiscoveryEntry>,
    configured: &[client::Device],
    local_id: &str,
) -> Vec<&'a String> {
    let mut ignored: BTreeSet<&str> = configured.iter().map(|d| d.device_id.as_str()).collect();
    ignored.insert(local_id);
    discovery
        .keys()
        .filter(|id| !ignored.contains(id.as_str()))
        .collect()
}

fn normalize_nearby_devices(
    discovery: &BTreeMap<String, client::DiscoveryEntry>,
    configured: &[client::Device],
    local_id: &str,
) -> Vec<NearbyDevice> {
    nearby_device_ids(discovery, configured, local_id)
        .into_iter()
        .take(MAX_NEARBY_DEVICES)
        .map(|id| NearbyDevice {
            id: bounded_identifier(id),
            addresses: discovery[id]
                .addresses
                .iter()
                .take(MAX_DEVICE_ADDRESSES)
                .map(|a| bounded_label(a))
                .collect(),
        })
        .collect()
}

fn collection_truncation(
    devices: &[client::Device],
    folders: &[client::Folder],
    pending: &client::PendingFolders,
) -> Truncation {
    let mut truncation = Truncation {
        devices: devices.len().saturating_sub(MAX_DEVICES) as i64,
        folders: folders.len().saturating_sub(MAX_FOLDERS) as i64,
        pending_folders: pending.len().saturating_sub(MAX_PENDING_FOLDERS) as i64,
        ..Truncation::default()
    };
    for folder in folders.iter().take(MAX_FOLDERS) {
        truncation.folder_devices += folder.devices.len().saturating_sub(MAX_FOLDER_DEVICES) as i64;
    }
    for folder in pending.values().take(MAX_PENDING_FOLDERS) {
        truncation.pending_offers +=
            folder.offered_by.len().saturating_sub(MAX_PENDING_OFFERS) as i64;
    }
    truncation
}

fn web_url(endpoint: &str) -> String {
    if endpoint.starts_with("http://") || endpoint.starts_with("https://") {
        endpoint.into()
    } else {
        String::new()
    }
}
