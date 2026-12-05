// The only Swift in the app: MusicKit and the audio tap, behind a C ABI.
// Rust owns all state; this file answers calls and reports what the player does.
import AudioToolbox
import CoreAudio
import Foundation
import MusicKit
import Network

public typealias AMReply = @convention(c) (UnsafeMutableRawPointer?, Int32, UnsafePointer<UInt8>?, Int) -> Void
public typealias AMAudio = @convention(c) (UnsafeMutableRawPointer?, UnsafePointer<Float>?, Int, UInt32) -> Void

/// A caller's context and callback, carried across a Task. Rust owns the context.
private struct Pending: @unchecked Sendable {
  let context: UnsafeMutableRawPointer?
  let reply: AMReply

  func send(_ status: Int32, _ data: Data = Data()) {
    data.withUnsafeBytes { bytes in
      reply(context, status, bytes.bindMemory(to: UInt8.self).baseAddress, bytes.count)
    }
  }
  func send(_ status: Int32, _ text: String) { send(status, Data(text.utf8)) }
  func sendJSON(_ object: [String: Any]) {
    let data = (try? JSONSerialization.data(withJSONObject: object)) ?? Data("{}".utf8)
    send(200, data)
  }
}

// MARK: - Songs already seen

/// Every song an API response has shown. A song on screen can start without
/// another round trip to Apple, which is most of what a song switch waits for.
@MainActor private var knownSongs: [String: Song] = [:]

private func collectResources(_ value: Any, into found: inout [[String: Any]]) {
  if let list = value as? [Any] {
    for item in list { collectResources(item, into: &found) }
  } else if let object = value as? [String: Any] {
    if let type = object["type"] as? String, type == "songs" || type == "library-songs", object["attributes"] != nil {
      found.append(object)
    }
    for item in object.values { collectResources(item, into: &found) }
  }
}

/// Decodes the songs in a response and remembers them, so playing one needs no
/// second request. A library song also answers to its catalog ID, which is the
/// one the interface uses.
private func harvestSongs(from data: Data) async {
  guard let root = try? JSONSerialization.jsonObject(with: data) else { return }
  var resources: [[String: Any]] = []
  collectResources(root, into: &resources)
  guard !resources.isEmpty,
    let collection = try? JSONSerialization.data(withJSONObject: ["data": resources]),
    let songs = try? JSONDecoder().decode(MusicItemCollection<Song>.self, from: collection)
  else { return }
  var catalogIDs: [String: String] = [:]
  for resource in resources {
    if let id = resource["id"] as? String,
      let attributes = resource["attributes"] as? [String: Any],
      let parameters = attributes["playParams"] as? [String: Any],
      let catalog = parameters["catalogId"] as? String
    {
      catalogIDs[id] = catalog
    }
  }
  await MainActor.run { [catalogIDs] in
    for song in songs {
      knownSongs[song.id.rawValue] = song
      if let catalog = catalogIDs[song.id.rawValue] { knownSongs[catalog] = song }
    }
  }
}

/// The songs for these IDs, in order, asking Apple only for those not seen yet.
///
/// A library song can name a catalog ID that the catalog doesn't return, as an
/// upload can. `libraryIDs` maps those catalog IDs to the song's own library ID.
@MainActor private func resolveSongs(_ ids: [String], libraryIDs: [String: String] = [:]) async throws -> [Song] {
  let missing = ids.filter { knownSongs[$0] == nil }
  let library = missing.filter { $0.hasPrefix("i.") }
  let catalog = missing.filter { !$0.hasPrefix("i.") }
  if !catalog.isEmpty {
    var request = MusicCatalogResourceRequest<Song>(matching: \.id, memberOf: catalog.map { MusicItemID($0) })
    request.limit = catalog.count
    for song in try await request.response().items { knownSongs[song.id.rawValue] = song }
  }
  if !library.isEmpty {
    var request = MusicLibraryRequest<Song>()
    request.filter(matching: \.id, memberOf: library.map { MusicItemID($0) })
    request.limit = library.count
    for song in try await request.response().items { knownSongs[song.id.rawValue] = song }
  }
  let fallbacks = ids.filter { knownSongs[$0] == nil }.compactMap { id in libraryIDs[id].map { (id, $0) } }
  if !fallbacks.isEmpty {
    var request = MusicLibraryRequest<Song>()
    request.filter(matching: \.id, memberOf: fallbacks.map { MusicItemID($0.1) })
    request.limit = fallbacks.count
    let found = try await request.response().items
    for (id, libraryID) in fallbacks {
      if let song = found.first(where: { $0.id.rawValue == libraryID }) { knownSongs[id] = song }
    }
  }
  return ids.compactMap { knownSongs[$0] }
}

