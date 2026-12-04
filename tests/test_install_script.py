"""scripts/syncthing-install.sh against fake commands in a temporary HOME:
the operation lock, its runtime directory, the blocking-file report over the
user manager's unit search path, the check of the loaded unit before it is
enabled, the refusal to replace an existing Syncthing and the setup
terminal's argv.

Nothing here installs anything or opens a terminal: `omarchy`, `systemctl`,
`busctl`, `pacman` and `uwsm-app` are logging fakes, and PATH holds only them
and the few real tools the script needs (so no real Syncthing is found). The
fake manager's unit search path lists directories in the temporary tree."""

import json
import os
from pathlib import Path
import signal
import subprocess
import tempfile
import time
import unittest

ROOT = Path(__file__).resolve().parents[1]
SCRIPT = ROOT / "scripts/syncthing-install.sh"
TOOLS = ("bash", "jq", "flock", "readlink", "timeout")
FAKE = """#!/usr/bin/bash
printf '%s\\n' "${0##*/} $*" >> "$TEST_LOG"
case "${0##*/}" in
  omarchy)
    if [ -n "${TEST_DAEMON:-}" ]; then
      /usr/bin/sleep 30 </dev/null >/dev/null 2>&1 &
      echo $! > "$TEST_DAEMON"
    fi
    while [ -e "$TEST_GATE" ]; do /usr/bin/sleep 0.05; done
    ;;
  busctl)
    # The manager's UnitPath property as busctl --json=short prints it.
    [ -z "${TEST_BUSCTL_FAIL:-}" ] || exit 1
    /usr/bin/cat "$TEST_UNIT_PATH"
    ;;
  pacman)
    printf '%s\\n' "${TEST_PACMAN_OWNER-syncthing}"
    ;;
  systemctl)
    # What the manager loaded for the unit (systemctl --user show).
    if [ "$2" = show ]; then /usr/bin/cat "$TEST_SHOW"; fi
    # A change that lands while the unit is enabled and started.
    if [ "$2" = enable ]; then
      [ -z "${TEST_SHOW_AFTER_ENABLE:-}" ] || /usr/bin/cp "$TEST_SHOW_AFTER_ENABLE" "$TEST_SHOW"
      if [ -n "${TEST_ADD_ON_ENABLE:-}" ]; then
        /usr/bin/mkdir -p "${TEST_ADD_ON_ENABLE%/*}"
        /usr/bin/ln -s /usr/lib/systemd/user/helper.service "$TEST_ADD_ON_ENABLE"
      fi
    fi
    ;;
esac
"""
# systemctl --user show after the package install: its own unit, nothing else.
PACKAGE_UNIT = "/usr/lib/systemd/user/syncthing.service"
LOADED = {
    "LoadState": "loaded",
    "FragmentPath": PACKAGE_UNIT,
    "DropInPaths": "",
    "SourcePath": "",
    "Names": "syncthing.service",
}
SHOW = (
    "systemctl --user show syncthing.service --property=LoadState --property=FragmentPath "
    "--property=DropInPaths --property=SourcePath --property=Names"
)
ENABLE = "systemctl --user enable --now --no-reload syncthing.service"


def wait_until(condition, timeout=10):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if condition():
            return True
        time.sleep(0.02)
    return False


class InstallScriptTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.base = Path(temporary.name)
        self.home = self.base / "home"
        self.home.mkdir()
        self.runtime = self.base / "runtime"
        self.runtime.mkdir(mode=0o700)
        self.bin = self.base / "bin"
        self.bin.mkdir()
        for tool in TOOLS:
            (self.bin / tool).symlink_to(Path("/usr/bin") / tool)
        for name in ("omarchy", "systemctl", "busctl", "pacman", "uwsm-app", "xdg-terminal-exec"):
            (self.bin / name).write_text(FAKE)
            (self.bin / name).chmod(0o755)
        self.log = self.base / "calls.log"
        self.log.touch()
        self.gate = self.base / "gate"
        # The user manager's search path, in systemd's order, with the
        # system directories under a stand-in root.
        system = self.base / "system"
        self.unit_dirs = [
            self.home / ".config/systemd/user.control",
            self.runtime / "systemd/user.control",
            self.runtime / "systemd/transient",
            self.runtime / "systemd/generator.early",
            self.home / ".config/systemd/user",
            system / "etc/systemd/user",
            self.runtime / "systemd/user",
            system / "run/systemd/user",
            self.runtime / "systemd/generator",
            self.home / ".local/share/systemd/user",
            system / "usr/share/systemd/user",
            system / "usr/local/lib/systemd/user",
            system / "usr/lib/systemd/user",
            self.runtime / "systemd/generator.late",
        ]
        self.unit_path = self.base / "unit-path.json"
        self.unit_path.write_text(json.dumps({"type": "as", "data": [str(d) for d in self.unit_dirs]}))
        self.show = self.base / "show.txt"
        self.loaded(**LOADED)
        self.env = {
            "HOME": str(self.home),
            "PATH": str(self.bin),
            "XDG_RUNTIME_DIR": str(self.runtime),
            "TEST_LOG": str(self.log),
            "TEST_GATE": str(self.gate),
            "TEST_UNIT_PATH": str(self.unit_path),
            "TEST_SHOW": str(self.show),
            "LANG": "C.UTF-8",
        }
        self.processes = []

    def tearDown(self):
        for process in self.processes:
            if process.poll() is None:
                os.killpg(process.pid, signal.SIGKILL)
                process.wait()

    def calls(self):
        return self.log.read_text().splitlines()

    def loaded(self, path=None, **properties):
        """What the fake manager shows for the unit after daemon-reload (in
        `path`, what it shows once the unit is enabled)."""
        (path or self.show).write_text("".join(f"{key}={value}\n" for key, value in properties.items()))

    def script(self, *args, env=None, stdin=""):
        return subprocess.run(
            ["/usr/bin/bash", str(SCRIPT), *args],
            env=env or self.env,
            input=stdin,
            capture_output=True,
            text=True,
            timeout=20,
            cwd=self.base,
        )

    def status(self, env=None):
        result = self.script("status", env=env)
        self.assertEqual(result.returncode, 0, result.stderr)
        return json.loads(result.stdout)

    def start_run(self, **extra):
        self.gate.touch()
        process = subprocess.Popen(
            ["/usr/bin/bash", str(SCRIPT), "run", "install-package"],
            env=dict(self.env, **extra),
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            start_new_session=True,
            cwd=self.base,
        )
        self.processes.append(process)
        self.assertTrue(wait_until(lambda: "omarchy pkg add syncthing" in self.calls()), self.calls())
        return process

    def finish(self, process):
        self.gate.unlink()
        self.assertTrue(wait_until(lambda: ENABLE in self.calls()))
        output, error = process.communicate("\n", timeout=20)
        self.assertEqual(process.returncode, 0, error)
        self.assertIn("completed successfully", output)

    def test_without_a_runtime_directory_nothing_runs(self):
        for value in (None, "", "relative/dir", str(self.base / "missing")):
            env = dict(self.env)
            if value is None:
                del env["XDG_RUNTIME_DIR"]
            else:
                env["XDG_RUNTIME_DIR"] = value
            with self.subTest(XDG_RUNTIME_DIR=value):
                for args in (["status"], ["install"], ["run", "install-package"]):
                    result = self.script(*args, env=env, stdin="\n")
                    self.assertNotEqual(result.returncode, 0, args)
                    self.assertIn("XDG_RUNTIME_DIR is not set to a directory", result.stderr, args)
                self.assertEqual(self.calls(), [])

    def test_a_run_holds_the_lock_until_it_ends_and_leaves_no_marker(self):
        self.assertFalse(self.status()["operationRunning"])
        run = self.start_run()
        self.assertTrue(self.status()["operationRunning"])
        second = self.script("run", "install-package", stdin="\n")
        self.assertEqual(second.returncode, 1)
        self.assertIn("Another Syncthing operation is already running", second.stderr)
        self.assertEqual(self.calls().count("omarchy pkg add syncthing"), 1)
        self.finish(run)
        self.assertFalse(self.status()["operationRunning"])
        self.assertEqual(sorted(p.name for p in self.runtime.iterdir()), ["foamy-syncthing-install.lock"])
        # The next run takes the lock again.
        self.log.write_text("")
        self.finish(self.start_run())

    def test_a_killed_run_frees_the_lock(self):
        run = self.start_run()
        os.killpg(run.pid, signal.SIGKILL)
        run.wait()
        self.assertFalse(self.status()["operationRunning"])

    def test_a_process_the_install_leaves_behind_does_not_hold_the_lock(self):
        daemon_file = self.base / "daemon.pid"
        run = self.start_run(TEST_DAEMON=str(daemon_file))
        self.assertTrue(wait_until(daemon_file.exists))
        daemon = int(daemon_file.read_text())
        self.addCleanup(lambda: os.kill(daemon, signal.SIGKILL) if Path(f"/proc/{daemon}").exists() else None)
        self.finish(run)
        self.assertTrue(Path(f"/proc/{daemon}").exists(), "the stand-in daemon outlives the run")
        self.assertFalse(self.status()["operationRunning"])

    def test_status_names_the_file_that_blocks_the_install(self):
        self.assertEqual(self.status()["state"], "missing")
        self.assertEqual(self.status()["blocking"], "")
        unit = self.home / ".config/systemd/user/syncthing.service"
        unit.parent.mkdir(parents=True)
        unit.write_text("[Service]\n")
        status = self.status()
        self.assertEqual((status["state"], status["blocking"]), ("incomplete", str(unit)))
        link = self.home / ".local/bin/syncthing"
        link.parent.mkdir(parents=True)
        link.symlink_to(self.base / "gone")
        status = self.status()
        self.assertEqual((status["state"], status["blocking"]), ("incomplete", str(link)))
        link.unlink()
        # The manager's search path decides, not this script's environment.
        status = self.status(dict(self.env, XDG_CONFIG_HOME=str(self.base / "config")))
        self.assertEqual(status["blocking"], str(unit))
        # The install refuses a blocked state, names the file and changes nothing.
        self.log.write_text("")
        result = self.script("run", "install-package", stdin="\n")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(f"state: incomplete). Remove or move {unit} first.", result.stderr)
        self.assertNotIn("omarchy pkg add syncthing", self.calls())
        self.assertFalse([call for call in self.calls() if call.startswith("systemctl")], self.calls())
        unit.unlink()
        self.assertEqual(self.status()["state"], "missing")

    def test_a_unit_file_drop_in_or_dependency_in_any_unit_directory_blocks_the_install(self):
        kinds = {
            "unit file": "syncthing.service",
            "unit drop-in": "syncthing.service.d/override.conf",
            "drop-in for every service": "service.d/10-defaults.conf",
            "link to a missing unit": "syncthing.service",
            "wanted unit": "syncthing.service.wants/helper.service",
            "required unit": "syncthing.service.requires/helper.service",
            "upheld unit": "syncthing.service.upholds/helper.service",
            "link to a missing wanted unit": "syncthing.service.wants/gone.service",
        }
        for directory in self.unit_dirs:
            for kind, name in kinds.items():
                with self.subTest(directory=str(directory), kind=kind):
                    path = directory / name
                    path.parent.mkdir(parents=True, exist_ok=True)
                    if kind.startswith("link"):
                        path.symlink_to(self.base / "gone.service")
                    else:
                        path.write_text("[Service]\n")
                    self.log.write_text("")
                    status = self.status()
                    self.assertEqual((status["state"], status["blocking"]), ("incomplete", str(path)))
                    result = self.script("run", "install-package", stdin="\n")
                    self.assertNotEqual(result.returncode, 0)
                    self.assertIn(f"Remove or move {path} first.", result.stderr)
                    self.assertNotIn("omarchy pkg add syncthing", self.calls())
                    self.assertNotIn(ENABLE, self.calls())
                    path.unlink()
        # Other files there are not drop-ins: systemd reads only *.conf. Empty
        # dependency directories add nothing.
        notes = self.unit_dirs[4] / "syncthing.service.d/README"
        notes.write_text("notes\n")
        self.assertEqual(self.status()["state"], "missing")
        self.assertEqual(self.status()["blocking"], "")

    def test_a_drop_in_or_dependency_added_during_the_install_keeps_the_unit_disabled(self):
        # The fake manager shows the package's unit alone: the directories decide.
        for name in (
            "syncthing.service.d/override.conf",
            "service.d/10-defaults.conf",
            "syncthing.service.wants/helper.service",
            "syncthing.service.requires/helper.service",
            "syncthing.service.upholds/helper.service",
        ):
            for directory in (self.unit_dirs[4], self.unit_dirs[12]):
                with self.subTest(directory=str(directory), name=name):
                    self.log.write_text("")
                    run = self.start_run()
                    path = directory / name
                    path.parent.mkdir(parents=True, exist_ok=True)
                    path.symlink_to(self.base / "helper.service")
                    self.gate.unlink()
                    output, error = run.communicate("\n", timeout=20)
                    self.assertNotEqual(run.returncode, 0, output)
                    self.assertIn(f"syncthing.service was not enabled: {path} changes it", error)
                    self.assertIn("systemctl --user daemon-reload", self.calls())
                    self.assertNotIn(ENABLE, self.calls())
                    path.unlink()

    def test_without_the_unit_search_path_nothing_is_installed(self):
        for name, env in (
            ("busctl fails", dict(self.env, TEST_BUSCTL_FAIL="1")),
            ("a relative directory", self.env),
            ("a directory with a line break", self.env),
        ):
            with self.subTest(name):
                if name == "a relative directory":
                    self.unit_path.write_text(json.dumps({"type": "as", "data": ["systemd/user"]}))
                if name == "a directory with a line break":
                    self.unit_path.write_text(json.dumps({"type": "as", "data": [str(self.base / "a\nb")]}))
                self.log.write_text("")
                result = self.script("status", env=env)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("Could not read the systemd user unit search path", result.stderr)
                result = self.script("run", "install-package", env=env, stdin="\n")
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("Could not read the systemd user unit search path", result.stderr)
                self.assertNotIn("omarchy pkg add syncthing", self.calls())

    def test_a_clean_install_checks_the_loaded_unit_before_enabling_it(self):
        self.finish(self.start_run())
        calls = self.calls()
        expected = [
            "omarchy pkg add syncthing",
            "systemctl --user daemon-reload",
            SHOW,
            f"pacman -Qqo {PACKAGE_UNIT}",
            ENABLE,
            SHOW,
            f"pacman -Qqo {PACKAGE_UNIT}",
        ]
        self.assertEqual([call for call in calls if call in expected], expected)
        self.assertTrue(calls[0].startswith("busctl --user --json=short get-property"), calls)

    def test_only_the_packages_own_unit_without_drop_ins_is_enabled(self):
        custom = self.home / ".config/systemd/user/syncthing.service"
        dropin = "/etc/systemd/user/syncthing.service.d/override.conf"
        for name, loaded, owner, message in (
            ("a drop-in", dict(LOADED, DropInPaths=dropin), "syncthing", f"these drop-ins change it: {dropin}"),
            (
                "two drop-ins",
                dict(LOADED, DropInPaths=f"{dropin} /run/systemd/user/service.d/x.conf"),
                "syncthing",
                f"{dropin} /run/systemd/user/service.d/x.conf",
            ),
            ("another unit file", dict(LOADED, FragmentPath=str(custom)), "syncthing", f"it loads from {custom}"),
            (
                "a masked unit",
                dict(LOADED, LoadState="masked", FragmentPath="/dev/null"),
                "syncthing",
                "its load state is masked (/dev/null)",
            ),
            (
                "a generated unit",
                dict(LOADED, SourcePath="/etc/fstab"),
                "syncthing",
                "it is generated from /etc/fstab",
            ),
            ("no unit", dict(LOADED, LoadState="not-found", FragmentPath=""), "syncthing", "load state is not-found"),
            (
                "an alias",
                dict(LOADED, Names="syncthing.service sync.service"),
                "syncthing",
                "other unit names lead to it: syncthing.service sync.service",
            ),
            ("a file of another package", LOADED, "other", f"{PACKAGE_UNIT} does not belong to the syncthing package"),
        ):
            with self.subTest(name):
                self.log.write_text("")
                self.loaded(**loaded)
                result = self.script("run", "install-package", env=dict(self.env, TEST_PACMAN_OWNER=owner), stdin="\n")
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("syncthing.service was not enabled", result.stderr)
                self.assertIn(message, result.stderr)
                self.assertIn("systemctl --user daemon-reload", self.calls())
                self.assertFalse([call for call in self.calls() if " enable" in call or " start" in call], self.calls())

    def test_a_change_after_the_check_is_reported_once_the_unit_runs(self):
        after = self.base / "show-after.txt"
        wanted = self.home / ".config/systemd/user/syncthing.service.wants/helper.service"
        dropin = "/etc/systemd/user/syncthing.service.d/override.conf"
        for name, extra, message in (
            (
                "a drop-in systemd loaded",
                {"TEST_SHOW_AFTER_ENABLE": str(after)},
                f"these drop-ins change it: {dropin}",
            ),
            ("a dependency entry", {"TEST_ADD_ON_ENABLE": str(wanted)}, f"{wanted} changes it"),
        ):
            with self.subTest(name):
                self.log.write_text("")
                self.loaded(**LOADED)
                self.loaded(after, **dict(LOADED, DropInPaths=dropin))
                result = self.script("run", "install-package", env=dict(self.env, **extra), stdin="\n")
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(
                    f"syncthing.service was enabled and started, but it changed after the check: {message}",
                    result.stderr,
                )
                calls = self.calls()
                self.assertEqual(calls.count(SHOW), 2, calls)
                self.assertIn(ENABLE, calls)
                # The user decides about the running unit.
                self.assertFalse([c for c in calls if " stop" in c or " disable" in c], calls)
                if wanted.is_symlink():
                    wanted.unlink()

    def test_an_existing_syncthing_is_reported_and_never_reinstalled(self):
        installed = self.base / "opt/syncthing"
        installed.parent.mkdir()
        installed.write_text("#!/usr/bin/bash\n")
        installed.chmod(0o755)
        (self.bin / "syncthing").symlink_to(installed)
        # A leftover unit next to a working Syncthing does not make it incomplete.
        unit = self.home / ".config/systemd/user/syncthing.service"
        unit.parent.mkdir(parents=True)
        unit.write_text("[Service]\n")
        status = self.status()
        self.assertEqual(
            (status["state"], status["executable"], status["blocking"]), ("existing", str(installed.resolve()), "")
        )
        result = self.script("run", "install-package", stdin="\n")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("state: existing", result.stderr)
        self.assertEqual(self.calls(), [])

    def test_install_opens_the_setup_terminal_with_a_fixed_argv(self):
        # This uwsm-app records its exact argv (NUL-separated) instead of a log line.
        argv = self.base / "uwsm-app.argv"
        (self.bin / "uwsm-app").write_text('#!/usr/bin/bash\nprintf \'%s\\0\' "$@" > "$TEST_ARGV"\n')
        result = self.script("install", env=dict(self.env, TEST_ARGV=str(argv)))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(
            argv.read_text().split("\0")[:-1],
            [
                "--",
                "xdg-terminal-exec",
                "--title=Syncthing setup",
                "--",
                "bash",
                str(SCRIPT.resolve()),
                "run",
                "install-package",
            ],
        )
        # Opening the terminal installs nothing by itself.
        self.assertEqual(self.calls(), [])


if __name__ == "__main__":
    unittest.main()
