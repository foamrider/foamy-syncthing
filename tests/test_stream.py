"""The native core (`stream`, protocol v2) at its process boundary: discovery,
the snapshot, requests, folder and service actions, TLS pinning, events and
the protocol bounds, against a fake Syncthing and a fake systemctl and busctl
(tests/core_harness.py). Nothing here reaches a real Syncthing or the user
service."""

import fcntl
import json
import os
import select
import shutil
import sys
import threading
import time
import unittest
from contextlib import contextmanager
from pathlib import Path
from urllib.parse import parse_qs, quote, urlsplit

sys.path.insert(0, str(Path(__file__).resolve().parent))

import fake_syncthing  # noqa: E402
from core_harness import Core, PLUGIN_FLAGS, UNIT, finish_unit, fixture_worker, silent_dns_prefix  # noqa: E402
from fake_syncthing import API_KEY, LOCAL_ID, OTHER_ID, PEER_ID  # noqa: E402

SHOW = [
    "systemctl",
    "--user",
    "show",
    UNIT,
    "--no-pager",
    "--property=LoadState",
    "--property=ActiveState",
    "--property=UnitFileState",
    "--property=FragmentPath",
    "--property=MainPID",
    "--property=InvocationID",
]
# The unit's argv and environment, every argument whole.
BUSCTL = [
    "busctl",
    "--user",
    "--json=short",
    "get-property",
    "org.freedesktop.systemd1",
    "/org/freedesktop/systemd1/unit/syncthing_2eservice",
    "org.freedesktop.systemd1.Service",
    "ExecStart",
    "Environment",
    "EnvironmentFiles",
    "UnsetEnvironment",
]
MANAGER = [*BUSCTL[:5], "/org/freedesktop/systemd1", "org.freedesktop.systemd1.Manager", "Environment"]


def controls(lifecycle):
    """What the panel's service buttons depend on."""
    return (lifecycle["classification"], lifecycle["canControl"], lifecycle["canStart"])


# `controls` of a running unit for the selected Syncthing, and of one that is
# not for it.
MANAGED = ("managed", True, False)
EXTERNAL = ("external", False, False)


class CoreTest(unittest.TestCase):
    def core(self, **options):
        core = Core(**options)
        self.addCleanup(core.close)
        return core

    def folder_core(self, paused=False, **options):
        core = self.core(start=False, **options)
        docs = core.home / "Docs"
        docs.mkdir()
        core.syncthing.state["folders"] = [fake_syncthing.folder(docs, paused=paused)]
        core.syncthing.state["status"]["docs"] = {
            "state": "idle",
            "needTotalItems": 2,
            "needBytes": 300,
            "globalFiles": 7,
            "globalBytes": 4000,
            "pullErrors": 0,
        }
        core.start()
        return core, docs

    def assert_secret_free(self, core):
        self.assertNotIn(API_KEY.encode(), getattr(core, "raw", b""))
        self.assertNotIn(API_KEY.encode(), core.stderr)


class SnapshotTests(CoreTest):
    def test_hello_then_a_complete_snapshot(self):
        core, docs = self.folder_core()
        hello = core.next_frame()
        self.assertEqual(hello["v"], 2)
        self.assertEqual(hello["type"], "hello")
        self.assertIsInstance(hello["build"]["version"], str)
        snapshot = core.snapshot(lambda s: s["connection"]["phase"] == "ready")
        self.assertIsInstance(snapshot["revision"], int)
        self.assertGreaterEqual(snapshot["revision"], 1)
        state = snapshot["state"]
        self.assertEqual(
            state["connection"],
            {
                "phase": "ready",
                "endpoint": "http://" + core.syncthing.address,
                "healthy": True,
                "authorized": True,
                "online": True,
                "fresh": True,
            },
        )
        self.assertEqual(state["identity"], {"deviceId": LOCAL_ID, "version": "v2.0.10"})
        # Sorted by ID, names as configured, connection state from /rest/system/connections.
        self.assertEqual(
            state["devices"],
            [
                {"id": LOCAL_ID, "name": "this", "untrusted": False, "connected": False},
                {"id": PEER_ID, "name": "laptop", "untrusted": False, "connected": True, "version": "v2.0.9"},
                {"id": OTHER_ID, "name": "<phone & co>", "untrusted": True, "connected": False},
            ],
        )
        self.assertEqual(
            state["folders"],
            [
                {
                    "id": "docs",
                    "label": "Documents",
                    "path": str(docs),
                    "paused": False,
                    "markerName": ".stfolder",
                    "devices": [{"id": LOCAL_ID}, {"id": PEER_ID}],
                    "status": {
                        "state": "idle",
                        "pullErrors": 0,
                        "needTotalItems": 2,
                        "needBytes": 300,
                        "globalFiles": 7,
                        "globalBytes": 4000,
                        "errors": None,
                    },
                }
            ],
        )
        self.assertEqual(state["pendingFolders"], {})
        self.assertEqual(
            state["counts"],
            {"folders": 1, "devices": 2, "connectedDevices": 1, "folderProblems": 0, "syncingFolders": 1},
        )
        self.assertEqual(state["truncation"], {})
        self.assertEqual(
            state["webUi"],
            {"url": "http://" + core.syncthing.address, "theme": "default", "guiAssets": "/usr/share/syncthing/gui"},
        )
        self.assertEqual(state["installation"], {"executablePath": str(core.bin / "syncthing"), "available": True})
        self.assertEqual(state["activity"], {"files": None})
        self.assertEqual(
            state["lifecycle"],
            {
                "kind": "systemd-user",
                "unit": UNIT,
                "classification": "managed",
                "available": True,
                "active": True,
                "activeState": "active",
                "unitFileState": "enabled",
                "authorized": True,
                "targetMatch": True,
                "canControl": True,
                "canStart": False,
            },
        )
        self.assertEqual(
            sorted(state),
            sorted(
                [
                    "connection",
                    "identity",
                    "devices",
                    "folders",
                    "pendingFolders",
                    "pendingDevices",
                    "nearbyDevices",
                    "activity",
                    "webUi",
                    "installation",
                    "counts",
                    "truncation",
                    "lifecycle",
                ]
            ),
        )
        core.request("shutdown", "bye")
        self.assertEqual(core.finish(), 0)
        self.assert_secret_free(core)

    def test_the_api_key_goes_only_to_authenticated_endpoints(self):
        core, _ = self.folder_core()
        core.ready()
        core.request("refresh", "1")
        health = core.syncthing.calls(prefix="/rest/noauth/health")
        self.assertTrue(health)
        self.assertTrue(all(call["key"] is None for call in health))
        others = [call for call in core.syncthing.calls() if call["path"] != "/rest/noauth/health"]
        self.assertTrue(others)
        self.assertTrue(all(call["key"] == API_KEY for call in others), others[:3])
        cmdline = Path(f"/proc/{core.process.pid}/cmdline").read_bytes()
        self.assertNotIn(API_KEY.encode(), cmdline)
        environ = Path(f"/proc/{core.process.pid}/environ").read_bytes()
        self.assertNotIn(API_KEY.encode(), environ)
        core.request("shutdown", "2")
        core.finish()
        self.assert_secret_free(core)

    def test_bounds_sorting_and_problem_counts(self):
        core = self.core(start=False)
        state = core.syncthing.state
        state["folders"] = [
            fake_syncthing.folder(core.home / f"f{i}", folder_id=f"f{i:03d}", label=" padded ") for i in range(130)
        ]
        state["errors"]["f000"] = [{"path": f"z{i}", "error": "denied"} for i in range(6)] + [
            {"path": "a", "error": "x" * 2000}
        ]
        state["status"]["f001"] = {"state": "error", "error": "  folder marker missing  "}
        state["pendingFolders"] = {
            "offer": {
                "offeredBy": {
                    PEER_ID: {"label": "Shared", "receiveEncrypted": False, "remoteEncrypted": True, "time": "x"}
                }
            }
        }
        state["pendingDevices"] = {"DDDDDDD": {"name": "new", "address": "192.0.2.1:22000", "time": "x"}}
        state["discovery"] = {
            "DDDDDDD": {"addresses": [f"tcp://192.0.2.{i}:22000" for i in range(10)]},
            PEER_ID: {"addresses": ["tcp://x"]},
        }
        core.start()
        snapshot = core.ready()["state"]
        self.assertEqual(len(snapshot["folders"]), 128)
        self.assertEqual(snapshot["folders"][0]["id"], "f000")
        self.assertEqual(snapshot["folders"][0]["label"], "padded")
        errors = snapshot["folders"][0]["status"]["errors"]
        self.assertEqual([e["path"] for e in errors], ["a", "z0", "z1", "z2"])
        self.assertEqual(len(errors[0]["error"]), 1024)
        self.assertEqual(snapshot["folders"][1]["status"]["error"], "folder marker missing")
        self.assertEqual(snapshot["truncation"], {"folders": 2, "folderErrors": 3})
        self.assertEqual(snapshot["counts"]["folderProblems"], 2)
        self.assertEqual(
            snapshot["pendingFolders"],
            {
                "offer": {
                    "offeredBy": {PEER_ID: {"label": "Shared", "receiveEncrypted": False, "remoteEncrypted": True}}
                }
            },
        )
        self.assertEqual(snapshot["pendingDevices"], [{"id": "DDDDDDD", "name": "new", "address": "192.0.2.1:22000"}])
        self.assertEqual(
            snapshot["nearbyDevices"], [{"id": "DDDDDDD", "addresses": [f"tcp://192.0.2.{i}:22000" for i in range(8)]}]
        )
        core.request("shutdown", "1")
        core.finish()

    def test_identifiers_are_cut_at_256_bytes(self):
        core = self.core(start=False)
        long_id = "é" * 200  # 400 bytes
        core.syncthing.state["folders"] = [fake_syncthing.folder(core.home / "long", folder_id=long_id)]
        core.start()
        folders = core.ready()["state"]["folders"]
        self.assertEqual([len(f["id"].encode()) for f in folders], [256])
        self.assertEqual(folders[0]["id"], "é" * 128)
        core.request("shutdown", "1")
        core.finish()


class RequestTests(CoreTest):
    def test_refresh_publishes_changes_before_its_result(self):
        core, _ = self.folder_core()
        first = core.ready()
        # Idle Syncthing: the event loop publishes nothing, so every frame
        # after a request belongs to that request.
        before = len(core.frames)
        result = core.request("refresh", "1")
        self.assertEqual(result, {"v": 2, "type": "result", "id": "1", "ok": True})
        self.assertEqual([f["type"] for f in core.frames[before:]], ["result"], "an unchanged refresh sent a snapshot")
        with core.syncthing.lock:
            core.syncthing.state["devices"][0]["name"] = "renamed"
        before = len(core.frames)
        result = core.request("refresh", "2")
        self.assertTrue(result["ok"], result)
        frames = core.frames[before:]
        self.assertEqual([f["type"] for f in frames], ["snapshot", "result"], "the change must come before the result")
        self.assertIn("renamed", [d["name"] for d in frames[0]["state"]["devices"]])
        self.assertGreater(frames[0]["revision"], first["revision"])
        core.request("shutdown", "3")
        self.assertEqual(core.finish(), 0)
        self.assertEqual(core.frames[-1], {"v": 2, "type": "end", "reason": "shutdown"})

    def test_configure_validates_the_intervals(self):
        core, _ = self.folder_core()
        core.ready()
        result = core.request("configure", "1", config={"probeIntervalSeconds": 5, "refreshIntervalSeconds": 60})
        self.assertTrue(result["ok"], result)
        self.assertNotIn("desiredState", core.latest_state()["lifecycle"])
        for config, message in [
            ({"probeIntervalSeconds": 0}, "probe interval must be between 1 and 3600 seconds"),
            ({"refreshIntervalSeconds": 59}, "refresh interval must be between 60 and 3600 seconds"),
            # The removed serviceState setting is no longer part of the request.
            ({"desiredServiceState": "enabled"}, "configuration request is invalid"),
            ({"unknown": 1}, "configuration request is invalid"),
            ("x", "configuration request is invalid"),
        ]:
            result = core.request("configure", "c" + json.dumps(config), config=config)
            self.assertEqual(result["ok"], False)
            self.assertEqual(result["error"], {"code": "invalid_config", "message": message})
        core.request("shutdown", "2")
        core.finish()

    def test_stdin_end_finishes_the_stream(self):
        core, _ = self.folder_core()
        core.ready()
        self.assertEqual(core.finish(), 0)
        self.assertEqual(core.frames[-1], {"v": 2, "type": "end", "reason": "stdin"})

    def test_protocol_violations_are_fatal(self):
        # One line per check; protocol.rs `requests_are_strict` has the rest
        # of the parser's rows.
        cases = [
            (b"not json", "protocol_request", "request is malformed"),
            (b'{"v":1,"type":"refresh","id":"1"}', "protocol_request", "protocol major 2 required"),
            (b'{"v":2,"type":"refresh","id":"' + b"x" * 129 + b'"}', "protocol_request", "request id is invalid"),
            (b'{"v":2,"type":"reboot","id":"1"}', "protocol_request", "request type is unsupported"),
        ]
        for line, code, message in cases:
            with self.subTest(line=line[:40]):
                core, _ = self.folder_core()
                core.ready()
                core.send(line)
                fatal = core.wait_for(lambda f: f["type"] == "fatal")
                self.assertEqual(fatal, {"v": 2, "type": "fatal", "code": code, "message": message})
                self.assertEqual(core.process.wait(timeout=10), 1)
                core.close()

    def test_overlong_input_line_is_fatal(self):
        core, _ = self.folder_core()
        core.ready()
        try:
            core.process.stdin.write(b"x" * (8 << 20))
            core.process.stdin.flush()
        except BrokenPipeError:
            pass
        fatal = core.wait_for(lambda f: f["type"] == "fatal", timeout=20)
        self.assertEqual(
            fatal, {"v": 2, "type": "fatal", "code": "line_too_large", "message": "protocol input is invalid"}
        )
        self.assertEqual(core.process.wait(timeout=10), 1)

    def test_action_arguments_are_strict(self):
        core, _ = self.folder_core()
        core.ready()
        # A field of another action, and arguments that are not an object.
        # actions.rs `argument_shapes_are_per_action` has the per-action rows.
        for request_id, args in [("1", {"folderId": "docs", "path": "/x"}), ("3", [])]:
            result = core.action("folder.pause", request_id, args)
            self.assertEqual(
                result["error"], {"code": "invalid_action", "message": "action arguments are invalid"}, request_id
            )
        self.assertEqual(
            core.action("does.not-exist", "6")["error"],
            {"code": "unsupported_action", "message": "action is not supported"},
        )
        self.assertEqual(core.request("action", "7", action="folder.suggest-id")["error"]["code"], "invalid_action")
        self.assertFalse(core.syncthing.calls("PATCH"))
        core.request("shutdown", "8")
        core.finish()