/// The newest load asked for.
@MainActor private var latestLoad = 0

// MARK: - Authorization and the Apple Music API

@_cdecl("am_authorize")
public func amAuthorize(_ context: UnsafeMutableRawPointer?, _ reply: @escaping AMReply) {
  let pending = Pending(context: context, reply: reply)
  Task { @MainActor in
    let status = await MusicAuthorization.request()
    pending.send(status == .authorized ? 200 : 403, "\(status)")
  }
}

/// Remembers the songs in a response kept from an earlier launch, so they
/// play without asking Apple for them again. Replies 200 once they're known.
@_cdecl("am_remember")
public func amRemember(_ json: UnsafePointer<CChar>, _ context: UnsafeMutableRawPointer?, _ reply: @escaping AMReply) {
  let pending = Pending(context: context, reply: reply)
  let data = Data(String(cString: json).utf8)
  Task {
    await harvestSongs(from: data)
    pending.send(200, "")
  }
}

/// GET against api.music.apple.com. `{storefront}` in the path is the user's country.
@_cdecl("am_request")
public func amRequest(_ path: UnsafePointer<CChar>, _ context: UnsafeMutableRawPointer?, _ reply: @escaping AMReply) {
  let pending = Pending(context: context, reply: reply)
  let template = String(cString: path)
  Task {
    do {
      let country = try await MusicDataRequest.currentCountryCode
      let resolved = template.replacingOccurrences(of: "{storefront}", with: country)
      guard let url = URL(string: "https://api.music.apple.com" + resolved) else {
        pending.send(-1, "bad path: \(resolved)")
        return
      }
      let response = try await MusicDataRequest(urlRequest: URLRequest(url: url)).response()
      await harvestSongs(from: response.data)
      pending.send(Int32(response.urlResponse.statusCode), response.data)
    } catch {
      // MusicDataRequest throws for non-2xx responses, with the status inside.
      if let failure = error as? MusicDataRequest.Error {
        pending.send(Int32(failure.status), failure.detailText)
      } else {
        pending.send(-1, String(describing: error))
      }
    }
  }
}

/// Any method against api.music.apple.com, for changing the user's library.
@_cdecl("am_send")
public func amSend(
  _ method: UnsafePointer<CChar>, _ path: UnsafePointer<CChar>, _ body: UnsafePointer<CChar>,
  _ context: UnsafeMutableRawPointer?, _ reply: @escaping AMReply
) {
  let pending = Pending(context: context, reply: reply)
  let method = String(cString: method)
  let path = String(cString: path)
  let body = String(cString: body)
  Task {
    guard let url = URL(string: "https://api.music.apple.com" + path) else {
      pending.send(-1, "bad path: \(path)")
      return
    }
    var request = URLRequest(url: url)
    request.httpMethod = method
    if !body.isEmpty {
      request.httpBody = Data(body.utf8)
      request.setValue("application/json", forHTTPHeaderField: "Content-Type")
    }
    do {
      let response = try await MusicDataRequest(urlRequest: request).response()
      pending.send(Int32(response.urlResponse.statusCode), response.data)
    } catch let failure as MusicDataRequest.Error {
      pending.send(Int32(failure.status), failure.detailText)
    } catch {
      pending.send(-1, String(describing: error))
    }
  }
}

// MARK: - Privileged endpoints

/// Apple Music's private API needs a privileged developer token, which the
/// public MusicKit never hands out. The owner supplies one for their own
/// account: in `APPLEBUM_PRIVILEGED_TOKEN`, or in the file below.
private func privilegedToken() -> String? {
  configuredSecret(environment: "APPLEBUM_PRIVILEGED_TOKEN", file: "privileged-token")
}

