# Working on Foamy Syncthing

- Preserve protocol v2 between `native/`, `service/CoreProcess.qml` and the
  view models. Keep revisions increasing, preserve null lists, and enforce the
  8 MiB frame limit. Test changes against the fake core and Syncthing server.
- Keep the API key inside the helper. Authenticate only to the verified endpoint.
  Read the [transport and lifecycle rules](DEVELOPMENT.md#rules) before changing
  HTTP, TLS, lock-owner checks, or user-unit authorization.
- Test lifecycle and install changes with the fake manager in `tests/`. The
  install path must verify the package unit before enabling or starting it.
  Exercise the folder chooser only on a private bus.
- Keep conflict-scan roots on stdin. The scanner launches no child processes.
- Port Syncshell changes by hand. Keep the upstream credit and follow the
  [native helper workflow](DEVELOPMENT.md#native-helper) for builds and pins.
- Run `tests/validate.sh`. Use the [validation guide](README.md#validate)
  for offscreen tests, the fake services and cross-architecture checks.

<!-- foamy-kit review: begin; managed by foamy-kit sync.sh, edit outside this block -->
## Code review

Follow [REVIEW.md](REVIEW.md) when reviewing or preparing a change. It is the
shared Foamy review standard, synced from foamy-kit. The rest of this file
adds repository-specific rules.

Before you add or change a test, read its section 6, "Test the behavior": a
test must fail when something a user or another component relies on breaks,
and you must have seen it fail.
<!-- foamy-kit review: end -->
