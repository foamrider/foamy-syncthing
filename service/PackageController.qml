import QtQuick
import Quickshell
import Quickshell.Io
import "../kit"
import "../kit/FoamyPrefs.js" as Prefs

QtObject {
  id: root

  required property string helperPath
  property int probeIntervalSeconds: 15
  // Probe periodically only while it matters (Syncthing offline or missing);
  // the owner turns this off while Syncthing is online.
  property bool probing: true
  property string state: "checking"
  property string executablePath: ""
  // The leftover file that keeps an "incomplete" installation from installing.
  property string blockingPath: ""
  // The installer's lock as the last valid check reported it.
  property bool operationRunning: false
  property bool refreshing: false
  // The detached installer terminal, one phase at a time:
  // - "idle": no installer is known to run.
  // - "awaitingTerminal": Install launched a terminal and no valid check has
  //   seen its lock yet. Only the poll deadline ends it.
  // - "running": a valid check saw the installer's lock held, from our
  //   terminal or one that ran before this controller started (a shell
  //   reload). Only a valid check that reports the lock released ends it.
  // A failed or malformed check is no evidence either way and changes no
  // phase; a lock seen after the deadline is still adopted.
  readonly property string phase: _phase
  readonly property bool packageActionRunning: _phase !== "idle"
  property string packageStatus: ""
  // A failed check stays until a check succeeds: a check asked for while one
  // runs starts right after it, so clearing the failure when a check starts
  // would erase it before the popup shows it. An install error goes when the
  // next check starts; Install clears both.
  readonly property string packageError: _installError || _checkError
  property string _checkError: ""
  property string _installError: ""
  property string _phase: "idle"
  property bool _statusRefreshPending: false
  property string _statusOutput: ""
  property string _statusErrorOutput: ""
  // Kills the running check's process group (Prefs.killGroupCommand); []
  // while no check runs.
  property var _groupKill: []

  signal statusApplied

  readonly property bool canInstall: _phase === "idle" && state === "missing" && !operationRunning && !refreshing

  function updateStatus() {
    if (refreshing) {
      _statusRefreshPending = true
      return
    }
    refreshing = true
    _installError = ""
    _statusOutput = ""
    _statusErrorOutput = ""
    statusProcess.running = true
  }

  function applyStatus(text) {
    var data
    try {
      data = JSON.parse(String(text || ""))
    } catch (error) {
      _checkError = FoamyI18n.t("Could not read Syncthing installation status")
      return
    }
    var nextState = data && typeof data.state === "string" ? data.state : ""
    // operationRunning must be a boolean: a check that cannot say whether
    // the installer holds its lock must not end or start an installation.
    if (["existing", "incomplete", "missing"].indexOf(nextState) < 0 || typeof data.operationRunning !== "boolean") {
      _checkError = FoamyI18n.t("Syncthing installation status is invalid")
      return
    }
    state = nextState
    executablePath = String(data.executable || "")
    blockingPath = nextState === "incomplete" && typeof data.blocking === "string" ? data.blocking.slice(0, 4096) : ""
    operationRunning = data.operationRunning
    reconcilePackageOperation()
    statusApplied()
  }

  // Called with each valid check only.
  function reconcilePackageOperation() {
    if (operationRunning) {
      if (_phase !== "running")
        _enterPhase("running")
    } else if (_phase === "running") {
      _enterPhase("idle")
      packageStatus = FoamyI18n.t("Installation terminal closed")
      packageMessageTimer.restart()
    }
  }

  // The one place the phase changes. Polling runs while an installer is
  // awaited or running, so a release is seen while Syncthing is online too.
  function _enterPhase(next) {
    _phase = next
    if (next === "idle") {
      operationPollTimer.stop()
      return
    }
    if (next === "running")
      _installError = ""
    packageMessageTimer.stop()
    packageStatus = FoamyI18n.t("Complete installation in the Omarchy terminal")
    if (next === "awaitingTerminal")
      operationPollTimer.ticks = 0
    operationPollTimer.start()
  }

  function install() {
    if (!canInstall)
      return
    _checkError = ""
    _installError = ""
    _enterPhase("awaitingTerminal")
    Quickshell.execDetached(["bash", helperPath, "install"])
  }

  property Timer statusTimer: Timer {
    interval: Math.max(1, root.probeIntervalSeconds) * 1000
    repeat: true
    running: root.probing
    triggeredOnStart: true
    onTriggered: root.updateStatus()
  }

  property Timer operationPollTimer: Timer {
    property int ticks: 0
    interval: 1500
    repeat: true
    onTriggered: {
      ticks++
      root.updateStatus()
      if (ticks >= 10 && root._phase === "awaitingTerminal") {
        // The error first: it is there when packageActionRunning goes false.
        root._installError = FoamyI18n.t("The installation terminal did not start")
        root._enterPhase("idle")
        root.packageStatus = ""
      }
    }
  }

  property Timer packageMessageTimer: Timer {
    interval: 3000
    repeat: false
    onTriggered: root.packageStatus = ""
  }

  // Destroyed during a check (a shell reload): Quickshell kills only
  // `timeout`, which leads the check's process group, so the check's bash
  // and its children would run on without a deadline. Kill the group with
  // a detached command, as this object is going.
  Component.onDestruction: {
    if (_groupKill.length === 0)
      return
    reaper.command = _groupKill
    reaper.startDetached()
  }

  property Process reaper: Process {}

  property Process statusProcess: Process {
    // A check takes well under a second (its flatpak lookup is bounded at
    // 3 s). One stuck on a filesystem would hold every later check, so
    // `timeout` ends it with all its children and it exits non-zero.
    command: ["timeout", "--kill-after=1s", "10s", "bash", root.helperPath, "status"]

    onStarted: root._groupKill = Prefs.killGroupCommand(processId)

    stdout: StdioCollector {
      waitForEnd: true
      onStreamFinished: root._statusOutput = text
    }

    stderr: StdioCollector {
      waitForEnd: true
      onStreamFinished: root._statusErrorOutput = text
    }

    onExited: function (exitCode) {
      root.finishStatus(exitCode)
    }
    onRunningChanged: if (!running)
      root.finishStatus(-1)
  }

  function finishStatus(exitCode) {
    if (!refreshing)
      return
    _groupKill = []
    var rerun = _statusRefreshPending
    _statusRefreshPending = false
    refreshing = false
    if (exitCode === 0) {
      _checkError = ""
      applyStatus(_statusOutput)
    } else {
      _checkError = String(_statusErrorOutput || FoamyI18n.t("Could not check Syncthing installation")).trim()
    }
    if (rerun)
      Qt.callLater(updateStatus)
  }
}