/// The captured `Media-User-Token`, used when MusicKit's user token does not
/// pair with the privileged developer token (a web-issued one may not).
private func configuredMediaUserToken() -> String? {
  configuredSecret(environment: "APPLEBUM_MEDIA_USER_TOKEN", file: "media-user-token")
}

private func configuredSecret(environment name: String, file: String) -> String? {
  if let value = ProcessInfo.processInfo.environment[name]?
    .trimmingCharacters(in: .whitespacesAndNewlines), !value.isEmpty
  {
    return value
  }
  guard
    let support = FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask).first
  else { return nil }
  let path = support.appendingPathComponent("xyz.vladik.applebum/\(file)")
  guard let text = try? String(contentsOf: path, encoding: .utf8) else { return nil }
  let value = text.trimmingCharacters(in: .whitespacesAndNewlines)
  return value.isEmpty ? nil : value
}

/// The user tokens to try, in order: the captured one, then MusicKit's.
private func privilegedUserTokens(for developerToken: String) async -> [String] {
  var tokens: [String] = []
  if let captured = configuredMediaUserToken() {
    tokens.append(captured)
  }
  if let fresh = try? await MusicUserTokenProvider()
    .userToken(for: developerToken, options: .ignoreCache), !fresh.isEmpty,
    !tokens.contains(fresh)
  {
    tokens.append(fresh)
  }
  return tokens
}

/// Whether a privileged token is configured, so the interface knows if the
/// endpoints can answer at all.
@_cdecl("am_privileged_available")
public func amPrivilegedAvailable() -> Int32 {
  privilegedToken() == nil ? 0 : 1
}

/// GET against amp-api.music.apple.com with the privileged developer token and
/// the signed-in user's music user token. `{storefront}` is the user's country.
@_cdecl("am_privileged_request")
public func amPrivilegedRequest(
  _ path: UnsafePointer<CChar>, _ context: UnsafeMutableRawPointer?, _ reply: @escaping AMReply
) {
  privileged(
    method: "GET", template: String(cString: path), body: "",
    pending: Pending(context: context, reply: reply))
}

/// Any method against amp-api.music.apple.com, for the library changes the
/// public API won't make, such as reordering a playlist's songs.
@_cdecl("am_privileged_send")
public func amPrivilegedSend(
  _ method: UnsafePointer<CChar>, _ path: UnsafePointer<CChar>, _ body: UnsafePointer<CChar>,
  _ context: UnsafeMutableRawPointer?, _ reply: @escaping AMReply
) {
  privileged(
    method: String(cString: method), template: String(cString: path), body: String(cString: body),
    pending: Pending(context: context, reply: reply))
}

private func privileged(method: String, template: String, body: String, pending: Pending) {
  Task {
    guard let token = privilegedToken() else {
      pending.send(403, "no privileged developer token")
      return
    }
    do {
      let country = try await MusicDataRequest.currentCountryCode
      let resolved = template.replacingOccurrences(of: "{storefront}", with: country)
      guard let url = URL(string: "https://amp-api.music.apple.com" + resolved) else {
        pending.send(-1, "bad path: \(resolved)")
        return
      }
      let tokens = await privilegedUserTokens(for: token)
      var lastStatus: Int32 = -1
      var lastData = Data("no music user token".utf8)
      // Lyrics may answer without a user token; pins need one. A captured
      // web user token and MusicKit's are tried in turn.
      for userToken in tokens.isEmpty ? [""] : tokens {
        var request = URLRequest(url: url)
        request.httpMethod = method
        if !body.isEmpty {
          request.httpBody = Data(body.utf8)
          request.setValue("application/json", forHTTPHeaderField: "Content-Type")
        }
        request.setValue("Bearer \(token)", forHTTPHeaderField: "Authorization")
        if !userToken.isEmpty {
          request.setValue(userToken, forHTTPHeaderField: "Media-User-Token")
        }
        request.setValue("https://music.apple.com", forHTTPHeaderField: "Origin")
        do {
          let (data, response) = try await URLSession.shared.data(for: request)
          let status = Int32((response as? HTTPURLResponse)?.statusCode ?? -1)
          if (200..<300).contains(status) {
            pending.send(status, data)
            return
          }
          lastStatus = status
          lastData = data
        } catch {
          lastStatus = -1
          lastData = Data(String(describing: error).utf8)
        }
      }
      pending.send(lastStatus, lastData)
    } catch {
      pending.send(-1, String(describing: error))
    }
  }
}