class FolderActionTests(CoreTest):
    def test_pause_resume_and_forget(self):
        core, _ = self.folder_core()
        core.ready()
        result = core.action("folder.pause", "1", {"folderId": "docs"})
        self.assertTrue(result["ok"], result)
        patch = core.syncthing.calls("PATCH")
        self.assertEqual(
            [(c["target"], json.loads(c["body"])) for c in patch], [("/rest/config/folders/docs", {"paused": True})]
        )
        self.assertEqual(patch[0]["headers"].get("Content-Type"), "application/json")
        self.assertTrue(core.latest_state()["folders"][0]["paused"])
        self.assertEqual(
            core.action("folder.pause", "2", {"folderId": "docs"})["error"],
            {"code": "folder_paused", "message": "folder is already paused"},
        )
        result = core.action("folder.forget", "3", {"folderId": "docs"})
        self.assertTrue(result["ok"], result)
        self.assertEqual([c["target"] for c in core.syncthing.calls("DELETE")], ["/rest/config/folders/docs"])
        self.assertEqual(core.latest_state()["folders"], None)
        self.assertEqual(
            core.action("folder.resume", "4", {"folderId": "docs"})["error"],
            {"code": "folder_missing", "message": "folder is no longer configured"},
        )
        core.request("shutdown", "5")
        core.finish()

    def test_forget_requires_a_paused_folder(self):
        core, _ = self.folder_core()
        core.ready()
        self.assertEqual(
            core.action("folder.forget", "1", {"folderId": "docs"})["error"],
            {"code": "folder_active", "message": "folder must be paused before it is forgotten"},
        )
        self.assertEqual(
            core.action("folder.resume", "2", {"folderId": "docs"})["error"],
            {"code": "folder_active", "message": "folder is already active"},
        )
        self.assertFalse(core.syncthing.calls("DELETE"))
        # A folder whose path changed behind the snapshot is refused.
        core.syncthing.state["folders"][0]["path"] = "/elsewhere"
        self.assertEqual(
            core.action("folder.pause", "3", {"folderId": "docs"})["error"],
            {"code": "folder_changed", "message": "folder changed before the action"},
        )
        self.assertFalse(core.syncthing.calls("PATCH"))
        core.request("shutdown", "4")
        core.finish()

    def test_suggest_id_and_recheck_errors(self):
        core, _ = self.folder_core()
        core.syncthing.state["status"]["docs"]["pullErrors"] = 1
        core.ready()
        core.request("refresh", "0")
        result = core.action("folder.suggest-id", "1")
        self.assertEqual(result["data"], {"folderId": "abcdefghij"})
        self.assertEqual(
            core.syncthing.calls(prefix="/rest/svc/random")[-1]["target"], "/rest/svc/random/string?length=10"
        )
        core.syncthing.state["random"] = "short"
        self.assertEqual(
            core.action("folder.suggest-id", "2")["error"],
            {"code": "suggestion_invalid", "message": "Syncthing returned an invalid folder ID"},
        )
        result = core.action("folder.recheck-errors", "3")
        self.assertTrue(result["ok"], result)
        self.assertEqual([c["target"] for c in core.syncthing.calls("POST")], ["/rest/db/scan?folder=docs"])
        core.request("shutdown", "4")
        core.finish()

    def test_add_existing_directory(self):
        core, _ = self.folder_core()
        core.ready()
        target = core.home / "Music"
        target.mkdir()
        (core.home / "link").symlink_to(target)
        args = {
            "folderId": "music-1",
            "path": str(core.home / "link") + "/",
            "createDirectory": False,
            "label": "",
            "deviceIds": [PEER_ID],
            "pendingDeviceId": "",
        }
        result = core.action("folder.add-existing", "1", args)
        self.assertEqual(result, {"v": 2, "type": "result", "id": "1", "ok": True, "data": {"folderId": "music-1"}})
        posted = json.loads(core.syncthing.calls("POST", "/rest/config/folders")[-1]["body"])
        self.assertEqual(posted["id"], "music-1")
        self.assertEqual(posted["label"], "Music")
        self.assertEqual(posted["path"], str(target))
        self.assertEqual(posted["paused"], False)
        self.assertEqual(posted["devices"], [{"deviceID": LOCAL_ID}, {"deviceID": PEER_ID}])
        self.assertEqual(posted["rescanIntervalS"], 3600)
        self.assertEqual(posted["minDiskFree"], {"value": 1, "unit": "%"})
        self.assertEqual([f["id"] for f in core.latest_state()["folders"]], ["docs", "music-1"])
        core.request("shutdown", "2")
        core.finish()

    def test_add_existing_rejections(self):
        core, docs = self.folder_core()
        core.ready()
        (core.home / "file").write_text("x")
        base = {"folderId": "new", "createDirectory": False, "label": "L", "deviceIds": [], "pendingDeviceId": ""}
        cases = [
            ({"path": "relative"}, "path_invalid", "folder path must be absolute"),
            ({"path": str(core.home / "missing" / "deeper")}, "path_missing", "folder path does not exist"),
            ({"path": str(core.home / "file")}, "path_invalid", "folder path is not a directory"),
            ({"path": str(docs / "inner")}, "path_missing", "folder path does not exist"),
            ({"path": str(core.home)}, "path_overlap", "folder path overlaps an existing folder"),
            ({"path": str(docs)}, "path_overlap", "folder path overlaps an existing folder"),
            ({"path": str(core.home / "bin"), "folderId": "docs"}, "folder_exists", "folder ID is already configured"),
            ({"path": str(core.home / "bin"), "folderId": "bad id"}, "folder_id_invalid", "folder ID is invalid"),
            ({"path": str(core.home / "bin"), "folderId": "x" * 129}, "folder_id_invalid", "folder ID is invalid"),
            (
                {"path": str(core.home / "bin"), "deviceIds": [OTHER_ID]},
                "device_invalid",
                "selected remote device is unavailable or untrusted",
            ),
            (
                {"path": str(core.home / "bin"), "deviceIds": [LOCAL_ID]},
                "device_invalid",
                "selected remote device is unavailable or untrusted",
            ),
            (
                {"path": str(core.home / "bin"), "pendingDeviceId": PEER_ID},
                "offer_missing",
                "selected folder offer is no longer available",
            ),
        ]
        for index, (override, code, message) in enumerate(cases):
            result = core.action("folder.add-existing", str(index), dict(base, **override))
            self.assertEqual(result.get("error"), {"code": code, "message": message}, override)
        self.assertFalse(core.syncthing.calls("POST", "/rest/config/folders"))
        core.request("shutdown", "x")
        core.finish()

    def test_accept_a_pending_offer(self):
        core = self.core(start=False)

        def offer(label, encrypted=False):
            return {"offeredBy": {PEER_ID: {"label": label, "receiveEncrypted": False, "remoteEncrypted": encrypted}}}

        core.syncthing.state["pendingFolders"] = {
            "offer-1": offer("Shared photos"),
            "enc-1": offer("Secret", encrypted=True),
            "offer-3": offer("Third"),
        }
        for name in ("Photos", "Other", "Enc", "Third"):
            (core.home / name).mkdir()
        core.start()
        core.ready()
        args = {
            "folderId": "offer-1",
            "path": str(core.home / "Photos"),
            "createDirectory": False,
            "label": "",
            "deviceIds": [PEER_ID],
            "pendingDeviceId": PEER_ID,
        }
        result = core.action("folder.add-existing", "1", args)
        self.assertTrue(result["ok"], result)
        posted = json.loads(core.syncthing.calls("POST", "/rest/config/folders")[-1]["body"])
        self.assertEqual(posted["label"], "Shared photos")
        self.assertEqual(posted["devices"], [{"deviceID": LOCAL_ID}, {"deviceID": PEER_ID}])
        # An encrypted share must never be accepted as a plain one, and an
        # accepted offer keeps the device that offered it.
        for request_id, override, error in [
            (
                "2",
                {"folderId": "offer-2", "path": str(core.home / "Other")},
                {"code": "offer_missing", "message": "selected folder offer is no longer available"},
            ),
            (
                "3",
                {"folderId": "enc-1", "path": str(core.home / "Enc")},
                {"code": "offer_encrypted", "message": "encrypted folder offers are unsupported"},
            ),
            (
                "4",
                {"folderId": "offer-3", "path": str(core.home / "Third"), "deviceIds": []},
                {"code": "offer_device_missing", "message": "offering device must remain selected"},
            ),
        ]:
            result = core.action("folder.add-existing", request_id, dict(args, **override))
            self.assertEqual(result.get("error"), error, override)
        self.assertEqual(len(core.syncthing.calls("POST", "/rest/config/folders")), 1)
        core.request("shutdown", "5")
        core.finish()

    def test_overlap_resolves_tilde_and_refuses_relative_paths(self):
        # A configured "~/Docs" is Syncthing's home (its `tilde`, not the
        # core's HOME), so a new folder inside it overlaps. A relative
        # configured path cannot be checked and refuses the add.
        core = self.core(start=False)
        st_home = core.home / "st-home"
        (st_home / "Docs" / "inner").mkdir(parents=True)
        (core.home / "Other").mkdir()
        core.syncthing.state["tilde"] = str(st_home)
        core.syncthing.state["folders"] = [fake_syncthing.folder("~/Docs")]
        core.start()
        core.ready()
        args = {"folderId": "new", "createDirectory": False, "label": "", "deviceIds": [], "pendingDeviceId": ""}
        result = core.action("folder.add-existing", "1", dict(args, path=str(st_home / "Docs" / "inner")))
        self.assertEqual(
            result.get("error"), {"code": "path_overlap", "message": "folder path overlaps an existing folder"}
        )
        with core.syncthing.lock:
            core.syncthing.state["folders"][0]["path"] = "Docs"
        result = core.action("folder.add-existing", "2", dict(args, path=str(core.home / "Other")))
        self.assertEqual(
            result.get("error"),
            {
                "code": "path_unresolved",
                "message": "cannot check folder overlap; set existing relative folder paths to absolute paths in Syncthing",
            },
        )
        self.assertFalse(core.syncthing.calls("POST", "/rest/config/folders"))
        core.request("shutdown", "3")
        core.finish()

    def test_actions_need_syncthing_online(self):
        # A stopped Syncthing has no listener left, so the daemon holds no copy.
        core = self.core(start=False, hold_listener=False)
        core.syncthing.close()
        core.start()
        state = core.ready()["state"]
        self.assertEqual(state["connection"]["phase"], "error")
        self.assertEqual(
            state["connection"]["error"], {"code": "connection", "message": "could not connect to Syncthing"}
        )
        for action, args in [
            ("folder.pause", {"folderId": "docs"}),
            ("folder.suggest-id", {}),
            ("folder.recheck-errors", {}),
            ("folder.add-existing", {"folderId": "x", "path": "/tmp"}),
        ]:
            self.assertEqual(
                core.action(action, action, args)["error"], {"code": "offline", "message": "Syncthing is not online"}
            )
        result = core.request("refresh", "r")
        self.assertEqual(result["error"], {"code": "connection", "message": "could not connect to Syncthing"})
        core.request("shutdown", "s")
        core.finish()


