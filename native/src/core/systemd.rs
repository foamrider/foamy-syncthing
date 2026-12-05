//! One explicitly authorized systemd user unit (Syncshell
//! `internal/systemduser`). Lifecycle probing reads unit state with
//! `systemctl --user show` and execution properties with `busctl`. For a
//! running unit it checks the main process's executable, arguments and launch
//! environment. For a stopped unit it uses the manager and unit environments.
//! Running defaults use the authenticated config path and the exclusive lock
//! held by the unit's daemon. Only directory variables are passed to
//! `syncthing paths` to resolve a future launch. Each probe command
//! has a 3 s limit and 64 KiB of output. Only the unit explicitly authorized
//! on the command line can receive `systemctl --user start|stop` (10 s).
//! The unit's argv and environment come from the bus, not from `systemctl
//! show` as in Syncshell: `systemctl show` joins argv with spaces and drops
//! the unit file's quotes, so its text can't say where a directory with a
//! space ends. Only a unit that runs syncthing itself, with no `$` in its
//! arguments, can match: a wrapper (a shell, env, a script) keeps the
//! configuration in a string or a file that the core does not parse, and
//! systemd expands `$NAME`, `${NAME}` and `$$` only when it starts the unit.

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::client::{self, Client, SystemPaths};
use foamy_helper::child::Bounded;
use foamy_helper::io::{read_limited, read_limited_string};
use rustix::fs::{AtFlags, Dir, Mode, OFlags, StatxFlags, open, openat, statat, statx};
use serde::Deserialize;

use super::discovery::{EndpointPaths, parse_endpoint_paths};
use super::gocompat::{base, clean, join};
use super::types::{Lifecycle, MAX_IDENTIFIER, bounded};

const MAX_SHOW_OUTPUT: usize = 64 << 10;
const SHOW_TIMEOUT: Duration = Duration::from_secs(3);
const ACTION_TIMEOUT: Duration = Duration::from_secs(10);

/// Host authority for one exact unit.
#[derive(Clone, Debug, Default)]
pub struct Binding {
    pub authorized: bool,
    pub unit: String,
    pub config_path: String,
}

/// Nonsecret facts about the selected target.
#[derive(Clone, Debug, Default)]
pub struct Target {
    pub config_path: String,
    pub local: bool,
    pub automatic: bool,
}

impl Target {
    fn matches_api_config(&self, paths: &SystemPaths) -> bool {
        valid_api_path(&paths.config) && clean(&paths.config) == clean(&self.config_path)
    }
}

/// `^[A-Za-z0-9_.@:-]+[.]service$`
pub fn valid_unit(unit: &str) -> bool {
    let Some(stem) = unit.strip_suffix(".service") else {
        return false;
    };
    !stem.is_empty()
        && stem
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.@:-".contains(&b))
}

/// `start` or `stop` of an already authorized unit.
pub fn apply(unit: &str, action: &str) -> Result<(), String> {
    if !valid_unit(unit) {
        return Err("lifecycle unit is invalid".into());
    }
    if action != "start" && action != "stop" {
        return Err("lifecycle action is invalid".into());
    }
    let failed = || "authorized user-service action failed".to_string();
    let output = Bounded::new("systemctl")
        .args(["--user", action, unit])
        .timeout(ACTION_TIMEOUT)
        .max_output(MAX_SHOW_OUTPUT)
        .run()
        .map_err(|_| failed())?;
    if !output.success() || output.stdout.len() + output.stderr.len() > MAX_SHOW_OUTPUT {
        return Err(failed());
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum InspectionFailure {
    Unavailable,
    TimedOut,
}

/// One probe shares a deadline. An unreadable command says nothing about ownership.
pub struct Inspection {
    deadline: Instant,
    failure: Cell<Option<InspectionFailure>>,
}

impl Inspection {
    pub fn until(deadline: Instant) -> Self {
        Self {
            deadline,
            failure: Cell::new(None),
        }
    }

    pub fn timed_out(&self) -> bool {
        self.failure.get() == Some(InspectionFailure::TimedOut) || Instant::now() >= self.deadline
    }

    fn failed(&self, why: InspectionFailure) {
        self.failure.set(self.failure.get().max(Some(why)));
    }

    fn read<T>(&self, command: Bounded, parse: impl FnOnce(&[u8]) -> Option<T>) -> Option<T> {
        let timeout = SHOW_TIMEOUT.min(self.deadline.saturating_duration_since(Instant::now()));
        if timeout.is_zero() || self.failure.get() == Some(InspectionFailure::TimedOut) {
            self.failed(InspectionFailure::TimedOut);
            return None;
        }
        let output = command.timeout(timeout).max_output(MAX_SHOW_OUTPUT).run();
        let result = match output {
            Ok(output) if output.timed_out => Err(InspectionFailure::TimedOut),
            Ok(output) if output.success() => {
                parse(&output.stdout).ok_or(InspectionFailure::Unavailable)
            }
            _ => Err(InspectionFailure::Unavailable),
        };
        result.inspect_err(|failure| self.failed(*failure)).ok()
    }
}

fn show(unit: &str, inspection: &Inspection) -> Option<BTreeMap<String, String>> {
    let command = Bounded::new("systemctl").args([
        "--user",
        "show",
        unit,
        "--no-pager",
        "--property=LoadState",
        "--property=ActiveState",
        "--property=UnitFileState",
        "--property=FragmentPath",
        "--property=MainPID",
        "--property=InvocationID",
    ]);
    inspection.read(command, |stdout| {
        let text = std::str::from_utf8(stdout).ok()?;
        let mut properties = BTreeMap::new();
        for line in text.lines() {
            let (key, value) = line.split_once('=')?;
            properties.insert(key.to_string(), value.trim().to_string());
        }
        properties.get("LoadState")?;
        properties.get("ActiveState")?;
        Some(properties)
    })
}

/// The unit's `ExecStart` commands, each the program systemd runs and its
/// argv, and its `Environment` entries; every argument whole.
#[derive(Clone, Debug, Default, PartialEq)]
struct Invocation {
    commands: Vec<(String, Vec<String>)>,
    environment: BTreeMap<String, String>,
    unsupported_environment: bool,
}

/// The unit's invocation as systemd's bus holds it.
fn invocation(unit: &str, inspection: &Inspection) -> Option<Invocation> {
    let path = unit_object_path(unit);
    let command = Bounded::new("busctl").args([
        "--user",
        "--json=short",
        "get-property",
        "org.freedesktop.systemd1",
        path.as_str(),
        "org.freedesktop.systemd1.Service",
        "ExecStart",
        "Environment",
        "EnvironmentFiles",
        "UnsetEnvironment",
    ]);
    inspection.read(command, parse_invocation)
}

/// The unit's object path on systemd's bus (`sd_bus_path_encode`): each
/// byte but a letter, or a digit after the first byte, as `_` and two
/// lowercase hex digits.
fn unit_object_path(unit: &str) -> String {
    let mut path = String::from("/org/freedesktop/systemd1/unit/");
    for (index, byte) in unit.bytes().enumerate() {
        if byte.is_ascii_alphabetic() || (index > 0 && byte.is_ascii_digit()) {
            path.push(char::from(byte));
        } else {
            path.push_str(&format!("_{byte:02x}"));
        }
    }
    path
}

/// One property as `busctl --json=short` prints it.
#[derive(Deserialize)]
struct Property<T> {
    #[serde(rename = "type")]
    signature: String,
    data: T,
}

/// One `ExecStart` command, D-Bus `(sasbttttuii)`: the path, argv, whether a
/// failure is ignored, start and exit times (realtime, monotonic), the pid,
/// the exit code and the status.
type ExecCommand = (String, Vec<String>, bool, u64, u64, u64, u64, u32, i32, i32);

/// busctl returns one typed line per requested property, in request order.
fn parse_invocation(stdout: &[u8]) -> Option<Invocation> {
    let text = std::str::from_utf8(stdout).ok()?;
    let mut lines = text.lines();
    let commands: Property<Vec<ExecCommand>> = serde_json::from_str(lines.next()?).ok()?;
    let environment: Property<Vec<String>> = serde_json::from_str(lines.next()?).ok()?;
    let files: Property<Vec<(String, bool)>> = serde_json::from_str(lines.next()?).ok()?;
    let unset: Property<Vec<String>> = serde_json::from_str(lines.next()?).ok()?;
    if files.signature != "a(sb)"
        || unset.signature != "as"
        || lines.next().is_some()
        || commands.signature != "a(sasbttttuii)"
        || environment.signature != "as"
    {
        return None;
    }
    // systemd resolves repeated Environment= assignments before exporting this
    // property. A typed but unsupported directory list still describes a unit change.
    let directories = directory_environment(environment.data.iter().map(String::as_bytes))?;
    Some(Invocation {
        commands: commands
            .data
            .into_iter()
            .map(|command| (command.0, command.1))
            .collect(),
        unsupported_environment: directories.unsupported
            || !files.data.is_empty()
            || unset
                .data
                .iter()
                .any(|entry| config_variable(entry.split('=').next().unwrap_or_default())),
        environment: directories.values,
    })
}

/// The manager's loaded definition, before applying a running process's environment
/// or resolving the default paths for a future launch.
#[derive(Clone, PartialEq)]
pub struct Definition {
    fragment: String,
    invocation: Invocation,
}

/// An authenticated mismatch also rules out control through explicit launch paths.
#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
pub enum Revocation {
    UnitChanged,
    External,
}

#[derive(Clone, Default)]
pub struct Observation {
    pub definition: Option<Definition>,
    verified: Option<Arc<VerifiedDaemon>>,
    former_worker: Option<FormerWorker>,
    pub external: bool,
}

impl Observation {
    /// An exited process cannot identify a later HTTP response, even if
    /// the preceding manager inspection timed out before its first reply.
    pub fn discard_departed(&mut self, revoke: &dyn Fn(Revocation)) {
        if self.verified.as_ref().is_some_and(|known| {
            owner_identity_lost(known.lock.started, Instant::now() + SHOW_TIMEOUT, || {
                same_user_process(known.lock.owner)
            })
        }) {
            self.revoke(Revocation::UnitChanged);
            revoke(Revocation::UnitChanged);
        }
    }

    pub fn conflicts_with_device(&self, device: &str) -> bool {
        self.verified
            .as_ref()
            .is_some_and(|last| last.lock.device != device)
    }

    pub fn conflicts_with_paths(&self, paths: &SystemPaths, target: &Target) -> bool {
        !target.matches_api_config(paths)
            || self
                .verified
                .as_ref()
                .is_some_and(|last| last.lock.lock_file != paths.lock_file)
    }

    pub fn has_verified_daemon(&self) -> bool {
        self.verified.is_some()
    }

    /// The verified data lock's owner, for the listener check's strong form.
    pub fn listener_owner(&self) -> Option<super::listener::Owner> {
        self.verified.as_ref().map(|known| super::listener::Owner {
            pid: known.lock.owner,
            started: known.lock.started,
        })
    }

    // A reported stop or replacement invalidates the old owner even if the
    // next read expires. Only a fresh API response identifies another daemon.
    fn unit_revocation(&self, properties: &BTreeMap<String, String>) -> Option<Revocation> {
        let verified = self.verified.as_ref()?;
        let last = &verified.lock;
        let stopping = properties
            .get("ActiveState")
            .is_some_and(|v| matches!(v.as_str(), "deactivating" | "inactive" | "failed"));
        let unloaded = properties.get("LoadState").is_some_and(|v| v != "loaded")
            || properties
                .get("FragmentPath")
                .is_some_and(|fragment| *fragment != verified.definition.fragment);
        let replaced = properties
            .get("InvocationID")
            .is_some_and(|id| *id != last.invocation);
        let pid_changed = properties
            .get("MainPID")
            .and_then(|pid| pid.parse::<u32>().ok())
            .is_some_and(|pid| pid != last.main_pid);
        (stopping || unloaded || replaced || pid_changed).then_some(Revocation::UnitChanged)
    }

    pub fn revoke(&mut self, why: Revocation) {
        self.definition = None;
        self.external |= matches!(why, Revocation::External);
        if let Some(verified) = self.verified.take() {
            let last = &verified.lock;
            self.former_worker = (last.owner != last.main_pid).then(|| FormerWorker {
                invocation: last.invocation.clone(),
                main_pid: last.main_pid,
                pid: last.owner,
                started: last.started,
            });
        }
        if matches!(why, Revocation::External) {
            self.former_worker = None;
        }
    }
}

pub struct AuthenticatedDaemon<'a> {
    pub paths: &'a SystemPaths,
    pub device: &'a str,
    pub client: &'a Client,
}

impl AuthenticatedDaemon<'_> {
    fn confirm(&self, inspection: &Inspection) -> Result<(), client::Error> {
        let deadline = inspection.deadline.min(Instant::now() + SHOW_TIMEOUT);
        let status = self.client.until(deadline).status().inspect_err(|error| {
            if error.code == client::Code::Timeout {
                inspection.failed(InspectionFailure::TimedOut);
            }
        })?;
        if status.my_id != self.device {
            return Err(client::Error::new(
                client::Code::Identity,
                "Syncthing device identity changed during service inspection",
            ));
        }
        Ok(())
    }
}

