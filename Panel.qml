pragma ComponentBehavior: Bound
import QtQuick
import Quickshell
import Quickshell.Io
import qs.Commons as Commons
import qs.Ui
import "." as Plugin
import "kit"
import "kit/FoamyNative.js" as FoamyNative
import "models/PanelModel.js" as PanelModel
import "Preferences.js" as Schema
import "ui"

// Foamy Syncthing bar widget: one per bar (4.5 draws a bar per monitor). The
// native core, probes and scans live in Service.qml, once per shell, shared
// through ServiceRegistry; the FoamyMember leader hands it this widget's
// settings and owns the IPC target. The popup body is built on first open.
Panel {
  id: root

  ipcTarget: "foamy.syncthing"
  manageIpc: false

  readonly property bool editingSettings: settingsState.editing
  property string pickerError: ""
  property string pickerTimeoutCommand: "timeout"
  property bool returningFromBrowser: false
  readonly property alias popup: popupWindow
  readonly property var view: popupWindow.bodyItem
  readonly property var syncthing: Plugin.ServiceRegistry.instance
  readonly property int openRefreshIntervalSec: prefs.value("openRefreshIntervalSec")

  // Settings saves (inline, else omarchy bar set), serialised; values saved
  // but not yet reflected in `settings` show through effectiveSettings.
  FoamyPrefsQueue {
    id: prefs
    bar: root.bar
    moduleName: root.moduleName
    fields: Schema.fields
    settings: root.settings
  }
  // Settings page state: resets on close only; held across the folder chooser.
  FoamySettingsState {
    id: settingsState
    panel: root
    holdOnClose: root.returningFromBrowser
  }

  FoamyMember {
    id: member
    scope: "syncthing"
    demanding: root.opened
  }
  Binding {
    target: root.syncthing
    property: "widgetSettings"
    value: prefs.effectiveSettings
    when: member.isLeader && !!root.syncthing
    restoreMode: Binding.RestoreNone
  }

  FoamyIpc {
    target: "foamy.syncthing"
    enabled: member.isLeader
    function open(): void {
      root.open()
    }
    function close(): void {
      root.close()
    }
    function show(): void {
      root.open()
    }
    function hide(): void {
      root.close()
    }
    function toggle(): void {
      root.toggle()
    }
    function settings(): void {
      root.openSettings()
    }
    function overview(): void {
      root.closeSettings()
    }
  }

  // ---- bar state ---------------------------------------------------------------
  readonly property string iconVariant: {
    if (!syncthing || !syncthing.online)
      return "notify"
    if (syncthing.hasProblems || syncthing.tooFewDevices || syncthing.phase === "error")
      return "notify"
    if (syncthing.serviceAvailable && !syncthing.serviceActive)
      return "pause"
    if (syncthing.syncInProgress)
      return "sync"
    return "default"
  }
  readonly property string barIcon: iconVariant === "sync" ? "\u{f063f}" : iconVariant === "default" ? "\u{f0160}" : "\u{f09e0}"
  readonly property color iconColor: {
    if (syncthing && (syncthing.hasProblems || syncthing.phase === "error"))
      return bar ? bar.urgent : Commons.Color.urgent
    if (syncthing && syncthing.tooFewDevices)
      return FoamyPalette.warning
    return bar ? bar.foreground : Commons.Color.foreground
  }
  readonly property string tooltip: !syncthing ? FoamyI18n.t("Syncthing unavailable") : FoamyI18n.t("Syncthing: %1", [FoamyI18n.t(iconVariant === "sync" ? "Syncing files" : syncthing.compactSummary.title)]) + "\n" + FoamyI18n.t("Left: details · Right: refresh")

  // ---- popup lifecycle -----------------------------------------------------------
  onOpenedChanged: {
    if (!opened || returningFromBrowser || !syncthing)
      return
    syncthing.recover()
    syncthing.refresh()
  }

  function openSettings() {
    pickerError = ""
    settingsState.show()
  }
  function closeSettings() {
    settingsState.hide()
  }
  function save(key, value) {
    prefs.save(key, value)
  }

  function openWebUi() {
    if (syncthing && syncthing.online && syncthing.baseUrl)
      Qt.openUrlExternally(syncthing.baseUrl)
  }
  property string homePath: Quickshell.env("HOME") || ""
  function openFolder(folder) {
    var resolved = PanelModel.resolveFolderPath(folder ? folder.path : "", homePath)
    if (resolved.startsWith("/") && !/[\u0000-\u001f\u007f-\u009f]/.test(resolved))
      Quickshell.execDetached(["uwsm-app", "--", "xdg-open", resolved])
  }

  // The folder chooser is the desktop's (xdg-desktop-portal, through the
  // helper's pick-folder), a separate window: release the popup while it is open.
  function browseFolder() {
    if (returningFromBrowser)
      return
    pickerError = ""
    returningFromBrowser = true
    root.close()
    folderPicker.running = true
  }

  Process {
    id: folderPicker
    // The helper waits up to 30 minutes for the choice (the dialog waits on
    // the user) and then answers PORTAL_FAILED; this is the backstop.
    command: [root.pickerTimeoutCommand, "--kill-after=5s", "1830s"].concat(FoamyNative.command(FoamyNative.localPath(Qt.resolvedUrl(".")), "foamy-syncthing-helper", ["pick-folder", FoamyI18n.t("Choose a Syncthing folder"), FoamyI18n.t("Choose")]))
    stdout: StdioCollector {
      id: folderPickerOutput
      waitForEnd: true
    }
    onExited: function (exitCode) {
      root.finishFolderPicker(exitCode, folderPickerOutput.text)
    }
    onRunningChanged: if (!running)
      root.finishFolderPicker(-1, "")
  }

  function finishFolderPicker(exitCode, output) {
    if (!returningFromBrowser)
      return
    var reply = PanelModel.folderPickReply(exitCode, output)
    root.open()
    if (FoamyNative.unavailable(exitCode))
      root.pickerError = FoamyI18n.t(FoamyNative.UNAVAILABLE_TEXT)
    else if (reply.error === "NO_SESSION_BUS")
      root.pickerError = FoamyI18n.t("The folder chooser needs a session bus, and there is none; enter the path manually.")
    else if (reply.error === "PORTAL_UNAVAILABLE")
      root.pickerError = FoamyI18n.t("No folder chooser is running (xdg-desktop-portal); enter the path manually.")
    else if (reply.error)
      root.pickerError = FoamyI18n.t("The folder chooser failed; enter the path manually.")
    else if (reply.path && root.view)
      root.view.setAddPath(reply.path)
    root.returningFromBrowser = false
  }

  // Native events update folders live; refresh service health while the popup is open.
  Timer {
    interval: root.openRefreshIntervalSec * 1000
    running: root.opened
    repeat: true
    onTriggered: {
      if (root.syncthing && !root.syncthing.refreshing && !root.syncthing.folderMutationBusy && !root.syncthing.serviceActionRunning)
        root.syncthing.refresh()
    }
  }

  implicitWidth: button.implicitWidth
  implicitHeight: button.implicitHeight

  BarIconButton {
    id: button
    anchors.fill: parent
    bar: root.bar
    iconComponent: Component {
      OpticalGlyph {
        anchors.fill: parent
        opacity: root.syncthing && root.syncthing.online ? 1.0 : 0.55
        text: root.barIcon
        color: root.iconColor
        fontFamily: button.fontFamily
        fontSize: button.fontSize
      }
    }
    active: !!root.syncthing && root.syncthing.hasProblems
    tooltipText: root.tooltip
    onPressed: function (buttonCode) {
      if (buttonCode === Qt.RightButton && root.syncthing) {
        root.syncthing.recover()
        root.syncthing.refresh(true)
      } else
        root.toggle()
    }
  }

  FoamyPopup {
    id: popupWindow
    anchorItem: button
    bar: root.bar
    owner: root
    open: root.opened
    body: Component {
      SyncthingView {
        service: root.syncthing
        settings: prefs.effectiveSettings
        queue: prefs
        opened: root.opened
        editingSettings: root.editingSettings
        saving: prefs.saving
        settingsError: prefs.error ? FoamyI18n.t(prefs.error) : ""
        retryable: prefs.canRetry
        pickerError: root.pickerError
        browsing: folderPicker.running || root.returningFromBrowser
        // A chooser error belongs to the Add folder page it came from.
        onAddOpenChanged: root.pickerError = ""
        onCloseRequestedByView: root.close()
        onSettingsRequested: root.openSettings()
        onSettingsClosed: root.closeSettings()
        onSaveRequested: function (key, value) {
          root.save(key, value)
        }
        onRetryRequested: prefs.retry()
        onSwitchPanelRequested: function (direction) {
          root.switchPanel(direction)
        }
        onOpenWebUiRequested: root.openWebUi()
        onOpenFolderRequested: function (folder) {
          root.openFolder(folder)
        }
        onBrowseRequested: root.browseFolder()
      }
    }
  }
}