class LifecycleTests(CoreTest):
    def test_stop_and_start_run_the_exact_unit(self):
        core, _ = self.folder_core()
        core.ready()
        # Start a new owned monitor and lock holder on the next launch. Concurrent
        # API requests must see the same transition in this fixture.
        previous = core.unit_process
        transition = threading.Lock()

        def service_down():
            with transition:
                if core.systemctl_state()["ActiveState"] != "active":
                    finish_unit(core.unit_process)
                    core.unit_process = None
                    return True
                if core.unit_process is None:
                    core.set_systemctl({})
                return False

        core.syncthing.down = service_down
        result = core.action("lifecycle.stop", "1")
        self.assertTrue(result["ok"], result)
        self.assertEqual(core.systemctl_state()["ActiveState"], "inactive")
        lifecycle = core.latest_state()["lifecycle"]
        self.assertEqual((lifecycle["active"], lifecycle["canControl"]), (False, True))
        self.assertEqual(lifecycle["classification"], "stopped-candidate")
        self.assertTrue(lifecycle["canStart"])
        self.assertFalse(core.latest_state()["connection"]["online"])
        result = core.action("lifecycle.start", "3")
        self.assertTrue(result["ok"], result)
        self.assertTrue(core.latest_state()["connection"]["online"])
        self.assertIsNotNone(previous.poll())
        self.assertNotEqual(core.unit_process.pid, previous.pid)
        self.assertEqual(core.latest_state()["lifecycle"]["classification"], "managed")
        # Already in the requested state: nothing runs.
        self.assertTrue(core.action("lifecycle.start", "2")["ok"])
        calls = [c for c in core.calls() if c[0] == "systemctl"]
        actions = [c for c in calls if c != SHOW]
        self.assertEqual(actions, [["systemctl", "--user", "stop", UNIT], ["systemctl", "--user", "start", UNIT]])
        self.assertTrue(all(c == SHOW for c in calls if c not in actions))
        self.assertEqual({tuple(c) for c in core.calls() if c[0] == "busctl"}, {tuple(BUSCTL), tuple(MANAGER)})
        core.request("shutdown", "4")
        core.finish()

    def test_lifecycle_failures_are_sanitized(self):
        core, _ = self.folder_core(systemctl={"fail_action": True})
        core.ready()
        result = core.action("lifecycle.stop", "1")
        self.assertEqual(
            result["error"], {"code": "lifecycle_failed", "message": "authorized user-service action failed"}
        )
        # A unit whose argv can't be read gets no controls.
        core.set_systemctl({"busctl": "fail"})
        core.request("refresh", "2")
        lifecycle = core.latest_state()["lifecycle"]
        self.assertEqual(lifecycle.get("error"), "could not inspect authorized user service")
        self.assertEqual((lifecycle["targetMatch"], controls(lifecycle)), (False, EXTERNAL))
        self.assertEqual(core.action("lifecycle.stop", "3")["error"]["code"], "lifecycle_forbidden")
        core.set_systemctl({"fail": True})
        core.request("refresh", "4")
        lifecycle = core.latest_state()["lifecycle"]
        self.assertEqual(lifecycle["error"], "could not inspect authorized user service")
        self.assertFalse(lifecycle["available"])
        self.assertFalse(lifecycle["canControl"])
        core.request("shutdown", "5")
        core.finish()
        self.assertNotIn(b"Canary", core.raw + core.stderr)

    def test_a_unit_for_another_config_is_external(self):
        # The GUI stays authenticated while the inspected unit changes its config.
        core, _ = self.folder_core(
            tls=True, systemctl={"ExecStart": ["/usr/bin/syncthing", "serve", "--home=/srv/other"]}
        )
        lifecycle = core.ready()["state"]["lifecycle"]
        self.assertEqual(
            (lifecycle["targetMatch"], lifecycle["classification"], lifecycle["canControl"]), (False, "external", False)
        )
        self.assertEqual(
            core.action("lifecycle.stop", "1")["error"],
            {"code": "lifecycle_forbidden", "message": "lifecycle binding does not apply to this target"},
        )
        # The unit's environment or a -H/-C/--config option names the directory.
        for index, (overrides, matches) in enumerate(
            [
                ({"Environment": ["STHOMEDIR=" + str(core.config_dir)]}, True),
                ({"ExecStart": ["/usr/bin/syncthing", "serve", "-H", "/srv/x"]}, False),
                (
                    {
                        "ExecStart": [
                            "/usr/bin/syncthing",
                            "serve",
                            "-C" + str(core.config_dir),
                            "--data",
                            str(core.config_dir),
                        ]
                    },
                    True,
                ),
                (
                    {
                        "ExecStart": [
                            "/usr/bin/syncthing",
                            "serve",
                            "--config",
                            "/srv/x",
                            "--data",
                            str(core.config_dir),
                        ]
                    },
                    False,
                ),
                ({"LoadState": "not-found"}, False),
                ({"FragmentPath": ""}, False),
            ]
        ):
            core.set_systemctl(overrides)
            self.assertTrue(core.request("refresh", f"config-{index}")["ok"], overrides)
            self.assertEqual(core.latest_state()["lifecycle"]["targetMatch"], matches, overrides)
        self.assertFalse([c for c in core.calls() if c[0] == "systemctl" and c != SHOW])
        core.request("shutdown", "4")
        core.finish()

    def test_short_equals_directory_is_relative(self):
        core, _ = self.folder_core(tls=True)
        core.ready()
        home = str(core.config_dir)
        argv = ["/usr/bin/syncthing", "serve"]
        for index, (flags, expected) in enumerate(
            [
                (["-H=" + home], EXTERNAL),
                (["-H", home], MANAGED),
                (["-C=" + home], EXTERNAL),
                (["-H" + home], MANAGED),
                (["-C", home, "-D=" + home], EXTERNAL),
                (["--home=" + home], MANAGED),
            ]
        ):
            core.set_systemctl({"ExecStart": argv + flags})
            self.assertTrue(core.request("refresh", f"flags-{index}")["ok"], flags)
            self.assertEqual(controls(core.latest_state()["lifecycle"]), expected, flags)

    def test_changed_manager_environment_cannot_authorize_stop(self):
        core = self.core(start=False)
        manager = ["HOME=" + str(core.home), "STHOMEDIR=/srv/other", "UNRELATED=private-Canary-847"]
        core.set_systemctl({"ManagerEnvironment": manager})
        core.start()
        self.assertEqual(controls(core.ready()["state"]["lifecycle"]), EXTERNAL)
        # Only the manager changes. The running daemon keeps its launch environment.
        state = core.systemctl_state()
        state["ManagerEnvironment"] = [f"HOME={core.home}", f"STHOMEDIR={core.config_dir}"]
        core.systemctl_path.write_text(json.dumps(state))
        result = core.action("lifecycle.stop", "changed")
        self.assertEqual(result.get("error", {}).get("code"), "lifecycle_forbidden", result)
        self.assertFalse([c for c in core.calls() if c[:3] == ["systemctl", "--user", "stop"]])
        core.request("shutdown", "done")
        core.finish()
        self.assertNotIn(b"Canary", core.raw + core.stderr)

    def test_running_default_survives_a_change_to_the_next_launch(self):
        core = self.core(start=False)
        launch = [f"HOME={core.home}", f"XDG_STATE_HOME={core.home / 'state'}", "UNRELATED=private-Canary-847"]
        core.set_systemctl({"ManagerEnvironment": launch})
        core.start()
        self.assertEqual(controls(core.ready()["state"]["lifecycle"]), MANAGED)
        state = core.systemctl_state()
        state["ManagerEnvironment"] = [f"HOME={core.home}", "STHOMEDIR=/srv/other"]
        core.systemctl_path.write_text(json.dumps(state))
        core.request("refresh", "next-home")
        self.assertEqual(controls(core.latest_state()["lifecycle"]), MANAGED)
        self.assertNotIn(MANAGER, core.calls())
        core.request("shutdown", "done")
        core.finish()
        self.assertNotIn(b"Canary", core.raw + core.stderr)

    def test_restored_legacy_config_does_not_select_another_running_daemon(self):
        core = self.core(start=False)
        legacy = core.home / "config" / "syncthing"
        legacy.mkdir(parents=True)
        restored = legacy / "config.xml"
        restored.write_bytes(core.config_path.read_bytes())
        core.env["FAKE_SYNCTHING_CONFIG"] = str(restored)
        core.start()
        state = core.ready()["state"]
        self.assertEqual(controls(state["lifecycle"]), EXTERNAL)
        self.assertEqual(state["connection"].get("error"), UNVERIFIED)
        self.assertFalse(core.syncthing.calls("GET", "/rest/system/status"))
        result = core.action("lifecycle.stop", "restored")
        self.assertEqual(result["error"]["code"], "lifecycle_forbidden")
        core.syncthing.down = lambda: True
        self.assertFalse(core.action("lifecycle.stop", "offline")["ok"])
        self.assertNotIn(["systemctl", "--user", "stop", UNIT], core.calls())

    def test_stop_running_default_even_if_next_start_would_select_restored_config(self):
        core, _ = self.folder_core()
        self.assertEqual(controls(core.ready()["state"]["lifecycle"]), MANAGED)
        legacy = core.home / "config" / "syncthing"
        legacy.mkdir(parents=True)
        (legacy / "config.xml").write_bytes(core.config_path.read_bytes())
        core.syncthing.down = lambda: core.systemctl_state()["ActiveState"] != "active"
        result = core.action("lifecycle.stop", "original")
        self.assertTrue(result["ok"], result)
        self.assertIn(["systemctl", "--user", "stop", UNIT], core.calls())
        self.assertFalse(core.latest_state()["lifecycle"]["canStart"])

    def test_another_daemon_answering_with_matching_paths_is_external(self):
        core, _ = self.folder_core()
        self.assertEqual(controls(core.ready()["state"]["lifecycle"]), MANAGED)
        # The endpoint reports a different daemon's real, exclusively held lock.
        other = self.core(start=False)
        core.syncthing.state["paths"]["lockFile"] = str(other.home / "syncthing.lock")
        result = core.action("lifecycle.stop", "wrong-daemon")
        self.assertEqual(result.get("error", {}).get("code"), "lifecycle_forbidden", result)
        self.assertNotIn(["systemctl", "--user", "stop", UNIT], core.calls())

    def test_stopped_unit_requires_an_installed_daemon_invocation(self):
        core = self.core(start=False)
        core.syncthing.down = lambda: True
        core.start()
        core.ready()
        home = str(core.config_dir)
        for index, args in enumerate(
            (
                ["/usr/bin/syncthing", "paths", "--home", home],
                [str(core.home / "missing/syncthing"), "serve", "--home", home],
                ["/usr/bin/syncthing", "--home", home, "paths"],
                ["/usr/bin/syncthing", "serve", "--home", home, "--version"],
                ["/usr/bin/syncthing", "serve", "--home", home, "--invalid-option"],
                ["/usr/bin/syncthing", "serve", "--home", home, "--db-maintenance-interval=oops"],
                ["/usr/bin/syncthing", "serve", "--home", home, "--db-maintenance-interval", "-1h"],
                ["/usr/bin/syncthing", "serve", "--home", home, "--db-delete-retention-interval", "-1h"],
                [
                    "/usr/bin/syncthing",
                    "serve",
                    "--home",
                    home,
                    "--db-maintenance-interval=9223372036854775807ns.999999999999999999ns",
                ],
                ["/usr/bin/syncthing", "serve", "--home", home, "--db-maintenance-interval=9223372036854775808ns"],
                ["/usr/bin/syncthing", "serve", "--home", home, "--data", home],
            )
        ):
            with self.subTest(args=args):
                core.set_systemctl({"ActiveState": "inactive", "ExecStart": args})
                result = core.action("lifecycle.start", str(index))
                self.assertEqual(result.get("error", {}).get("code"), "lifecycle_forbidden", result)
        self.assertNotIn(["systemctl", "--user", "start", UNIT], core.calls())
        for mode in ([], ["serve"]):
            core.set_systemctl(
                {
                    "ActiveState": "inactive",
                    "ExecStart": [
                        "/usr/bin/syncthing",
                        *mode,
                        "--home",
                        home,
                        "--log-level=INFO",
                        "--db-maintenance-interval=24h" if not mode else "--db-maintenance-interval=-1h",
                        "--db-delete-retention-interval",
                        "1h30m",
                        "--no-browser",
                    ],
                }
            )
            core.request("refresh", str(mode))
            self.assertTrue(core.latest_state()["lifecycle"]["canStart"])

    def test_completed_action_must_observe_the_requested_service(self):
        for action, after in (
            ("start", {"InvocationID": "e" * 32}),
            ("stop", {"LoadState": "not-found"}),
            ("stop", {"ActiveState": "deactivating"}),
            ("stop", {"fail": True}),
            ("stop", {"busctl": "hang"}),
            ("stop", {"FragmentPath": "/other/syncthing.service"}),
            ("stop", {"ExecStart": ["/usr/bin/syncthing", "serve", "--home=/srv/elsewhere"]}),
        ):
            with self.subTest(action=action, after=after):
                initial = "inactive" if action == "start" else "active"
                core = self.core(start=False, systemctl={"ActiveState": initial, "after_action": after})
                core.syncthing.down = lambda c=core: c.systemctl_state()["ActiveState"] != "active"
                core.start()
                core.ready()
                result = core.action("lifecycle." + action, "verify", timeout=14)
                self.assertFalse(result["ok"], (action, after, result))
                self.assertIn(["systemctl", "--user", action, UNIT], core.calls())

    def test_missing_or_oversized_process_evidence_forbids_control(self):
        core, _ = self.folder_core()
        self.assertEqual(controls(core.ready()["state"]["lifecycle"]), MANAGED)
        for mode in ("exited", "oversized"):
            if mode == "exited":
                core.unit_process.stdin.close()
                core.unit_process.wait(timeout=5)
            else:
                core.set_systemctl({"ManagerEnvironment": [f"HOME={core.home}", "UNRELATED=" + "x" * (64 << 10)]})
                state = core.systemctl_state()
                del state["ManagerEnvironment"]
                core.systemctl_path.write_text(json.dumps(state))
            result = core.action("lifecycle.stop", mode)
            self.assertEqual(result.get("error", {}).get("code"), "lifecycle_forbidden", (mode, result))
        self.assertFalse([c for c in core.calls() if c[:3] == ["systemctl", "--user", "stop"]])

    def test_replaced_service_during_action_probe_forbids_stop(self):
        core, _ = self.folder_core()
        self.assertEqual(controls(core.ready()["state"]["lifecycle"]), MANAGED)
        state = core.systemctl_state()
        state["replace_during_bus_read"] = True
        core.systemctl_path.write_text(json.dumps(state))
        result = core.action("lifecycle.stop", "replace")
        self.assertEqual(result.get("error", {}).get("code"), "lifecycle_forbidden", result)
        self.assertFalse([c for c in core.calls() if c[:3] == ["systemctl", "--user", "stop"]])

    def home_core(self, name):
        """A core, not started yet, whose Syncthing home is `name` in its
        temporary HOME (found through STHOMEDIR)."""
        core = self.core(start=False, tls=True)
        home = core.home / name
        home.mkdir()
        (core.config_dir / "https-cert.pem").rename(home / "https-cert.pem")
        core.config_path.rename(home / "config.xml")
        core.syncthing.state["paths"]["config"] = str(home / "config.xml")
        core.env["STHOMEDIR"] = str(home)
        return core, home

    def assert_unit_controls(self, core, rows):
        """Each row's unit state gives its controls after a refresh; a unit
        that is not for the selected Syncthing can't be stopped. Neighbouring
        rows differ, so each refresh publishes a new snapshot."""
        for request_id, (overrides, expected) in enumerate(rows):
            core.set_systemctl(overrides)
            core.request("refresh", f"refresh {request_id}")
            lifecycle = core.latest_state()["lifecycle"]
            self.assertEqual(controls(lifecycle), expected, overrides)
            if expected == EXTERNAL:
                stop = core.action("lifecycle.stop", f"stop {request_id}")
                self.assertEqual(stop["error"]["code"], "lifecycle_forbidden", overrides)
        self.assertFalse([c for c in core.calls() if c[0] == "systemctl" and c != SHOW])

    def test_a_unit_for_a_home_with_a_space_is_controlled(self):
        # The unit's argv and environment come from the bus with every
        # argument whole, so a home with a space matches its unit, and only
        # that home: a unit for a directory that begins with it runs another
        # Syncthing.
        core, home = self.home_core("My Sync")
        core.set_systemctl({"ExecStart": ["/usr/bin/syncthing", "serve", "--home", f"{home} -archive"]})
        core.start()
        self.assertEqual(controls(core.ready()["state"]["lifecycle"]), EXTERNAL)
        syncthing = ["/usr/bin/syncthing", "serve"]
        self.assert_unit_controls(
            core,
            [
                ({"ExecStart": syncthing + ["--home", str(home), "--no-browser"]}, MANAGED),
                ({"ExecStart": syncthing + ["--home", f"{home} Other"]}, EXTERNAL),
                ({"ExecStart": syncthing + [f"--config={home}", "--data", str(home)]}, MANAGED),
                ({"Environment": [f"STHOMEDIR={home} -archive", "STNORESTART=1"]}, EXTERNAL),
                ({"Environment": [f"STHOMEDIR={home}", "STNORESTART=1"]}, MANAGED),
            ],
        )
        core.request("shutdown", "1")
        core.finish()

    def test_uncertain_service_configurations_cannot_control_the_selected_instance(self):
        core, home = self.home_core("plugin-only")
        core.start()
        core.ready()
        argv = ["/usr/bin/syncthing", "serve", "--home", str(home)]
        self.assert_unit_controls(
            core,
            [
                ({"fixture_lock": "other-daemon.lock"}, EXTERNAL),
                ({"ManagerEnvironment": [f"HOME={core.home}", f"STCONFDIR={home}", f"STDATADIR={home}"]}, MANAGED),
                ({"ManagerEnvironment": [f"HOME={core.home}", "STCONFDIR=/srv/other"]}, EXTERNAL),
                ({"ExecStart": argv}, MANAGED),
                ({"ExecStart": argv, "EnvironmentFiles": [["/srv/syncthing.env", False]]}, EXTERNAL),
                ({"ExecStart": argv}, MANAGED),
                ({"ExecStart": argv + ["--config=/srv/other"]}, EXTERNAL),
                (
                    {
                        "ExecStart": ["/usr/bin/syncthing", "serve", "--data", str(home)],
                        "Environment": [f"STCONFDIR={home}"],
                    },
                    MANAGED,
                ),
                ({"fixture_lock": "other-daemon.lock"}, EXTERNAL),
                ({"Environment": [f"STHOMEDIR={home}"], "UnsetEnvironment": ["TMPDIR"]}, MANAGED),
                ({"Environment": [f"STHOMEDIR={home}"], "UnsetEnvironment": ["STHOMEDIR"]}, EXTERNAL),
                ({"Environment": [f"STHOMEDIR={home}"]}, MANAGED),
                ({"Environment": [f"STHOMEDIR={home}", "STCONFDIR=/srv/other"]}, EXTERNAL),
            ],
        )
        core.request("shutdown", "done")
        core.finish()

    def test_a_unit_for_a_longer_directory_is_external(self):
        # `systemctl show` prints a unit for "<home> -archive" like one for
        # <home> with one more option; the bus keeps them apart.
        core, home = self.home_core("Sync")
        core.start()
        core.ready()
        syncthing = ["/usr/bin/syncthing", "serve"]
        self.assert_unit_controls(
            core,
            [
                ({"ExecStart": syncthing + ["--home", f"{home} -archive", "--no-browser"]}, EXTERNAL),
                ({"ExecStart": syncthing + ["--home", str(home), "--no-browser"]}, MANAGED),
                ({"Environment": [f"STHOMEDIR={home} -archive", "STNORESTART=1"]}, EXTERNAL),
                ({"ExecStart": syncthing + ["-H", str(home)]}, MANAGED),
            ],
        )
        core.request("shutdown", "1")
        core.finish()

    def test_a_unit_that_wraps_syncthing_is_external(self):
        # Only syncthing's own argv says which configuration it runs. A
        # wrapper (a shell, env) holds the command in a string the core does
        # not parse, so its unit gets no controls, even when that string
        # names the selected directory. syncthing without options runs the
        # default configuration and keeps its controls.
        core, _ = self.folder_core(tls=True)
        core.ready()
        home = str(core.config_dir)
        self.assert_unit_controls(
            core,
            [
                ({"ExecStart": ["/bin/sh", "-c", "exec syncthing serve --home /srv/other"]}, EXTERNAL),
                ({"ExecStart": ["/usr/bin/syncthing", "serve"]}, MANAGED),
                ({"ExecStart": ["/bin/sh", "-c", f"exec syncthing serve --home {home}"]}, EXTERNAL),
                ({"ExecStart": ["/usr/bin/syncthing", "serve", "--home", home]}, MANAGED),
                ({"ExecStart": ["/usr/bin/env", f"STHOMEDIR={home}", "/usr/bin/syncthing", "serve"]}, EXTERNAL),
            ],
        )
        core.request("shutdown", "1")
        core.finish()

    def test_a_unit_with_a_variable_in_its_command_is_external(self):
        # The bus keeps a command's arguments as written: systemd replaces
        # $NAME and ${NAME} only when it starts the unit, and turns $$ into
        # $ unless the command has the ":" prefix, which the bus does not
        # show. An argument with a $ has no known value, so the unit gets no
        # controls. The selected home's name holds a literal "$$".
        core, home = self.home_core("Sync$$1")
        core.start()
        core.ready()
        syncthing = ["/usr/bin/syncthing", "serve"]
        self.assert_unit_controls(
            core,
            [
                (
                    {"ExecStart": syncthing + ["$ARGS"], "Environment": ["ARGS=--home /srv/other"]},
                    EXTERNAL,
                ),
                ({"Environment": [f"STHOMEDIR={home}"]}, MANAGED),
                (
                    {"ExecStart": syncthing + ["${ARGS}"], "Environment": [f"ARGS=--home={home}"]},
                    EXTERNAL,
                ),
                ({"Environment": [f"STHOMEDIR={home}"]}, MANAGED),
                # Started without the ":" prefix, this runs <HOME>/Sync$1.
                ({"ExecStart": syncthing + ["--home", str(home)]}, EXTERNAL),
            ],
        )
        core.request("shutdown", "1")
        core.finish()

    def test_a_hung_or_overlong_unit_read_gives_no_controls(self):
        # The bus read has the bounds of `systemctl show`: 3 s and 64 KiB.
        core, _ = self.folder_core()
        self.assertEqual(controls(core.ready()["state"]["lifecycle"]), MANAGED)
        failed = (EXTERNAL, "could not inspect authorized user service")
        core.set_systemctl({"busctl": "hang"})
        # Well inside the 10 s that a child without a deadline of its own gets.
        core.request("refresh", "hung", timeout=8)
        lifecycle = core.latest_state()["lifecycle"]
        self.assertEqual((controls(lifecycle), lifecycle.get("error")), failed)
        core.set_systemctl({})
        core.request("refresh", "answered")
        self.assertEqual(controls(core.latest_state()["lifecycle"]), MANAGED)
        # Refused even though it names the selected directory.
        core.set_systemctl({"ExecStart": ["/usr/bin/syncthing", "--home", str(core.config_dir), "x" * (64 << 10)]})
        core.request("refresh", "overlong")
        lifecycle = core.latest_state()["lifecycle"]
        self.assertEqual((controls(lifecycle), lifecycle.get("error")), failed)
        core.request("shutdown", "1")
        core.finish()

    def test_offline_start_after_an_authenticated_daemon_stops(self):
        for transition in ("between-reads", "deactivating", "last-api-reply"):
            with self.subTest(transition=transition):
                core = self.core()
                self.assertEqual(controls(core.ready()["state"]["lifecycle"]), MANAGED)
                unit = core.systemctl_state()
                if transition == "between-reads":
                    reply = dict(unit, after_show={"ActiveState": "inactive"})
                elif transition == "deactivating":
                    reply = dict(unit, ActiveState="deactivating")
                else:
                    reply = unit

                    def stop_on_last_reply(_handler, path, core=core, unit=unit):
                        if path == "/rest/system/paths":
                            core.systemctl_path.write_text(json.dumps(dict(unit, ActiveState="inactive")))
                            return False
                        return core.systemctl_state()["ActiveState"] == "inactive"

                    core.syncthing.before_reply = stop_on_last_reply
                core.systemctl_path.write_text(json.dumps(reply))
                core.request("refresh", "shutdown")
                core.syncthing.before_reply = None
                self.assertFalse(core.latest_state()["lifecycle"]["canControl"])
                core.systemctl_path.write_text(json.dumps(dict(unit, ActiveState="inactive")))
                core.syncthing.down = lambda c=core: c.systemctl_state()["ActiveState"] != "active"
                result = core.action("lifecycle.start", "restart")
                self.assertTrue(result["ok"], result)
                self.assertEqual(core.calls().count(["systemctl", "--user", "start", UNIT]), 1)
                core.request("shutdown", "done")
                core.finish()

    def test_start_recovers_after_the_advertised_process_exits(self):
        core = self.core()
        self.assertEqual(controls(core.ready()["state"]["lifecycle"]), MANAGED)
        unit = core.systemctl_state()
        # The captured active reply carries the old PID. The next show sees the completed stop.
        finish_unit(core.unit_process)
        core.unit_process = None
        unit["after_show"] = {"ActiveState": "inactive"}
        core.systemctl_path.write_text(json.dumps(unit))
        core.request("refresh", "shutdown")
        self.assertFalse(core.latest_state()["lifecycle"]["canControl"])
        core.set_systemctl({"ActiveState": "inactive"})
        core.syncthing.down = lambda: core.systemctl_state()["ActiveState"] != "active"
        result = core.action("lifecycle.start", "restart")
        self.assertTrue(result["ok"], result)
        self.assertEqual(core.calls().count(["systemctl", "--user", "start", UNIT]), 1)

    def test_stopped_confirmation_after_slow_hydration(self):
        core = self.core(flags=[*PLUGIN_FLAGS, "--probe-interval-seconds", "3600"])
        self.assertEqual(controls(core.ready()["state"]["lifecycle"]), MANAGED)
        unit = dict(core.systemctl_state(), ActiveState="inactive", show_delay=1.8, after_show={"show_delay": 0})
        core.systemctl_path.write_text(json.dumps(unit))
        confirmations = []

        def slow_paths(_handler, path):
            if path == "/rest/system/paths":
                time.sleep(3.6)
            if path == "/rest/system/status":
                confirmations.append(path)
            return False

        core.syncthing.before_reply = slow_paths
        result = core.action("lifecycle.start", "slow")
        self.assertEqual(result.get("error", {}).get("code"), "lifecycle_forbidden", result)
        self.assertEqual(len(confirmations), 2, "a fresh status must follow the inactive unit observation")
        self.assertTrue(core.latest_state()["connection"]["online"])
        core.syncthing.before_reply = None
        core.syncthing.down = lambda: True
        self.assertFalse(core.action("lifecycle.start", "offline")["ok"])
        self.assertNotIn(["systemctl", "--user", "start", UNIT], core.calls())

    def test_stalled_stopped_confirmation_times_out_the_inspection(self):
        core = self.core(flags=[*PLUGIN_FLAGS, "--probe-interval-seconds", "3600"])
        self.assertEqual(controls(core.ready()["state"]["lifecycle"]), MANAGED)
        core.set_systemctl({"ActiveState": "inactive"})
        after_paths = threading.Event()
        release = threading.Event()
        self.addCleanup(release.set)

        def stall(handler, path):
            if path == "/rest/system/paths":
                after_paths.set()
            if path == "/rest/system/status" and after_paths.is_set():
                handler.send_response(200)
                handler.send_header("Content-Length", "100")
                handler.end_headers()
                release.wait(14)
                return True
            return False

        core.syncthing.before_reply = stall
        result = core.action("lifecycle.start", "stall", timeout=7)
        self.assertEqual(result.get("error", {}).get("code"), "lifecycle_timeout", result)
        self.assertNotIn(["systemctl", "--user", "start", UNIT], core.calls())
        release.set()
        core.syncthing.before_reply = None
        core.syncthing.down = lambda: core.systemctl_state()["ActiveState"] == "inactive"
        self.assertTrue(core.action("lifecycle.start", "restart")["ok"])

    @contextmanager
    def managed_core_with_pending_poll(self, unit=None):
        core = self.core(
            start=False, tls=True, systemctl=unit, flags=[*PLUGIN_FLAGS, "--probe-interval-seconds", "3600"]
        )
        pending, release = threading.Event(), threading.Event()

        def hold_poll(handler, path):
            if path != "/rest/events":
                return False
            # The body uses the long-poll deadline once headers have arrived.
            handler.send_response(200)
            handler.send_header("Content-Length", "2")
            handler.end_headers()
            pending.set()
            release.wait()
            handler.wfile.write(b"[]")
            return True

        # An event failure can mark a snapshot stale or start its own unit inspection.
        # Keep one poll in flight so the explicit requests drive the ownership transitions.
        core.syncthing.before_reply = hold_poll
        try:
            core.start()
            self.assertEqual(controls(core.ready()["state"]["lifecycle"]), MANAGED)
            self.assertTrue(pending.wait(5), "the core did not request events")
            core.syncthing.before_reply = None
            yield core
        finally:
            release.set()

    def test_external_lock_owner_after_monitor_worker_exit(self):
        for reaped, disable_unit in ((False, False), (True, False), (True, True)):
            with self.subTest(reaped=reaped, disable_unit=disable_unit), self.managed_core_with_pending_poll() as core:
                fixture_worker(core.unit_process, b"exit")
                if reaped:
                    fixture_worker(core.unit_process, b"reap")
                    # A probe can notice departure before the new daemon answers.
                    core.request("refresh", "departed")
                    self.assertFalse(core.latest_state()["lifecycle"]["canControl"])
                with (core.home / "syncthing.lock").open("rb") as other:
                    fcntl.flock(other, fcntl.LOCK_EX | fcntl.LOCK_NB)
                    if disable_unit:
                        unit = dict(core.systemctl_state(), after_show={"UnitFileState": "disabled"})
                        core.systemctl_path.write_text(json.dumps(unit))
                    core.request("refresh", "other")
                    self.assertEqual(controls(core.latest_state()["lifecycle"]), EXTERNAL)
                fixture_worker(core.unit_process, b"restart")
                unit = core.systemctl_state()
                core.systemctl_path.write_text(json.dumps(dict(unit, ActiveState="inactive")))
                core.syncthing.down = lambda c=core: c.systemctl_state()["ActiveState"] == "inactive"
                result = core.action("lifecycle.start", "offline")
                self.assertEqual(result.get("error", {}).get("code"), "lifecycle_forbidden", result)
                self.assertNotIn(["systemctl", "--user", "start", UNIT], core.calls())
                core.systemctl_path.write_text(json.dumps(unit))
                core.request("refresh", "replacement")
                self.assertEqual(controls(core.latest_state()["lifecycle"]), MANAGED)
                core.request("shutdown", "done")
                core.finish()

    def test_start_stays_available_after_the_offline_event_retry(self):
        core = self.core(start=False, flags=[*PLUGIN_FLAGS, "--probe-interval-seconds", "1"])
        core.syncthing.close_connections = True
        core.start()
        self.assertEqual(controls(core.ready()["state"]["lifecycle"]), MANAGED)
        finish_unit(core.unit_process)
        core.unit_process = None
        unit = dict(core.systemctl_state(), ActiveState="inactive", MainPID=0)
        core.systemctl_path.write_text(json.dumps(unit))
        core.syncthing.close()
        core.request("refresh", "stopped")
        self.assertTrue(core.latest_state()["lifecycle"]["canStart"])
        # The next scheduled lifecycle probe runs only after the event poll.
        # Change a visible property so we can wait for that specific observation.
        unit = dict(core.systemctl_state(), ActiveState="failed")
        core.systemctl_path.write_text(json.dumps(unit))
        state = core.snapshot(lambda s: s["lifecycle"]["activeState"] == "failed")["state"]
        self.assertEqual(state["connection"]["error"]["code"], "connection")
        self.assertTrue(state["lifecycle"]["canStart"])

    def test_shutdown_after_the_last_worker_reply_still_allows_start(self):
        core = self.core(start=False, flags=[*PLUGIN_FLAGS, "--probe-interval-seconds", "3600"])
        polling = threading.Event()
        exited = threading.Event()
        finish_paths = threading.Event()
        self.addCleanup(exited.set)
        self.addCleanup(finish_paths.set)

        def last_reply(_handler, path):
            if path == "/rest/events":
                polling.set()
                return exited.wait(10)
            if path == "/rest/system/paths" and polling.is_set() and not exited.is_set():
                fixture_worker(core.unit_process, b"exit")
                exited.set()
                return not finish_paths.wait(10)
            return exited.is_set()

        core.syncthing.before_reply = last_reply
        core.start()
        self.assertEqual(controls(core.ready()["state"]["lifecycle"]), MANAGED)
        self.assertTrue(polling.wait(10))
        core.send({"v": 2, "type": "refresh", "id": "last-reply"})
        # The outstanding poll observes the shutdown before the final paths reply
        # reaches the refresh. Keep that newer connection observation visible.
        self.assertTrue(exited.wait(10))
        core.snapshot(lambda state: not state["connection"]["fresh"])
        finish_paths.set()
        result = core.wait_for(lambda frame: frame["type"] == "result" and frame["id"] == "last-reply")
        self.assertTrue(result["ok"], result.get("error"))
        self.assertFalse(core.latest_state()["connection"]["fresh"])
        self.assertFalse(core.latest_state()["lifecycle"]["canControl"])
        core.set_systemctl({"ActiveState": "inactive"})
        core.syncthing.before_reply = None
        core.syncthing.down = lambda: core.systemctl_state()["ActiveState"] == "inactive"
        self.assertTrue(core.action("lifecycle.start", "restart")["ok"])
        self.assertEqual(core.calls().count(["systemctl", "--user", "start", UNIT]), 1)

    def test_a_live_worker_can_give_its_last_reply_after_unlock(self):
        core = self.core(tls=True, flags=[*PLUGIN_FLAGS, "--probe-interval-seconds", "3600"])
        self.assertEqual(controls(core.ready()["state"]["lifecycle"]), MANAGED)
        fixture_worker(core.unit_process, b"unlock")
        with (core.home / "syncthing.lock").open("rb") as other:
            fcntl.flock(other, fcntl.LOCK_EX | fcntl.LOCK_NB)
            # Another holder alone cannot identify which daemon replied. This
            # former worker is still serving its final authenticated requests.
            for request in ("released", "last-reply"):
                core.request("refresh", request)
                self.assertFalse(core.latest_state()["lifecycle"]["canControl"])
        core.set_systemctl({"ActiveState": "inactive"})
        core.syncthing.down = lambda: core.systemctl_state()["ActiveState"] == "inactive"
        self.assertTrue(core.action("lifecycle.start", "restart")["ok"])
        self.assertEqual(core.calls().count(["systemctl", "--user", "start", UNIT]), 1)

    def test_replacement_worker_can_answer_after_unlock(self):
        for when in ("before-confirmation", "during-confirmation", "reaped-during-confirmation"):
            with self.subTest(when=when):
                core = self.core(tls=True, flags=[*PLUGIN_FLAGS, "--probe-interval-seconds", "3600"])
                self.assertEqual(controls(core.ready()["state"]["lifecycle"]), MANAGED)
                fixture_worker(core.unit_process, b"exit")
                fixture_worker(core.unit_process, b"reap")
                core.request("refresh", "departed")
                with (core.home / "syncthing.lock").open("rb") as other:
                    fcntl.flock(other, fcntl.LOCK_EX | fcntl.LOCK_NB)
                    paths = threading.Event()
                    started = threading.Event()

                    def replace(core=core, other=other, when=when, started=started):
                        fcntl.flock(other, fcntl.LOCK_UN)
                        fixture_worker(core.unit_process, b"restart")
                        fixture_worker(core.unit_process, b"unlock")
                        fcntl.flock(other, fcntl.LOCK_EX | fcntl.LOCK_NB)
                        if when == "reaped-during-confirmation":
                            fixture_worker(core.unit_process, b"exit")
                            fixture_worker(core.unit_process, b"reap")
                        started.set()

                    def reply(_handler, path, paths=paths, replace=replace, started=started):
                        if path == "/rest/system/paths":
                            paths.set()
                        elif path == "/rest/system/status" and paths.is_set() and not started.is_set():
                            replace()
                        return False

                    if when == "before-confirmation":
                        replace()
                    else:
                        core.syncthing.before_reply = reply
                    core.request("refresh", "last-reply")
                    self.assertTrue(started.is_set())
                    self.assertFalse(core.latest_state()["lifecycle"]["canControl"])
                core.syncthing.before_reply = None
                core.set_systemctl({"ActiveState": "inactive"})
                core.syncthing.down = lambda c=core: c.systemctl_state()["ActiveState"] == "inactive"
                core.request("refresh", "stopped")
                self.assertTrue(core.latest_state()["lifecycle"]["canStart"])
                core.request("shutdown", "done")
                core.finish()

    def test_departed_owner_is_discarded_before_the_next_inspection(self):
        for mode, remove_lock, reaped, expire in (
            ("worker", False, False, True),
            ("worker", True, False, True),
            ("worker", True, True, True),
            ("direct", True, False, True),
            ("direct", True, False, False),
            ("direct", True, True, True),
            ("monitor", True, False, True),
            ("monitor", True, False, False),
            ("activating", True, True, True),
            ("activating", True, True, False),
        ):
            unit = {"ExecStart": ["/usr/bin/syncthing", "serve", "--no-restart"]} if mode == "direct" else {}
            with (
                self.subTest(mode=mode, remove_lock=remove_lock, reaped=reaped, expire=expire),
                self.managed_core_with_pending_poll(unit) as core,
            ):
                unit = core.systemctl_state()
                process = core.unit_process
                if remove_lock:
                    fixture_worker(process, b"unlock")
                    (core.home / "syncthing.lock").unlink()
                    core.syncthing.down = lambda: True
                if mode == "worker":
                    fixture_worker(process, b"exit")
                    if reaped:
                        fixture_worker(process, b"reap")
                else:
                    # EOF stops either the direct daemon or the worker and its monitor.
                    process.stdin.close()
                    # A pidfd signals exit without reaping the zombie under inspection.
                    fd = os.pidfd_open(process.pid)
                    try:
                        self.assertTrue(select.select([fd], [], [], 5)[0], "fixture daemon did not exit")
                    finally:
                        os.close(fd)
                    if reaped:
                        process.wait(timeout=5)
                    if mode == "activating":
                        unit.update(ActiveState="activating", MainPID=0)
                if expire:
                    # Delay even the first show in the two CI cases. Status can arrive
                    # before any new manager reply has retired the departed identity.
                    first_show = remove_lock and (mode == "activating" or (mode == "worker" and not reaped))
                    delay = {"show_delay": 60} if first_show else {"after_show": {"show_delay": 60}}
                    core.systemctl_path.write_text(json.dumps(dict(unit, **delay)))
                    result = core.action("lifecycle.stop", "expired")
                    self.assertEqual(result.get("error", {}).get("code"), "lifecycle_timeout", result)
                    self.assertNotIn(["systemctl", "--user", "stop", UNIT], core.calls())
                else:
                    core.systemctl_path.write_text(json.dumps(unit))
                    core.request("refresh", "departed")
                    self.assertFalse(core.latest_state()["lifecycle"]["canControl"])

                # A different device reports status, then disconnects before it reports its
                # lock. The departed worker can no longer identify this as a conflict.
                core.systemctl_path.write_text(json.dumps(unit))
                core.syncthing.down = None
                core.syncthing.overrides[("GET", "/rest/system/status")] = (200, {"myID": OTHER_ID})
                core.syncthing.before_reply = lambda _handler, path: path == "/rest/system/paths"
                result = core.request("refresh", "disconnect")
                self.assertEqual(result.get("error", {}).get("code"), "connection", result)
                core.syncthing.overrides.clear()
                core.syncthing.before_reply = None
                core.set_systemctl({"ActiveState": "inactive"})
                core.syncthing.down = lambda c=core: c.systemctl_state()["ActiveState"] == "inactive"
                result = core.action("lifecycle.start", "restart")
                self.assertTrue(result["ok"], result)
                self.assertEqual(core.calls().count(["systemctl", "--user", "start", UNIT]), 1)
                core.request("shutdown", "done")
                core.finish()

    def test_stopped_external_daemon_survives_an_unreadable_unit_definition(self):
        core = self.core(systemctl={"ActiveState": "inactive", "busctl": "fail"})
        self.assertTrue(core.ready()["state"]["connection"]["online"])
        core.syncthing.down = lambda: core.systemctl_state()["ActiveState"] == "inactive"
        core.set_systemctl({"ActiveState": "inactive"})
        result = core.action("lifecycle.start", "external")
        self.assertEqual(result.get("error", {}).get("code"), "lifecycle_forbidden", result)
        self.assertNotIn(["systemctl", "--user", "start", UNIT], core.calls())

    def test_external_daemon_confirmation_requires_the_same_stopped_unit(self):
        for change, can_start in (
            ({"UnitFileState": "disabled"}, False),
            ({"FragmentPath": "/other/syncthing.service"}, True),
            ({"InvocationID": "e" * 32}, True),
            ({"ActiveState": "active"}, True),
        ):
            with self.subTest(change=change):
                core = self.core(systemctl={"ActiveState": "inactive", "busctl": "fail", "after_show": change})
                self.assertTrue(core.ready()["state"]["connection"]["online"])
                core.syncthing.down = lambda: True
                unit = core.systemctl_state()
                del unit["busctl"]
                unit["ActiveState"] = "inactive"
                core.systemctl_path.write_text(json.dumps(unit))
                core.request("refresh", "offline")
                self.assertEqual(core.latest_state()["lifecycle"]["canStart"], can_start)
                core.request("shutdown", "done")
                core.finish()

    def test_stopped_external_confirmation_reports_current_enablement(self):
        change = {"UnitFileState": "disabled"}
        for after_show in (change, {"after_show": change}):
            with self.subTest(after_show=after_show):
                core = self.core(systemctl={"ActiveState": "inactive", "after_show": after_show})
                state = core.ready()["state"]["lifecycle"]
                self.assertEqual(
                    (state["unitFileState"], state.get("error"), controls(state)), ("disabled", None, EXTERNAL)
                )
                core.syncthing.down = lambda: True
                core.request("refresh", "offline")
                self.assertFalse(core.latest_state()["lifecycle"]["canStart"])
                core.request("shutdown", "done")
                core.finish()

    def test_completed_definition_conflicts_survive_a_confirmation_timeout(self):
        for change, recover in (
            ({"MainPID": 0}, False),
            ({"MainPID": os.getpid(), "busctl": "hang"}, False),
            ({"ExecStart": ["/absent/wrapper"]}, False),
            ({"ExecStart": ["/absent/syncthing", "serve"]}, False),
            ({"Environment": ["STHOMEDIR=/first", "STHOMEDIR=/second"]}, False),
            ({"Environment": ["STHOMEDIR=/second"]}, False),
            ({"Environment": ["STHOMEDIR=/with\ttab"]}, False),
            ({"MainPID": "unknown"}, True),
            ({"Environment": ["malformed"]}, True),
            ({"busctl": "fail"}, True),
        ):
            with self.subTest(change=change):
                core = self.core(flags=[*PLUGIN_FLAGS, "--probe-interval-seconds", "3600"])
                self.assertEqual(controls(core.ready()["state"]["lifecycle"]), MANAGED)
                unit = core.systemctl_state()
                core.syncthing.down = lambda: True
                core.systemctl_path.write_text(json.dumps(dict(unit, **change, after_show={"show_delay": 60})))
                result = core.action("lifecycle.stop", "inspect")
                self.assertEqual(result.get("error", {}).get("code"), "lifecycle_timeout", result)
                self.assertNotIn(["systemctl", "--user", "stop", UNIT], core.calls())
                core.systemctl_path.write_text(json.dumps(unit))
                core.request("refresh", "offline")
                self.assertEqual(core.latest_state()["lifecycle"]["canControl"], recover)
                core.syncthing.down = None
                core.request("refresh", "authenticated")
                self.assertEqual(controls(core.latest_state()["lifecycle"]), MANAGED)
                core.request("shutdown", "done")
                core.finish()

    def test_stopped_daemon_confirmation_reports_a_new_authorization_rejection(self):
        core = self.core(start=False, systemctl={"ActiveState": "inactive"})

        def reject_after_paths(_handler, path):
            if path == "/rest/system/paths":
                core.syncthing.overrides[("GET", "/rest/system/status")] = (403, b"denied")
            return False

        core.syncthing.before_reply = reject_after_paths
        core.start()
        state = core.ready()["state"]
        connection = state["connection"]
        self.assertEqual(connection.get("phase"), "error", connection)
        self.assertEqual(connection["error"]["code"], "unauthorized")
        self.assertFalse(connection["authorized"])
        self.assertFalse(connection["online"])
        self.assertFalse(state["lifecycle"]["canControl"])

    def test_a_healthy_instance_with_an_inactive_unit_is_external(self):
        # Syncshell issue 45: a Syncthing that answers while the user unit is
        # inactive was started by someone else. No Start button, and it stays
        # so once that Syncthing goes away.
        core, _ = self.folder_core(systemctl={"ActiveState": "inactive"})
        state = core.ready()["state"]
        self.assertTrue(state["connection"]["online"])
        self.assertEqual(controls(state["lifecycle"]), ("external", False, False))
        core.syncthing.down = lambda: True
        core.request("refresh", "1")
        state = core.latest_state()
        self.assertFalse(state["connection"]["online"])
        self.assertEqual(controls(state["lifecycle"]), ("external", False, False))
        self.assertEqual(core.action("lifecycle.start", "2")["error"]["code"], "lifecycle_forbidden")
        self.assertFalse([c for c in core.calls() if c[0] == "systemctl" and c != SHOW])
        core.request("shutdown", "3")
        core.finish()

    def test_unverified_outage_allows_a_later_offline_start(self):
        core = self.core(start=False)
        core.syncthing.before_reply = lambda _handler, path: path == "/rest/system/status"
        core.start()
        self.assertEqual(controls(core.ready()["state"]["lifecycle"]), EXTERNAL)
        core.set_systemctl({"ActiveState": "inactive"})
        core.syncthing.before_reply = None
        core.syncthing.down = lambda: core.systemctl_state()["ActiveState"] == "inactive"
        result = core.action("lifecycle.start", "offline-start")
        self.assertTrue(result["ok"], result)
        self.assertEqual(controls(core.latest_state()["lifecycle"]), MANAGED)

    def test_failed_hydration_cannot_establish_the_first_owner(self):
        core = self.core(start=False)
        core.syncthing.before_reply = lambda _handler, path: path == "/rest/config/devices"
        core.start()
        state = core.ready()["state"]
        self.assertEqual(state["connection"]["error"]["code"], "connection")
        self.assertFalse(state["lifecycle"]["canControl"])
        self.assertNotIn("/rest/system/paths", [r["path"] for r in core.syncthing.requests])
        core.syncthing.down = lambda: True
        self.assertFalse(core.action("lifecycle.stop", "offline")["ok"])
        self.assertNotIn(["systemctl", "--user", "stop", UNIT], core.calls())

    def test_expired_confirmation_keeps_the_last_observed_transition(self):
        core = self.core(systemctl={"after_action": {"ActiveState": "deactivating"}})
        self.assertEqual(controls(core.ready()["state"]["lifecycle"]), MANAGED)
        core.syncthing.down = lambda: core.systemctl_state()["ActiveState"] == "deactivating"
        result = core.action("lifecycle.stop", "stuck", timeout=14)
        self.assertEqual(result.get("error", {}).get("code"), "lifecycle_timeout", result)
        lifecycle = core.latest_state()["lifecycle"]
        self.assertEqual(lifecycle.get("activeState"), "deactivating", lifecycle)
        self.assertTrue(lifecycle["available"])
        self.assertEqual(core.calls().count(["systemctl", "--user", "stop", UNIT]), 1)

    def test_show_timeout_after_deactivating_preserves_transition(self):
        core = self.core(systemctl={"after_action": {"ActiveState": "deactivating", "after_show": {"show_delay": 60}}})
        self.assertEqual(controls(core.ready()["state"]["lifecycle"]), MANAGED)
        core.syncthing.down = lambda: core.systemctl_state()["ActiveState"] == "deactivating"
        result = core.action("lifecycle.stop", "stop", timeout=14)
        self.assertEqual(result.get("error", {}).get("code"), "lifecycle_timeout", result)
        state = core.latest_state()["lifecycle"]
        self.assertEqual(state.get("activeState"), "deactivating", state)
        self.assertTrue(state["available"])
        self.assertEqual(core.calls().count(["systemctl", "--user", "stop", UNIT]), 1)

    def test_command_timeout_keeps_preflight_evidence(self):
        for command in ("busctl", "confirming-show", "paths"):
            with self.subTest(command=command):
                core = self.core()
                self.assertEqual(controls(core.ready()["state"]["lifecycle"]), MANAGED)
                unit = core.systemctl_state()
                if command == "paths":
                    unit["ActiveState"] = "inactive"
                    core.syncthing.down = lambda c=core: c.systemctl_state()["ActiveState"] == "inactive"
                    normal_paths = (core.home / "paths").read_bytes()
                    (core.home / "paths").write_text("import time\ntime.sleep(60)\n")
                    slow = unit
                elif command == "busctl":
                    slow = dict(unit, busctl="hang")
                else:
                    slow = dict(unit, after_show={"show_delay": 60})
                core.systemctl_path.write_text(json.dumps(slow))
                action = "start" if command == "paths" else "stop"
                started = time.monotonic()
                result = core.action("lifecycle." + action, "timeout", timeout=14)
                self.assertLess(time.monotonic() - started, 8, command)
                self.assertEqual(result.get("error", {}).get("code"), "lifecycle_timeout", result)
                self.assertEqual(controls(core.latest_state()["lifecycle"]), MANAGED)
                self.assertNotIn(["systemctl", "--user", action, UNIT], core.calls())
                if command == "paths":
                    (core.home / "paths").write_bytes(normal_paths)
                else:
                    core.syncthing.down = lambda: True
                core.systemctl_path.write_text(json.dumps(unit))
                result = core.action("lifecycle." + action, "offline-retry")
                self.assertTrue(result["ok"], result)
                core.request("shutdown", "done")
                core.finish()

    def test_offline_actions_after_inconclusive_online_inspection(self):
        for case in ("same-owner", "changed-owner", "stopped"):
            with self.subTest(case=case):
                core = self.core(systemctl={"busctl": "fail"} if case == "stopped" else {})
                state = core.ready()["state"]
                unit = core.systemctl_state()
                if case != "stopped":
                    self.assertEqual(controls(state["lifecycle"]), MANAGED)
                    core.systemctl_path.write_text(json.dumps(dict(unit, busctl="fail")))
                    core.request("refresh", "inspection-failed")
                self.assertEqual(controls(core.latest_state()["lifecycle"]), EXTERNAL)
                if case == "stopped":
                    core.set_systemctl({"ActiveState": "inactive"})
                elif case == "changed-owner":
                    core.set_systemctl({})
                else:
                    core.systemctl_path.write_text(json.dumps(unit))
                core.syncthing.down = lambda c=core, case=case: (
                    case != "stopped" or c.systemctl_state()["ActiveState"] == "inactive"
                )
                action = "start" if case == "stopped" else "stop"
                result = core.action("lifecycle." + action, "retry")
                self.assertEqual(result["ok"], case != "changed-owner", result)
                self.assertEqual(
                    core.calls().count(["systemctl", "--user", action, UNIT]), int(case != "changed-owner")
                )
                core.request("shutdown", "done")
                core.finish()

    def test_offline_stop_rechecks_a_temporarily_unavailable_lock(self):
        core = self.core()
        self.assertEqual(controls(core.ready()["state"]["lifecycle"]), MANAGED)
        core.syncthing.down = lambda: True
        lock = core.home / "syncthing.lock"
        inaccessible = core.home / "unavailable.lock"
        lock.rename(inaccessible)
        result = core.action("lifecycle.stop", "unavailable")
        self.assertEqual(result.get("error", {}).get("code"), "lifecycle_forbidden", result)
        stop = ["systemctl", "--user", "stop", UNIT]
        self.assertNotIn(stop, core.calls())
        inaccessible.rename(lock)
        result = core.action("lifecycle.stop", "restored")
        self.assertTrue(result["ok"], result)
        self.assertEqual(core.calls().count(stop), 1)

    def test_confirmation_change_preserves_only_the_same_owner(self):
        for change, recover in (
            ({"UnitFileState": "disabled"}, True),
            ({"MainPID": 0}, False),
            ({"MainPID": "unknown"}, True),
            ({"FragmentPath": ""}, False),
        ):
            with self.subTest(change=change):
                core = self.core()
                self.assertEqual(controls(core.ready()["state"]["lifecycle"]), MANAGED)
                unit = core.systemctl_state()
                core.systemctl_path.write_text(json.dumps(dict(unit, after_show=change)))
                core.request("refresh", "changed")
                self.assertFalse(core.latest_state()["lifecycle"]["canControl"])
                # Restore the original manager reply. A positive owner conflict must
                # survive this, while a change to enablement alone leaves the owner valid.
                core.systemctl_path.write_text(json.dumps(unit))
                core.syncthing.down = lambda: True
                result = core.action("lifecycle.stop", "offline")
                self.assertEqual(result["ok"], recover, result)
                self.assertEqual(core.calls().count(["systemctl", "--user", "stop", UNIT]), int(recover))
                core.request("shutdown", "done")
                core.finish()

    def test_expired_probe_preserves_only_uncontradicted_evidence(self):
        for case in ("preflight", "confirmation", "device", "unit", "argv", "wrapper", "inode", "unlocked"):
            with self.subTest(case=case):
                # Keep the delayed authenticated HTTP leg reachable when this case
                # deliberately removes the local lock proof.
                core = self.core(
                    start=False,
                    tls=case in ("inode", "unlocked"),
                    flags=[*PLUGIN_FLAGS, "--probe-interval-seconds", "3600"],
                )
                if case in ("inode", "unlocked"):
                    core.set_systemctl({"ExecStart": ["/usr/bin/syncthing", "serve", "--home", str(core.config_dir)]})
                core.start()
                self.assertEqual(controls(core.ready()["state"]["lifecycle"]), MANAGED)
                if case == "device":
                    core.syncthing.overrides[("GET", "/rest/system/status")] = (200, {"myID": OTHER_ID})
                release = threading.Event()
                self.addCleanup(release.set)

                def stall(handler, path, release=release, core=core):
                    if path != "/rest/system/paths" or not core.systemctl_state().get("show_delay"):
                        return False
                    handler.send_response(200)
                    handler.send_header("Content-Length", "100")
                    handler.end_headers()
                    release.wait(15)
                    return True

                core.syncthing.before_reply = stall
                # Keep the real invocation. HTTP uses its five seconds, then the
                # final show (or the unit read after conflicting evidence) expires.
                unit = core.systemctl_state()
                slow = dict(unit, show_delay=2.7)
                lock = core.home / "syncthing.lock"
                pinned = core.home / "original.lock"
                if case == "unlocked":
                    fixture_worker(core.unit_process, b"unlock")
                if case == "inode":
                    lock.rename(pinned)
                    lock.touch()
                changes = {
                    "device": {"busctl": "hang"},
                    "unit": {"busctl": "hang", "InvocationID": "e" * 32},
                    "argv": {"ExecStart": [*unit["ExecStart"], "--log-level=INFO"]},
                    "wrapper": {"ExecStart": ["/bin/sh", "-c", "exec syncthing serve"]},
                }
                slow.update(changes.get(case, {}))
                if case == "confirmation":
                    slow = dict(unit, after_action=slow)
                core.systemctl_path.write_text(json.dumps(slow))
                result = core.action("lifecycle.stop", "expired", timeout=14)
                self.assertEqual(result.get("error", {}).get("code"), "lifecycle_timeout", result)
                stop = ["systemctl", "--user", "stop", UNIT]
                self.assertEqual(core.calls().count(stop), int(case == "confirmation"))
                self.assertTrue(core.latest_state()["connection"]["online"], "expired hydration was published")
                release.set()
                core.systemctl_path.write_text(json.dumps(unit))
                core.syncthing.before_reply = None
                if case == "inode":
                    pinned.replace(lock)
                if case == "unlocked":
                    fixture_worker(core.unit_process, b"lock")
                if case in ("inode", "unlocked"):
                    core.syncthing.before_reply = lambda _handler, path: path == "/rest/system/status"
                else:
                    core.syncthing.down = lambda: True
                result = core.action("lifecycle.stop", "retry")
                self.assertEqual(result["ok"], case in ("preflight", "confirmation"), result)
                if case not in ("preflight", "confirmation"):
                    self.assertNotIn(["systemctl", "--user", "stop", UNIT], core.calls())
                    core.syncthing.overrides.clear()
                    core.syncthing.down = None
                    core.syncthing.before_reply = None
                    core.request("refresh", "reauthenticated")
                    self.assertEqual(controls(core.latest_state()["lifecycle"]), MANAGED)
                core.request("shutdown", "done")
                core.finish()

    def test_expired_probe_cannot_undo_auth_or_path_revocation(self):
        for changed in ("authorization", "lock-path"):
            with self.subTest(changed=changed):
                core = self.core(start=False, tls=True, flags=[*PLUGIN_FLAGS, "--probe-interval-seconds", "3600"])
                core.set_systemctl({"ExecStart": ["/usr/bin/syncthing", "serve", "--home", str(core.config_dir)]})
                core.start()
                self.assertEqual(controls(core.ready()["state"]["lifecycle"]), MANAGED)
                unit = core.systemctl_state()
                core.systemctl_path.write_text(json.dumps(dict(unit, show_delay=2.5, bus_delay=2.5)))
                # A complete REST reply contradicts the old proof. Both user-manager
                # reads succeed, but the confirming show exceeds the remaining time.
                if changed == "authorization":
                    reply = (403, b"denied")
                else:
                    moved = core.home / "moved" / "syncthing.lock"
                    moved.parent.mkdir()
                    moved.hardlink_to(core.home / "syncthing.lock")
                    reply = (200, dict(core.syncthing.state["paths"], lockFile=str(moved)))
                core.syncthing.overrides[("GET", "/rest/system/paths")] = reply

                def slow_paths(_handler, path):
                    if path == "/rest/system/paths":
                        time.sleep(3.5)
                    return False

                core.syncthing.before_reply = slow_paths
                result = core.action("lifecycle.stop", "expired", timeout=14)
                self.assertEqual(result.get("error", {}).get("code"), "lifecycle_timeout", result)
                core.systemctl_path.write_text(json.dumps(unit))
                core.syncthing.before_reply = None
                core.syncthing.down = lambda: True
                retry = core.action("lifecycle.stop", "offline")
                self.assertEqual(retry.get("error", {}).get("code"), "lifecycle_forbidden", retry)
                self.assertNotIn(["systemctl", "--user", "stop", UNIT], core.calls())
                core.syncthing.overrides.clear()
                core.syncthing.down = None
                self.assertTrue(core.request("refresh", "verified")["ok"])
                self.assertEqual(controls(core.latest_state()["lifecycle"]), MANAGED)
                core.request("shutdown", "done")
                core.finish()

    def test_mid_refresh_disconnect_requires_the_verified_lock_owner(self):
        for endpoint in ("/rest/system/status", "/rest/system/paths", "/rest/config/devices"):
            with self.subTest(endpoint=endpoint):
                core = self.core()
                self.assertEqual(controls(core.ready()["state"]["lifecycle"]), MANAGED)
                # Lose the connection here and at every subsequent authenticated read.
                outage = threading.Event()

                def drop(_handler, path, endpoint=endpoint, outage=outage):
                    if path == endpoint:
                        outage.set()
                    return path != "/rest/noauth/health" and outage.is_set()

                core.syncthing.before_reply = drop
                core.request("refresh", "disconnect")
                state = core.latest_state()
                self.assertFalse(state["connection"]["online"])
                self.assertEqual(state["connection"]["error"]["code"], "connection")
                self.assertTrue(state["lifecycle"]["canControl"], endpoint)
                core.set_systemctl({})
                result = core.action("lifecycle.stop", "replacement")
                self.assertEqual(result.get("error", {}).get("code"), "lifecycle_forbidden", result)
                self.assertNotIn(["systemctl", "--user", "stop", UNIT], core.calls())
                core.request("shutdown", "done")
                core.finish()

    def test_paths_outage_cannot_hide_changed_identity_or_invalid_hydration(self):
        core = self.core()
        self.assertEqual(controls(core.ready()["state"]["lifecycle"]), MANAGED)
        for index, (path, reply) in enumerate(
            [
                ("/rest/system/status", (200, {"myID": OTHER_ID})),
                ("/rest/config/devices", (403, b"denied")),
                ("/rest/config/devices", (200, b"bad json")),
            ]
        ):
            with self.subTest(path=path, reply=reply):
                core.syncthing.overrides[("GET", path)] = reply
                core.syncthing.before_reply = lambda _handler, path: path == "/rest/system/paths"
                result = core.action("lifecycle.stop", f"untrusted-{index}")
                self.assertEqual(result.get("error", {}).get("code"), "lifecycle_forbidden", result)
                self.assertNotIn(["systemctl", "--user", "stop", UNIT], core.calls())
                core.syncthing.overrides.clear()
                core.syncthing.before_reply = None
                core.request("refresh", f"restored-{index}")
                self.assertEqual(controls(core.latest_state()["lifecycle"]), MANAGED)

    def test_stop_rechecks_local_evidence_when_paths_hangs(self):
        core = self.core()
        self.assertEqual(controls(core.ready()["state"]["lifecycle"]), MANAGED)
        release = threading.Event()
        self.addCleanup(release.set)

        def withhold_paths(handler, path):
            if core.systemctl_state()["ActiveState"] == "inactive":
                return True
            if path == "/rest/system/paths":
                # A partial body waits for the overall HTTP deadline, past the header timeout.
                handler.send_response(200)
                handler.send_header("Content-Length", "100")
                handler.end_headers()
                handler.wfile.write(b"{")
                release.wait(14)
                return True
            return False

        core.syncthing.before_reply = withhold_paths
        result = core.action("lifecycle.stop", "timed-out-paths", timeout=14)
        self.assertTrue(result["ok"], result)
        self.assertIn(["systemctl", "--user", "stop", UNIT], core.calls())

    def stall_config_refresh(self, core):
        core.syncthing.wait_polling()
        stalled, release, resumed = threading.Event(), threading.Event(), threading.Event()
        self.addCleanup(release.set)

        def hold(handler, path):
            if path == "/rest/events" and release.is_set():
                resumed.set()
            if path == "/rest/system/paths" and not stalled.is_set():
                body = json.dumps(core.syncthing.state["paths"]).encode()
                handler.send_response(200)
                handler.send_header("Content-Length", str(len(body)))
                handler.end_headers()
                handler.wfile.write(body[:1])
                stalled.set()
                if release.wait(20):
                    handler.wfile.write(body[1:])
                return True
            return False

        core.syncthing.before_reply = hold
        core.syncthing.add_event("ConfigSaved", {})
        self.assertTrue(stalled.wait(5), "ConfigSaved did not reach the paths read")
        return release, resumed

    def test_stop_supersedes_stalled_config_refresh(self):
        core = self.core()
        self.assertEqual(controls(core.ready()["state"]["lifecycle"]), MANAGED)
        release, resumed = self.stall_config_refresh(core)
        # The action sees an outage and must verify the original local owner.
        core.syncthing.down = lambda: True
        result = core.action("lifecycle.stop", "stop", timeout=13)
        self.assertTrue(result["ok"], result)
        self.assertEqual(core.calls().count(["systemctl", "--user", "stop", UNIT]), 1)
        release.set()
        self.assertTrue(resumed.wait(5), "event worker did not resume after the late paths reply")
        core.request("configure", "read-state", config={})
        state = core.latest_state()
        self.assertFalse(state["connection"]["online"])
        self.assertEqual(state["lifecycle"]["activeState"], "inactive")

    def test_stalled_config_refresh_cannot_restore_revoked_owner(self):
        core = self.core()
        self.assertEqual(controls(core.ready()["state"]["lifecycle"]), MANAGED)
        release, resumed = self.stall_config_refresh(core)
        core.syncthing.overrides[("GET", "/rest/config/devices")] = (403, b"denied")
        result = core.action("lifecycle.stop", "denied", timeout=13)
        self.assertEqual(result.get("error", {}).get("code"), "lifecycle_forbidden", result)
        release.set()
        self.assertTrue(resumed.wait(5))
        core.syncthing.down = lambda: True
        result = core.action("lifecycle.stop", "offline")
        self.assertEqual(result.get("error", {}).get("code"), "lifecycle_forbidden", result)
        self.assertNotIn(["systemctl", "--user", "stop", UNIT], core.calls())

    def test_stalled_config_refresh_cannot_authorize_a_replacement(self):
        for replacement in ("unit", "device"):
            with self.subTest(replacement=replacement):
                core = self.core()
                self.assertEqual(controls(core.ready()["state"]["lifecycle"]), MANAGED)
                if replacement == "device":
                    # Only the background refresh sees the authenticated device change.
                    core.syncthing.overrides[("GET", "/rest/system/status")] = (200, {"myID": OTHER_ID})
                release, _ = self.stall_config_refresh(core)
                if replacement == "unit":
                    core.set_systemctl({})
                core.syncthing.down = lambda: True
                result = core.action("lifecycle.stop", "replacement", timeout=13)
                self.assertEqual(result.get("error", {}).get("code"), "lifecycle_forbidden", result)
                self.assertNotIn(["systemctl", "--user", "stop", UNIT], core.calls())
                release.set()
                core.request("shutdown", "done")
                core.finish()

    def test_offline_default_needs_verified_identity_but_explicit_home_can_stop(self):
        core = self.core(start=False)
        core.syncthing.down = lambda: True
        core.start()
        state = core.ready()["state"]
        self.assertFalse(state["connection"]["online"])
        self.assertFalse(state["lifecycle"]["canControl"])
        self.assertFalse(core.action("lifecycle.stop", "unverified")["ok"])
        core.syncthing.down = None
        core.request("refresh", "verified")
        self.assertEqual(controls(core.latest_state()["lifecycle"]), MANAGED)
        core.syncthing.down = lambda: True
        core.request("refresh", "outage")
        self.assertTrue(core.latest_state()["lifecycle"]["canControl"])
        core.set_systemctl({})
        core.request("refresh", "new-invocation")
        self.assertFalse(core.latest_state()["lifecycle"]["canControl"])
        core.set_systemctl({"ExecStart": ["/usr/bin/syncthing", "serve", "--home", str(core.config_dir)]})
        core.request("refresh", "explicit")
        self.assertTrue(core.latest_state()["lifecycle"]["canControl"])
        for index, flags in enumerate(
            (["--config", str(core.config_dir)], ["--home", str(core.config_dir), "--data", "/other"])
        ):
            core.set_systemctl({"ActiveState": "activating", "ExecStart": ["/usr/bin/syncthing", "serve", *flags]})
            core.request("refresh", f"bad-directories-{index}")
            self.assertFalse(core.latest_state()["lifecycle"]["canControl"], flags)
            self.assertEqual(core.action("lifecycle.stop", f"denied-{index}")["error"]["code"], "lifecycle_forbidden")
        core.request("shutdown", "1")
        core.finish()

    def test_a_flatpak_configuration_gets_no_service_control(self):
        # Discovery falls back to SyncThingy's Flatpak config; the native
        # syncthing.service must never count as its unit.
        core = self.core(start=False, tls=True)
        core.write_config(tls=False, address=core.syncthing.address)
        flatpak = core.home / ".var/app/com.github.zocker_160.SyncThingy/config/syncthing/config.xml"
        flatpak.parent.mkdir(parents=True)
        (core.config_dir / "https-cert.pem").rename(flatpak.parent / "https-cert.pem")
        core.config_path.rename(flatpak)
        (core.home / "syncthing.lock").rename(flatpak.parent / "syncthing.lock")
        core.syncthing.state["paths"].update(config=str(flatpak), lockFile=str(flatpak.parent / "syncthing.lock"))
        core.start()
        state = core.ready()["state"]
        self.assertTrue(state["connection"]["online"], state["connection"])
        self.assertEqual(state["connection"]["endpoint"], "https://" + core.syncthing.address)
        lifecycle = state["lifecycle"]
        self.assertEqual(lifecycle["targetMatch"], False)
        self.assertEqual(controls(lifecycle), ("external", False, False))
        self.assertEqual(core.action("lifecycle.stop", "1")["error"]["code"], "lifecycle_forbidden")
        self.assertFalse([c for c in core.calls() if c[0] == "systemctl" and c != SHOW])
        core.request("shutdown", "2")
        core.finish()

    def test_without_authority_nothing_runs(self):
        core, _ = self.folder_core(flags=["--probe-interval-seconds", "15"])
        lifecycle = core.ready()["state"]["lifecycle"]
        self.assertEqual(
            lifecycle,
            {
                "kind": "systemd-user",
                "classification": "external",
                "available": False,
                "active": False,
                "authorized": False,
                "targetMatch": False,
                "canControl": False,
                "canStart": False,
            },
        )
        self.assertEqual(core.action("lifecycle.start", "1")["error"]["code"], "lifecycle_forbidden")
        self.assertFalse([c for c in core.calls() if c[0] in ("systemctl", "busctl")])
        core.request("shutdown", "2")
        core.finish()