// MARK: - Playback

@MainActor private func describe(_ song: Song) -> [String: Any] {
  [
    "id": song.id.rawValue,
    "title": song.title,
    "artist": song.artistName,
    "album": song.albumTitle ?? "",
    "durationMs": Int((song.duration ?? 0) * 1000),
    "art": song.artwork?.url(width: 640, height: 640)?.absoluteString ?? "",
  ]
}

/// The songs queued by hand that are still to come, in order. They sit right
/// after the current song, ahead of the rest of the playlist or album.
/// `asked` is the ID the app queued the song by, which Apple may answer with another.
/// `entry` is its place in the player's queue and `id` the song Apple resolved.
@MainActor private var handQueued: [(asked: String, id: String, entry: String)] = []
/// Queue changes run one after another, in the order they were asked for.
@MainActor private var queueChange: Task<Void, Never>?

/// Where the current song is, and how many songs after it were queued by hand.
/// Forgets the ones already played or jumped past.
@MainActor private func handQueuedAhead() -> (current: Int, count: Int)? {
  let queue = ApplicationMusicPlayer.shared.queue
  let entries = Array(queue.entries)
  guard let current = queue.currentEntry,
    let at = entries.firstIndex(where: { $0.id == current.id })
  else {
    handQueued = []
    return nil
  }
  // The player may hand an entry back under either name, so both count.
  let upcoming = Array(entries[(at + 1)...])
  func stillAhead() -> Bool {
    handQueued.count <= upcoming.count
      && zip(handQueued, upcoming).allSatisfy { queued, entry in
        queued.entry == "\(entry.id)" || queued.id == entry.item?.id.rawValue
      }
  }
  while !handQueued.isEmpty && !stillAhead() {
    let gone = handQueued.removeFirst()
    NSLog("queue: %@ is no longer ahead (next is %@ / %@)", gone.id, upcoming.first.map { "\($0.id)" } ?? "-", upcoming.first?.item?.id.rawValue ?? "-")
  }
  return (at, handQueued.count)
}

@MainActor private func changeQueue(_ change: @escaping @MainActor () async -> Void) {
  let earlier = queueChange
  queueChange = Task { @MainActor in
    await earlier?.value
    await change()
  }
}

/// Queues a song after the current one and the songs queued before it.
@_cdecl("am_enqueue")
public func amEnqueue(_ id: UnsafePointer<CChar>, _ context: UnsafeMutableRawPointer?, _ reply: @escaping AMReply) {
  let pending = Pending(context: context, reply: reply)
  let id = String(cString: id)
  Task { @MainActor in
    changeQueue {
      do {
        guard let song = try await resolveSongs([id]).first else {
          pending.send(-1, "Apple Music didn't return this song")
          return
        }
        let player = ApplicationMusicPlayer.shared
        if let ahead = handQueuedAhead() {
          let entry = ApplicationMusicPlayer.Queue.Entry(song)
          player.queue.entries.insert(entry, at: ahead.current + 1 + ahead.count)
          handQueued.append((id, song.id.rawValue, "\(entry.id)"))
        } else {
          try await player.queue.insert(song, position: .tail)
        }
        pending.send(200)
      } catch {
        pending.send(-1, String(describing: error))
      }
    }
  }
}

/// Takes the songs queued by hand back out, leaving the playlist or album.
@_cdecl("am_queue_clear")
public func amQueueClear() {
  Task { @MainActor in
    changeQueue {
      guard let ahead = handQueuedAhead(), ahead.count > 0 else { return }
      let start = ahead.current + 1
      ApplicationMusicPlayer.shared.queue.entries.removeSubrange(start..<(start + ahead.count))
      handQueued = []
    }
  }
}

