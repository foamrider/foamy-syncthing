# Foamy Syncthing: notes for coding agents

An Omarchy shell plugin (QML) with one bundled native helper,
`foamy-syncthing-helper` (Rust, `native/`). README.md describes the plugin,
DEVELOPMENT.md the layout and the build; this file is the short list of
rules a change must keep.

## The native core is our Rust port of Syncshell

- `foamy-syncthing-helper stream` is a port of the Go core of Syncshell
  (https://github.com/omarchy-QOL/syncshell, MIT, by IlyaZar) at commit
  `7318f1404e765f274df3d079e35d0ad32b5c1701` (v0.1.9). Keep the credit in
  `LICENSE-SYNCSHELL`, README "Native core" and the crate documentation.
- Nothing tracks upstream. A Syncshell fix is carried over by hand
  (DEVELOPMENT.md, "Porting an upstream Syncshell fix by hand"), and only
  for what the panel uses.
- `foamy-syncthing-helper conflicts` is the conflict scan: roots on stdin
  only, never in argv or diagnostics; it starts no programs.
- `foamy-syncthing-helper pick-folder` is the folder chooser: one
  xdg-desktop-portal `OpenFile` request (`directory: true`) on the session
  bus, the same `native/src/portal.rs` and `dbus.rs` as foamy-github (from
  foamy-lock's studio). Never run it against the real session bus in tests:
  it opens a dialog on the user's screen. The unit tests use a fake bus.

## Rules for changing the core

- **Protocol v2 stays compatible** with `service/CoreProcess.qml`,
  `service/Facade.js` and `models/*.js`: the frame types (`hello`,
  `snapshot`, `result`, `end`, `fatal`), field names, `null` for empty
  lists, strictly increasing revisions, the 8 MiB line bound, strict
  requests. Add fields only in a backwards-compatible way, together with the
  QML/JS that reads them.
- **The API key never leaves the process**: not in argv, the environment,
  stdout, stderr, snapshots, errors, logs or `Debug` output; it goes only
  into the `X-API-Key` header of authenticated requests to the selected
  endpoint (never on `/rest/noauth/health`, never across a cross-origin
  redirect). With TLS on, the GUI certificate stays pinned; `--insecure-tls`
  stays limited to an explicit HTTPS endpoint. Over plain HTTP, a
  connection carries a request only after the listener check
  (`native/src/core/listener.rs`) passed. TCP, any address: the connection
  stays on this host; its server-side row names the table (`tcp` or
  `tcp6`) whose listeners decide (a v4-mapped wildcard takes IPv4 too;
  for an IPv4 peer the v4-mapped listeners of `tcp6` count in `tcp`);
  that row is open, and it and those listeners belong to this user or
  root, are the same sockets in the same form before and after the
  connect, and are held by the verified lock owner while that process
  lives, in both checks. Both tables must be read in both checks; a check
  that ends late is a timeout. Read each table once per check, at most 2 MiB plus
  one byte and 16384 entries, 16 listeners, 4096 descriptors, 8 resolved
  addresses, within the dial deadline; anything else is no proof, so a
  remote Syncthing needs HTTPS. Unix socket: the `SO_PEERCRED` uid is this
  user's or root's, and the pid is the verified lock owner's while it
  lives. Rows of one table with the same address pair are one socket
  (the kernel repeats rows); check each row's user. A new owner, an
  `unverified` dial (also after a second stale proof) or a late check that
  found a refusal retires every kept connection; compare the generation under its lock as the request is
  written, and dial again for any method when it changed. Publish the
  newest observation of the connection. `unverified` is not evidence of another daemon: it never
  latches the lifecycle as external.
- **Lifecycle**: inspect only the `--lifecycle-authorized` user unit. Read
  `LoadState`, `ActiveState`, `UnitFileState`, `FragmentPath`, `MainPID` and
  `InvocationID` with `systemctl --user show` to identify its state and
  recheck it after a match. Read the unit's `ExecStart`, `Environment`,
  `EnvironmentFiles` and `UnsetEnvironment` with `busctl --user get-property`
  to preserve argument boundaries and reject indirect directory settings.
- For a running unit, pin its same-user `/proc/<MainPID>` directory, match
  `exe` and `cmdline` to the installed executable and unit argv, then read
  `environ` for the invocation ID and directory variables. Read at most
  64 KiB per proc file plus one overflow byte. For a stopped unit's default
  path, read the user manager's `Environment` over the bus and overlay the
  unit's values. Run the matching `syncthing paths` with a cleared
  environment containing only `HOME`, `XDG_CONFIG_HOME`, `XDG_STATE_HOME`,
  `XDG_DATA_HOME`, `STCONFDIR`, `STHOMEDIR` and `STDATADIR` as applicable.
  Keep environment contents out of diagnostics and deny control on uncertainty.
- Verify the running daemon's default config with authenticated
  `/rest/system/paths`. Use `/proc/locks` (512 KiB) to find up to 16
  candidate owners. Inspect descriptors only in the pinned MainPID or its
  same-user direct child with the same executable. Match the lock's device
  and inode to `fd/<n>` and verify the owner's exclusive whole-file flock
  in `fdinfo/<n>`. Bound each search to 4096 entries and eight 64 KiB
  fdinfo reads. During a transport outage, recheck the verified invocation,
  process start time, descriptor and pinned inode. Discard evidence on a
  conflicting device, path, authorization failure or invalid response.
- Confirm the matched running invocation after Start and an inspected
  inactive state after Stop.
- Run only `systemctl --user start|stop <unit>` for a matched, authorized
  action. Test with the fake manager and owned process in
  `tests/core_harness.py`; never act on the real user service.
- Keep every bound (timeouts, output caps, list limits, string lengths) on
  purpose; no async runtime; same system tools with the same argv.
- **Binaries come only from the plugin's build tool** (`kit/native/`), never by hand:
  `kit/native/build-native.sh . --test`, `kit/native/build-native.sh .`,
  `kit/native/build-native.sh . --verify` (byte-identical rebuild). Commit
  `bin/x86_64/…`, `bin/aarch64/…` and `native/native.pin` with the source
  change. Never write a Cargo `target/` inside the plugin
  (`CARGO_TARGET_DIR=~/.cache/foamy-native/foamy-syncthing`).
- Never touch a real Syncthing, its `config.xml` or its API key in tests
  or by hand: use `tests/fake_syncthing.py`, or a throwaway
  `syncthing serve --home <tmp> --no-browser --gui-address=127.0.0.1:<port>`.
- `kit/` holds foamy-kit copies: change foamy-kit and run its `sync.sh`.

## Tests

Run `tests/validate.sh` (after `mise install`) before calling a change
ready; `tests/validate.sh --ci` is what CI runs. Besides the linters it runs
`bash tests/kit-check.sh`, `$FOAMY_KIT/check.sh .` and
`omarchy plugin validate .`, and it ends with `tests/suite.sh`, which runs
these:

```sh
export FOAMY_KIT=~/GitHub/Personal/foamy-kit   # or the foamy-kit checkout in use
node --test tests/*.test.js tests/*.test.cjs
python3 -I -m unittest discover -s tests -p 'test_*.py'
# the aarch64 build (qemu binfmt), only the files that run the helper:
for file in test_stream.py test_conflicts.py test_pick_folder.py; do
  FOAMY_HELPER='["bin/aarch64/foamy-syncthing-helper"]' python3 -I -m unittest discover -s tests -p "$file"
done
python3 tests/runtime.py
python3 "$FOAMY_KIT"/preview/i18n_runtime.py .
```

`tests/test_stream.py` is the core's black-box contract (fake Syncthing,
fake `systemctl` and `busctl`); `tests/test_conflicts.py` the scan's;
`tests/test_pick_folder.py` the folder chooser's (a private `dbus-daemon`,
never the session bus); `tests/test_install_script.py` the install
script's (fake `omarchy`, `systemctl`, `busctl`, `pacman` and `uwsm-app`).

The install script checks the user manager's whole `UnitPath` (from
`busctl`) for a `syncthing.service` file, drop-in or dependency entry
(`.wants/`, `.requires/`, `.upholds/`) before the package install. After
`daemon-reload` it enables the unit only when `systemctl --user show`
reports the package's own fragment, no drop-in, no source path and no other
name, with `NeedDaemonReload=no`, and the search path holds no drop-in or
dependency entry. `enable` (never `--now`) reads the unit files again, so
it first runs `enable --runtime` and, after a second `daemon-reload`, the
same check, and also that `WantedBy` lists `default.target` (the reference
keeps the checked unit loaded), before a separate `start`. Only when the
check after the start passes does a persistent `enable` follow, checked
once more; a failed check only reports. Keep these checks when you change it.

<!-- foamy-kit review: begin; managed by foamy-kit sync.sh, edit outside this block -->
## Code review

Follow [REVIEW.md](REVIEW.md) when reviewing or preparing a change. It is the
shared Foamy review standard, synced from foamy-kit. The rest of this file
adds repository-specific rules.

Before you add or change a test, read its section 6, "Test the behavior": a
test must fail when something a user or another component relies on breaks,
and you must have seen it fail.
<!-- foamy-kit review: end -->