class ArgumentTests(CoreTest):
    def run_core(self, flags, config=True):
        core = self.core(flags=flags, config=config, start=False)
        core.start()
        code = core.finish()
        return core, code

    def test_invalid_invocations_exit_before_hello(self):
        # One row per kind of refusal; mod.rs `go_flag_rules_and_syncshell_checks`
        # has the parser's other rows. The reason is one line on stderr.
        for flags, reason in (
            (["--unknown"], "invalid command arguments"),
            # Both ends of the range: 0 would probe systemctl on every pass.
            (["--probe-interval-seconds", "0"], "probe interval must be between 1 and 3600 seconds"),
            (["--probe-interval-seconds", "3601"], "probe interval must be between 1 and 3600 seconds"),
            (["--lifecycle-authorized"], "authorized lifecycle binding is incomplete"),
            (
                ["--lifecycle-authorized", "--lifecycle-kind", "systemd-user", "--lifecycle-unit", "a\nb.service"],
                "lifecycle unit is invalid",
            ),
        ):
            with self.subTest(flags=flags):
                core, code = self.run_core(flags)
                self.assertEqual(code, 1)
                self.assertEqual(core.frames, [])
                self.assertEqual(core.stderr, f"foamy-syncthing-helper: {reason}\n".encode())

    def test_missing_configuration_exits_before_hello(self):
        core, code = self.run_core(PLUGIN_FLAGS, config=False)
        self.assertEqual(code, 1)
        self.assertEqual(core.frames, [])
        self.assertIn(b"Syncthing configuration was not found", core.stderr)

    def test_explicit_config_and_expected_identity(self):
        core = self.core(start=False)
        other = core.home / "elsewhere" / "config.xml"
        other.parent.mkdir()
        core.config_path.rename(other)
        core.set_systemctl(
            {"Environment": [f"STHOMEDIR={other.parent}"], "fixture_lock": str(other.parent / "syncthing.lock")}
        )
        core.syncthing.state["paths"].update(config=str(other), lockFile=str(other.parent / "syncthing.lock"))
        core.flags = ["--config", str(other), "--expected-device-id", " " + LOCAL_ID + " "]
        core.start()
        state = core.ready()["state"]
        self.assertTrue(state["connection"]["online"])
        core.request("shutdown", "1")
        core.finish()
        core = self.core(flags=["--expected-device-id", PEER_ID] + PLUGIN_FLAGS)
        state = core.ready()["state"]
        self.assertEqual(
            state["connection"]["error"],
            {"code": "identity", "message": "Syncthing device identity does not match the selected target"},
        )
        self.assertFalse(state["connection"]["online"])
        self.assertEqual((state["lifecycle"]["classification"], state["lifecycle"]["canControl"]), ("external", False))
        core.request("shutdown", "2")
        core.finish()

    def test_configuration_discovery(self):
        # Two candidates: `syncthing paths` decides.
        core = self.core(start=False)
        second = core.home / "config" / "syncthing" / "config.xml"
        second.parent.mkdir(parents=True)
        second.write_text("<configuration/>")
        core.env["FAKE_SYNCTHING_CONFIG"] = str(core.config_path)
        core.set_systemctl({"Environment": [f"STCONFDIR={core.config_dir}", f"STDATADIR={core.home}"]})
        core.start()
        self.assertTrue(core.ready()["state"]["connection"]["online"])
        self.assertIn(["syncthing", "paths"], core.calls())
        core.request("shutdown", "1")
        core.finish()
        # Ambiguous without an answer from `syncthing paths`.
        core = self.core(start=False)
        core.env["FAKE_SYNCTHING_CONFIG"] = ""
        second = core.home / "config" / "syncthing" / "config.xml"
        second.parent.mkdir(parents=True)
        second.write_text("<configuration/>")
        core.start()
        self.assertEqual(core.finish(), 1)
        self.assertIn(b"multiple Syncthing configurations were found", core.stderr)
        # STHOMEDIR is a candidate too.
        core = self.core(start=False)
        moved = core.home / "sthome"
        moved.mkdir()
        core.config_path.rename(moved / "config.xml")
        core.env["STHOMEDIR"] = str(moved)
        core.set_systemctl({"Environment": [f"STHOMEDIR={moved}"], "fixture_lock": str(moved / "syncthing.lock")})
        core.start()
        self.assertTrue(core.ready()["state"]["connection"]["online"])
        core.request("shutdown", "2")
        core.finish()

    def test_configuration_errors(self):
        for name, text, message in [
            ("malformed", "<configuration><gui>", "Syncthing configuration is malformed"),
            (
                "no key",
                "<configuration><gui><address>127.0.0.1:1</address></gui></configuration>",
                "Syncthing API credential is missing",
            ),
            (
                "bad address",
                "<configuration><gui><address>nope</address><apikey>k</apikey></gui></configuration>",
                "Syncthing GUI address is invalid",
            ),
            (
                "tls without cert",
                '<configuration><gui tls="true"><address>127.0.0.1:1</address><apikey>k</apikey></gui></configuration>',
                "local HTTPS certificate was not found",
            ),
            ("large", "<configuration>" + " " * (1 << 20) + "</configuration>", "Syncthing configuration is too large"),
        ]:
            with self.subTest(name):
                core = self.core(start=False)
                core.config_path.write_text(text)
                core.start()
                self.assertEqual(core.finish(), 1)
                self.assertEqual(core.frames, [])
                self.assertIn(message.encode(), core.stderr)


