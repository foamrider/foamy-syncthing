.pragma library

// Protocol v2 from native/src/core/types.rs and activity.rs. Sparse records
// keep their existing defaults. A present field must have its wire type.
function record(fields, required) {
  var keys = Object.keys(fields)
  return function(value) {
    if (!isRecord(value)) return false
    if (required && !required.every(function(key) { return value[key] !== undefined })) return false
    return keys.every(function(key) {
      return value[key] === undefined || fields[key](value[key])
    })
  }
}

function isRecord(value) {
  return value !== null && typeof value === "object" && !Array.isArray(value)
}

function nullable(check) {
  return function(value) { return value === null || check(value) }
}

// The helper writes null for an empty list. Maps always serialize as objects.
function list(limit, check) {
  return nullable(function(value) {
    return Array.isArray(value) && value.length <= limit && value.every(check)
  })
}

function keyed(limit, check) {
  return function(value) {
    if (!isRecord(value)) return false
    var count = 0
    for (var key in value) {
      if (++count > limit || !identifier(key) || !check(value[key])) return false
    }
    return true
  }
}

// Native strings are bounded before serialization. A cut inside a UTF-8
// character produces one replacement character per remaining source byte.
function text(limit) {
  return function(value) {
    if (typeof value !== "string" || value.length > limit) return false
    var bytes = 0
    for (var i = 0; i < value.length; i++) {
      var point = value.codePointAt(i)
      if (point < 128) bytes++
      else if (point < 2048) bytes += 2
      else if (point >= 0xD800 && point <= 0xDFFF) return false
      else if (point <= 65535) bytes += 3
      else { bytes += 4; i++ }
    }
    if (bytes <= limit) return true
    var extra = bytes - limit
    var replacements = extra / 2
    return Number.isInteger(replacements) && replacements <= 3
      && value.endsWith("\uFFFD".repeat(replacements))
  }
}

function boolean(value) { return typeof value === "boolean" }
// JSON numbers round the native i64 maximum to 2^63 in JavaScript.
function count(value) { return Number.isInteger(value) && value >= 0 && value <= Math.pow(2, 63) }
function folderCount(value) { return count(value) && value <= 128 }
function deviceCount(value) { return count(value) && value <= 256 }

var identifier = text(256)
var label = text(512)
var path = text(4096)
var errorText = text(1024)
var version = text(40)

var device = record({id: identifier, name: label, untrusted: boolean, connected: boolean, version: version}, ["id"])
var status = record({
  state: label, error: errorText, pullErrors: count, needTotalItems: count, needBytes: count,
  globalFiles: count, globalBytes: count, errors: list(4, record({path: label, error: errorText}, ["path", "error"]))
})
var folder = record({
  id: identifier, path: path, label: label, markerName: identifier, paused: boolean,
  devices: list(64, record({id: identifier}, ["id"])), status: nullable(status)
}, ["id", "path"])
var offer = record({label: label, receiveEncrypted: boolean, remoteEncrypted: boolean}, ["receiveEncrypted", "remoteEncrypted"])
var activity = record({folderId: identifier, path: path, action: label, detail: label}, ["folderId", "detail"])

var snapshot = record({
  connection: record({
    phase: label, endpoint: path, healthy: boolean, authorized: boolean, online: boolean, fresh: boolean,
    error: nullable(record({code: identifier, message: errorText}, ["code", "message"]))
  }),
  identity: record({deviceId: identifier, version: version}),
  devices: list(256, device), folders: list(128, folder),
  pendingFolders: keyed(32, record({offeredBy: keyed(16, offer)}, ["offeredBy"])),
  pendingDevices: list(64, record({id: identifier, name: label, address: label}, ["id"])),
  nearbyDevices: list(64, record({id: identifier, addresses: list(8, label)}, ["id"])),
  activity: record({files: list(12, activity), current: nullable(activity)}),
  webUi: record({url: path, theme: identifier, guiAssets: path}),
  installation: record({executablePath: path, available: boolean}),
  counts: record({folders: folderCount, devices: deviceCount, connectedDevices: deviceCount,
    folderProblems: folderCount, syncingFolders: folderCount}),
  truncation: record({
    devices: count, folders: count, folderDevices: count, folderErrors: count,
    pendingFolders: count, pendingOffers: count, pendingDevices: count, nearbyDevices: count
  }),
  lifecycle: record({
    kind: label, unit: identifier, classification: label, available: boolean, active: boolean,
    activeState: label, unitFileState: label, authorized: boolean, targetMatch: boolean,
    canControl: boolean, canStart: boolean, error: errorText
  })
})

function valid(value) {
  if (!snapshot(value)) return false
  const folders = value.folders
  if (!folders) return true
  // Conflict flags and folder commands share the native folder ID as their key.
  return new Set(folders.map(row => row.id)).size === folders.length
}