/// Observes the unit after the API state is known.
pub fn probe(
    binding: &Binding,
    target: &Target,
    api_online: bool,
    authenticated: Option<AuthenticatedDaemon<'_>>,
    observation: &mut Observation,
    inspection: &Inspection,
    revoke: &dyn Fn(Revocation),
) -> (Lifecycle, Option<client::Error>) {
    let paths = authenticated.as_ref().map(|api| (api.paths, api.device));
    observation.definition = None;
    let mut state = Lifecycle {
        kind: "systemd-user".into(),
        unit: binding.unit.clone(),
        classification: "external".into(),
        authorized: binding.authorized,
        ..Lifecycle::default()
    };
    if !binding.authorized || !valid_unit(&binding.unit) {
        return (state, None);
    }
    let Some(mut properties) = show(&binding.unit, inspection) else {
        state.error = "could not inspect authorized user service".into();
        return (state, None);
    };
    let invalidate = |observation: &mut Observation, why| {
        observation.revoke(why);
        revoke(why);
    };
    if let Some(why) = observation.unit_revocation(&properties) {
        invalidate(observation, why);
    }
    let get = |key: &str| properties.get(key).map(String::as_str).unwrap_or("");
    state.active_state = bounded(get("ActiveState"), 64);
    state.unit_file_state = bounded(get("UnitFileState"), 64);
    state.available = get("LoadState") == "loaded" && !get("FragmentPath").is_empty();
    state.active = matches!(
        state.active_state.as_str(),
        "active" | "activating" | "reloading"
    );
    if state.active
        && let Some((paths, _)) = paths
        && !target.matches_api_config(paths)
    {
        // A different authenticated config is conclusive. Do not inspect the unit's process.
        observation.verified = None;
        return (state, None);
    }
    let stopped =
        matches!(state.active_state.as_str(), "inactive" | "failed") && get("MainPID") == "0";
    let enablement = |properties: &BTreeMap<String, String>| {
        bounded(
            properties
                .get("UnitFileState")
                .map(String::as_str)
                .unwrap_or(""),
            64,
        )
    };
    let confirm_unit = |before: &BTreeMap<String, String>,
                        observation: &mut Observation,
                        allow_enablement_change: bool| {
        show(&binding.unit, inspection).filter(|after| {
            if after == before {
                return true;
            }
            let replaced = ["LoadState", "FragmentPath", "MainPID", "InvocationID"]
                .iter()
                .any(|key| after.get(*key) != before.get(*key));
            // Enablement affects future logins. It does not change the identity
            // of the unit observed across an external daemon's reply.
            if allow_enablement_change
                && !replaced
                && after.get("ActiveState") == before.get("ActiveState")
            {
                return true;
            }
            if let Some(why) = observation.unit_revocation(after) {
                invalidate(observation, why);
            }
            inspection.failed(InspectionFailure::Unavailable);
            false
        })
    };
    // A running endpoint belongs to another daemon only if the unit stayed stopped
    // across its reply. This evidence is independent of the unit's launch arguments.
    if stopped && let Some(api) = &authenticated {
        if let Err(error) = api.confirm(inspection) {
            if error.code.distrusts() {
                invalidate(observation, Revocation::External);
            }
            return (state, Some(error));
        }
        let Some(after) = confirm_unit(&properties, observation, true) else {
            state.error = "could not inspect authorized user service".into();
            return (state, None);
        };
        state.unit_file_state = enablement(&after);
        properties = after;
        invalidate(observation, Revocation::External);
    }
    let get = |key: &str| properties.get(key).map(String::as_str).unwrap_or("");
    if state.available && (state.active || stopped) {
        let mut identity = None;
        let mut outside = None;
        let mut definition = None;
        let matched = target_matches(
            binding,
            target,
            || {
                let mut unit = invocation(&binding.unit, inspection)?;
                // Compare the exported definition before touching its executable. Even
                // an uninstalled replacement is a completed change to the unit.
                if observation
                    .verified
                    .as_ref()
                    .is_some_and(|known| known.definition.invocation != unit)
                {
                    invalidate(observation, Revocation::UnitChanged);
                }
                let mut changed_definition = || {
                    if state.active {
                        invalidate(observation, Revocation::UnitChanged);
                    }
                    None
                };
                let [(program, argv)] = unit.commands.as_slice() else {
                    return changed_definition();
                };
                if unit.unsupported_environment
                    || !daemon_mode(argv)
                    || !Path::new(program).is_absolute()
                {
                    return changed_definition();
                }
                let installed = super::gocompat::look_path("syncthing")?;
                if !fs::metadata(&installed).ok()?.is_file()
                    || fs::canonicalize(program).ok()? != fs::canonicalize(&installed).ok()?
                {
                    return changed_definition();
                }
                definition = Some(Definition {
                    fragment: get("FragmentPath").into(),
                    invocation: unit.clone(),
                });
                if state.active {
                    let pid = get("MainPID").parse::<u32>().ok().filter(|pid| *pid != 0)?;
                    let main = File::open(format!("/proc/{pid}"))
                        .inspect_err(|error| {
                            if disappeared(error) {
                                invalidate(observation, Revocation::UnitChanged);
                            } else {
                                inspection.failed(InspectionFailure::Unavailable);
                            }
                        })
                        .ok()?;
                    let environment =
                        running_environment(&main, get("InvocationID"), program, argv, || {
                            invalidate(observation, Revocation::UnitChanged);
                        });
                    // A pinned proc directory can outlive its task. Recheck after the
                    // environment read, even when shutdown has removed exe or the lock.
                    if let Some(known) = &observation.verified
                        && (known.lock.owner == pid || environment.is_none())
                    {
                        match inspect_owned_task(&main, rustix::process::getuid().as_raw()) {
                            Ok(OwnedTask::Live(task))
                                if known.lock.owner != pid
                                    || task.started == known.lock.started => {}
                            Err(error) if !disappeared(&error) => return None,
                            _ => {
                                invalidate(observation, Revocation::UnitChanged);
                                return None;
                            }
                        }
                    }
                    unit.environment = environment?;
                    let changed = Cell::new(false);
                    let owner = LockOwner::from_paths(
                        paths,
                        observation.verified.as_ref().map(|known| &known.lock),
                        &main,
                        pid,
                        get("InvocationID"),
                        inspection.deadline,
                        &|| {
                            changed.set(true);
                            revoke(Revocation::UnitChanged);
                        },
                    );
                    match owner {
                        Some(LockOwner::Unit(worker)) => identity = Some(worker),
                        Some(LockOwner::Outside(candidate)) => outside = Some(candidate),
                        None => {}
                    }
                    if changed.get() {
                        observation.revoke(Revocation::UnitChanged);
                    } else if identity.is_none()
                        && let Some(last) = &observation.verified
                    {
                        // Shutdown can remove the lock before this probe can inspect its owner.
                        // A missing path alone says nothing about whether the process exited.
                        if owner_identity_lost(last.lock.started, inspection.deadline, || {
                            same_user_process(last.lock.owner)
                        }) {
                            invalidate(observation, Revocation::UnitChanged);
                        } else {
                            outside = None;
                            inspection.failed(InspectionFailure::Unavailable);
                        }
                        return None;
                    }
                    // Without a verified daemon, only a valid explicit launch can identify
                    // the target during an outage. A default depends on files present at startup.
                    if identity.is_none()
                        && (api_online
                            || paths.is_some()
                            || !has_config_directory(argv, &unit.environment)
                            || !valid_launch_directories(argv, &unit.environment))
                    {
                        return None;
                    }
                } else {
                    let mut effective = manager_environment(inspection)?;
                    effective.extend(unit.environment);
                    unit.environment = effective;
                    if !valid_launch_directories(argv, &unit.environment) {
                        return None;
                    }
                }
                Some(unit)
            },
            |program, data, environment| {
                if state.active
                    && !["STCONFDIR", "STHOMEDIR"]
                        .iter()
                        .any(|key| environment.contains_key(*key))
                {
                    // A live, authenticated lock owner supplied this default.
                    Some(clean(&target.config_path))
                } else {
                    service_config_path(program, data, environment, inspection)
                }
            },
        );
        // A foreign nominee can share the inode number on Btrfs. Exclude the
        // former identity and every live child across the authenticated reply.
        let confirmed_outside = if let (Some(candidate), Some(api), Some(former)) =
            (outside, &authenticated, &observation.former_worker)
            && former.lost_identity(candidate.main_pid, get("InvocationID"), inspection.deadline)
            && let Some(before) = candidate.idle_monitor(former.pid, inspection.deadline)
        {
            if let Err(error) = api.confirm(inspection) {
                if error.code.distrusts() {
                    invalidate(observation, Revocation::External);
                }
                return (state, Some(error));
            }
            candidate
                .idle_monitor(former.pid, inspection.deadline)
                .as_ref()
                == Some(&before)
                && candidate.still_outside(&api.paths.lock_file, inspection.deadline)
        } else {
            false
        };
        // Even an unreadable process may have exited between show and /proc.
        // An incomplete match cannot establish a persistent external classification.
        let external_confirmed = confirmed_outside || (stopped && authenticated.is_some());
        let after = confirm_unit(&properties, observation, external_confirmed);
        if let Some(properties) = &after {
            state.unit_file_state = enablement(properties);
        }
        let stable = after.is_some();
        if stable && let Some(matched) = matched {
            state.target_match = matched;
            if matched || stopped {
                observation.definition = definition.clone();
            }
            if state.active && paths.is_some() {
                observation.external = !matched;
            }
        } else if stable && confirmed_outside {
            invalidate(observation, Revocation::External);
            return (state, None);
        } else {
            inspection.failed(InspectionFailure::Unavailable);
            state.error = "could not inspect authorized user service".into();
        }
        if inspection.failure.get().is_none() && !inspection.timed_out() {
            observation.verified = identity
                .filter(|_| state.target_match)
                .zip(definition)
                .map(|(lock, definition)| Arc::new(VerifiedDaemon { lock, definition }));
            if observation.verified.is_some() {
                observation.former_worker = None;
            }
        }
    } else {
        observation.verified = None;
    }
    if api_online && (!state.active || !state.target_match) {
        state.classification = "external".into();
        return (state, None);
    }
    if state.active {
        state.classification = if api_online {
            "managed"
        } else {
            "unit-active-api-unavailable"
        }
        .into();
        state.can_control = state.target_match;
        return (state, None);
    }
    if state.target_match {
        state.classification = "stopped-candidate".into();
        state.can_control = true;
        state.can_start = true;
    }
    (state, None)
}