/// The songs after the current one, as {"current":{...},"next":[{...}]}.
@_cdecl("am_queue")
public func amQueue(_ context: UnsafeMutableRawPointer?, _ reply: @escaping AMReply) {
  let pending = Pending(context: context, reply: reply)
  Task { @MainActor in
    let queue = ApplicationMusicPlayer.shared.queue
    var result: [String: Any] = [:]
    var before: [[String: Any]] = []
    var next: [[String: Any]] = []
    var passed = queue.currentEntry == nil
    let byHand = handQueuedAhead().map { _ in handQueued.map(\.asked) } ?? []
    for entry in queue.entries {
      // Not every entry resolves to a song, but each has a title of its own.
      var row: [String: Any]
      if case let .song(song)? = entry.item {
        row = describe(song)
      } else {
        row = ["id": "entry-\(entry.id)", "title": entry.title, "artist": entry.subtitle ?? "", "album": "", "durationMs": 0, "art": ""]
      }
      if passed {
        // The app finds its own queued songs by the IDs it queued them with.
        if next.count < byHand.count { row["id"] = byHand[next.count] }
        next.append(row)
      } else if entry.id == queue.currentEntry?.id {
        result["current"] = row
        passed = true
      } else {
        before.append(row)
      }
    }
    result["before"] = before
    result["next"] = next
    pending.sendJSON(result)
  }
}

/// {"ids":[...], "start":0, "positionMs":0, "play":true}. Replies with timings.
@_cdecl("am_load")
public func amLoad(_ json: UnsafePointer<CChar>, _ context: UnsafeMutableRawPointer?, _ reply: @escaping AMReply) {
  let pending = Pending(context: context, reply: reply)
  let text = String(cString: json)
  Task { @MainActor in
    do {
      guard let spec = try JSONSerialization.jsonObject(with: Data(text.utf8)) as? [String: Any],
        let ids = spec["ids"] as? [String], !ids.isEmpty
      else {
        pending.send(-1, "nothing to play")
        return
      }
      // The latest choice wins, however long an older one takes to answer.
      let generation = spec["generation"] as? Int ?? 0
      if generation > 0 { latestLoad = generation }
      // A warm-up never replaces anything: a song may already be loaded.
      let warm = (spec["warm"] as? Bool) ?? false
      if warm, ApplicationMusicPlayer.shared.queue.currentEntry != nil {
        pending.sendJSON(["skipped": true])
        return
      }
      let began = Date()
      let start = min(max(spec["start"] as? Int ?? 0, 0), ids.count - 1)
      // One request can name 300 songs; a longer list starts around its chosen song.
      let first = max(0, min(start, ids.count - 300))
      let window = Array(ids[first..<min(first + 300, ids.count)])
      let libraryIDs = spec["libraryIDs"] as? [String: String] ?? [:]
      let songs = try await resolveSongs(window, libraryIDs: libraryIDs)
      // Songs are found under the ID asked for, which a fallback's own ID differs from.
      let present = window.filter { knownSongs[$0] != nil }
      guard !songs.isEmpty else {
        pending.send(-1, "Apple Music didn't return these songs")
        return
      }
      let startIndex = present.firstIndex(of: ids[start]) ?? 0
      let resolved = Date()
      let player = ApplicationMusicPlayer.shared
      if (warm && player.queue.currentEntry != nil) || (generation > 0 && generation != latestLoad) {
        pending.sendJSON(["skipped": true])
        return
      }
      let playing = (spec["play"] as? Bool) ?? true
      // A warm-up prepares after answering: the list shouldn't wait for it.
      func begin() async throws {
        if playing {
          try await player.play()
        } else if !warm {
          try await player.prepareToPlay()
        }
      }
      if startIndex == 0 {
        player.queue = ApplicationMusicPlayer.Queue(for: songs)
        try await begin()
      } else {
        // `startingAt` can refuse a song with "unexpected start item". Starting
        // the list at that song still plays it, without the songs before it.
        do {
          player.queue = ApplicationMusicPlayer.Queue(for: songs, startingAt: songs[startIndex])
          try await begin()
        } catch {
          NSLog("am_load: startingAt failed, trimming the queue: %@", String(describing: error))
          player.queue = ApplicationMusicPlayer.Queue(for: Array(songs[startIndex...]))
          try await begin()
        }
      }
      if let position = spec["positionMs"] as? Int, position > 0 {
        player.playbackTime = TimeInterval(position) / 1000
      }
      let dropped = window.filter { knownSongs[$0] == nil }
      if warm { Task { @MainActor in try? await player.prepareToPlay() } }
      pending.sendJSON([
        "requested": ids.count,
        "queued": songs.count,
        "dropped": Array(dropped.prefix(12)),
        "resolveMs": Int(resolved.timeIntervalSince(began) * 1000),
        "playMs": Int(Date().timeIntervalSince(resolved) * 1000),
      ])
    } catch {
      pending.send(-1, String(describing: error))
    }
  }
}

