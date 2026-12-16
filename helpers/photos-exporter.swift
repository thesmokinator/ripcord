import Foundation
import Photos
import UniformTypeIdentifiers

func eprint(_ s: String) { FileHandle.standardError.write(Data((s + "\n").utf8)) }

var outDir = ""
var args = CommandLine.arguments
args.removeFirst()
var i = 0
while i < args.count {
    if args[i] == "--out" && i + 1 < args.count { outDir = args[i + 1]; i += 2 }
    else { i += 1 }
}
guard !outDir.isEmpty else { eprint("usage: photo-exporter --out <dir>"); exit(1) }
try! FileManager.default.createDirectory(atPath: outDir, withIntermediateDirectories: true)

let authSem = DispatchSemaphore(value: 0)
var authStatus: PHAuthorizationStatus = .notDetermined
// PhotoKit has no read-only access level (only .readWrite, which
// also covers the .limited status handled below); this exporter
// only ever reads asset resources and never writes to the library.
PHPhotoLibrary.requestAuthorization(for: .readWrite) { st in
    authStatus = st
    authSem.signal()
}
authSem.wait()
guard authStatus == .authorized || authStatus == .limited else {
    eprint("Photos access not authorized (status \(authStatus.rawValue)). Grant access in System Settings > Privacy & Security > Photos.")
    exit(2)
}

let options = PHFetchOptions()
options.sortDescriptors = [NSSortDescriptor(key: "creationDate", ascending: true)]
options.includeHiddenAssets = false
let result = PHAsset.fetchAssets(with: options)
eprint("assets: \(result.count)")

let filesDir = (outDir as NSString).appendingPathComponent("files")
try! FileManager.default.createDirectory(atPath: filesDir, withIntermediateDirectories: true)
let manifestPath = (outDir as NSString).appendingPathComponent("manifest.jsonl")
FileManager.default.createFile(atPath: manifestPath, contents: nil)
let manifest = try! FileHandle(forWritingTo: URL(fileURLWithPath: manifestPath))

let calendar = Calendar(identifier: .gregorian)
var usedNames = [String: Int]()
var counter = 0

func jsonEscape(_ s: String) -> String {
    var r = ""
    for scalar in s.unicodeScalars {
        if scalar == "\"" {
            r += "\\\""
        } else if scalar == "\\" {
            r += "\\\\"
        } else if scalar == "\n" {
            r += "\\n"
        } else if scalar == "\r" {
            r += "\\r"
        } else if scalar == "\t" {
            r += "\\t"
        } else if scalar.value < 0x20 {
            r += String(format: "\\u%04x", scalar.value)
        } else {
            r.unicodeScalars.append(scalar)
        }
    }
    return r
}

result.enumerateObjects { asset, _, _ in
    counter += 1
    let resources = PHAssetResource.assetResources(for: asset)
    let priority: [PHAssetResourceType] = [.fullSizePhoto, .photo, .alternatePhoto, .fullSizeVideo, .video, .audio]
    var resource: PHAssetResource? = nil
    for p in priority {
        if let r = resources.first(where: { $0.type == p }) { resource = r; break }
    }
    if resource == nil { resource = resources.first }
    guard let res = resource else {
        eprint("SKIP asset \(asset.localIdentifier): no resources")
        return
    }
    var filename = res.originalFilename
    if filename.isEmpty {
        let ext = asset.mediaType == .video ? "mov" : "jpg"
        filename = "asset-\(asset.localIdentifier).\(ext)"
    }
    let year: Int
    if let d = asset.creationDate { year = calendar.component(.year, from: d) } else { year = 0 }
    let yearFolder = year > 0 ? String(year) : "UnknownYear"
    var rel = "Photos/\(yearFolder)/\(filename)"
    if let n = usedNames[rel] {
        usedNames[rel] = n + 1
        let ext = (filename as NSString).pathExtension
        let stem = (filename as NSString).deletingPathExtension
        filename = ext.isEmpty ? "\(stem) (\(n + 1))" : "\(stem) (\(n + 1)).\(ext)"
        rel = "Photos/\(yearFolder)/\(filename)"
    } else {
        usedNames[rel] = 0
    }
    let stagedName = String(format: "%06d-%@", counter, filename)
    let stagedPath = (filesDir as NSString).appendingPathComponent(stagedName)
    FileManager.default.createFile(atPath: stagedPath, contents: nil)
    let handle = try! FileHandle(forWritingTo: URL(fileURLWithPath: stagedPath))
    let sem = DispatchSemaphore(value: 0)
    var requestError: Error? = nil
    let reqOptions = PHAssetResourceRequestOptions()
    reqOptions.isNetworkAccessAllowed = true
    _ = PHAssetResourceManager.default().requestData(for: res, options: reqOptions, dataReceivedHandler: { data in
        handle.write(data)
    }, completionHandler: { err in
        requestError = err
        sem.signal()
    })
    sem.wait()
    try! handle.close()
    if let err = requestError {
        eprint("ERROR \(rel): \(err.localizedDescription)")
        try? FileManager.default.removeItem(atPath: stagedPath)
        return
    }
    let size = (try? FileManager.default.attributesOfItem(atPath: stagedPath))?[.size] as? NSNumber ?? 0
    let mtime = asset.modificationDate?.timeIntervalSince1970 ?? asset.creationDate?.timeIntervalSince1970 ?? 0
    let line = "{\"rel\":\"\(jsonEscape(rel))\",\"file\":\"\(jsonEscape(stagedPath))\",\"size\":\(size),\"mtime\":\(Int64(mtime))}\n"
    manifest.write(Data(line.utf8))
    eprint("[\(counter)/\(result.count)] \(rel)")
}
try! manifest.close()
exit(0)