/// Whether the unit runs the selected Syncthing; `None` when its argv could
/// not be read. `invocation` reads it, only when a local target needs it.
fn target_matches(
    binding: &Binding,
    target: &Target,
    invocation: impl FnOnce() -> Option<Invocation>,
    default_path: impl FnOnce(&str, Option<&str>, &BTreeMap<String, String>) -> Option<String>,
) -> Option<bool> {
    if !target.local || target.config_path.is_empty() {
        return Some(false);
    }
    let selected = clean(&target.config_path);
    if !binding.config_path.is_empty() && clean(&binding.config_path) != selected {
        return Some(false);
    }
    let invocation = invocation()?;
    // Only syncthing's own argv, as systemd passes it on, says which
    // configuration it runs. A wrapper (`sh -c '…'`, env, a script) holds it
    // where it isn't parsed here. systemd replaces `$NAME` and `${NAME}` only
    // when it starts the command, and turns `$$` into `$` unless the command
    // has the `:` prefix, which the bus doesn't show: an argument with a `$`
    // has no known value. Such a unit matches nothing, also when its strings
    // name this configuration.
    let [(program, argv)] = invocation.commands.as_slice() else {
        return Some(false);
    };
    if invocation.unsupported_environment
        || base(program) != "syncthing"
        || argv.iter().any(|arg| arg.contains('$') || arg == "--")
    {
        return Some(false);
    }
    let mut directories = ["STCONFDIR", "STHOMEDIR"]
        .into_iter()
        .filter_map(|key| invocation.environment.get(key))
        .peekable();
    let explicit_environment = directories.peek().is_some();
    if directories.any(|dir| !dir.starts_with('/') || join(&[dir, "config.xml"]) != selected) {
        return Some(false);
    }
    // --data may supply the required counterpart to STCONFDIR.
    let Ok(data) = directory_option(argv, &["--data", "-D"]) else {
        return Some(false);
    };
    match directory_option(argv, &["--config", "--home", "-C", "-H"]) {
        Ok(Some(dir)) => return Some(join(&[dir, "config.xml"]) == selected),
        Err(()) => return Some(false),
        Ok(None) => {}
    }
    if !explicit_environment && (!binding.config_path.is_empty() || !target.automatic) {
        return Some(false);
    }
    Some(default_path(program, data, &invocation.environment)? == selected)
}

/// The directory named by separate, joined short, or equals-form arguments.
/// Conflicting, missing and relative values cannot establish the unit's path.
fn directory_option<'a>(argv: &'a [String], flags: &[&str]) -> Result<Option<&'a str>, ()> {
    let mut directory = None;
    let mut args = argv.iter().skip(1);
    while let Some(arg) = args.next() {
        for &flag in flags {
            let Some(rest) = arg.strip_prefix(flag) else {
                continue;
            };
            let value = if rest.is_empty() {
                args.next().ok_or(())?.as_str()
            } else if flag.len() == 2 {
                rest
            } else if let Some(value) = rest.strip_prefix('=') {
                value
            } else {
                continue;
            };
            if !value.starts_with('/') || directory.is_some_and(|old| old != value) {
                return Err(());
            }
            directory = Some(value);
            break;
        }
    }
    Ok(directory)
}

/// Only daemon-mode arguments that we can parse unambiguously. In particular,
/// a positional subcommand, --help or --version never starts the daemon.
fn daemon_mode(argv: &[String]) -> bool {
    let Some((_, rest)) = argv.split_first() else {
        return false;
    };
    let mut args = rest.iter();
    let mut serve = false;
    let mut serve_flags = false;
    while let Some(arg) = args.next() {
        if arg == "serve" && !serve && !serve_flags {
            serve = true;
            continue;
        }
        let (flag, value) = arg
            .split_once('=')
            .map_or((arg.as_str(), None), |(f, v)| (f, Some(v)));
        if matches!(flag, "--home" | "--config" | "--data" | "-H" | "-C" | "-D") {
            if value.is_none() && !args.next().is_some_and(|v| v.starts_with('/')) {
                return false;
            }
        } else if ["-H/", "-C/", "-D/"]
            .iter()
            .any(|prefix| arg.starts_with(prefix))
        {
            continue;
        } else if matches!(
            flag,
            "--no-browser"
                | "--no-restart"
                | "--no-upgrade"
                | "--no-port-probing"
                | "--paused"
                | "--unpaused"
                | "--allow-newer-config"
                | "--audit"
                | "--log-format-level-string"
                | "--no-log-format-level-string"
                | "--log-format-level-syslog"
                | "--no-log-format-level-syslog"
                | "--debug-perf-stats"
                | "--debug-profile-block"
                | "--debug-profile-cpu"
                | "--debug-profile-heap"
                | "--debug-reset-delta-idxs"
        ) {
            if value.is_some_and(|v| !matches!(v, "true" | "false")) {
                return false;
            }
            serve_flags = true;
        } else {
            let attached = value.is_some();
            let value = value.or_else(|| args.next().map(String::as_str));
            let Some(value) = value else {
                return false;
            };
            let valid = match flag {
                "--log-max-old-files" | "--log-max-size" | "--logflags" => {
                    value.parse::<i64>().is_ok()
                }
                "--db-maintenance-interval" | "--db-delete-retention-interval" => {
                    (attached || !value.starts_with('-')) && database_interval(value)
                }
                "--log-level" => matches!(
                    value.to_ascii_uppercase().as_str(),
                    "DEBUG" | "INFO" | "WARN" | "ERROR"
                ),
                "--gui-address"
                | "--log-file"
                | "--logfile"
                | "--auditfile"
                | "--log-format-timestamp"
                | "--debug-gui-assets-dir"
                | "--debug-profiler-listen" => !value.starts_with('-') || value == "-",
                _ => false,
            };
            if !valid {
                return false;
            }
            serve_flags = true;
        }
    }
    true
}