class TlsTests(CoreTest):
    def test_selected_gui_certificate_works_when_https_is_optional(self):
        for source in ("explicit", "flatpak"):
            for socket_name in (None, "gui.sock"):
                with self.subTest(source=source, socket=socket_name):
                    core = self.core(tls=True, start=False, unix_socket=socket_name)
                    core.write_config(tls=False, address=core.syncthing.address)
                    if source == "explicit":
                        core.flags = ["--config", str(core.config_path)]
                    else:
                        profile = core.home / ".var/app/com.github.zocker_160.SyncThingy/config/syncthing"
                        profile.parent.mkdir(parents=True)
                        core.config_dir.rename(profile)
                    core.start()
                    state = core.ready()["state"]
                    self.assertTrue(state["connection"]["online"], state["connection"])
                    self.assertTrue(core.syncthing.calls("GET", "/rest/system/status"))
                    core.request("shutdown", "done")
                    core.finish()
                    self.assert_secret_free(core)

    def test_pinned_certificate(self):
        core, _ = self.folder_core(tls=True)
        state = core.ready()["state"]
        self.assertTrue(state["connection"]["online"], state["connection"])
        self.assertEqual(state["connection"]["endpoint"], "https://" + core.syncthing.address)
        self.assertEqual(state["webUi"]["url"], "https://" + core.syncthing.address)
        core.request("shutdown", "1")
        core.finish()
        self.assert_secret_free(core)

    def test_another_certificate_is_refused_before_the_key_is_sent(self):
        core = self.core(tls=True, start=False)
        fake_syncthing.make_certificate(str(core.home), "other")
        (core.home / "other-cert.pem").replace(core.config_dir / "https-cert.pem")
        core.start()
        state = core.ready()["state"]
        self.assertEqual(state["connection"]["error"], {"code": "tls", "message": "Syncthing TLS verification failed"})
        self.assertFalse(state["connection"]["online"])
        self.assertEqual(core.syncthing.calls(), [])
        core.request("shutdown", "1")
        core.finish()

    def test_every_new_connection_checks_the_pin_before_the_key_is_sent(self):
        core = self.core(tls=True, start=False)
        core.syncthing.close_connections = True
        core.start()
        self.assertTrue(core.ready()["state"]["connection"]["online"])
        # Syncthing now presents another certificate: the event loop's
        # reconnects and a refresh fail their handshakes before any request.
        other = fake_syncthing.make_certificate(str(core.home), "other")
        core.syncthing.tls_context.load_cert_chain(*other)
        result = core.request("refresh", "1")
        self.assertEqual(
            (result["ok"], result.get("error")),
            (False, {"code": "tls", "message": "Syncthing TLS verification failed"}),
        )
        time.sleep(0.5)
        mark = len(core.syncthing.calls())
        time.sleep(2.5)
        self.assertEqual(core.syncthing.calls()[mark:], [])
        core.request("shutdown", "2")
        core.finish()

    def test_plain_http_to_a_tls_server_fails_cleanly(self):
        core = self.core(tls=True, start=False)
        core.write_config(tls=False, address=core.syncthing.address)
        core.start()
        state = core.ready()["state"]
        self.assertFalse(state["connection"]["online"])
        self.assertIn(state["connection"]["error"]["code"], ("connection", "schema", "http"))
        core.request("shutdown", "1")
        core.finish()


