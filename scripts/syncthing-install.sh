#!/bin/bash

set -euo pipefail

service_name="syncthing.service"
# The unit file of the official package: the one the install may enable.
package_unit="/usr/lib/systemd/user/$service_name"
bin_link="$HOME/.local/bin/syncthing"
script_path="$(readlink -f -- "$0")"

fail() {
  printf 'Error: %s\n' "$*" >&2
  return 1
}

step() {
  printf '\n==> %s\n' "$*"
}

require_command() {
  command -v "$1" >/dev/null 2>&1 || fail "Required command not found: $1"
}

# One operation at a time: a run holds an exclusive flock on this file until
# it ends (its terminal closes), and status reports a held lock as
# operationRunning. The kernel drops the lock with the process, so there is no
# marker to remove (or to remove from another run). The file lives only in the
# per-user runtime directory, which no other user can write to; without one
# there is no lock, so nothing runs.
lock_file() {
  # Called in $(…), where errexit is off: return explicitly.
  if [[ ${XDG_RUNTIME_DIR:-} != /* || ! -d $XDG_RUNTIME_DIR ]]; then
    fail "XDG_RUNTIME_DIR is not set to a directory, so the install lock can't be held" || return
  fi
  printf '%s/foamy-syncthing-install.lock\n' "$XDG_RUNTIME_DIR"
}

operation_running() {
  local file="$1" code=0
  if [[ ! -e $file ]]; then
    echo false
    return
  fi
  # A shared lock conflicts only with a run's exclusive one.
  flock --nonblock --shared --conflict-exit-code 75 "$file" /usr/bin/true || code=$?
  case $code in
    0) echo false ;;
    75) echo true ;;
    *) fail "Could not inspect the Syncthing installer lock (flock exited $code)" ;;
  esac
}

# The user manager's unit search path, one directory per line. busctl's
# JSON keeps each path whole; a path with a control character is refused.
unit_path() {
  local reply=""
  # Called in $(…), where errexit is off: return explicitly.
  reply="$(busctl --user --json=short get-property org.freedesktop.systemd1 \
    /org/freedesktop/systemd1 org.freedesktop.systemd1.Manager UnitPath 2>/dev/null)" \
    && jq -er '
      if .type == "as" and (.data | type) == "array" and (.data | length) > 0
        and all(.data[]; type == "string" and startswith("/") and (explode | all(. >= 32 and . != 127)))
      then .data[] else error("invalid UnitPath") end' <<<"$reply" 2>/dev/null \
    || fail "Could not read the systemd user unit search path" || return
}

# The first file in a directory the user manager loads units from that
# changes the unit: a drop-in (<unit>.d/*.conf, and service.d/*.conf, which
# applies to every service; a unit name without a dash has no other prefix
# drop-ins) or an entry in a dependency directory (<unit>.wants/,
# .requires/ and .upholds/, systemd.unit(5)). With "unit", a unit file of
# its name too.
unit_file_in_search_path() {
  local with_unit=${1-} listing="" directory="" path=""
  local -a directories=() paths=()
  listing="$(unit_path)" || return
  mapfile -t directories <<<"$listing"
  for directory in "${directories[@]}"; do
    paths=()
    if [[ $with_unit == unit ]]; then
      paths+=("$directory/$service_name")
    fi
    for path in "${paths[@]}" "$directory/$service_name.d"/*.conf "$directory/service.d"/*.conf \
      "$directory/$service_name".{wants,requires,upholds}/*; do
      if [[ -e $path || -L $path ]]; then
        printf '%s\n' "$path"
        return 0
      fi
    done
  done
}

# The file that keeps a missing Syncthing from being installed: a leftover
# command link, or a unit file, drop-in or dependency entry for the unit
# (never replaced or enabled by the install).
blocking_file() {
  if [[ -e $bin_link || -L $bin_link ]]; then
    printf '%s\n' "$bin_link"
    return 0
  fi
  unit_file_in_search_path unit
}

detect_status() {
  local executable="" executable_path="" blocking="" lock=""
  local flatpak_id="com.github.zocker_160.SyncThingy"
  local label="Not installed" state="missing" running=""

  require_command flock
  lock="$(lock_file)"

  executable="$(command -v syncthing 2>/dev/null || true)"
  if [[ -n $executable ]]; then
    executable_path="$(readlink -f -- "$executable" 2>/dev/null || true)"
    [[ -n $executable_path ]] || executable_path="$executable"
  elif command -v flatpak >/dev/null 2>&1 \
    && timeout 3s flatpak info "$flatpak_id" >/dev/null 2>&1; then
    executable_path="$flatpak_id (Flatpak)"
  fi

  if [[ -n $executable_path ]]; then
    state="existing"
    label="Existing installation found: working"
  else
    blocking="$(blocking_file)" || return
    if [[ -n $blocking ]]; then
      state="incomplete"
      label="Incomplete installation: non-working"
    fi
  fi

  running="$(operation_running "$lock")" || return
  jq -n \
    --arg state "$state" \
    --arg label "$label" \
    --arg executable "$executable_path" \
    --arg blocking "$blocking" \
    --argjson operationRunning "$running" \
    '{
      state: $state,
      label: $label,
      executable: $executable,
      blocking: $blocking,
      operationRunning: $operationRunning
    }'
}

ensure_initial_install() {
  local status="" state="" blocking=""
  status="$(detect_status)" || return
  state="$(jq -r '.state' <<<"$status")" || return
  blocking="$(jq -r '.blocking' <<<"$status")" || return
  if [[ -n $blocking ]]; then
    fail "Syncthing must be absent before installing it (state: $state). Inspect $blocking. If this customization is intentional, set up Syncthing manually."
    return
  fi
  [[ $state == missing ]] || fail \
    "Syncthing must be absent before installing it (state: $state)"
}

# What the user manager loaded for the unit: the package's own unit file
# under its own name only (an alias brings its own drop-ins and dependency
# directories), with no drop-in and not generated, unchanged on disk since
# it was loaded, and no drop-in or dependency entry in its search path.
# Anything else is a customization the install does not enable or start.
# (systemctl show merges dependencies from the unit file, default
# dependencies and the dependency directories without naming the source, so
# the directories themselves are checked.) With "pinned", default.target
# must also want the loaded unit: the manager keeps a unit that another
# loaded unit references in memory (systemd.unit(5), CollectMode=), so
# until the next daemon-reload a start runs this checked definition and
# does not load the files again. $2 starts each message.
verify_loaded_unit() {
  local phase=$1 outcome=$2 show="" line="" load="" fragment="" dropins="" source="" names=""
  local stale="" wanted_by="" active="" sub="" owner="" added=""
  show="$(systemctl --user show "$service_name" --property=LoadState \
    --property=FragmentPath --property=DropInPaths --property=SourcePath \
    --property=Names --property=NeedDaemonReload --property=WantedBy --property=ActiveState --property=SubState)" \
    || fail "$outcome: could not inspect $service_name" || return
  while IFS= read -r line; do
    case $line in
      LoadState=*) load="${line#*=}" ;;
      FragmentPath=*) fragment="${line#*=}" ;;
      DropInPaths=*) dropins="${line#*=}" ;;
      SourcePath=*) source="${line#*=}" ;;
      Names=*) names="${line#*=}" ;;
      NeedDaemonReload=*) stale="${line#*=}" ;;
      WantedBy=*) wanted_by="${line#*=}" ;;
      ActiveState=*) active="${line#*=}" ;;
      SubState=*) sub="${line#*=}" ;;
    esac
  done <<<"$show"
  [[ -z $dropins ]] || fail "$outcome: these drop-ins change it: $dropins" || return
  [[ -z $source ]] || fail "$outcome: it is generated from $source" || return
  [[ $load == loaded ]] || fail \
    "$outcome: its load state is ${load:-unknown}${fragment:+ ($fragment)}" || return
  [[ $fragment == "$package_unit" ]] || fail \
    "$outcome: it loads from ${fragment:-no file}, not from $package_unit" || return
  [[ $names == "$service_name" ]] || fail \
    "$outcome: other unit names lead to it: ${names:-none}" || return
  [[ $stale == no ]] || fail \
    "$outcome: its files changed on disk after systemd loaded it" || return
  if [[ $phase != unpinned && " $wanted_by " != *" default.target "* ]]; then
    fail "$outcome: default.target does not want it (wanted by: ${wanted_by:-nothing})"
    return
  fi
  owner="$(pacman -Qqo "$package_unit" 2>/dev/null)" || owner=""
  [[ $owner == syncthing ]] || fail \
    "$outcome: $package_unit does not belong to the syncthing package" || return
  if [[ $phase == running && "$active/$sub" != active/running ]]; then
    fail "$outcome: service state is ${active:-unknown}/${sub:-unknown}"
    return
  fi
  added="$(unit_file_in_search_path)" || fail "$outcome: could not verify the user unit search path" || return
  [[ -z $added ]] || fail "$outcome: $added changes it" || return
}

install_package() {
  ensure_initial_install
  require_command omarchy
  require_command pacman

  step "Installing the official Arch package through Omarchy"
  omarchy pkg add syncthing
  step "Checking the Syncthing user service"
  systemctl --user daemon-reload
  verify_loaded_unit unpinned "$service_name was not enabled"
  step "Enabling the Syncthing user service for this session"
  # Enable reads the unit files again, so it doesn't start anything (no
  # --now): the start below runs only after the unit it will start is
  # checked. The runtime entry ($XDG_RUNTIME_DIR, gone after logout or
  # reboot) is loaded by the reload and keeps the unit loaded from here
  # on; a failed check leaves nothing that starts at a later login.
  systemctl --user enable --runtime --no-reload "$service_name"
  systemctl --user daemon-reload
  step "Checking the Syncthing user service again"
  verify_loaded_unit pinned "$service_name was not started. Its enable link is session-only; later logins are unchanged"
  step "Starting the Syncthing user service"
  systemctl --user start "$service_name"
  # Only this user's processes (or root) can reload the manager in between;
  # report such a change and leave the running service to the user.
  verify_loaded_unit running \
    "$service_name was started for this session, but not enabled for later logins: it changed after the check"
  step "Enabling the Syncthing user service for later logins"
  # Reads the unit files again and starts nothing; it adds the entry that
  # starts Syncthing at the next login.
  systemctl --user enable --no-reload "$service_name"
  verify_loaded_unit running "$service_name was started and enabled, but it changed after the check"
}

run_and_prompt() {
  local action="$1" result=0 lock="" lock_fd=""
  shift

  require_command flock
  lock="$(lock_file)"
  exec {lock_fd}>>"$lock"
  # A status check holds a shared lock for a moment; wait that out.
  flock --exclusive --wait 2 "$lock_fd" \
    || fail "Another Syncthing operation is already running"

  printf 'Syncthing for Omarchy\n'
  printf '%s\n' '----------------------'
  set +e
  (
    set -Eeuo pipefail
    case "$action" in
      install-package) install_package ;;
      *) fail "Unknown operation: $action" ;;
    esac
    # The commands don't get the lock's descriptor, so a daemon one of them
    # leaves behind can't keep the lock after this run ends.
  ) {lock_fd}>&-
  result=$?
  set -e

  if ((result == 0)); then
    printf '\nDone. The Syncthing operation completed successfully.\n'
  else
    printf '\nThe operation failed. Review the error above.\n' >&2
  fi
  printf 'Press Enter to close this terminal. '
  IFS= read -r _
  return "$result"
}

launch_terminal() {
  local action="$1"
  shift
  lock_file >/dev/null
  require_command uwsm-app
  require_command xdg-terminal-exec
  exec uwsm-app -- xdg-terminal-exec --title="Syncthing setup" -- \
    bash "$script_path" run "$action" "$@"
}

main() {
  case "${1:-status}" in
    status) detect_status ;;
    install) launch_terminal install-package ;;
    run)
      shift
      run_and_prompt "$@"
      ;;
    *)
      fail "usage: ${0##*/} {status|install}"
      return 2
      ;;
  esac
}

main "$@"