// Syncthing accepts Go duration components such as 24h, 1h30m or 0.
fn database_interval(value: &str) -> bool {
    let mut remaining = value.strip_prefix(['+', '-']).unwrap_or(value);
    if remaining == "0" {
        return true;
    }
    let limit = i64::MAX as u128 + u128::from(value.starts_with('-'));
    let mut total = 0u128;
    if remaining.is_empty() {
        return false;
    }
    while !remaining.is_empty() {
        let number_end = remaining
            .find(|c: char| !c.is_ascii_digit() && c != '.')
            .unwrap_or(remaining.len());
        let (number, rest) = remaining.split_at(number_end);
        let (whole, fraction) = number.split_once('.').unwrap_or((number, ""));
        if (whole.is_empty() && fraction.is_empty())
            || !fraction.bytes().all(|b| b.is_ascii_digit())
        {
            return false;
        }
        let Some((unit, tail)) = [
            ("ns", 1u128),
            ("us", 1_000),
            ("µs", 1_000),
            ("μs", 1_000),
            ("ms", 1_000_000),
            ("s", 1_000_000_000),
            ("m", 60_000_000_000),
            ("h", 3_600_000_000_000),
        ]
        .into_iter()
        .find_map(|(name, unit)| rest.strip_prefix(name).map(|tail| (unit, tail))) else {
            return false;
        };
        let integer = if whole.is_empty() {
            0
        } else if let Ok(n) = whole.parse::<u64>() {
            n
        } else {
            return false;
        };
        // Match Go time.ParseDuration: keep the representable decimal prefix,
        // then convert with the same floating-point rounding before the range check.
        let mut digits = 0u64;
        let mut scale = 1.0f64;
        for byte in fraction.bytes() {
            if digits > i64::MAX as u64 / 10 {
                break;
            }
            let next = digits * 10 + u64::from(byte - b'0');
            if next > 1u64 << 63 {
                break;
            }
            digits = next;
            scale *= 10.0;
        }
        let nanos = (digits as f64 * (unit as f64 / scale)) as u128;
        total += u128::from(integer) * unit + nanos;
        if total > limit {
            return false;
        }
        remaining = tail;
    }
    true
}

fn has_config_directory(argv: &[String], env: &BTreeMap<String, String>) -> bool {
    matches!(
        directory_option(argv, &["--home", "--config", "-C", "-H"]),
        Ok(Some(_))
    ) || ["STCONFDIR", "STHOMEDIR"]
        .iter()
        .any(|key| env.get(*key).is_some_and(|v| !v.is_empty()))
}

/// Syncthing requires both config and data, or just home. The manager supplies
/// defaults for the next launch; command-line options override those defaults.
fn valid_launch_directories(argv: &[String], env: &BTreeMap<String, String>) -> bool {
    let present = |flags: &[&str], variable: &str| {
        directory_option(argv, flags)
            .map(|dir| dir.is_some() || env.get(variable).is_some_and(|v| !v.is_empty()))
    };
    matches!(
        (
            present(&["--home", "-H"], "STHOMEDIR"),
            present(&["--config", "-C"], "STCONFDIR"),
            present(&["--data", "-D"], "STDATADIR")
        ),
        (Ok(_), Ok(false), Ok(false)) | (Ok(false), Ok(true), Ok(true))
    )
}

fn valid_api_path(path: &str) -> bool {
    path.starts_with('/') && path.len() < 4096 && !path.chars().any(char::is_control)
}

/// The API reports its data lock. Linux identifies its exclusive flock owner,
/// either MainPID or the Syncthing worker directly below the stock monitor.
struct VerifiedDaemon {
    lock: VerifiedLock,
    definition: Definition,
}

struct VerifiedLock {
    main_pid: u32,
    device: String,
    invocation: String,
    owner: u32,
    descriptor: u32,
    started: u64,
    lock_file: String,
    // Hold a path-only descriptor so an unlinked inode cannot be recycled during an outage.
    file: File,
}

// This identity cannot authorize control. A local-only or expired inspection
// can revoke ownership before an authenticated reply establishes who replaced it.
#[derive(Clone)]
struct FormerWorker {
    invocation: String,
    main_pid: u32,
    pid: u32,
    started: u64,
}

impl FormerWorker {
    fn lost_identity(&self, main_pid: u32, invocation: &str, deadline: Instant) -> bool {
        main_pid == self.main_pid
            && invocation == self.invocation
            && owner_identity_lost(self.started, deadline, || same_user_process(self.pid))
    }
}

fn owner_identity_lost(
    started: u64,
    deadline: Instant,
    inspect: impl FnOnce() -> io::Result<OwnedTask>,
) -> bool {
    if Instant::now() >= deadline {
        return false;
    }
    let lost = match inspect() {
        Ok(OwnedTask::Live(task)) => task.started != started,
        Ok(OwnedTask::Zombie | OwnedTask::OtherUser) => true,
        Err(error) => disappeared(&error),
    };
    lost && Instant::now() < deadline
}

enum OwnedTask {
    Live(ProcessIdentity),
    Zombie,
    OtherUser,
}

fn same_user_process(pid: u32) -> io::Result<OwnedTask> {
    let dir = File::open(format!("/proc/{pid}"))?;
    inspect_owned_task(&dir, rustix::process::getuid().as_raw())
}

fn inspect_owned_task(dir: &File, expected_uid: u32) -> io::Result<OwnedTask> {
    if dir.metadata()?.uid() != expected_uid {
        // The directory owner was observed successfully. This PID can no longer
        // prove the original same-user identity. Do not open its process records.
        return Ok(OwnedTask::OtherUser);
    }
    Ok(match live_process(dir)? {
        Some(task) => OwnedTask::Live(task),
        None => OwnedTask::Zombie,
    })
}

enum LockOwner {
    Unit(VerifiedLock),
    Outside(OutsideCandidate),
}

struct OutsideCandidate {
    file: File,
    owner: u32,
    started: u64,
    main_pid: u32,
    monitor: File,
}

impl OutsideCandidate {
    // Every thread can start a worker. Require a complete, quiescent monitor
    // across the API call: a worker can be launched AND reaped between samples.
    fn idle_monitor(&self, former: u32, deadline: Instant) -> Option<BTreeMap<u32, (u64, u64)>> {
        let uid = rustix::process::getuid().as_raw();
        if self.monitor.metadata().ok()?.uid() != uid {
            return None;
        }
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
        let tasks = openat(&self.monitor, "task", flags, Mode::empty()).ok()?;
        let mut switches = BTreeMap::new();
        const MAX_THREADS: usize = 128;
        let mut threads = None;
        for (index, entry) in Dir::read_from(&tasks).ok()?.enumerate() {
            if index >= MAX_THREADS + 2 || Instant::now() >= deadline {
                return None;
            }
            let entry = entry.ok()?;
            let name = entry.file_name().to_str().ok()?;
            if matches!(name, "." | "..") {
                continue;
            }
            let tid = name.parse::<u32>().ok()?;
            let task = File::from(openat(&tasks, name, flags, Mode::empty()).ok()?);
            if task.metadata().ok()?.uid() != uid {
                return None;
            }
            let record = |name, limit| {
                let fd =
                    openat(&task, name, OFlags::RDONLY | OFlags::CLOEXEC, Mode::empty()).ok()?;
                read_limited_string(File::from(fd), limit).ok()
            };
            let status = record("status", 8192)?;
            let field = |name: &str| {
                status
                    .lines()
                    .find_map(|line| line.strip_prefix(name))
                    .map(str::trim)
            };
            if !matches!(
                field("State:")?.split_ascii_whitespace().next()?,
                "S" | "D" | "T"
            ) {
                return None;
            }
            let count = field("Threads:")?.parse::<usize>().ok()?;
            if count > MAX_THREADS
                || threads
                    .replace(count)
                    .is_some_and(|previous| previous != count)
            {
                return None;
            }
            switches.insert(
                tid,
                (
                    field("voluntary_ctxt_switches:")?.parse().ok()?,
                    field("nonvoluntary_ctxt_switches:")?.parse().ok()?,
                ),
            );
            // Besides an empty list, only the known unreaped zombie is harmless.
            let children = record("children", 32)?;
            if !children.is_empty()
                && (children.trim().parse::<u32>().ok()? != former
                    || !matches!(same_user_process(former).ok()?, OwnedTask::Zombie))
            {
                return None;
            }
        }
        (threads? == switches.len()
            && switches.contains_key(&self.main_pid)
            && Instant::now() < deadline)
            .then_some(switches)
    }

    fn still_outside(&self, path: &str, deadline: Instant) -> bool {
        let check = || {
            let lock = self.file.metadata().ok()?;
            let owners = flock_candidates(lock.ino())?;
            if owners.as_slice() != [self.owner] {
                return None;
            }
            let OwnedTask::Live(process) = same_user_process(self.owner).ok()? else {
                return None;
            };
            Some(
                process.parent != self.main_pid
                    && process.started == self.started
                    && lock_path_matches(path, &lock, None)?,
            )
        };
        Instant::now() < deadline && check() == Some(true) && Instant::now() < deadline
    }
}