/// Rearranges what comes after the current song to follow `ids`, leaving the song
/// itself playing. {"ids":[...], "libraryIDs":{...}}. Replies {"applied":bool}.
@_cdecl("am_requeue")
public func amRequeue(_ json: UnsafePointer<CChar>, _ context: UnsafeMutableRawPointer?, _ reply: @escaping AMReply) {
  let pending = Pending(context: context, reply: reply)
  let text = String(cString: json)
  Task { @MainActor in
    do {
      let player = ApplicationMusicPlayer.shared
      guard let spec = try JSONSerialization.jsonObject(with: Data(text.utf8)) as? [String: Any],
        let ids = spec["ids"] as? [String],
        player.state.shuffleMode == .off,
        let current = player.queue.currentEntry,
        let playing = current.item?.id.rawValue,
        let at = ids.firstIndex(where: { $0 == playing || knownSongs[$0]?.id.rawValue == playing })
      else {
        // Without the song on in the playlist there's no "after it" to follow.
        pending.sendJSON(["applied": false])
        return
      }
      let window = Array(ids[(at + 1)...].prefix(300))
      let upcoming = try await resolveSongs(window, libraryIDs: spec["libraryIDs"] as? [String: String] ?? [:])
      // The wait let anything happen: only rearrange around the same song.
      guard player.queue.currentEntry?.id == current.id,
        let position = player.queue.entries.firstIndex(where: { $0.id == current.id })
      else {
        pending.sendJSON(["applied": false])
        return
      }
      let entries = player.queue.entries
      // Songs queued by hand stay where they are, ahead of the playlist.
      let kept = handQueuedAhead()?.count ?? 0
      let start = entries.index(position, offsetBy: 1 + kept)
      player.queue.entries.replaceSubrange(start..<entries.endIndex, with: upcoming.map { ApplicationMusicPlayer.Queue.Entry($0) })
      pending.sendJSON(["applied": true, "upcoming": upcoming.count])
    } catch {
      pending.send(-1, String(describing: error))
    }
  }
}

/// 1 toggle, 2 next, 3 previous, 4 seek to `value` ms, 5 shuffle `value` != 0,
/// 6 repeat (0 off, 1 all, 2 one), 7 stop.
@_cdecl("am_control")
public func amControl(_ operation: Int32, _ value: Double) {
  Task { @MainActor in
    let player = ApplicationMusicPlayer.shared
    do {
      switch operation {
      case 1:
        if player.state.playbackStatus == .playing { player.pause() } else { try await player.play() }
      case 2: try await player.skipToNextEntry()
      case 3: try await player.skipToPreviousEntry()
      case 4: player.playbackTime = value / 1000
      case 5: player.state.shuffleMode = value != 0 ? .songs : .off
      case 6: player.state.repeatMode = value == 2 ? .one : value == 1 ? .all : MusicPlayer.RepeatMode.none
      case 7: player.stop()
      default: break
      }
    } catch {
      NSLog("am_control %d failed: %@", operation, String(describing: error))
    }
  }
}

/// Jumps `count` songs at once, back if negative, for a click on a row of the queue.
@_cdecl("am_skip")
public func amSkip(_ count: Int32) {
  Task { @MainActor in
    let player = ApplicationMusicPlayer.shared
    do {
      if count != 1 {
        let entries = Array(player.queue.entries)
        if let current = player.queue.currentEntry,
          let index = entries.firstIndex(where: { $0.id == current.id }),
          entries.indices.contains(index + Int(count))
        {
          player.queue.currentEntry = entries[index + Int(count)]
          try await player.play()
        } else {
          NSLog("am_skip %d: no such row", count)
        }
        return
      }
      try await player.skipToNextEntry()
      if player.state.playbackStatus != .playing { try await player.play() }
    } catch {
      NSLog("am_skip %d failed: %@", count, String(describing: error))
    }
  }
}

