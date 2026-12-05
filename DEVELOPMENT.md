# Development

Targets Omarchy 4.5 and 4.6, with runtime feature detection.

## Layout

| Path | What |
|---|---|
| `Service.qml` | The `service` entry point: one per shell. Owns the native core, the install probe and the conflict scan; registers itself in `ServiceRegistry` |
| `service/` | `CoreProcess.qml` (JSON-lines protocol v2, restart backoff), `PackageController.qml` (install probe/terminal), `Facade.js` (snapshot projection) |
| `Panel.qml` | The bar widget, one per bar (per monitor on 4.5). A `FoamyMember` leader feeds the service its settings and owns the `foamy.syncthing` IPC target |
| `ui/` | `SyncthingView.qml` (lazy popup body), `AddFolderForm.qml`, `UnlinkDialog.qml`, `SyncthingProgress.qml` |
| `models/` | Pure JS: `PanelModel.js` (folder rows, summary, formatting), `OverviewModel.js` (tab rows), `Keyed.js` (in-place ListModel sync) |
| `scripts/` | `syncthing-install.sh` |
| `kit/` | foamy-kit copies. Never edit them here: change foamy-kit and run its `sync.sh` (`tests/kit-check.sh` fails on local edits) |
| `native/` | The Rust helper `foamy-syncthing-helper` (`conflicts`, `stream`, the Syncshell core port, and `pick-folder`, the xdg-desktop-portal folder chooser); its contract is the doc comment in `src/main.rs`; `native.pin` is written by the build tool |
| `bin/<arch>/` | The built helper for x86_64 and aarch64 (never edited by hand) |
| `Cargo.toml`, `Cargo.lock`, `rust-toolchain.toml` | The Cargo workspace, its lock file and the kit's pinned toolchain |
| `preview/Preview.qml` | Mock states for foamy-kit's preview harness (not loaded at runtime) |

## Rules

- Follow foamy-kit's DESIGN.md: kit components, `FoamyStyle`/`FoamyPalette`/
  `FoamyMotion` tokens, qualified `Commons.Color`, one keyboard cursor, lazy
  popup body. `foamy-kit/check.sh .` lints this.
- Strings: English keys in `i18n/en.json` with Norwegian in `i18n/no.json`;
  counts through `FoamyI18n.tn` (plural entries), decimals through
  `FoamyI18n.number`. Pass names and paths as `{name}` values, never as keys.
- Never store user paths, API keys, Syncthing configuration or machine
  preferences in the repository. Settings go through `FoamyPrefsQueue`;
  the settings page state through `FoamySettingsState`.
- Keep conflict-scan roots on stdin, never in arguments or diagnostics; the
  scanner launches no children, follows root links only, ignores
  `.stversions`/`.stfolder`, and returns index-aligned booleans.
- Nothing polls for the UI while the popup is closed; the install probe runs
  only while Syncthing is offline; the conflict scan runs on folder-set
  changes and the 5-minute timer.
- Credential delivery is independent of lifecycle authorization. For plain
  HTTP, `syncthing paths` supplies the selected default config and database
  directory. An explicit config may use its adjacent lock. For split
  directories, the daemon's launch arguments or Syncthing directory variables
  must associate the selected config with the data directory. A conflicting
  launch path prevents credential delivery even when the lock hint matches.
  An explicit URL without a config requires the discovered default config and
  lock together. For a default launch, run the installed `syncthing paths`
  with the lock owner's allowlisted directory environment within the dial
  deadline. Resolve at most once per dial. Reuse the result for a verified
  live owner with the same launch environment and lock. A cold lookup with
  competing config files cannot establish which one the daemon opened.
- The transport reads at most 512 KiB of `/proc/locks` and tries the expected
  inode first. It checks up to 256 process entries and inspects descriptors of
  up to 16 same-user processes running the installed executable. The matching
  descriptor's fdinfo must report the exclusive whole-file flock. TCP also
  requires the listeners across the dial and the accepted socket for the exact
  connection. The helper waits up to the dial deadline for accept to publish the
  socket inode and descriptor, with up to 250 ms between checks. Unix peer credentials must name
  the same PID. Each write rechecks the executable, process, lock and
  recorded socket descriptors. Key-free health uses a separate pool.
  A departed lifecycle owner is discarded before comparing device IDs.