TIMEOUT = {"code": "timeout", "message": "request timed out"}
# Syncshell's Go transport: 8 s from the written request to the response
# headers, 15 s for a whole request. Slack covers a loaded host and qemu.
HEADER_BOUND, REQUEST_BOUND, EARLY, SLACK = 8.0, 15.0, 0.5, 2.5
# 3 s to connect (Go's net.Dialer.Timeout).
DIAL_BOUND = 3.0


class DeadlineTests(CoreTest):
    def test_local_daemon_can_accept_after_a_short_gui_delay(self):
        core = self.core(start=False)
        server = core.syncthing.server
        accept = server.finish_request

        def accept_later(request, address):
            # Model a busy GUI listener that publishes its accepted socket late.
            time.sleep(0.25)
            accept(request, address)

        server.finish_request = accept_later
        core.start()
        connection = core.ready()["state"]["connection"]
        self.assertTrue(connection["online"], connection)

    """A peer that trickles a reply a piece at a time (each piece well inside
    any per-read timeout) is cut off at Go's absolute bounds, over HTTP and
    HTTPS, and the requests queued behind it still run."""

    def trickle_core(self, mode, gap, tls):
        core = self.core(tls=tls, start=False)
        certificate = (str(core.config_dir / "https-cert.pem"), str(core.config_dir / "https-key.pem")) if tls else None
        trickler = fake_syncthing.Trickler(mode, gap, tls=certificate)
        self.addCleanup(trickler.close)
        core.write_config(tls=tls, address=trickler.address)
        return core

    def assert_bound(self, took, bound, what):
        self.assertGreaterEqual(took, bound - EARLY, f"{what} after {took:.2f}s")
        self.assertLess(took, bound + SLACK, f"{what} after {took:.2f}s")

    def test_a_trickling_peer_ends_at_the_absolute_bounds(self):
        # A trickled header ends at the header bound, a trickled body at the
        # request bound. The four cores run at the same time.
        cases = [
            (mode, tls, self.trickle_core(mode, gap, tls), bound)
            for mode, gap, bound in (("header", 2, HEADER_BOUND), ("body", 1, REQUEST_BOUND))
            for tls in (False, True)
        ]
        for _, _, core, _ in cases:
            core.start()
            # The core reads stdin only after its first snapshot, so this
            # waits in the pipe behind the request that trickles.
            core.send({"v": 2, "type": "shutdown", "id": "1"})
        for mode, tls, core, bound in cases:
            with self.subTest(mode=mode, tls=tls):
                state = core.ready(timeout=bound + 10)["state"]
                self.assertEqual(state["connection"]["error"], TIMEOUT)
                self.assertFalse(state["connection"]["online"])
                self.assert_bound(core.arrived - core.started, bound, "initial snapshot")
                snapshot_at = core.arrived
                result = core.wait_for(lambda f: f["type"] == "result" and f["id"] == "1", 5, "shutdown")
                self.assertTrue(result["ok"], result)
                self.assertLess(core.arrived - snapshot_at, 1.5)
                self.assertEqual(core.finish(), 0)
                self.assert_secret_free(core)

    def test_ordinary_hydration_shares_one_network_deadline(self):
        core = self.core(start=False)
        release = threading.Event()
        self.addCleanup(release.set)

        def slow_reads(_handler, path):
            if path in ("/rest/noauth/health", "/rest/system/status", "/rest/config/devices"):
                release.wait(6)
            return False

        core.syncthing.before_reply = slow_reads
        core.start()
        state = core.ready(timeout=REQUEST_BOUND + 8)["state"]
        self.assertEqual(state["connection"].get("error"), TIMEOUT)
        self.assert_bound(core.arrived - core.started, REQUEST_BOUND, "initial hydration")
        self.assertNotIn("/rest/system/paths", [r["path"] for r in core.syncthing.requests])
        release.set()
        self.assertTrue(core.request("refresh", "retry")["ok"])
        self.assertEqual(controls(core.latest_state()["lifecycle"]), MANAGED)

    def test_a_silent_dns_server_ends_at_the_dial_bound(self):
        # The lookup of a host name counts against the dial bound: a DNS
        # server that never answers (the resolver itself would wait 30 s)
        # ends the first refresh at 3 s, and a shutdown sent while it
        # waits is answered right after.
        core = self.core(start=False)
        prefix = silent_dns_prefix(core.home)
        if prefix is None:
            self.skipTest("unprivileged user and network namespaces are unavailable")
        core.wrapper = prefix
        core.write_config(address="syncthing-gui.example.test:8384")
        core.start()
        self.assertEqual(core.next_frame()["type"], "hello")
        core.send({"v": 2, "type": "shutdown", "id": "1"})
        state = core.snapshot(lambda s: s["connection"]["phase"] in ("ready", "error"), DIAL_BOUND + 10)["state"]
        self.assertEqual(state["connection"]["error"], TIMEOUT)
        self.assertFalse(state["connection"]["online"])
        self.assert_bound(core.arrived - core.started, DIAL_BOUND, "initial snapshot")
        snapshot_at = core.arrived
        result = core.wait_for(lambda f: f["type"] == "result" and f["id"] == "1", 5, "shutdown")
        self.assertTrue(result["ok"], result)
        self.assertLess(core.arrived - snapshot_at, 1.5)
        self.assertEqual(core.finish(), 0)
        self.assert_secret_free(core)


