//! One explicitly authorized systemd user unit (Syncshell
//! `internal/systemduser`). Lifecycle probing reads unit state with
//! `systemctl --user show` and execution properties with `busctl`. For a
//! default directory it reads the manager environment and runs `syncthing
//! paths` with only the effective directory variables. Each probe command
//! has a 3 s limit and 64 KiB of output. Only the unit explicitly authorized
//! on the command line can receive `systemctl --user start|stop` (10 s).
//! The unit's argv and environment come from the bus, not from `systemctl
//! show` as in Syncshell: `systemctl show` joins argv with spaces and drops
//! the unit file's quotes, so its text can't say where a directory with a
//! space ends. Only a unit that runs syncthing itself, with no `$` in its
//! arguments, can match: a wrapper (a shell, env, a script) keeps the
//! configuration in a string or a file that the core does not parse, and
//! systemd expands `$NAME`, `${NAME}` and `$$` only when it starts the unit.

use std::collections::BTreeMap;
use std::time::Duration;

use foamy_helper::child::Bounded;
use serde::Deserialize;

use super::gocompat::{base, clean, join};
use super::types::{Lifecycle, bounded};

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

fn show(unit: &str) -> Option<BTreeMap<String, String>> {
    let output = Bounded::new("systemctl")
        .args([
            "--user",
            "show",
            unit,
            "--no-pager",
            "--property=LoadState",
            "--property=ActiveState",
            "--property=UnitFileState",
            "--property=FragmentPath",
        ])
        .timeout(SHOW_TIMEOUT)
        .max_output(MAX_SHOW_OUTPUT)
        .run()
        .ok()?;
    if !output.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let mut properties = BTreeMap::new();
    for line in text.split('\n') {
        if let Some((key, value)) = line.split_once('=') {
            properties.insert(key.to_string(), value.trim().to_string());
        }
    }
    Some(properties)
}

/// The unit's `ExecStart` commands, each the program systemd runs and its
/// argv, and its `Environment` entries; every argument whole.
#[derive(Debug, Default, PartialEq)]
struct Invocation {
    commands: Vec<(String, Vec<String>)>,
    environment: Vec<String>,
    indirect_environment: bool,
}

/// The unit's invocation as systemd's bus holds it.
fn invocation(unit: &str) -> Option<Invocation> {
    let path = unit_object_path(unit);
    let output = Bounded::new("busctl")
        .args([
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
        ])
        .timeout(SHOW_TIMEOUT)
        .max_output(MAX_SHOW_OUTPUT)
        .run()
        .ok()?;
    if !output.success() {
        return None;
    }
    parse_invocation(&output.stdout)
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
    Some(Invocation {
        commands: commands
            .data
            .into_iter()
            .map(|command| (command.0, command.1))
            .collect(),
        environment: environment.data,
        indirect_environment: !files.data.is_empty()
            || unset
                .data
                .iter()
                .any(|entry| config_variable(entry.split('=').next().unwrap_or_default())),
    })
}

/// Observes the unit after the API state is known.
pub fn probe(binding: &Binding, target: &Target, api_online: bool) -> Lifecycle {
    let mut state = Lifecycle {
        kind: "systemd-user".into(),
        unit: binding.unit.clone(),
        classification: "external".into(),
        authorized: binding.authorized,
        ..Lifecycle::default()
    };
    if !binding.authorized || !valid_unit(&binding.unit) {
        return state;
    }
    let Some(properties) = show(&binding.unit) else {
        state.error = "could not inspect authorized user service".into();
        return state;
    };
    let get = |key: &str| properties.get(key).map(String::as_str).unwrap_or("");
    state.active_state = bounded(get("ActiveState"), 64);
    state.unit_file_state = bounded(get("UnitFileState"), 64);
    state.available = get("LoadState") == "loaded" && !get("FragmentPath").is_empty();
    state.active = matches!(
        state.active_state.as_str(),
        "active" | "activating" | "reloading"
    );
    if state.available {
        match target_matches(
            binding,
            target,
            || invocation(&binding.unit),
            service_config_path,
        ) {
            Some(matched) => state.target_match = matched,
            None => state.error = "could not inspect authorized user service".into(),
        }
    }
    if api_online && (!state.active || !state.target_match) {
        state.classification = "external".into();
        return state;
    }
    if state.active {
        state.classification = if api_online {
            "managed"
        } else {
            "unit-active-api-unavailable"
        }
        .into();
        state.can_control = state.target_match;
        return state;
    }
    if state.target_match {
        state.classification = "stopped-candidate".into();
        state.can_control = true;
        state.can_start = true;
    }
    state
}

