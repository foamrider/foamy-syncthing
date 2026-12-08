"""Check conflict semantics and private stdin at the real process boundary.

FOAMY_HELPER: JSON argv prefix of the helper binary; the scan runs as
`<prefix> conflicts`. The default is this machine's bundled helper,
bin/<machine>/foamy-syncthing-helper."""

import json
import os
from pathlib import Path
import platform
import shutil
import subprocess
import sys
import tempfile
import time
import unittest

ROOT = Path(__file__).resolve().parents[1]
KIT = Path(os.environ.get("FOAMY_KIT", Path.home() / "GitHub/Personal/foamy-kit"))


def hostenv():
    """The kit checkout's preview/hostenv.py. Imported on use, so the
    helper-only tests run without a foamy-kit checkout."""
    sys.path.insert(0, str(KIT / "preview"))
    import hostenv

    return hostenv


def isolated_env(base, **overrides):
    """os.environ with `overrides`, then the kit's host isolation
    (hostenv.isolate: no Omarchy bin dir or AppImage libraries on PATH and
    LD_LIBRARY_PATH, dead audio, system and session bus addresses, no
    display)."""
    return hostenv().isolate(dict(os.environ, **overrides), base)


MAX_INPUT_BYTES = 1048576
GENERIC = b"Could not check for Syncthing conflicts.\n"


def scanner():
    if os.environ.get("FOAMY_HELPER"):
        prefix = json.loads(os.environ["FOAMY_HELPER"])
        return [str(Path(prefix[0]).resolve())] + prefix[1:] + ["conflicts"]
    return [str(ROOT / "bin" / platform.machine() / "foamy-syncthing-helper"), "conflicts"]


def scan(paths=None, raw=None, args=(), env=None, timeout=30):
    data = raw if raw is not None else json.dumps(paths, ensure_ascii=False).encode()
    return subprocess.run(
        scanner() + list(args), input=data, capture_output=True, timeout=timeout, env=dict(os.environ, **(env or {}))
    )


def flags(paths):
    result = scan(paths)
    if result.returncode != 0:
        raise AssertionError(result.stderr)
    return json.loads(result.stdout)


def has_conflicts(paths):
    return any(flags(paths))