UNVERIFIED = {"code": "unverified", "message": "Syncthing endpoint could not be verified"}
# `controls` of the running unit while its API can't be used (an outage).
UNAVAILABLE = ("unit-active-api-unavailable", True, False)


class ListenerTests(CoreTest):
    """Plain HTTP on loopback: a request (and with it the API key) goes only
    on a connection whose listener the kernel's socket table proves
    (native/src/core/listener.rs). Here the fake closes every connection, so
    each request connects, and is checked, anew. The cases a test can't make
    for real (another user's listener, an unreadable table, a listener gone
    between the checks) are the crate's tests in listener.rs."""

    def test_default_launch_matches_selected_config_and_data_across_restart(self):
        for explicit_url in (False, True):
            with self.subTest(explicit_url=explicit_url):
                core = self.core(start=False, unix_socket="gui.sock")
                if explicit_url:
                    credential = core.home / "credential"
                    credential.write_text(API_KEY)
                    credential.chmod(0o600)
                    core.flags = ["--endpoint", str(core.home / "gui.sock"), "--credential-file", str(credential)]
                other = core.home / "other config"
                other_config = other / "syncthing/config.xml"
                other_config.parent.mkdir(parents=True)
                other_config.write_bytes(core.config_path.read_bytes())
                core.set_systemctl({"Environment": [f"XDG_CONFIG_HOME={other}"]})
                core.start()
                self.assertEqual(core.ready()["state"]["connection"].get("error"), UNVERIFIED)
                self.assertFalse(core.syncthing.calls("GET", "/rest/system/status"))
                core.set_systemctl({})
                self.assertTrue(core.request("refresh", "matching-launch")["ok"])
                self.assertTrue(core.syncthing.calls("GET", "/rest/system/status"))

    def test_default_data_resolution_is_bound_to_the_worker(self):
        core = self.core(start=False, unix_socket="gui.sock")
        core.syncthing.close_connections = True
        core.flags = ["--config", str(core.config_path)]
        # The installed fixture reports separate XDG data, and counts only
        # resolutions run with the daemon's allowlisted directory environment.
        (core.home / "paths").write_text(
            "import os\n"
            "from pathlib import Path\n"
            "if 'FAKE_CALLS' not in os.environ:\n"
            "    with Path('resolved').open('a') as calls: calls.write('1')\n"
            "print('Configuration file:', Path(os.environ['XDG_STATE_HOME']) / 'syncthing/config.xml', sep='\\n')\n"
            "print('Database location:', Path(os.environ.get('XDG_DATA_HOME', os.environ['HOME'])) / 'index-v2', sep='\\n')\n"
        )
        core.set_systemctl({"Environment": [f"XDG_DATA_HOME={core.home / 'other data'}"]})
        core.start()
        self.assertEqual(core.ready()["state"]["connection"].get("error"), UNVERIFIED)
        self.assertFalse(core.syncthing.calls("GET", "/rest/system/status"))
        core.set_systemctl({})
        self.assertTrue(core.request("refresh", "matching-data")["ok"])
        calls = core.home / "resolved"
        previous = calls.read_text()
        self.assertTrue(previous)
        self.assertTrue(core.request("refresh", "same-worker")["ok"])
        self.assertEqual(calls.read_text(), previous, "redialing this worker must reuse its verified directory pair")

    def test_split_config_and_data_require_matching_local_evidence(self):
        core = self.core(start=False)
        directory = core.home / "separate data"
        directory.mkdir()
        lock = directory / "syncthing.lock"
        core.flags = ["--config", str(core.config_path)]
        core.syncthing.state["paths"]["lockFile"] = str(lock)

        def launch(config):
            core.set_systemctl(
                {
                    "fixture_lock": str(lock),
                    "ExecStart": ["/usr/bin/syncthing", "serve", "--config", str(config), "--data", str(directory)],
                }
            )

        launch(core.config_dir)
        core.start()
        self.assertTrue(core.ready()["state"]["connection"]["online"])
        launch(core.home / "other config")
        self.assertEqual(core.request("refresh", "different-config").get("error"), UNVERIFIED)
        nested = core.config_dir / "nested"
        nested.mkdir()
        launch(nested / "..")
        self.assertTrue(core.request("refresh", "same-config")["ok"])

    def test_split_data_lock_after_unrelated_flocks(self):
        core = self.core(start=False, unix_socket="gui.sock")
        data = core.home / "separate data"
        data.mkdir()
        extras = core.home / "held files"
        extras.mkdir()
        files = {}
        for index in range(24):
            path = extras / str(index)
            path.touch()
            files[path.stat().st_ino] = path
        core.flags = ["--config", str(core.config_path)]
        core.set_systemctl(
            {
                "ExecStart": [
                    "/usr/bin/syncthing",
                    "serve",
                    "--no-restart",
                    "--config",
                    str(core.config_dir),
                    "--data",
                    str(data),
                ],
                "Environment": [f"FIXTURE_EXTRA_LOCK_DIR={extras}"],
                "fixture_lock": "worker.lock",
            }
        )
        # Name the last fixture inode as the data lock, independent of kernel lock order.
        owner = str(core.unit_process.pid)
        ordered = []
        with Path("/proc/locks").open() as locks:
            for row in locks:
                fields = row.split()
                if fields[1:5] == ["FLOCK", "ADVISORY", "WRITE", owner]:
                    inode = int(fields[5].rsplit(":", 1)[1])
                    if inode in files:
                        ordered.append(files[inode])
        self.assertCountEqual(ordered, files.values())
        lock = data / "syncthing.lock"
        os.link(ordered[-1], lock)
        core.syncthing.state["paths"]["lockFile"] = str(lock)
        core.start()
        self.assertTrue(core.ready()["state"]["connection"]["online"], "the custom data lock must remain usable")
        self.assertTrue(core.syncthing.calls("GET", "/rest/system/status"))

    def test_pooled_credentials_require_the_currently_installed_executable(self):
        core = self.core(start=False)
        binary = core.bin / "syncthing"
        replacement = core.bin / "next"
        original = core.bin / "original"
        shutil.copy2(binary, replacement)
        replacement.replace(binary)
        os.link(binary, original)
        core.set_systemctl({"ExecStart": ["/usr/bin/syncthing", "serve", "--no-restart"]})
        core.start()
        self.assertTrue(core.ready()["state"]["connection"]["online"])
        core.syncthing.wait_polling()
        self.assertTrue(core.action("folder.suggest-id", "warm")["ok"])
        seen = len(core.syncthing.calls("GET", "/rest/svc/random/string"))
        # A package upgrade can preserve the path and bytes while replacing the inode.
        shutil.copy2(binary, replacement)
        replacement.replace(binary)
        result = core.action("folder.suggest-id", "changed")
        self.assertEqual(result.get("error"), UNVERIFIED)
        self.assertEqual(len(core.syncthing.calls("GET", "/rest/svc/random/string")), seen)
        original.replace(binary)
        self.assertTrue(core.request("refresh", "restored")["ok"])

    def test_a_lock_holder_must_run_the_installed_executable(self):
        core = self.core(start=False)
        installed = core.bin / "syncthing"
        # A separate executable inode gives the same paths reply. The old
        # process still holds both the selected lock and the TCP listener.
        replacement = core.bin / "replacement"
        shutil.copy2(installed, replacement)
        replacement.replace(installed)
        core.start()
        state = core.ready()["state"]
        self.assertEqual(state["connection"].get("error"), UNVERIFIED)
        self.assertFalse(core.syncthing.calls("GET", "/rest/system/status"))

    def test_plaintext_requests_require_the_selected_daemon_lock(self):
        for socket_name in (None, "gui.sock"):
            with self.subTest(socket=socket_name):
                core = self.core(start=False, unix_socket=socket_name)
                fixture_worker(core.unit_process, b"unlock")
                core.start()
                state = core.ready()["state"]
                self.assertEqual(state["connection"].get("error"), UNVERIFIED)
                self.assertTrue(core.syncthing.calls("GET", "/rest/noauth/health"))
                self.assertFalse(core.syncthing.calls("GET", "/rest/system/status"))
                fixture_worker(core.unit_process, b"lock")
                self.assertTrue(core.request("refresh", "locked")["ok"])
                # The server keeps connections open. Losing the exclusive lock
                # must also stop actions on a connection already in the idle pool.
                fixture_worker(core.unit_process, b"unlock")
                denied = core.action("folder.suggest-id", "released")
                self.assertFalse(denied["ok"])
                self.assertFalse(core.syncthing.calls("GET", "/rest/svc/random/string"))
                self.assertEqual(core.request("refresh", "released-refresh").get("error"), UNVERIFIED)
                core.request("shutdown", "done")
                core.finish()

    def test_a_verified_daemon_must_hold_the_listener_of_every_new_connection(self):
        core = self.core(start=False)
        core.syncthing.close_connections = True
        core.start()
        state = core.ready()["state"]
        self.assertTrue(state["connection"]["online"], state["connection"])
        self.assertEqual(controls(state["lifecycle"]), MANAGED)
        # The verified daemon holds the listener: new connections keep working.
        polls = lambda: len(core.syncthing.calls("GET", "/rest/events"))  # noqa: E731
        first = polls()
        deadline = time.monotonic() + 10
        while polls() < first + 3 and time.monotonic() < deadline:
            time.sleep(0.05)
        self.assertGreaterEqual(polls(), first + 3, "the event loop stopped polling")
        self.assertTrue(core.request("refresh", "1")["ok"])
        self.assertTrue(core.latest_state()["connection"]["online"])
        # It closes its copy, so another process serves the port: no new
        # connection carries a request. The event loop's next connection
        # fails the check, and the state says so at once.
        fixture_worker(core.unit_process, b"drop-listener")
        state = core.snapshot(lambda s: s["connection"].get("error") == UNVERIFIED, 5, "unverified")["state"]
        self.assertFalse(state["connection"]["online"])
        # Nothing answered, so nothing shows another daemon: once the
        # refresh after it probed the unit, the unit stays under control, as
        # in an outage, and no external classification is latched.
        state = core.snapshot(lambda s: s["lifecycle"]["classification"] != "managed", 5, "probed unit")["state"]
        self.assertEqual(state["connection"].get("error"), UNVERIFIED)
        self.assertEqual(controls(state["lifecycle"]), UNAVAILABLE)
        result = core.request("refresh", "2")
        self.assertEqual((result["ok"], result.get("error")), (False, UNVERIFIED))
        # An event poll sent before the drop may still be on its way.
        time.sleep(0.5)
        mark = len(core.syncthing.calls())
        # Event retries back off 250 ms, 500 ms, 1 s: three more connections.
        time.sleep(2.5)
        self.assertEqual(core.syncthing.calls()[mark:], [])
        # Once the unit stopped and nothing listens, Start is there again.
        core.syncthing.close()
        core.hold_listener = False
        core.set_systemctl({"ActiveState": "inactive"})
        core.request("refresh", "3")
        state = core.latest_state()
        self.assertEqual(state["connection"]["error"]["code"], "connection", state["connection"])
        self.assertTrue(state["lifecycle"]["canStart"], state["lifecycle"])
        core.request("shutdown", "4")
        core.finish()
        self.assert_secret_free(core)

    def test_a_failed_check_is_shown_while_a_stop_runs(self):
        core = self.core(start=False)
        core.syncthing.close_connections = True
        gate = core.home / "action-gate"
        core.set_systemctl({"action_gate": str(gate)})
        core.start()
        state = core.ready()["state"]
        self.assertTrue(state["connection"]["online"], state["connection"])
        self.assertEqual(controls(state["lifecycle"]), MANAGED)
        core.send({"v": 2, "type": "action", "id": "1", "action": "lifecycle.stop", "args": {}})
        stopping = lambda: any(c[:3] == ["systemctl", "--user", "stop"] for c in core.calls())  # noqa: E731
        deadline = time.monotonic() + 10
        while not stopping() and time.monotonic() < deadline:
            time.sleep(0.05)
        self.assertTrue(stopping(), "the Stop never reached systemctl")
        # The Stop waits for systemctl. The event loop's next connection
        # fails the check, and the panel hears of it before the Stop ends.
        fixture_worker(core.unit_process, b"drop-listener")
        frame = core.wait_for(
            lambda f: (
                f["type"] == "result"
                or (f["type"] == "snapshot" and f["state"]["connection"].get("error") == UNVERIFIED)
            ),
            5,
            "unverified",
        )
        self.assertEqual(frame["type"], "snapshot", frame)
        self.assertFalse(frame["state"]["connection"]["online"])
        gate.touch()
        result = core.wait_for(lambda f: f["type"] == "result" and f.get("id") == "1", 20, "result 1")
        # The unit stopped; whatever the Stop concluded, the failed check stays shown.
        self.assertIn("ok", result)
        self.assertEqual(core.latest_state()["connection"].get("error"), UNVERIFIED)
        core.request("shutdown", "2")
        core.finish()
        self.assert_secret_free(core)

    def test_an_action_that_fails_the_check_shows_it_with_its_result(self):
        core = self.core(start=False)
        core.syncthing.close_connections = True
        core.start()
        state = core.ready()["state"]
        self.assertTrue(state["connection"]["online"], state["connection"])
        core.syncthing.wait_polling()
        # The event loop's next poll waits, on a connection proven earlier.
        polling, release = threading.Event(), threading.Event()

        def hold(_, path):
            if path == "/rest/events" and not release.is_set():
                polling.set()
                release.wait(10)
            return False

        core.syncthing.before_reply = hold
        self.assertTrue(polling.wait(10), "the event loop stopped polling")
        fixture_worker(core.unit_process, b"drop-listener")
        result = core.action("folder.suggest-id", "1")
        self.assertEqual((result["ok"], result.get("error")), (False, UNVERIFIED))
        # The state said so before the result.
        state = core.latest_state()
        self.assertEqual(state["connection"].get("error"), UNVERIFIED, state["connection"])
        self.assertFalse(state["connection"]["online"])
        release.set()
        core.request("shutdown", "2")
        core.finish()
        self.assert_secret_free(core)