// A truncated list still has multiple entries, so it cannot establish a sole nominee.
fn flock_candidates(inode: u64) -> Option<Vec<u32>> {
    let locks = read_limited_string(File::open("/proc/locks").ok()?, 512 << 10).ok()?;
    Some(
        locks
            .lines()
            .filter_map(|line| flock_owner(line, inode))
            .take(16)
            .collect(),
    )
}

impl LockOwner {
    fn from_paths(
        paths: Option<(&SystemPaths, &str)>,
        previous: Option<&VerifiedLock>,
        main: &File,
        main_pid: u32,
        invocation: &str,
        deadline: Instant,
        owner_changed: &dyn Fn(),
    ) -> Option<Self> {
        let (path, device) = match paths {
            Some((paths, device)) => (&paths.lock_file, device),
            None => {
                let last = previous.filter(|last| last.invocation == invocation)?;
                (&last.lock_file, last.device.as_str())
            }
        };
        if device.len() > MAX_IDENTIFIER || !valid_api_path(path) || base(path) != "syncthing.lock"
        {
            return None;
        }
        let file = File::from(
            open(
                path.as_str(),
                OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .ok()?,
        );
        let lock = file.metadata().ok()?;
        let same_file =
            |other: fs::Metadata| (other.dev(), other.ino()) == (lock.dev(), lock.ino());
        if let Some(last) = previous
            && !same_file(last.file.metadata().ok()?)
        {
            owner_changed();
            // Only authenticated paths can establish ownership of the new inode.
            paths?;
        }
        if !lock.is_file() || lock.uid() != rustix::process::getuid().as_raw() {
            if previous.is_some() {
                owner_changed();
            }
            return None;
        }
        // The global list only nominates owners. Its device number can differ from
        // st_dev on Btrfs. The authorized owner's descriptor must prove the actual file.
        let mut search = DescriptorSearch {
            lock: &lock,
            deadline,
            entries_left: 4096,
            info_left: 8,
        };
        let mut foreign = None;
        let mut inspect = |owner, last: Option<&VerifiedLock>| {
            if Instant::now() >= deadline {
                return None;
            }
            let contradict = || {
                if last.is_some() {
                    owner_changed();
                }
            };
            let missing = |error: &io::Error| {
                if disappeared(error) {
                    contradict();
                }
            };
            let child;
            let dir = if owner == main_pid {
                main
            } else {
                child = File::open(format!("/proc/{owner}"))
                    .inspect_err(missing)
                    .ok()?;
                &child
            };
            if dir.metadata().inspect_err(missing).ok()?.uid() != lock.uid() {
                contradict();
                return None;
            }
            let identity = || {
                let live = live_process(dir).inspect_err(missing).ok()?;
                if live.is_none() {
                    contradict();
                }
                live
            };
            let process = identity()?;
            if owner != main_pid && process.parent != main_pid {
                foreign = Some((owner, process.started));
                contradict();
                return None;
            }
            if last.is_some_and(|last| last.started != process.started) {
                contradict();
                return None;
            }
            let mut descriptor = || {
                if owner != main_pid {
                    let exe = statat(dir, "exe", AtFlags::empty()).ok()?;
                    let monitor = statat(main, "exe", AtFlags::empty()).ok()?;
                    if (exe.st_dev, exe.st_ino) != (monitor.st_dev, monitor.st_ino) {
                        contradict();
                        return None;
                    }
                }
                search.find(
                    dir,
                    owner,
                    last.map(|known| known.descriptor),
                    owner_changed,
                )
            };
            let descriptor = descriptor();
            // A pinned task can exit during the exe or fd read. A failed read
            // alone is inconclusive, even when it used the remaining probe time.
            if (last.is_some() || descriptor.is_some()) && identity()? != process {
                contradict();
                return None;
            }
            let descriptor = descriptor?;
            let started = process.started;
            if !lock_path_matches(path, &lock, previous.map(|_| owner_changed))? {
                return None;
            }
            Some((owner, started, descriptor))
        };
        // Check the known descriptor directly. The global list can stop nominating
        // this owner after unlock, even while its fdinfo remains readable.
        let known = previous.and_then(|last| inspect(last.owner, Some(last)));
        let (owner, started, descriptor) = if let Some(known) = known {
            known
        } else {
            paths?;
            let owners = flock_candidates(lock.ino())?;
            if let Some(found) = owners.iter().find_map(|&owner| inspect(owner, None)) {
                found
            } else {
                let (owner, started) = foreign?;
                // Multiple nominations, including uninspected ones, are ambiguous.
                // Never look at the descriptors of a process outside the unit.
                return (owners.as_slice() == [owner] && Instant::now() < deadline).then_some(
                    Self::Outside(OutsideCandidate {
                        file,
                        owner,
                        started,
                        main_pid,
                        monitor: main.try_clone().ok()?,
                    }),
                );
            }
        };
        if previous.is_some_and(|last| {
            (last.owner, last.started, last.descriptor) != (owner, started, descriptor)
        }) {
            owner_changed();
        }
        Some(Self::Unit(VerifiedLock {
            main_pid,
            device: device.into(),
            invocation: invocation.into(),
            owner,
            descriptor,
            started,
            lock_file: path.clone(),
            file,
        }))
    }
}

/// A successful stat of a replacement contradicts the pinned lock. A failed
/// read leaves no evidence of which file is there.
fn lock_path_matches(
    path: &str,
    lock: &fs::Metadata,
    owner_changed: Option<&dyn Fn()>,
) -> Option<bool> {
    let current = fs::symlink_metadata(path).ok()?;
    let matches = (current.dev(), current.ino()) == (lock.dev(), lock.ino());
    if !matches && let Some(changed) = owner_changed {
        changed();
    }
    Some(matches)
}

// A pinned proc directory can outlive the task. ENOENT and ESRCH on its
// process records prove disappearance; permission and read limits do not.
pub(super) fn disappeared(error: &io::Error) -> bool {
    matches!(
        rustix::io::Errno::from_io_error(error),
        Some(rustix::io::Errno::NOENT | rustix::io::Errno::SRCH)
    )
}

#[derive(PartialEq)]
pub(super) struct ProcessIdentity {
    parent: u32,
    pub(super) started: u64,
}

pub(super) fn live_process(dir: &File) -> io::Result<Option<ProcessIdentity>> {
    let stat = openat(dir, "stat", OFlags::RDONLY | OFlags::CLOEXEC, Mode::empty())?;
    let stat = read_limited_string(File::from(stat), MAX_SHOW_OUTPUT as u64)?;
    // comm can contain spaces and ')'. State, PPid and starttime are fields 3, 4 and 22.
    let invalid = io::ErrorKind::InvalidData;
    let mut fields = stat
        .rsplit_once(')')
        .ok_or(invalid)?
        .1
        .split_ascii_whitespace();
    if matches!(fields.next().ok_or(invalid)?, "Z" | "X") {
        return Ok(None);
    }
    Ok(Some(ProcessIdentity {
        parent: fields.next().and_then(|s| s.parse().ok()).ok_or(invalid)?,
        started: fields.nth(17).and_then(|s| s.parse().ok()).ok_or(invalid)?,
    }))
}

fn flock_owner(record: &str, inode: u64) -> Option<u32> {
    let (pid, number) = exclusive_flock(record)?;
    (number == inode).then_some(pid)
}

fn exclusive_flock(record: &str) -> Option<(u32, u64)> {
    let mut fields = record.split_ascii_whitespace().skip(1);
    if !fields.by_ref().take(3).eq(["FLOCK", "ADVISORY", "WRITE"]) {
        return None;
    }
    let owner = fields.next()?.parse().ok()?;
    let (_, number) = fields.next()?.rsplit_once(':')?;
    fields
        .eq(["0", "EOF"])
        .then_some((owner, number.parse().ok()?))
}

/// Local evidence for credential delivery. This is independent of both HTTP
/// and the unit's authorization to start or stop a service.
pub(super) struct EndpointDaemon {
    pub owner: super::listener::Owner,
    pub process: File,
    executable_path: std::path::PathBuf,
    executable: fs::Metadata,
    lock: fs::Metadata,
    lock_path: std::path::PathBuf,
    descriptor: u32,
    default_environment: Option<BTreeMap<String, String>>,
}

impl EndpointDaemon {
    pub fn resolved_default(&self) -> bool {
        self.default_environment.is_some()
    }

    pub fn find(paths: &EndpointPaths, previous: Option<&Self>, deadline: Instant) -> Option<Self> {
        let executable = super::gocompat::look_path("syncthing")?;
        Self::find_in(
            Path::new("/proc"),
            Path::new(&executable),
            paths,
            previous,
            deadline,
        )
    }

