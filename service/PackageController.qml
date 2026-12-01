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
  property bool operationRunning: false
  property bool refreshing: false
  property bool packageActionRunning: false
  property string packageStatus: ""
  // A failed check stays until a check succeeds: a check asked for while one
  // runs starts right after it, so clearing the failure when a check starts
  // would erase it before the popup shows it. An install error goes when the
  // next check starts; Install clears both.
  readonly property string packageError: _installError || _checkError
  property string _checkError: ""
  property string _installError: ""
  property bool _operationSeen: false
  property bool _statusRefreshPending: false
  property string _statusOutput: ""
  property string _statusErrorOutput: ""
  // Kills the running check's process group (Prefs.killGroupCommand); []
  // while no check runs.
  property var _groupKill: []

  signal statusApplied

  readonly property bool canInstall: state === "missing" && !refreshing && !packageActionRunning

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
    var nextState = String(data.state || "")
    if (["existing", "incomplete", "missing"].indexOf(nextState) < 0) {
      _checkError = FoamyI18n.t("Syncthing installation status is invalid")
      return
    }
    state = nextState
    executablePath = String(data.executable || "")
    blockingPath = nextState === "incomplete" && typeof data.blocking === "string" ? data.blocking.slice(0, 4096) : ""
    operationRunning = data.operationRunning === true
    reconcilePackageOperation()
    statusApplied()
  }

  function reconcilePackageOperation() {
    if (packageActionRunning && operationRunning)
      _operationSeen = true
    if (!packageActionRunning || !_operationSeen || operationRunning)
      return
    packageActionRunning = false
    packageStatus = FoamyI18n.t("Installation terminal closed")
    _operationSeen = false
    operationPollTimer.stop()
    packageMessageTimer.restart()
  }

  function install() {
    if (!canInstall)
      return
    packageActionRunning = true
    _checkError = ""
    _installError = ""
    packageStatus = FoamyI18n.t("Complete installation in the Omarchy terminal")
    operationPollTimer.ticks = 0
    _operationSeen = false
    operationPollTimer.start()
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
      if (ticks >= 10 && !root._operationSeen) {
        stop()
        root.packageActionRunning = false
        root.packageStatus = ""
        root._installError = FoamyI18n.t("The installation terminal did not start")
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