class UnixSocketTests(CoreTest):
    def test_unverified_listener_cannot_offer_start_for_an_inactive_unit(self):
        core = self.core(start=False, unix_socket="gui.sock")
        core.syncthing.close_connections = True
        core.start()
        self.assertEqual(controls(core.ready()["state"]["lifecycle"]), MANAGED)
        # The old worker still lives, but the Unix peer and unit state changed.
        unit = dict(core.systemctl_state(), ActiveState="inactive")
        core.systemctl_path.write_text(json.dumps(unit))
        core.syncthing.server.socket.listen()
        self.assertEqual(core.request("refresh", "unknown").get("error"), UNVERIFIED)
        self.assertFalse(core.latest_state()["lifecycle"]["canStart"])
        self.assertFalse(core.action("lifecycle.start", "unknown-peer")["ok"])
        self.assertNotIn(["systemctl", "--user", "start", UNIT], core.calls())

    def test_an_escaped_unix_url_reaches_its_socket(self):
        # unix:///…/gui%20socket is the socket "gui socket" (Go's URL.Path is
        # decoded); the raw absolute path is taken as it is.
        for escaped in (True, False):
            with self.subTest(escaped=escaped):
                core = self.core(start=False, unix_socket="gui socket")
                path = core.syncthing.address
                self.assertTrue(path.endswith("/gui socket"), path)
                core.write_config(address="unix://" + quote(path) if escaped else path)
                core.start()
                state = core.ready()["state"]
                self.assertEqual(state["connection"]["phase"], "ready", state["connection"])
                self.assertEqual(state["connection"]["endpoint"], "unix://" + path)
                self.assertTrue(state["connection"]["online"])
                self.assertTrue(core.syncthing.calls("GET", "/rest/system/status"))
                # No web UI link: the panel would open a unix:// URL in a browser.
                self.assertNotIn("url", state["webUi"])
                self.assertEqual(core.finish(), 0)
                self.assert_secret_free(core)

    def test_a_unix_socket_request_goes_only_to_the_verified_daemons_listener(self):
        # The fixture daemon called listen() last, so the socket's peer
        # credentials name it (native/src/core/listener.rs).
        core = self.core(start=False, unix_socket="gui.sock")
        core.syncthing.close_connections = True
        core.write_config(address=core.syncthing.address)
        core.start()
        state = core.ready()["state"]
        self.assertTrue(state["connection"]["online"], state["connection"])
        self.assertEqual(controls(state["lifecycle"]), MANAGED)
        self.assertTrue(core.request("refresh", "1")["ok"])
        # Another process listens on it now: no new connection carries a request.
        core.syncthing.server.socket.listen()
        result = core.request("refresh", "2")
        self.assertEqual((result["ok"], result.get("error")), (False, UNVERIFIED))
        self.assertEqual(controls(core.latest_state()["lifecycle"]), UNAVAILABLE)
        # An event poll sent before the change may still be on its way.
        time.sleep(0.5)
        mark = len(core.syncthing.calls())
        time.sleep(2.5)
        self.assertEqual(core.syncthing.calls()[mark:], [])
        core.request("shutdown", "3")
        core.finish()
        self.assert_secret_free(core)


class FailureTests(CoreTest):
    def test_wrong_api_key_is_unauthorized_and_external(self):
        core, _ = self.folder_core(api_key="wrong-Canary-1234")
        state = core.ready()["state"]
        self.assertEqual(
            state["connection"]["error"], {"code": "unauthorized", "message": "Syncthing authorization failed"}
        )
        self.assertEqual((state["connection"]["healthy"], state["connection"]["authorized"]), (True, False))
        self.assertEqual(state["lifecycle"]["classification"], "external")
        core.request("shutdown", "1")
        core.finish()
        self.assertNotIn(b"Canary", core.raw + core.stderr)

    def test_bad_responses(self):
        for override, code, message in [
            ((200, b"not json"), "schema", "Syncthing response is invalid"),
            ((200, b'{"myID":"x"} {}'), "schema", "Syncthing response contains trailing data"),
            ((200, b'{"myID":"  "}'), "schema", "Syncthing identity is missing"),
            ((500, b"boom"), "http", "Syncthing returned HTTP 500"),
            ((200, b" " * ((8 << 20) + 1)), "schema", "Syncthing response is too large"),
        ]:
            with self.subTest(message):
                core = self.core(start=False)
                core.syncthing.overrides[("GET", "/rest/system/status")] = override
                core.start()
                state = core.ready()["state"]
                self.assertEqual(state["connection"]["error"], {"code": code, "message": message})
                core.request("shutdown", "1")
                core.finish()

    def test_a_folder_without_its_error_model_is_still_shown(self):
        # A 404 from /rest/folder/errors (the folder's error model is not
        # ready yet) reads as "no errors": not a failure, not the old list.
        core, _ = self.folder_core()
        core.ready()
        with core.syncthing.lock:
            core.syncthing.state["errors"]["docs"] = [{"path": "a", "error": "denied"}]
        self.assertTrue(core.request("refresh", "1")["ok"])
        self.assertEqual(core.latest_state()["counts"]["folderProblems"], 1)
        core.syncthing.overrides[("GET", "/rest/folder/errors")] = (404, b"not ready")
        result = core.request("refresh", "2")
        self.assertTrue(result["ok"], result)
        state = core.latest_state()
        self.assertEqual([f["id"] for f in state["folders"]], ["docs"])
        self.assertIsNone(state["folders"][0]["status"]["errors"])
        self.assertEqual(state["counts"]["folderProblems"], 0)
        self.assertTrue(state["connection"]["online"])
        core.request("shutdown", "3")
        core.finish()

    def test_health_failure_is_reported_and_recovers(self):
        core = self.core(start=False)
        core.syncthing.overrides[("GET", "/rest/noauth/health")] = (200, {"status": "starting"})
        core.start()
        state = core.ready()["state"]
        self.assertEqual(
            state["connection"]["error"], {"code": "schema", "message": "Syncthing health response is invalid"}
        )
        del core.syncthing.overrides[("GET", "/rest/noauth/health")]
        core.request("refresh", "1")
        self.assertTrue(core.latest_state()["connection"]["online"])
        core.request("shutdown", "2")
        core.finish()


class VersionTests(CoreTest):
    def version_reads(self, core):
        return len(core.syncthing.calls("GET", "/rest/system/version"))

    def test_our_version_is_read_once_per_connection_and_restart(self):
        core = self.core()
        self.assertEqual(core.ready()["state"]["identity"]["version"], "v2.0.10")
        for request_id in ("1", "2"):
            self.assertTrue(core.request("refresh", request_id)["ok"])
        self.assertEqual(self.version_reads(core), 1, "not on every refresh")
        # A Syncthing restart (new start time) reads it again.
        with core.syncthing.lock:
            core.syncthing.state["startTime"] = "2026-11-12T09:00:00+01:00"
            core.syncthing.state["version"] = "v2.0.11"
        core.request("refresh", "3")
        self.assertEqual(self.version_reads(core), 2)
        self.assertEqual(core.latest_state()["identity"]["version"], "v2.0.11")
        # So does a new connection after the old one failed.
        core.syncthing.overrides[("GET", "/rest/noauth/health")] = (503, b"down")
        core.request("refresh", "4")
        self.assertFalse(core.latest_state()["connection"]["online"])
        del core.syncthing.overrides[("GET", "/rest/noauth/health")]
        core.request("refresh", "5")
        self.assertTrue(core.latest_state()["connection"]["online"])
        self.assertEqual(self.version_reads(core), 3)
        core.request("shutdown", "6")
        core.finish()

    def test_version_recovers_after_mid_hydration_outage(self):
        for endpoint in ("/rest/config/devices", "/rest/system/paths"):
            with self.subTest(endpoint=endpoint):
                core = self.core(start=False)
                core.syncthing.before_reply = lambda _h, p, endpoint=endpoint: p in ("/rest/system/version", endpoint)
                core.start()
                self.assertFalse(core.ready()["state"]["connection"]["online"])
                core.syncthing.before_reply = None
                self.assertTrue(core.request("refresh", "recover")["ok"])
                self.assertEqual(core.latest_state()["identity"].get("version"), "v2.0.10")
                reads = self.version_reads(core)
                self.assertTrue(core.request("refresh", "again")["ok"])
                self.assertEqual(self.version_reads(core), reads)
                core.request("shutdown", "done")
                core.finish()

    def test_a_failed_version_read_hides_it_without_an_error(self):
        core = self.core(start=False)
        core.syncthing.overrides[("GET", "/rest/system/version")] = (500, b"boom")
        core.start()
        state = core.ready()["state"]
        self.assertEqual(state["connection"]["phase"], "ready")
        self.assertTrue(state["connection"]["online"])
        self.assertNotIn("error", state["connection"])
        self.assertEqual(state["identity"], {"deviceId": LOCAL_ID})
        core.request("shutdown", "1")
        core.finish()

    def test_untrusted_versions_are_bounded_and_printable(self):
        # Both Syncthing's own version and a peer's go through the bound:
        # trimmed, too long, a control sequence. types.rs
        # `versions_are_short_printable_ascii_or_nothing` has the other rows.
        cases = [
            (" v2.0.9 ", "v2.0.9"),
            ("v" + "1" * 40, None),
            ("v2.0.9\x1b[31m", None),
        ]
        for value, expected in cases:
            with self.subTest(value=value):
                core = self.core(start=False)
                with core.syncthing.lock:
                    core.syncthing.state["connections"][PEER_ID]["clientVersion"] = value
                    core.syncthing.state["version"] = value
                core.start()
                state = core.ready()["state"]
                peer = next(d for d in state["devices"] if d["id"] == PEER_ID)
                self.assertTrue(peer["connected"])
                self.assertEqual(peer.get("version"), expected)
                self.assertEqual(state["identity"].get("version"), expected)
                core.request("shutdown", "1")
                core.finish()


class EventTests(CoreTest):
    def test_item_events_become_rotating_activity(self):
        core, docs = self.folder_core()
        core.ready()
        core.syncthing.wait_polling()
        core.syncthing.add_event(
            "ItemStarted", {"folder": "docs", "item": "notes/plan.md", "type": "file", "action": "update"}
        )
        state = core.snapshot(lambda s: s["activity"]["files"], timeout=10)["state"]
        self.assertEqual(
            state["activity"]["files"],
            [{"folderId": "docs", "path": "notes/plan.md", "action": "syncing", "detail": "plan.md"}],
        )
        self.assertEqual(state["activity"]["current"]["detail"], "plan.md")
        core.syncthing.add_event("ItemStarted", {"folder": "docs", "item": "old.txt", "action": "delete"})
        state = core.snapshot(lambda s: len(s["activity"]["files"] or []) == 2, timeout=10)["state"]
        self.assertIn(
            {"folderId": "docs", "path": "old.txt", "action": "removing", "detail": "Removing old.txt"},
            state["activity"]["files"],
        )
        core.syncthing.add_event("ItemFinished", {"folder": "docs", "item": "old.txt"})
        core.syncthing.add_event("ItemFinished", {"folder": "docs", "item": "notes/plan.md"})
        core.snapshot(lambda s: s["activity"]["files"] is None, timeout=10)
        core.request("shutdown", "1")
        core.finish()

    def test_config_events_rehydrate(self):
        core, _ = self.folder_core()
        core.ready()
        core.syncthing.wait_polling()
        core.syncthing.state["devices"][0]["name"] = "renamed by event"
        core.syncthing.add_event("ConfigSaved", {})
        core.snapshot(lambda s: any(d["name"] == "renamed by event" for d in s["devices"]), timeout=10)
        events = core.syncthing.calls("GET", "/rest/events")
        self.assertTrue(events)
        # The long poll asks for config changes, with its stated bounds.
        query = parse_qs(urlsplit(events[-1]["target"]).query)
        self.assertEqual(query["limit"], ["256"])
        self.assertEqual(query["timeout"], ["1"])
        self.assertIn("ConfigSaved", query["events"][0].split(","))
        core.request("shutdown", "1")
        core.finish()

    def test_activity_resumes_when_syncthing_restarts_its_event_ids(self):
        # A restarted Syncthing numbers its events from 1 again; the core
        # must start its cursor over instead of waiting for ids above the old.
        core, _ = self.folder_core()
        core.ready()
        core.syncthing.wait_polling()
        for _ in range(3):
            core.syncthing.add_event("FolderSummary", {"folder": "docs"})
        until = time.monotonic() + 10
        while not any("since=3&" in c["target"] for c in core.syncthing.calls("GET", "/rest/events")):
            self.assertLess(time.monotonic(), until, "the core never polled after event 3")
            time.sleep(0.05)
        core.syncthing.overrides[("GET", "/rest/events")] = (500, b"restarting")
        core.snapshot(lambda s: s["connection"]["fresh"] is False, timeout=10)
        with core.syncthing.lock:
            core.syncthing.state["events"] = []
            core.syncthing.next_event = 1
        core.syncthing.add_event("ItemStarted", {"folder": "docs", "item": "after.txt", "action": "update"})
        del core.syncthing.overrides[("GET", "/rest/events")]
        state = core.snapshot(lambda s: s["activity"]["files"], 15, "activity after the restart")["state"]
        self.assertEqual([f["path"] for f in state["activity"]["files"]], ["after.txt"])
        core.request("shutdown", "1")
        core.finish()

    def test_local_index_updates_are_bounded_and_rescan_new_directories(self):
        # One LocalIndexUpdated looks up at most 16 files, rescans a new
        # directory instead of listing it, and keeps at most 12 activity rows.
        core, _ = self.folder_core()
        names = [f"gone-{i:02}.txt" for i in range(20)]
        files = core.syncthing.state["files"]
        for name in names:
            files[("docs", name)] = {"local": {"type": "FILE_INFO_TYPE_FILE", "deleted": True}}
        files[("docs", "photos")] = {"local": {"type": "FILE_INFO_TYPE_DIRECTORY", "deleted": False}}
        core.ready()
        core.syncthing.wait_polling()
        core.syncthing.add_event("LocalIndexUpdated", {"folder": "docs", "filenames": ["photos"] + names})
        state = core.snapshot(lambda s: s["activity"]["files"], timeout=10)["state"]
        read = {c["target"] for c in core.syncthing.calls("GET", "/rest/db/file")}
        self.assertEqual(len(read), 16, sorted(read))  # "photos" and gone-00 .. gone-14
        self.assertFalse([t for t in read if "gone-15" in t or "gone-19" in t])
        self.assertIn("/rest/db/scan?folder=docs&sub=photos", [c["target"] for c in core.syncthing.calls("POST")])
        activity = state["activity"]["files"]
        self.assertEqual(len(activity), 12)
        self.assertTrue(
            all(f["action"] == "removing" and f["detail"] == "Removing " + f["path"] for f in activity), activity
        )
        core.request("shutdown", "1")
        core.finish()

    def test_unreachable_events_mark_the_snapshot_stale(self):
        core, _ = self.folder_core()
        core.ready()
        core.syncthing.overrides[("GET", "/rest/events")] = (500, b"down")
        core.snapshot(lambda s: s["connection"]["fresh"] is False, timeout=10)
        del core.syncthing.overrides[("GET", "/rest/events")]
        core.snapshot(lambda s: s["connection"]["fresh"] is True, timeout=15)
        core.request("shutdown", "1")
        core.finish()


class LiveConfigTests(CoreTest):
    def test_the_probe_interval_drives_lifecycle_probes(self):
        core, _ = self.folder_core(flags=["--probe-interval-seconds", "1"] + PLUGIN_FLAGS[2:])
        core.ready()
        core.set_systemctl({"ActiveState": "activating"})
        state = core.snapshot(lambda s: s["lifecycle"]["activeState"] == "activating", timeout=10)["state"]
        self.assertTrue(state["lifecycle"]["active"])
        core.request("shutdown", "1")
        core.finish()

    def test_configure_applies_the_probe_interval_at_once(self):
        # The panel's settings reach a running core through `configure`.
        # Started with a 15 s probe, the change must show well before that.
        core, _ = self.folder_core()
        core.ready()
        core.set_systemctl({"ActiveState": "activating"})
        result = core.request("configure", "1", config={"probeIntervalSeconds": 1, "refreshIntervalSeconds": 60})
        self.assertTrue(result["ok"], result)
        # `configure` itself starts one refresh, which probes at once whatever
        # the interval; only the probe after it shows the new interval.
        state = core.snapshot(lambda s: s["lifecycle"]["activeState"] == "activating", 5, "the refresh after configure")
        self.assertTrue(state["state"]["lifecycle"]["active"])
        core.set_systemctl({"ActiveState": "active"})
        core.snapshot(lambda s: s["lifecycle"]["activeState"] == "active", 5, "a probe on the new 1 s interval")
        core.request("shutdown", "2")
        core.finish()


if __name__ == "__main__":
    unittest.main()