- Plain HTTP: the transport (`native/src/core/http.rs`) asks the listener
  check (`listener.rs`) before and after each TCP connect and writes nothing
  unless the connection stays on this host and the table whose listener
  took it (found by the connection's open server-side row) showed the
  same proven sockets both times, in the same form (base or strong); a
  change of form is no proof and dials once more. The kernel can repeat
  a row while the table grows: rows of one table with the same address
  pair must agree on the accepted inode for credential delivery. Each row's
  user is checked. Rows in both tables are
  ambiguous. On a Unix socket it checks the peer credentials once
  connected. A check that ends after the dial deadline is a timeout,
  whatever it found; one that found a refusal first (`RefusedLate`) also
  retires the kept connections. The session hands the
  check the verified lock owner after each committed probe; a revocation
  keeps that owner until its process exits. A new owner, or a dial that
  ends `Unverified` (a failed proof, or a second stale one), starts a new
  generation and closes the kept
  connections; one handed out before is not written to (checked under
  the generation's lock at the write) and the request dials again, for
  every method. The published connection state follows the newest
  observation: the event loop emits an `unverified` failure before its
  refresh (`Session::report_failure`, also while a lifecycle action holds
  the refresh state, unless that action published since: the count is
  compared under the state lock), and `protocol.rs` writes event snapshots
  as they come, also during a request; an action whose request fails the
  check reports it the same way before its result; a refresh that began
  before a reported failure does not publish an online state; a failure
  of another kind replaces it, a repeat changes nothing, and the next
  good poll refreshes. The dial deadline bounds the table reads and
  descriptor scans (`Late`). Tests feed tables, credentials, stalls and
  the moment of an owner change through the check's `Source` (and
  `Transport::before_next_write`); test folders come from `scratch()`,
  never a removed and recreated name; the
  black-box tests give the fixture worker its listener and the accepted TCP
  descriptors for the lifetime of the HTTP fixture's handlers.
- Keep a test's descriptors few and close-on-exec: other tests count the
  descriptors of this process and of the children they spawn.
- To confirm an external daemon after a verified worker exits, also check
  the authorized monitor's pinned `task/<tid>/status` and `children` records.
  Check at most 128 threads, with 8 KiB for each status and 32 bytes for
  each child list. Check before and after the authenticated reply. A live
  child, monitor activity, or an incomplete read leaves ownership unresolved.
- Don't unlink a user's real folder to test removal: the tests exercise the
  native pause/forget contract with `tests/fake-core.py` (the service
  scene of `tests/runtime.py`) and the fake Syncthing in
  `tests/fake_syncthing.py`.

## Native helper

`foamy-syncthing-helper` is our Rust port of Syncshell's Go core (commit
`7318f1404e765f274df3d079e35d0ad32b5c1701`, v0.1.9) plus the conflict scan.
Nothing tracks upstream automatically; see `AGENTS.md` for the rules
(protocol v2 stays compatible with `service/CoreProcess.qml`, the API key
never leaves the process, binaries only from the plugin's build tool, `kit/native/`).

Rebuild (developers only; needs rustup with Rust 1.99.1, both musl targets,
`file`, and qemu-user binfmt to test the aarch64 build), from the plugin root:

```sh
export CARGO_TARGET_DIR=~/.cache/foamy-native/foamy-syncthing   # never inside the plugin
kit/native/build-native.sh . --test      # cargo fmt --check, clippy -D warnings, cargo test
kit/native/build-native.sh .             # both arches into bin/<arch>/, writes native/native.pin and THIRD_PARTY_NOTICES.md
kit/native/build-native.sh . --verify    # clean rebuild, byte compare
python3 -I -m unittest discover -s tests -p 'test_*.py'
FOAMY_HELPER='["bin/aarch64/foamy-syncthing-helper"]' python3 -I -m unittest discover -s tests -p 'test_*.py'
bash tests/kit-check.sh
```

Format only this crate (`cargo fmt -p foamy-syncthing-helper`, never
`--all`). After a dependency change run `cargo update -p <crate>`, then run
`kit/native/build-native.sh .` so the binaries, `native/native.pin` and
`THIRD_PARTY_NOTICES.md` are regenerated together.

Porting an upstream Syncshell fix by hand:

1. Read the upstream `core/` change. The Rust modules keep Syncshell's
   names: `internal/session` is `native/src/core/session.rs`, `actions.rs`,
   `activity.rs` and `events.rs`; `internal/syncthing` is `client.rs`,
   `discovery.rs`, `http.rs` and `tls.rs`; `internal/systemduser` is
   `systemd.rs`; `internal/protocol` is `protocol.rs`; Go standard-library
   behaviour the core depends on is in `gocompat.rs`.
2. Port only what the panel uses. A new protocol field or action needs a
   matching change in `service/CoreProcess.qml`, `service/Facade.js` or
   `models/*.js` and stays backwards compatible within protocol v2.
3. Add a case to `tests/test_stream.py` (black-box, fake Syncthing) and,
   for parsing or bounds, a cargo unit test; run the commands above.
4. Against a throwaway Syncthing (`syncthing generate --home <tmp>` and
   `syncthing serve --home <tmp> --no-browser --gui-address=127.0.0.1:<port>`,
   discovery, relays and NAT off, a fake `systemctl` and `busctl` on
   `PATH`), with TLS on and off, compare the snapshots and action results
   with the previous build. Never use your own Syncthing or its
   configuration.
5. Rebuild, then update README "Native core", the CHANGELOG and, when the
   upstream license text changes, `LICENSE-SYNCSHELL`.

## Tests

See README "Validate". `tests/runtime.py` and the kit's `preview/i18n_runtime.py`
load the real QML offscreen in temporary directories; set `FOAMY_KIT` if foamy-kit
isn't at `~/GitHub/Personal/foamy-kit`. They run on Omarchy 4.5, the installed
shell (`FOAMY_HOST_45` picks another 4.5 tree). Screenshots:
`FOAMY_HOST_45=/usr/share/omarchy/shell foamy-kit/preview/render.py . --host 4.5`.