    pub(super) fn find_in(
        proc_root: &Path,
        installed: &Path,
        paths: &EndpointPaths,
        previous: Option<&Self>,
        deadline: Instant,
    ) -> Option<Self> {
        if paths.config.is_empty() {
            return None;
        }
        let executable = fs::metadata(installed).ok()?;
        let locks =
            read_limited_string(File::open(proc_root.join("locks")).ok()?, 512 << 10).ok()?;
        let uid = rustix::process::getuid().as_raw();
        let lock_at = |path: &Path| {
            fs::symlink_metadata(path)
                .ok()
                .filter(|lock| lock.is_file() && lock.uid() == uid)
        };
        let reported = paths
            .lock
            .as_deref()
            .and_then(|path| Some((path, lock_at(path)?)));
        let mut entries_left = 4096;
        let mut info_left = 8;
        let candidates = locks.lines().filter_map(exclusive_flock);
        // Try the discovered inode before looking up any unrelated process.
        let preferred = reported.iter().flat_map(|(path, lock)| {
            candidates
                .clone()
                .filter(move |(_, ino)| *ino == lock.ino())
                .map(move |(pid, _)| (pid, Some(*path)))
        });
        // A holder may have several flocks. Its argv identifies at most one
        // custom data directory for this config, so inspect each owner once.
        let mut seen = BTreeSet::new();
        let others = (!paths.default_only)
            .then(|| candidates.clone())
            .into_iter()
            .flatten()
            .filter(|(pid, _)| seen.insert(*pid))
            .map(|(pid, _)| (pid, None));
        // Ignore unrelated applications without spending one of the sixteen
        // Syncthing inspections on them. Cap those cheap proc lookups too.
        let mut can_resolve = true;
        let mut remaining_daemons = 16;
        for (pid, known_path) in preferred.chain(others).take(256) {
            if remaining_daemons == 0 || Instant::now() >= deadline {
                return None;
            }
            let Ok(process) = File::open(proc_root.join(pid.to_string())) else {
                continue;
            };
            if !process.metadata().is_ok_and(|meta| meta.uid() == uid) {
                continue;
            }
            let Ok(exe) = statat(&process, "exe", AtFlags::empty()) else {
                continue;
            };
            if (exe.st_dev, exe.st_ino) != (executable.dev(), executable.ino()) {
                continue;
            }
            remaining_daemons -= 1;
            let Some((lock_path, default_environment)) =
                daemon_lock(&process, &paths.config, known_path)
            else {
                continue;
            };
            if paths.default_only && Some(lock_path.as_path()) != known_path {
                continue;
            }
            let Some(lock) = lock_at(&lock_path) else {
                continue;
            };
            let Some(task) = live_process(&process).ok().flatten() else {
                continue;
            };
            let mut search = DescriptorSearch {
                lock: &lock,
                deadline,
                entries_left,
                info_left,
            };
            let descriptor = search.find(&process, pid, None, &|| {});
            entries_left = search.entries_left;
            info_left = search.info_left;
            let Some(descriptor) = descriptor else {
                continue;
            };
            let daemon = Self {
                owner: super::listener::Owner {
                    pid,
                    started: task.started,
                },
                process,
                lock,
                descriptor,
                lock_path,
                executable_path: installed.to_path_buf(),
                executable: executable.clone(),
                default_environment,
            };
            if daemon.matches_launch(paths, previous, &mut can_resolve, deadline)
                && daemon.current(deadline)
            {
                return Some(daemon);
            }
        }
        None
    }

    fn matches_launch(
        &self,
        paths: &EndpointPaths,
        previous: Option<&Self>,
        can_resolve: &mut bool,
        deadline: Instant,
    ) -> bool {
        let Some(environment) = &self.default_environment else {
            return true;
        };
        // A later filesystem restore can change a new launch's default. Reuse
        // earlier evidence only while this owner, lock and environment still match.
        if previous.is_some_and(|p| {
            p.owner == self.owner
                && p.default_environment.as_ref() == Some(environment)
                && p.current(deadline)
        }) {
            return true;
        }
        // At most one paths subprocess per dial, after the actual lock check.
        if !std::mem::take(can_resolve) {
            return false;
        }
        let Some(command) = paths_command(&self.executable_path, environment, None) else {
            return false;
        };
        let Some((config, lock)) = Inspection::until(deadline).read(command, parse_endpoint_paths)
        else {
            return false;
        };
        if config != paths.config || lock != self.lock_path || !Path::new(&config).is_file() {
            return false;
        }
        // A command run now cannot distinguish two plausible startup configs.
        super::discovery::candidate_config_paths(|k| {
            environment.get(k).cloned().unwrap_or_default()
        })
        .iter()
        .all(|p| *p == config || matches!(Path::new(p).try_exists(), Ok(false)))
    }

    /// Check the fixed descriptor slot on every write, including idle reuse.
    pub fn current(&self, deadline: Instant) -> bool {
        let check = || {
            let path = fs::symlink_metadata(&self.lock_path).ok()?;
            let installed = fs::metadata(&self.executable_path).ok()?;
            let exe = statat(&self.process, "exe", AtFlags::empty()).ok()?;
            if (path.dev(), path.ino()) != (self.lock.dev(), self.lock.ino())
                || (installed.dev(), installed.ino())
                    != (self.executable.dev(), self.executable.ino())
                || (exe.st_dev, exe.st_ino) != (installed.dev(), installed.ino())
                || live_process(&self.process).ok()??.started != self.owner.started
            {
                return None;
            }
            DescriptorSearch {
                lock: &self.lock,
                deadline,
                entries_left: 0,
                info_left: 1,
            }
            .find(&self.process, self.owner.pid, Some(self.descriptor), &|| {})
        };
        Instant::now() < deadline && check().is_some() && Instant::now() < deadline
    }
}

/// Explicit directory pairs identify the data lock directly. With defaults,
/// only the discovered lock is eligible, pending resolution in the owner's
/// launch environment after its descriptor has been verified.
fn daemon_lock(
    process: &File,
    selected: &str,
    reported: Option<&Path>,
) -> Option<(std::path::PathBuf, Option<BTreeMap<String, String>>)> {
    let bytes = proc_records(process, "cmdline")?;
    let argv: Vec<String> = std::str::from_utf8(&bytes)
        .ok()?
        .split('\0')
        .map(str::to_owned)
        .collect();
    if reported.is_none() && !daemon_mode(&argv) {
        return None;
    }
    let home = directory_option(&argv, &["--home", "-H"]).ok()?;
    let config = directory_option(&argv, &["--config", "-C"]).ok()?;
    let data = directory_option(&argv, &["--data", "-D"]).ok()?;
    // A native daemon can receive its directories from the launcher or from
    // Syncthing's directory variables. Only inspect its environment if needed.
    let environment;
    let (config, data) = match (home, config, data) {
        (Some(home), None, None) => (home, home),
        (None, Some(config), Some(data)) => (config, data),
        (None, config, data) => {
            let bytes = proc_records(process, "environ")?;
            environment = directory_environment(bytes.split(|&b| b == 0))?.into_supported()?;
            let value = |key| {
                environment
                    .get(key)
                    .map(String::as_str)
                    .filter(|v| !v.is_empty())
            };
            match (
                value("STHOMEDIR"),
                config.or(value("STCONFDIR")),
                data.or(value("STDATADIR")),
            ) {
                (None, None, None) => return Some((reported?.to_owned(), Some(environment))),
                (Some(home), None, None) => (home, home),
                (None, Some(config), Some(data)) => (config, data),
                _ => return None,
            }
        }
        _ => return None,
    };
    if !config.starts_with('/') || !data.starts_with('/') {
        return None;
    }
    // Match Syncthing's filepath.Join for both explicit launch directories.
    (join(&[config, "config.xml"]) == selected).then(|| {
        (
            std::path::PathBuf::from(join(&[data, "syncthing.lock"])),
            None,
        )
    })
}

struct DescriptorSearch<'a> {
    lock: &'a fs::Metadata,
    deadline: Instant,
    entries_left: usize,
    info_left: usize,
}

