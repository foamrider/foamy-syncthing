.pragma library

function folderState(folder, service, peers) {
  if (!service || !service.online) return "Unavailable"
  if (folder.outOfSync) return "Out of sync"
  if (folder.problem) return "Error"
  if (folder.conflict) return "Conflicts"
  if (folder.paused) return "Paused"
  if (folder.scanning) return "Scanning"
  if (folder.state === "syncing" || (service.syncActivityFolderId === folder.id && service.syncActivityDetail)) return "Syncing"
  if (peers.length && !peers.some(function(peer) { return peer.connected })) return "Disconnected"
  if (folder.needItems > 0) return "Waiting to sync"
  if (folder.state !== "idle") return "Checking"
  return "Up to date"
}

function errorText(folder) {
  var lines = folder.error ? [folder.error] : []
  var errors = folder.errorDetails || []
  for (var i = 0; i < errors.length; i++) {
    var value = errors[i]
    var message = typeof value === "string" ? value
      : value && value.error ? (value.path ? value.path + ": " : "") + value.error : ""
    if (message && lines.indexOf(message) < 0) lines.push(message)
  }
  return lines.join("\n")
}

function indexDevices(service, tr) {
  var devices = service && service.devices ? service.devices : []
  var byId = Object.create(null)
  var deviceRows = []
  // Index memberships once per snapshot; both tabs share the same relationships.
  for (var i = 0; i < devices.length; i++) {
    var device = devices[i]
    var id = String(device.deviceID || "")
    if (!id || id === service.localDeviceId || byId[id]) continue
    var row = {id: id, label: device.name || tr("Device {id}", {id: id.slice(0, 7)}),
      connected: device.connected === true, version: String(device.version || ""),
      state: "", subtitle: "", detail: "", related: [], icon: "devices", progress: -1}
    byId[id] = row
    deviceRows.push(row)
  }
  return {byId: byId, rows: deviceRows}
}

function folderPeers(folder, byId, localId, tr) {
  var members = folder.devices || []
  var peers = []
  var seen = Object.create(null)
  for (var k = 0; k < members.length; k++) {
    var memberId = String(members[k].deviceID || "")
    if (!memberId || memberId === localId || seen[memberId]) continue
    seen[memberId] = true
    // Missing devices can be a truncated snapshot, not a disconnected peer.
    peers.push(byId[memberId] || {id: memberId, label: tr("Device {id}", {id: memberId.slice(0, 7)}), connected: false, missing: true})
  }
  return peers
}

function folderDetail(folder, state, service, peers, tr, tn, formatCount) {
  var detail = folder.path
  if (state === "Error" || state === "Out of sync") {
    var errors = errorText(folder)
    if (errors || state === "Error") detail += "\n" + (errors || tr("Check the folder errors in the Web UI"))
  }
  if (folder.conflict) detail += "\n" + tr("This folder has sync conflict files (*.sync-conflict-*). Open it to compare and keep one version.")
  if (state === "Unavailable") detail += "\n" + tr("Current status is unavailable.")
  if (!peers.length) detail += "\n" + tr("Local only")
  if (state === "Syncing" || state === "Waiting to sync" || state === "Out of sync") {
    detail += "\n" + tn("{count} items remaining", folder.needItems, {count: formatCount(folder.needItems)})
    if (state !== "Out of sync" && service.syncActivityFolderId === folder.id && service.syncActivityDetail) detail += "\n" + service.syncActivityDetail
  }
  return detail
}

function overviewFolder(folder, peers, service, tr, tn, formatCount, formatBytes) {
  var state = folderState(folder, service, peers)
  if (state === "Disconnected" && peers.some(function(peer) { return peer.missing })) state = "Unavailable"
  var progress = -1
  // Queued bytes describe local folder completion, never a peer's transfer rate.
  if (state === "Syncing" && folder.globalBytes > 0 && folder.needBytes > 0)
    progress = Math.max(0, Math.min(99, Math.floor(100 * (folder.globalBytes - folder.needBytes) / folder.globalBytes)))
  var entry = {id: folder.id, label: folder.label, state: state, icon: "folder", folder: folder,
    subtitle: tr("{count} files · {size}", {count: formatCount(folder.globalFiles), size: formatBytes(folder.globalBytes)}),
    detail: folderDetail(folder, state, service, peers, tr, tn, formatCount), progress: progress, related: []}
  peers.forEach(function(peer) {
    entry.related.push({label: peer.label, state: !service || !service.online || peer.missing ? "Unavailable" : peer.connected ? "Connected" : "Disconnected"})
    if (!peer.missing) peer.related.push({label: folder.label, state: state})
  })
  return entry
}

function summarizeDevice(row, service, tr, tn) {
  row.state = !service || !service.online ? "Unavailable" : !row.connected ? "Disconnected" : "Connected"
  if (row.state === "Connected") {
    if (row.related.some(function(folder) { return folder.state === "Error" })) row.state = "Error"
    else if (row.related.some(function(folder) { return folder.state === "Out of sync" })) row.state = "Out of sync"
    else if (row.related.some(function(folder) { return folder.state === "Syncing" })) row.state = "Syncing"
  }
  var shared = tn("{count} shared folders", row.related.length, {count: row.related.length})
  // A peer's Syncthing version is known only while it is connected.
  row.subtitle = row.version && row.state !== "Unavailable" && row.connected ? shared + " · " + row.version : shared
  row.detail = row.state === "Error" ? tr("Connected. A shared folder has a local error.")
    : row.state === "Out of sync" ? tr("Connected. A shared folder is out of sync locally.")
    : row.state === "Syncing" ? tr("Connected. A shared folder is syncing locally.")
    : row.state === "Unavailable" ? tr("Current status is unavailable.") : ""
  if (!row.related.length) row.detail += (row.detail ? "\n" : "") + tr("No shared folders")
}

function rows(service, folders, translate, formatBytes, formatCount, translatePlural) {
  var tr = translate
  var tn = translatePlural || function(key, count, values) { return tr(key, values) }
  var devices = indexDevices(service, tr)
  var folderRows = []
  for (var i = 0; i < folders.length; i++) {
    var folder = folders[i]
    var peers = folderPeers(folder, devices.byId, service && service.localDeviceId, tr)
    folderRows.push(overviewFolder(folder, peers, service, tr, tn, formatCount, formatBytes))
  }
  devices.rows.forEach(function(row) { summarizeDevice(row, service, tr, tn) })
  return {folders: folderRows, devices: devices.rows}
}