class ConflictTests(unittest.TestCase):
    def test_only_matching_regular_files_count(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "nested").mkdir()
            (root / "directory.sync-conflict-test").mkdir()
            (root / "normal.txt").touch()
            os.mkfifo(root / "pipe.sync-conflict-test")
            self.assertFalse(has_conflicts([directory]))
            (root / "nested" / '.private 📁 "quote"\n.sync-conflict-test').touch()
            self.assertTrue(has_conflicts([directory]))

    def test_the_pattern_is_a_substring_match(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            for name in ("sync-conflict-x", "a.sync-conflict", "a.SYNC-CONFLICT-x", "a.sync_conflict-x"):
                (root / name).touch()
            self.assertFalse(has_conflicts([directory]))
            (root / ".sync-conflict-").touch()
            self.assertTrue(has_conflicts([directory]))
            (root / ".sync-conflict-").unlink()
            name = os.fsencode(directory) + b"/\xff.sync-conflict-\xfe"
            with open(name, "wb"):
                pass
            self.assertTrue(has_conflicts([directory]))

    def test_versioned_copies_and_the_folder_marker_are_ignored(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            # Syncthing's file versioning keeps resolved conflicts as
            # name.sync-conflict-…~timestamp in .stversions.
            for internal in (".stversions/nested", ".stfolder"):
                (root / internal).mkdir(parents=True)
                (root / internal / "a.sync-conflict-20260101-000000-ABCDEFG~20260102-000000.txt").touch()
            self.assertFalse(has_conflicts([directory]))
            # Only directories by those names are skipped, at any depth.
            (root / "docs" / ".stversions").mkdir(parents=True)
            (root / "docs" / ".stversions" / "b.sync-conflict-x").touch()
            self.assertFalse(has_conflicts([directory]))
            (root / "docs" / "a.sync-conflict-20260101-000000-ABCDEFG.txt").touch()
            self.assertTrue(has_conflicts([directory]))

    def test_flags_are_per_folder_and_in_order(self):
        with tempfile.TemporaryDirectory() as directory:
            base = Path(directory)
            for name in ("clean", "conflicted", "also-clean"):
                (base / name).mkdir()
            (base / "conflicted" / "b.sync-conflict-x").touch()
            paths = [str(base / name) for name in ("clean", "conflicted", "missing", "also-clean")]
            result = scan(paths)
            self.assertEqual(
                (result.returncode, result.stdout, result.stderr), (0, b"[false, true, false, false]\n", b"")
            )
            self.assertEqual(scan([]).stdout, b"[]\n")
            self.assertEqual(flags([paths[1], paths[1]]), [True, True])

    def test_root_links_are_followed_but_descendant_links_are_not(self):
        with tempfile.TemporaryDirectory() as directory:
            base = Path(directory)
            root = base / "root"
            outside = base / "outside"
            root.mkdir()
            outside.mkdir()
            conflict = outside / "a.sync-conflict-test"
            conflict.touch()
            (root / "linked-directory").symlink_to(outside, target_is_directory=True)
            (root / "linked.sync-conflict-test").symlink_to(conflict)
            (root / "broken.sync-conflict-test").symlink_to(base / "missing")
            self.assertFalse(has_conflicts([str(root)]))
            configured_link = base / "configured-link"
            configured_link.symlink_to(outside, target_is_directory=True)
            self.assertTrue(has_conflicts([str(configured_link)]))
            (base / "loop").symlink_to(base / "loop")
            self.assertEqual(scan([str(base / "loop")]).returncode, 1)

    def test_empty_missing_and_non_directory_roots_remain_clear(self):
        with tempfile.TemporaryDirectory() as directory:
            file = Path(directory) / "file.sync-conflict-test"
            file.touch()
            self.assertFalse(has_conflicts([]))
            self.assertFalse(has_conflicts([str(file), str(file / "missing"), directory + "/missing"]))
            second = Path(directory) / "second"
            second.mkdir()
            (second / "a.sync-conflict-test").touch()
            self.assertTrue(has_conflicts([directory + "/missing", str(second)]))
            # Relative roots resolve against the working directory.
            result = subprocess.run(scanner(), input=b'["second"]', capture_output=True, timeout=30, cwd=directory)
            self.assertEqual(result.stdout, b"[true]\n")

    def test_request_validation_and_unicode(self):
        with tempfile.TemporaryDirectory() as directory:
            paths = [directory + '/private 📁 "quote"\n--exec', "-leading-dash"]
            self.assertEqual(flags(paths), [False, False])
            # The scan walks exactly the root it was given, also an unusual
            # one: a changed path would miss the conflict.
            Path(paths[0]).mkdir()
            (Path(paths[0]) / "a.sync-conflict-x").touch()
            self.assertEqual(flags(paths), [True, False])
            (Path(directory) / paths[1]).mkdir()
            (Path(directory) / paths[1] / "a.sync-conflict-x").touch()
            result = subprocess.run(
                scanner(), input=b'["-leading-dash"]', capture_output=True, timeout=30, cwd=directory
            )
            self.assertEqual(result.stdout, b"[true]\n")
            self.assertEqual(scan(raw=b'  ["a"]  \n').stdout, b"[false]\n")
            self.assertEqual(scan(raw=b" " * MAX_INPUT_BYTES + b"[]").returncode, 1)
            self.assertEqual(scan(raw=b" " * (MAX_INPUT_BYTES - 2) + b"[]").stdout, b"[]\n")
        invalid = [
            b"bad",
            b"\xff",
            b"{}",
            b"[7]",
            b'[""]',
            b'["nul\\u0000"]',
            b'["\\ud800"]',
            b"",
            b'["a"] ["b"]',
            b"\xef\xbb\xbf[]",
            b'["\xff"]',
            b" " * (MAX_INPUT_BYTES + 1),
        ]
        for raw in invalid:
            with self.subTest(raw=raw[:40]):
                result = scan(raw=raw)
                self.assertEqual((result.returncode, result.stdout, result.stderr), (1, b"", GENERIC))

    @unittest.skipIf(os.geteuid() == 0, "root bypasses directory permissions")
    def test_unreadable_directory_is_a_generic_scan_failure(self):
        with tempfile.TemporaryDirectory() as directory:
            unreadable = Path(directory) / "private-Canary-847"
            unreadable.mkdir()
            unreadable.chmod(0)
            try:
                for paths in ([directory], [str(unreadable)]):
                    result = scan(paths)
                    self.assertEqual((result.returncode, result.stdout, result.stderr), (1, b"", GENERIC))
            finally:
                unreadable.chmod(0o700)

    def test_arguments_and_malformed_input_fail_without_disclosure(self):
        for args, request in [(["private-Canary-847"], b"[]"), ([], b'["private-Canary-847", 7]')]:
            result = scan(raw=request, args=args)
            self.assertNotEqual(result.returncode, 0)
            self.assertEqual(result.stdout, b"")
            self.assertNotIn(b"private-Canary-847", result.stderr)
        self.assertEqual(scan(raw=b"[]", args=["x"]).stderr, b"Conflict helper accepts stdin only.\n")
        self.assertEqual(scan(raw=b"[]", args=["x"]).returncode, 2)

    def test_stalled_stdin_is_bounded_by_the_helper_deadline(self):
        # The scanner gives up after 25 s on its own (the Python one through
        # SIGALRM); FOAMY_SYNCTHING_CONFLICTS_DEADLINE shortens that for tests.
        with subprocess.Popen(
            scanner(),
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            env=dict(os.environ, FOAMY_SYNCTHING_CONFLICTS_DEADLINE="1"),
        ) as process:
            started = time.monotonic()
            process.wait(timeout=30)
            output, error = process.communicate()
            self.assertEqual(process.returncode, 1)
            self.assertEqual(output, b"")
            self.assertEqual(error, GENERIC)
            self.assertLess(time.monotonic() - started, 27)

    def test_qml_stdin_failure_timeout_and_destruction(self):
        runner = shutil.which("qs")
        if not runner or os.environ.get("FOAMY_TESTS_NO_QUICKSHELL"):
            # tests/suite.sh --ci sets FOAMY_TESTS_NO_QUICKSHELL: no host QML there.
            self.skipTest("Quickshell is unavailable")
        if os.environ.get("FOAMY_HELPER"):
            # The scene runs a Python stand-in, never FOAMY_HELPER: a second
            # pass for the other CPU would repeat it unchanged.
            self.skipTest("the QML case runs a stand-in helper, not FOAMY_HELPER")
        source = (ROOT / "Service.qml").read_text()
        methods = []
        for name in ("scanConflicts", "finishConflictScan"):
            start = source.index("  function " + name + "(")
            methods.append(source[start : source.index("\n  }", start) + 4])
        start = source.index("  // Folder ids whose directory holds")
        state_block = source[start : source.index("\n\n", start)]
        start = source.index("  property Process conflictScan:")
        process = source[start : source.index("  // One diagnostics target per shell", start)]
        start = source.index("  Component.onDestruction:")
        cleanup = source[start : source.index("    if (Plugin.ServiceRegistry", start)] + "  }"
        with tempfile.TemporaryDirectory() as directory:
            base = Path(directory)
            # The helper as FoamyNative launches it: bin/$HOSTTYPE/<name>.
            helper_dir = base / "bin" / platform.machine()
            helper_dir.mkdir(parents=True)
            (base / "kit").mkdir()
            shutil.copy(ROOT / "kit/FoamyNative.js", base / "kit/FoamyNative.js")
            (base / "models").mkdir()
            shutil.copy(ROOT / "models/PanelModel.js", base / "models/PanelModel.js")
            stub = helper_dir / "foamy-syncthing-helper"
            state = base / "delivered.jsonl"
            gate = base / "gate"
            stub.write_text("""#!/usr/bin/python3
import json, os, sys, time
from pathlib import Path
assert sys.argv[1:] == ["conflicts"], sys.argv
paths = json.load(sys.stdin)
with Path(os.environ["TEST_CONFLICT_STATE"]).open("a") as output:
    output.write(json.dumps({"paths":paths, "cmdline":Path("/proc/self/cmdline").read_bytes().decode()}) + "\\n")
if "stall" in paths or "destroy" in paths: time.sleep(30)
if paths == ["gated"] or "root-gate" in paths:
    # Held until the test removes the gate file (at most 20 s).
    until = time.monotonic() + 20
    while os.path.exists(os.environ["TEST_CONFLICT_GATE"]) and time.monotonic() < until:
        time.sleep(0.02)
if "fail" in paths: sys.exit(1)
if "invalid" in paths: print("unexpected")
elif "short" in paths: print("[]")
else: print(json.dumps([path == "found" for path in paths]))
""")
            # Isolate the host adapter, while exercising the actual QML functions,
            # state, Process, deadline and destruction handler from Service.qml unchanged.
            stub.chmod(0o755)
            (base / "Scanner.qml").write_text(
                """import QtQuick
import Quickshell.Io
import "kit/FoamyNative.js" as FoamyNative
import "models/PanelModel.js" as PanelModel
QtObject {
  id: root
  property string pluginRoot: %s
  property string homePath: ""
  property bool online: true
  property var folders: []
  function tr(key) { return key }
%s
%s
%s
%s
}
"""
                % (json.dumps(str(base)), state_block, "\n".join(methods), process, cleanup)
            )
            (base / "shell.qml").write_text("""import QtQuick
import QtTest
import Quickshell
import Quickshell.Io
import "kit/FoamyNative.js" as FoamyNative
ShellRoot {
  FloatingWindow {
    visible: true; implicitWidth: 300; implicitHeight: 100
    Item {
      id: root
      property bool ready: false
      property bool probeFinished: false
      property int probeExit: -1
      Timer { interval: 100; running: true; onTriggered: root.ready = true }
      Scanner { id: scanner }
      Component { id: factory; Scanner {} }
      Process { id: probe; onExited: function(code) { root.probeExit = code; root.probeFinished = true } }
      TestCase {
        name: "PrivateConflictScan"; when: root.ready
        function scan(paths) {
          scanner.folders = paths.map(function(path, index) { return {id:"f" + index, path:path} })
          scanner.scanConflicts(true)
          tryCompare(scanner, "conflictInput", "", 20000)
        }
        // Runs `command` until it succeeds (at most 20 s): conditions that
        // take a moment on a loaded machine, without a fixed wait.
        function waitForCommand(command) {
          root.probeFinished = false; root.probeExit = -1
          tryVerify(function() {
            if (!probe.running && !(root.probeFinished && root.probeExit === 0)) {
              probe.command = command
              root.probeFinished = false
              probe.running = true
            }
            return root.probeFinished && root.probeExit === 0
          }, 20000, String(command))
        }
        // QtTest's own FAIL lines do not reach the captured output: name the
        // failed case here.
        function cleanup() {
          if (qtest_results.failed)
            console.log("CONFLICT_SCAN failed: " + qtest_results.functionName)
        }
        function test_1_stdin_results_per_folder() {
          scan(['private-Canary-847 📁 "quote"\\n--exec', '-leading-dash'])
          compare(scanner.conflictScanError, "")
          compare(scanner.hasConflicts, false)
          scan(["found"])
          compare(scanner.hasConflicts, true)
          scan(["clean", "found", "other"])
          compare(JSON.stringify(scanner.conflictFolderIds), JSON.stringify({f1: true}))
          // Syncthing's "~/" paths reach the helper expanded.
          scanner.homePath = "/home/me"
          scan(["~/Sync"])
          scanner.homePath = ""
        }
        function test_2_failure_retains_status_and_recovery() {
          scan(["found"])
          scan(["found", "fail"])
          verify(scanner.conflictScanError !== "")
          compare(scanner.hasConflicts, true)
          scan(["found", "invalid"])
          verify(scanner.conflictScanError !== "")
          scan(["found", "short"])
          verify(scanner.conflictScanError !== "")
          compare(scanner.hasConflicts, true)
          scan(["clear"])
          compare(scanner.conflictScanError, "")
          compare(scanner.hasConflicts, false)
        }
        function test_3_deadline_and_busy() {
          scan(["found"])
          scanner.folders = [{id:"f0", path:"found"}, {id:"f1", path:"stall"}]
          scanner.scanConflicts()
          scanner.scanConflicts()
          // Once the stalled scan really runs, a short deadline (a new
          // interval restarts the running timer) has to end it.
          // The stub logs a run first thing (its Python start can be slow).
          waitForCommand(["/usr/bin/grep", "-qF", '"paths": ["found", "stall"]', CONFLICT_STATE_FILE])
          scanner.conflictDeadline.interval = 250
          tryCompare(scanner, "conflictInput", "", 20000)
          verify(scanner.conflictScanError !== "")
          compare(scanner.hasConflicts, true)
          tryCompare(scanner.conflictScan, "running", false, 20000)
          scanner.conflictDeadline.interval = 30000
          scan(["clear"])
          compare(scanner.conflictScanError, "")
        }
        function test_4_limits_empty_and_offline() {
          scan(["found"])
          scan(["found", "x".repeat(262145)])
          verify(scanner.conflictScanError !== "")
          compare(scanner.hasConflicts, true)
          scan([])
          compare(scanner.conflictScanError, "")
          compare(scanner.hasConflicts, false)
          scanner.online = false
          scan(["found"])
          compare(scanner.hasConflicts, false)
          scanner.online = true
        }
        function test_5_destruction_stops_worker() {
          var worker = factory.createObject(root)
          worker.folders = [{id:"f0", path:"destroy"}]
          worker.scanConflicts()
          tryVerify(function() { return Number(worker.conflictScan.processId) > 0 }, 20000)
          var pid = worker.conflictScan.processId
          worker.destroy()
          waitForCommand(["/usr/bin/test", "!", "-e", "/proc/" + pid])
        }
        function test_6_snapshots_with_the_same_folders_skip_the_walk() {
          scanner.folders = [{id:"a", path:"counted"}]
          scanner.scanConflicts()
          tryCompare(scanner, "conflictInput", "", 20000)
          // A new snapshot rebuilds the array with the same folders: no walk.
          scanner.folders = [{id:"a", path:"counted"}]
          scanner.scanConflicts()
          compare(scanner.conflictInput, "")
          compare(scanner.conflictScan.running, false)
          // A changed folder set and the periodic timer (force) do walk.
          scanner.folders = [{id:"a", path:"counted"}, {id:"b", path:"counted"}]
          scanner.scanConflicts()
          tryCompare(scanner, "conflictInput", "", 20000)
          scanner.scanConflicts(true)
          tryCompare(scanner, "conflictInput", "", 20000)
        }
        function test_7_a_change_during_a_scan_gets_one_follow_up() {
          scanner.folders = [{id:"f0", path:"gated"}]
          scanner.scanConflicts()
          waitForCommand(["/usr/bin/grep", "-qF", '"paths": ["gated"]', CONFLICT_STATE_FILE])
          // Two snapshots change the folder set while the walk runs: only
          // the latest set gets the one follow-up scan.
          scanner.folders = [{id:"f0", path:"gated"}, {id:"f1", path:"found"}]
          scanner.scanConflicts()
          scanner.folders = [{id:"f0", path:"gated"}, {id:"f1", path:"found"}, {id:"f2", path:"clean"}]
          scanner.scanConflicts()
          waitForCommand(["/usr/bin/rm", "-f", GATE])
          tryVerify(function() {
            return scanner.conflictFolderIds.f1 === true && !scanner.conflictScan.running && scanner.conflictInput === ""
          }, 20000, "the follow-up scan of the latest folder set")
          compare(JSON.stringify(scanner.conflictFolderIds), JSON.stringify({f1: true}))
        }
        function test_7b_reconfigured_folders_drop_cached_and_late_flags() {
          scan(["found", "found", "found"])
          waitForCommand(["/usr/bin/touch", GATE])
          scanner.folders = scanner.folders.concat([{id:"gate", path:"root-gate"}])
          scanner.scanConflicts()
          waitForCommand(["/usr/bin/grep", "-qF", '"root-gate"', CONFLICT_STATE_FILE])
          // Keep one pair, move another ID, and give the old path a new ID.
          scanner.folders = [{id:"f0", path:"clean"}, {id:"new", path:"found"}, {id:"f2", path:"found"},
                             {id:"fail", path:"fail"}]
          scanner.scanConflicts()
          var beforeReply = JSON.stringify(scanner.conflictFolderIds)
          waitForCommand(["/usr/bin/rm", "-f", GATE])
          tryVerify(function() { return scanner.conflictScanError !== "" && !scanner.conflictScan.running }, 20000)
          compare(beforeReply, JSON.stringify({f2:true}), "cached flags follow only the original pair")
          compare(JSON.stringify(scanner.conflictFolderIds), JSON.stringify({f2:true}), "late flags follow only the original pair")
          scanner.folders = scanner.folders.slice(0, 3)
          scanner.scanConflicts()
          tryCompare(scanner, "conflictInput", "", 20000)
          verify(scanner.conflictFolderIds.new && scanner.conflictFolderIds.f2 && !scanner.conflictFolderIds.f0)
        }
        // Last: it leaves the helper missing for the shared scanner.
        function test_8_a_missing_helper_is_reported_once() {
          scan(["found"])
          probe.command = ["/usr/bin/mv", STUB, STUB + ".off"]
          root.probeFinished = false; probe.running = true
          tryCompare(root, "probeFinished", true, 20000)
          scan(["found"])
          compare(scanner.conflictScanError, FoamyNative.UNAVAILABLE_TEXT)
          compare(scanner.conflictScanUnavailable, true)
          compare(scanner.hasConflicts, true)
          scanner.folders = [{id:"z", path:"other"}]
          scanner.scanConflicts(true)
          compare(scanner.conflictInput, "")
          compare(scanner.conflictScan.running, false)
        }
        onCompletedChanged: if (completed) {
          console.log("CONFLICT_SCAN passed=" + qtest_results.passCount + " failed=" + qtest_results.failCount)
          Qt.quit()
        }
      }
    }
  }
}
""")
            shell = base / "shell.qml"
            shell.write_text(
                shell.read_text()
                .replace("STUB", json.dumps(str(stub)))
                .replace("CONFLICT_STATE_FILE", json.dumps(str(state)))
                .replace("GATE", json.dumps(str(gate)))
            )
            gate.touch()
            runtime = base / "runtime"
            runtime.mkdir(mode=0o700)
            env = isolated_env(
                base,
                QT_QPA_PLATFORM="offscreen",
                QT_QUICK_BACKEND="software",
                QT_QPA_PLATFORMTHEME="",
                XDG_RUNTIME_DIR=str(runtime),
                TEST_CONFLICT_STATE=str(state),
                TEST_CONFLICT_GATE=str(gate),
            )
            # Its own process group: stop() also ends any stub scan (a stalled
            # one sleeps 30 s) that outlived the shell's own cleanup.
            with tempfile.TemporaryFile("w+", errors="replace") as out:
                with hostenv().ProcessGroup(
                    [runner, "-p", str(base), "--no-color"], env=env, stdout=out, stderr=subprocess.STDOUT
                ) as shell:
                    status = shell.wait(180)
                # After stop(): nothing in the group writes to it any more.
                out.seek(0)
                output = out.read()
            self.assertIsNotNone(status, "qs did not finish within 180 s\n" + output)
            self.assertEqual(status, 0, output)
            failed = [
                line.split("CONFLICT_SCAN failed: ")[1]
                for line in output.splitlines()
                if "CONFLICT_SCAN failed: " in line
            ]
            self.assertEqual(failed, [], "failed scene cases")
            self.assertIn("CONFLICT_SCAN passed=10 failed=0", output)
            records = [json.loads(line) for line in state.read_text().splitlines()]
            self.assertEqual(records[0]["paths"], ['private-Canary-847 📁 "quote"\n--exec', "-leading-dash"])
            self.assertIn(["/home/me/Sync"], [record["paths"] for record in records])
            for record in records:
                # The paths travel on stdin only.
                self.assertEqual(record["cmdline"].split("\x00")[:-1], ["/usr/bin/python3", str(stub), "conflicts"])
            self.assertEqual(sum(record["paths"] == ["found", "stall"] for record in records), 1)
            self.assertEqual(sum(record["paths"] == ["counted"] for record in records), 1)
            self.assertEqual(sum(record["paths"] == ["counted", "counted"] for record in records), 2)
            walks = [record["paths"] for record in records]
            self.assertEqual(walks.count(["gated"]), 1)
            self.assertEqual(walks.count(["gated", "found", "clean"]), 1)
            self.assertNotIn(["gated", "found"], walks)
            print("CONFLICT_SCAN passed=10 failed=0")


if __name__ == "__main__":
    unittest.main()