impl DescriptorSearch<'_> {
    fn find(
        &mut self,
        process: &File,
        owner: u32,
        previous: Option<u32>,
        owner_changed: &dyn Fn(),
    ) -> Option<u32> {
        let fds = openat(
            process,
            "fd",
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .inspect_err(|error| {
            if previous.is_some()
                && matches!(*error, rustix::io::Errno::NOENT | rustix::io::Errno::SRCH)
            {
                owner_changed();
            }
        })
        .ok()?;
        if let Some(fd) = previous {
            match self.matches(process, &fds, owner, &fd.to_string()) {
                Ok(true) => return Some(fd),
                Ok(false) => owner_changed(),
                Err(error) if disappeared(&error) => owner_changed(),
                Err(_) => (),
            }
            return None;
        }
        for entry in Dir::read_from(&fds).ok()? {
            if self.entries_left == 0 || Instant::now() >= self.deadline {
                return None;
            }
            self.entries_left -= 1;
            let entry = entry.ok()?;
            let name = entry.file_name().to_str().ok()?;
            if let Ok(fd) = name.parse()
                && matches!(self.matches(process, &fds, owner, name), Ok(true))
            {
                return Some(fd);
            }
        }
        None
    }

    /// Only a complete observation can contradict a previously verified descriptor.
    fn matches(
        &mut self,
        process: &File,
        fds: &rustix::fd::OwnedFd,
        owner: u32,
        fd: &str,
    ) -> std::io::Result<bool> {
        use std::io::ErrorKind;
        let identity = || -> std::io::Result<_> {
            let wanted = StatxFlags::INO | StatxFlags::MNT_ID;
            let stat = statx(fds, fd, AtFlags::empty(), wanted)?;
            StatxFlags::from_bits_retain(stat.stx_mask)
                .contains(wanted)
                .then_some((
                    rustix::fs::makedev(stat.stx_dev_major, stat.stx_dev_minor),
                    stat.stx_ino,
                    stat.stx_mnt_id,
                ))
                .ok_or_else(|| ErrorKind::Unsupported.into())
        };
        let (dev, ino, mount) = identity()?;
        if (dev, ino) != (self.lock.dev(), self.lock.ino()) {
            return Ok(false);
        }
        if self.info_left == 0 || Instant::now() >= self.deadline {
            return Err(ErrorKind::WouldBlock.into());
        }
        self.info_left -= 1;
        let info = openat(
            process,
            format!("fdinfo/{fd}"),
            OFlags::RDONLY | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        let info = read_limited_string(File::from(info), MAX_SHOW_OUTPUT as u64)?;
        // All three fields come from the same kernel fdinfo snapshot. Recheck the
        // descriptor slot after the read so closing or reusing it invalidates the match.
        let number = |field| {
            info.lines()
                .find_map(|s| s.strip_prefix(field))?
                .trim()
                .parse::<u64>()
                .ok()
        };
        Ok(number("mnt_id:").ok_or(ErrorKind::InvalidData)? == mount
            && number("ino:").ok_or(ErrorKind::InvalidData)? == ino
            && info
                .lines()
                .filter_map(|line| line.strip_prefix("lock:"))
                .any(|line| flock_owner(line, ino) == Some(owner))
            && identity()? == (dev, ino, mount))
    }
}

fn config_variable(name: &str) -> bool {
    matches!(
        name,
        "HOME"
            | "XDG_CONFIG_HOME"
            | "XDG_STATE_HOME"
            | "XDG_DATA_HOME"
            | "STCONFDIR"
            | "STHOMEDIR"
            | "STDATADIR"
    )
}

/// Read one complete NUL-delimited proc file. A truncated last record cannot
/// prove that a later directory override was absent.
fn proc_records(dir: &File, name: &str) -> Option<Vec<u8>> {
    let file = openat(dir, name, OFlags::RDONLY | OFlags::CLOEXEC, Mode::empty()).ok()?;
    let mut bytes = read_limited(File::from(file), MAX_SHOW_OUTPUT as u64).ok()?;
    (bytes.pop() == Some(0)).then_some(bytes)
}

/// Only inspect the authorized unit's same-user main process. Its executable
/// and kernel argv must agree with ExecStart before we read its environment.
fn running_environment(
    dir: &File,
    invocation_id: &str,
    program: &str,
    argv: &[String],
    mut owner_changed: impl FnMut(),
) -> Option<BTreeMap<String, String>> {
    if invocation_id.len() != 32
        || !invocation_id.bytes().all(|b| b.is_ascii_hexdigit())
        || base(program) != "syncthing"
    {
        owner_changed();
        return None;
    }
    if dir.metadata().ok()?.uid() != rustix::process::getuid().as_raw() {
        owner_changed();
        return None;
    }
    let binary = super::gocompat::look_path("syncthing")?;
    let installed = fs::metadata(binary).ok()?;
    let configured = fs::metadata(program).ok()?;
    let running = statat(dir, "exe", AtFlags::empty()).ok()?;
    let identity = (installed.dev(), installed.ino());
    if identity != (configured.dev(), configured.ino())
        || identity != (running.st_dev, running.st_ino)
        || !proc_records(dir, "cmdline")?
            .split(|&b| b == 0)
            .eq(argv.iter().map(String::as_bytes))
    {
        owner_changed();
        return None;
    }
    let bytes = proc_records(dir, "environ")?;
    let fields = bytes.split(|&b| b == 0);
    let mut ids = fields
        .clone()
        .filter_map(|field| field.strip_prefix(b"INVOCATION_ID="));
    if ids.next() != Some(invocation_id.as_bytes()) || ids.next().is_some() {
        owner_changed();
        return None;
    }
    directory_environment(fields)?.into_supported()
}

#[derive(Default)]
struct DirectoryEnvironment {
    values: BTreeMap<String, String>,
    unsupported: bool,
}

impl DirectoryEnvironment {
    fn into_supported(self) -> Option<BTreeMap<String, String>> {
        (!self.unsupported).then_some(self.values)
    }
}

/// Retain only the directory variables. Unrelated values can be non-UTF-8
/// and must never reach the paths subprocess or a diagnostic.
fn directory_environment<'a>(
    entries: impl Iterator<Item = &'a [u8]>,
) -> Option<DirectoryEnvironment> {
    let mut environment = DirectoryEnvironment::default();
    for entry in entries {
        let mut pair = entry.splitn(2, |&b| b == b'=');
        let name = pair.next()?;
        let value = pair.next()?;
        let Ok(name) = std::str::from_utf8(name) else {
            continue;
        };
        if config_variable(name) {
            let value = std::str::from_utf8(value).ok()?;
            if value.chars().any(char::is_control) {
                environment.unsupported = true;
                continue;
            }
            environment.unsupported |= environment
                .values
                .insert(name.to_owned(), value.to_owned())
                .is_some();
        }
    }
    Some(environment)
}

fn manager_environment(inspection: &Inspection) -> Option<BTreeMap<String, String>> {
    let command = Bounded::new("busctl").args([
        "--user",
        "--json=short",
        "get-property",
        "org.freedesktop.systemd1",
        "/org/freedesktop/systemd1",
        "org.freedesktop.systemd1.Manager",
        "Environment",
    ]);
    inspection.read(command, |stdout| {
        let manager: Property<Vec<String>> = serde_json::from_slice(stdout).ok()?;
        if manager.signature != "as" {
            return None;
        }
        directory_environment(manager.data.iter().map(String::as_bytes))?.into_supported()
    })
}

/// Ask the installed unit binary for the default, with only directory variables.
fn service_config_path(
    program: &str,
    data_directory: Option<&str>,
    environment: &BTreeMap<String, String>,
    inspection: &Inspection,
) -> Option<String> {
    let binary = super::gocompat::look_path("syncthing")?;
    if fs::canonicalize(&binary).ok()? != fs::canonicalize(program).ok()? {
        return None;
    }
    inspection.read(
        paths_command(Path::new(&binary), environment, data_directory)?,
        super::discovery::parse_config_path,
    )
}