/// Stops the player, for quitting: its process outlives ours. Called on the main
/// thread, which is about to block, so nothing may wait for a later turn of it.
@_cdecl("am_stop")
public func amStop() {
  if Thread.isMainThread {
    MainActor.assumeIsolated { ApplicationMusicPlayer.shared.stop() }
  } else {
    DispatchQueue.main.async { MainActor.assumeIsolated { ApplicationMusicPlayer.shared.stop() } }
  }
}

@_cdecl("am_state")
public func amState(_ context: UnsafeMutableRawPointer?, _ reply: @escaping AMReply) {
  let pending = Pending(context: context, reply: reply)
  Task { @MainActor in
    let player = ApplicationMusicPlayer.shared
    var state: [String: Any] = [
      "status": String(describing: player.state.playbackStatus),
      "positionMs": Int(player.playbackTime * 1000),
      "shuffle": player.state.shuffleMode == .songs,
      "repeat": player.state.repeatMode == .one ? 2 : player.state.repeatMode == .all ? 1 : 0,
    ]
    if let entry = player.queue.currentEntry {
      state["entryTitle"] = entry.title
      state["entrySubtitle"] = entry.subtitle ?? ""
      // An upload's entry may not resolve to a song; it still has a title.
      state["id"] = "entry-\(entry.id)"
      state["title"] = entry.title
      state["artist"] = entry.subtitle ?? ""
      state["album"] = ""
      state["durationMs"] = 0
      state["art"] = ""
      // An upload's entry doesn't resolve to a song, but the song it was
      // queued from is known: without its length nothing can seek in it.
      var current: Song? = nil
      if case let .song(song)? = entry.item {
        current = song
      } else {
        current = knownSongs.values.first {
          $0.title == entry.title && $0.artistName == (entry.subtitle ?? $0.artistName)
        }
      }
      if let song = current {
        state["id"] = song.id.rawValue
        state["title"] = song.title
        state["artist"] = song.artistName
        state["album"] = song.albumTitle ?? ""
        state["durationMs"] = Int((song.duration ?? 0) * 1000)
        // Before the first play a queued song may arrive without its
        // artwork; the copy remembered from Apple's listing has it.
        let artwork = song.artwork ?? knownSongs[song.id.rawValue]?.artwork
        state["art"] = artwork?.url(width: 640, height: 640)?.absoluteString ?? ""
      }
      if (state["art"] as? String ?? "").isEmpty,
        let url = entry.artwork?.url(width: 640, height: 640)?.absoluteString
      {
        state["art"] = url
      }
    }
    pending.sendJSON(state)
  }
}

// MARK: - The audio tap

private func address(_ selector: AudioObjectPropertySelector) -> AudioObjectPropertyAddress {
  AudioObjectPropertyAddress(mSelector: selector, mScope: kAudioObjectPropertyScopeGlobal, mElement: kAudioObjectPropertyElementMain)
}

private func playerProcess() -> AudioObjectID? {
  var list = address(kAudioHardwarePropertyProcessObjectList)
  var size: UInt32 = 0
  guard AudioObjectGetPropertyDataSize(AudioObjectID(kAudioObjectSystemObject), &list, 0, nil, &size) == noErr else { return nil }
  var ids = [AudioObjectID](repeating: 0, count: Int(size) / MemoryLayout<AudioObjectID>.size)
  guard AudioObjectGetPropertyData(AudioObjectID(kAudioObjectSystemObject), &list, 0, nil, &size, &ids) == noErr else { return nil }
  for id in ids {
    var bundle: Unmanaged<CFString>?
    var length = UInt32(MemoryLayout<CFString?>.size)
    var property = address(kAudioProcessPropertyBundleID)
    guard AudioObjectGetPropertyData(id, &property, 0, nil, &length, &bundle) == noErr,
      let name = bundle?.takeRetainedValue() as String?, name == "com.apple.MediaPlayer.RemotePlayerService"
    else { continue }
    return id
  }
  return nil
}