/// Whether the unit runs the selected Syncthing; `None` when its argv could
/// not be read. `invocation` reads it, only when a local target needs it.
fn target_matches(
    binding: &Binding,
    target: &Target,
    invocation: impl FnOnce() -> Option<Invocation>,
    default_path: impl FnOnce(&str, Option<&str>, &[String]) -> Option<String>,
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
    if invocation.indirect_environment
        || base(program) != "syncthing"
        || argv.iter().any(|arg| arg.contains('$') || arg == "--")
    {
        return Some(false);
    }
    let mut directories = invocation
        .environment
        .iter()
        .filter_map(|field| {
            field
                .strip_prefix("STCONFDIR=")
                .or_else(|| field.strip_prefix("STHOMEDIR="))
        })
        .peekable();
    let explicit_environment = directories.peek().is_some();
    if directories.any(|dir| !dir.starts_with('/') || join(&[dir, "config.xml"]) != selected) {
        return Some(false);
    }
    match directory_option(argv, &["--config", "--home", "-C", "-H"]) {
        Ok(Some(dir)) => return Some(join(&[dir, "config.xml"]) == selected),
        Err(()) => return Some(false),
        Ok(None) => {}
    }
    if !explicit_environment && (!binding.config_path.is_empty() || !target.automatic) {
        return Some(false);
    }
    // --data may supply the required counterpart to STCONFDIR.
    let Ok(data) = directory_option(argv, &["--data", "-D"]) else {
        return Some(false);
    };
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
            } else if let Some(value) = rest.strip_prefix('=') {
                value
            } else if flag.len() == 2 {
                rest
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

/// Ask the same installed binary for its default using only path-related
/// variables from the user manager, overlaid with the unit's environment.
fn service_config_path(
    program: &str,
    data_directory: Option<&str>,
    unit_environment: &[String],
) -> Option<String> {
    let binary = super::gocompat::look_path("syncthing")?;
    if std::fs::canonicalize(&binary).ok()? != std::fs::canonicalize(program).ok()? {
        return None;
    }
    let output = Bounded::new("busctl")
        .args([
            "--user",
            "--json=short",
            "get-property",
            "org.freedesktop.systemd1",
            "/org/freedesktop/systemd1",
            "org.freedesktop.systemd1.Manager",
            "Environment",
        ])
        .timeout(SHOW_TIMEOUT)
        .max_output(MAX_SHOW_OUTPUT)
        .run()
        .ok()?;
    if !output.success() {
        return None;
    }
    let manager: Property<Vec<String>> = serde_json::from_slice(&output.stdout).ok()?;
    if manager.signature != "as" {
        return None;
    }
    let mut env = BTreeMap::new();
    for entry in manager.data.iter().chain(unit_environment) {
        let (name, value) = entry.split_once('=')?;
        if config_variable(name) {
            env.insert(name, value);
        }
    }
    if !env.get("HOME")?.starts_with('/')
        || env.values().any(|v| !v.is_empty() && !v.starts_with('/'))
    {
        return None;
    }
    let mut command = Bounded::new(binary).env_clear();
    for (name, value) in env {
        command = command.env(name, value);
    }
    if let Some(dir) = data_directory {
        command = command.env("STDATADIR", dir);
    }
    super::discovery::config_path_from(command)
}

#[cfg(test)]
mod tests {
    use super::*;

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
            (vec!["syncthing", "-H=/d"], Ok(Some("/d"))),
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
                environment: lists(&[&["STHOMEDIR=/srv/My Sync"]]).remove(0),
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