fn paths_command(
    binary: &Path,
    environment: &BTreeMap<String, String>,
    data_directory: Option<&str>,
) -> Option<Bounded> {
    if !environment.get("HOME")?.starts_with('/')
        || environment
            .values()
            .any(|v| !v.is_empty() && !v.starts_with('/'))
    {
        return None;
    }
    let mut command = Bounded::new(binary).env_clear();
    for (name, value) in environment {
        command = command.env(name, value);
    }
    if let Some(dir) = data_directory {
        command = command.env("STDATADIR", dir);
    }
    Some(command.arg("paths"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_changed_proc_owner_revokes_only_on_completed_evidence() {
        let dir = File::open("/proc/self").unwrap();
        let uid = dir.metadata().unwrap().uid();
        let started = live_process(&dir).unwrap().unwrap().started;
        let deadline = Instant::now() + SHOW_TIMEOUT;
        assert!(!owner_identity_lost(started, deadline, || {
            inspect_owned_task(&dir, uid)
        }));
        // Vary the expected owner of our own task. The other-UID branch must
        // decide from directory metadata alone, before opening any process file.
        assert!(owner_identity_lost(started, deadline, || {
            inspect_owned_task(&dir, uid ^ 1)
        }));
        assert!(!owner_identity_lost(started, deadline, || Err(
            io::ErrorKind::PermissionDenied.into()
        )));
        assert!(!owner_identity_lost(started, Instant::now(), || panic!(
            "expired probe performed I/O"
        )));
    }

    #[test]
    fn offline_evidence_requires_the_same_file_and_real_exclusive_flock() {
        use rustix::fs::{FlockOperation, fcntl_lock};

        let pid = std::process::id();
        let dir = std::env::temp_dir().join(format!("foamy-flock-{pid}"));
        fs::create_dir(&dir).unwrap();
        let path = dir.join("syncthing.lock");
        // Keep the lock away from the low descriptor slots the probe itself opens.
        let original = File::from(
            rustix::io::fcntl_dupfd_cloexec(File::create_new(&path).unwrap(), 64).unwrap(),
        );
        let main = File::open("/proc/self").unwrap();
        let paths = SystemPaths {
            lock_file: path.to_str().unwrap().into(),
            ..SystemPaths::default()
        };
        let probe = |paths, previous| {
            LockOwner::from_paths(
                paths,
                previous,
                &main,
                pid,
                "invocation",
                Instant::now() + SHOW_TIMEOUT,
                &|| {},
            )
            .and_then(|owner| match owner {
                LockOwner::Unit(worker) => Some(worker),
                LockOwner::Outside(_) => None,
            })
        };
        let api = Some((&paths, "device"));
        // POSIX record locks and shared flocks cannot prove Syncthing ownership.
        fcntl_lock(&original, FlockOperation::NonBlockingLockExclusive).unwrap();
        assert!(probe(api, None).is_none());
        fcntl_lock(&original, FlockOperation::Unlock).unwrap();
        original.lock_shared().unwrap();
        assert!(probe(api, None).is_none());
        original.unlock().unwrap();
        original.lock().unwrap();
        let verified = probe(api, None).expect("MainPID holds the exclusive flock");
        assert!(probe(None, Some(&verified)).is_some());

        // Model PID reuse while the current process holds the real flock.
        let mut stale = probe(api, None).unwrap();
        stale.started = stale.started.wrapping_sub(1);
        assert!(probe(None, Some(&stale)).is_none());
        let current = probe(api, Some(&stale)).expect("fresh probe identifies the replacement");
        assert!(probe(None, Some(&current)).is_some());

        // An inconclusive probe must preserve the evidence. A completed probe of
        // the same descriptor after unlock must invalidate it, even before commit.
        let revoked = std::cell::Cell::new(false);
        let check = |authenticated, deadline| {
            LockOwner::from_paths(
                authenticated,
                Some(&verified),
                &main,
                pid,
                "invocation",
                deadline,
                &|| revoked.set(true),
            )
        };
        assert!(check(None, Instant::now()).is_none());
        assert!(!revoked.get());
        original.unlock().unwrap();
        for authenticated in [None, api] {
            revoked.set(false);
            assert!(check(authenticated, Instant::now() + SHOW_TIMEOUT).is_none());
            assert!(
                revoked.get(),
                "a complete fdinfo read saw the lock released"
            );
        }
        original.lock().unwrap();

        drop(original);
        revoked.set(false);
        assert!(check(None, Instant::now() + SHOW_TIMEOUT).is_none());
        assert!(
            revoked.get(),
            "a closed lock descriptor must revoke its ownership"
        );

        fs::rename(&path, dir.join("original")).unwrap();
        let replacement = File::create_new(&path).unwrap();
        replacement.lock().unwrap();
        revoked.set(false);
        assert_eq!(
            lock_path_matches(
                &paths.lock_file,
                &verified.file.metadata().unwrap(),
                Some(&|| revoked.set(true))
            ),
            Some(false)
        );
        assert!(revoked.get(), "the final path check saw a replacement");
        assert!(
            probe(None, Some(&verified)).is_none(),
            "same owner replaced its lock inode"
        );
        assert!(
            probe(api, None).is_some(),
            "fresh API evidence identifies the new lock"
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn units_are_validated_exactly() {
        assert!(valid_unit("syncthing.service"));
        assert!(valid_unit("syncthing@me:x-1_.service"));
        for bad in [
            "../bad.service",
            ".service",
            "syncthing",
            "a b.service",
            "syncthing.service\n",
            "x.service.d",
        ] {
            assert!(!valid_unit(bad), "{bad}");
        }
    }

    /// Argument lists from string slices.
    fn lists(lists: &[&[&str]]) -> Vec<Vec<String>> {
        lists
            .iter()
            .map(|list| list.iter().map(|field| field.to_string()).collect())
            .collect()
    }

    /// A unit whose one command runs `fields[0]` with argv `fields`.
    fn command(fields: &[&str]) -> Invocation {
        Invocation {
            commands: vec![(fields[0].to_string(), lists(&[fields]).remove(0))],
            ..Invocation::default()
        }
    }

    #[test]
    fn invocations_name_their_config_directory() {
        for (argv, expected) in [
            (vec!["syncthing", "serve", "--home", "/d"], Ok(Some("/d"))),
            (vec!["syncthing", "--config=/d/"], Ok(Some("/d/"))),
            (vec!["syncthing", "-C/d"], Ok(Some("/d"))),
            (vec!["syncthing", "-H=/d"], Err(())),
            (vec!["syncthing", "-H", "/d"], Ok(Some("/d"))),
            (
                vec!["syncthing", "--home", "/srv/My Sync", "--no-browser"],
                Ok(Some("/srv/My Sync")),
            ),
            (
                vec!["syncthing", "--home=/srv/Sync -archive"],
                Ok(Some("/srv/Sync -archive")),
            ),
            (vec!["syncthing", "--home"], Err(())),
            (vec!["syncthing", "--config="], Err(())),
            (vec!["syncthing", "serve", "--no-browser"], Ok(None)),
        ] {
            let argv: Vec<_> = argv.into_iter().map(str::to_owned).collect();
            assert_eq!(
                directory_option(&argv, &["--config", "--home", "-C", "-H"]),
                expected
            );
        }
    }

    #[test]
    fn bus_replies_keep_every_argument_whole() {
        let reply = concat!(
            r#"{"type":"a(sasbttttuii)","data":[["/usr/bin/syncthing","#,
            r#"["/usr/bin/syncthing","serve","--home","/srv/My Sync"],false,0,0,0,0,0,0,0]]}"#,
            "\n",
            r#"{"type":"as","data":["STHOMEDIR=/srv/My Sync"]}"#,
            "\n",
            r#"{"type":"a(sb)","data":[]}"#,
            "\n",
            r#"{"type":"as","data":[]}"#
        );
        assert_eq!(
            parse_invocation(reply.as_bytes()),
            Some(Invocation {
                environment: BTreeMap::from([("STHOMEDIR".into(), "/srv/My Sync".into())]),
                ..command(&["/usr/bin/syncthing", "serve", "--home", "/srv/My Sync"])
            })
        );
        let empty = "{\"type\":\"a(sasbttttuii)\",\"data\":[]}\n{\"type\":\"as\",\"data\":[]}\n{\"type\":\"a(sb)\",\"data\":[]}\n{\"type\":\"as\",\"data\":[]}\n";
        assert_eq!(
            parse_invocation(empty.as_bytes()),
            Some(Invocation::default())
        );
        for bad in [
            "",
            "{\"type\":\"a(sasbttttuii)\",\"data\":[]}\n",
            "{\"type\":\"a(sasasttttuii)\",\"data\":[]}\n{\"type\":\"as\",\"data\":[]}\n",
            "{\"type\":\"a(sasbttttuii)\",\"data\":[]}\n{\"type\":\"s\",\"data\":[]}\n",
            "{\"type\":\"a(sasbttttuii)\",\"data\":[[\"/x\",[\"/x\",1],false,0,0,0,0,0,0,0]]}\n\
             {\"type\":\"as\",\"data\":[]}\n",
            "{\"type\":\"a(sasbttttuii)\",\"data\":[[\"/x\",[\"/x\"]]]}\n{\"type\":\"as\",\"data\":[]}\n",
            "{\"type\":\"a(sasbttttuii)\",\"data\":[]}\n{\"type\":\"as\",\"data\":[]}\n{}\n",
            "{\"type\":\"a(sasbttttuii)\",\"data\":[]}\n{\"type\":\"as\",\"data\":[\"A=1\"",
        ] {
            assert_eq!(parse_invocation(bad.as_bytes()), None, "{bad}");
        }
    }

    #[test]
    fn unit_object_paths_are_escaped_as_systemd_does() {
        // As systemd 262 names these units' objects (`GetUnit`), and a
        // leading digit as `sd_bus_path_encode` escapes it.
        for (unit, element) in [
            ("syncthing.service", "syncthing_2eservice"),
            ("pipewire-pulse.service", "pipewire_2dpulse_2eservice"),
            (
                "syncthing@me:x-1_.service",
                "syncthing_40me_3ax_2d1_5f_2eservice",
            ),
            ("1st.service", "_31st_2eservice"),
        ] {
            assert_eq!(
                unit_object_path(unit),
                format!("/org/freedesktop/systemd1/unit/{element}")
            );
        }
    }

    #[test]
    fn matching_needs_a_local_target_and_the_same_config() {
        let argv = |fields: &'static [&'static str]| move || Some(command(fields));
        let binding = Binding {
            authorized: true,
            unit: "syncthing.service".into(),
            config_path: String::new(),
        };
        let target = Target {
            config_path: "/s/config.xml".into(),
            local: true,
            automatic: true,
        };
        let matches = |binding: &Binding, target: &Target, fields| {
            target_matches(binding, target, argv(fields), |_, _, _| {
                Some("/s/config.xml".into())
            })
        };
        assert_eq!(
            matches(&binding, &target, &["syncthing", "serve"]),
            Some(true)
        );
        assert_eq!(
            matches(&binding, &target, &["syncthing", "-H", "/s/"]),
            Some(true)
        );
        assert_eq!(
            matches(&binding, &target, &["syncthing", "-H", "/t"]),
            Some(false)
        );
        let flatpak = Target {
            automatic: false,
            ..target.clone()
        };
        assert_eq!(
            matches(&binding, &flatpak, &["syncthing", "serve"]),
            Some(false)
        );
        let remote = Target {
            local: false,
            ..target.clone()
        };
        assert_eq!(
            matches(&binding, &remote, &["syncthing", "-H", "/s"]),
            Some(false)
        );
        let bound = Binding {
            config_path: "/s/config.xml".into(),
            ..binding.clone()
        };
        assert_eq!(
            matches(&bound, &target, &["syncthing", "serve"]),
            Some(false)
        );
        assert_eq!(
            matches(&bound, &target, &["syncthing", "--home=/s"]),
            Some(true)
        );
        // A wrapper's command string is not parsed: its unit matches nothing,
        // whichever directory the string names. syncthing itself without
        // options runs the default configuration.
        for wrapped in [
            &["/bin/sh", "-c", "exec syncthing serve --home /t"][..],
            &["/bin/sh", "-c", "exec syncthing serve --home /s"],
            &[
                "/usr/bin/env",
                "STHOMEDIR=/s",
                "/usr/bin/syncthing",
                "serve",
            ],
        ] {
            assert_eq!(
                matches(&binding, &target, wrapped),
                Some(false),
                "{wrapped:?}"
            );
        }
        assert_eq!(
            matches(&binding, &target, &["/usr/bin/syncthing", "serve"]),
            Some(true)
        );
        // A unit without a command runs no Syncthing.
        assert_eq!(
            target_matches(
                &binding,
                &target,
                || Some(Invocation::default()),
                |_, _, _| None
            ),
            Some(false)
        );
        // An argument with a `$` is known only when systemd starts the unit:
        // `$ARGS` and `${ARGS}` from its environment, and `$$` as `$` or, with
        // the `:` prefix, as `$$`. Its unit matches nothing.
        let dollars = Target {
            config_path: "/s$$/config.xml".into(),
            ..target.clone()
        };
        for variable in [
            &["/usr/bin/syncthing", "$ARGS"][..],
            &["/usr/bin/syncthing", "${ARGS}"],
            &["/usr/bin/syncthing", "serve", "--home", "/s$$"],
        ] {
            assert_eq!(
                matches(&binding, &dollars, variable),
                Some(false),
                "{variable:?}"
            );
        }
    }
}