/// Apple's player process, whose sound the app takes over: 0 until it exists.
@_cdecl("am_player_pid")
public func amPlayerPid() -> Int32 {
  guard let process = playerProcess() else { return 0 }
  var pid: pid_t = 0
  var size = UInt32(MemoryLayout<pid_t>.size)
  var property = address(kAudioProcessPropertyPID)
  guard AudioObjectGetPropertyData(process, &property, 0, nil, &size, &pid) == noErr else { return 0 }
  return pid
}

// MARK: - Speakers

/// HomePods on the network. Other AirPlay receivers ask for a PIN or are this Mac.
private final class Speakers: @unchecked Sendable {
  static let shared = Speakers()
  private let lock = NSLock()
  private var found: [String: NWEndpoint] = [:]
  private let queue = DispatchQueue(label: "am.speakers")
  private var browser: NWBrowser?

  func start() {
    let browser = NWBrowser(for: .bonjourWithTXTRecord(type: "_airplay._tcp", domain: nil), using: .tcp)
    browser.browseResultsChangedHandler = { [weak self] results, _ in
      var speakers: [String: NWEndpoint] = [:]
      for result in results {
        guard case let .service(name, _, _, _) = result.endpoint,
          case let .bonjour(record) = result.metadata,
          record["model"]?.hasPrefix("AudioAccessory") == true
        else { continue }
        speakers[name] = result.endpoint
      }
      NSLog("am speakers: %d results, %d HomePods", results.count, speakers.count)
      self?.lock.lock()
      self?.found = speakers
      self?.lock.unlock()
    }
    browser.stateUpdateHandler = { state in
      NSLog("am speakers: browser state %@", String(describing: state))
    }
    browser.start(queue: queue)
    self.browser = browser
  }

  var names: [String] {
    lock.lock()
    defer { lock.unlock() }
    return found.keys.sorted()
  }

  func endpoint(_ name: String) -> NWEndpoint? {
    lock.lock()
    defer { lock.unlock() }
    return found[name]
  }
}

@_cdecl("am_speakers_start")
public func amSpeakersStart() {
  Speakers.shared.start()
}

@_cdecl("am_speakers")
public func amSpeakers(_ context: UnsafeMutableRawPointer?, _ reply: @escaping AMReply) {
  let pending = Pending(context: context, reply: reply)
  pending.sendJSON(["names": Speakers.shared.names])
}

/// Connects once to find the speaker's IPv4 address: {"host":"...","port":7000}.
@_cdecl("am_speaker_resolve")
public func amSpeakerResolve(_ name: UnsafePointer<CChar>, _ context: UnsafeMutableRawPointer?, _ reply: @escaping AMReply) {
  let pending = Pending(context: context, reply: reply)
  guard let endpoint = Speakers.shared.endpoint(String(cString: name)) else {
    pending.send(-1, "That speaker isn't on the network right now")
    return
  }
  let parameters = NWParameters.tcp
  if let ip = parameters.defaultProtocolStack.internetProtocol as? NWProtocolIP.Options { ip.version = .v4 }
  let connection = NWConnection(to: endpoint, using: parameters)
  let finished = OSAllocatedUnfairLockBox()
  connection.stateUpdateHandler = { state in
    switch state {
    case .ready:
      guard finished.claim() else { return }
      if case let .hostPort(host, port)? = connection.currentPath?.remoteEndpoint {
        let address = "\(host)".split(separator: "%").first.map(String.init) ?? "\(host)"
        pending.sendJSON(["host": address, "port": Int(port.rawValue)])
      } else {
        pending.send(-1, "The speaker didn't report an address")
      }
      connection.cancel()
    case let .failed(error):
      guard finished.claim() else { return }
      pending.send(-1, String(describing: error))
      connection.cancel()
    default:
      break
    }
  }
  connection.start(queue: .global())
  DispatchQueue.global().asyncAfter(deadline: .now() + 8) {
    guard finished.claim() else { return }
    pending.send(-1, "Timed out reaching the speaker")
    connection.cancel()
  }
}

/// Lets exactly one of several callbacks answer.
private final class OSAllocatedUnfairLockBox: @unchecked Sendable {
  private let lock = NSLock()
  private var done = false
  func claim() -> Bool {
    lock.lock()
    defer { lock.unlock() }
    if done { return false }
    done = true
    return true
  }
}
