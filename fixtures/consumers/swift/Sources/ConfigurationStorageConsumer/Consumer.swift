import ConfigurationStorage
import Foundation

private struct AcceptanceFailure: Error {
  let message: String
}

private func require(_ condition: Bool, _ message: String) throws {
  guard condition else { throw AcceptanceFailure(message: message) }
}

@main
struct ConfigurationStorageConsumer {
  static func main() async throws {
    let manager = FileManager.default
    let directory = manager.temporaryDirectory.appendingPathComponent(UUID().uuidString)
    try manager.createDirectory(at: directory, withIntermediateDirectories: false)
    defer { try? manager.removeItem(at: directory) }
    try await exercise(directory: directory.appendingPathComponent("store", isDirectory: true))
    try await exerciseRecoveryCopy(in: directory)
    try await exerciseSaveQueue()
    print("Standalone ConfigurationStorage acceptance passed.")
  }

  private static func exercise(directory: URL) async throws {
    let configuration = ConfigurationStore.Configuration(
      directory: directory, owner: "com.example.standalone-storage")
    let writer = try await ConfigurationStore.open(configuration: configuration)
    let initial = try await writer.load()
    try require(initial.generation == nil && initial.payload == nil, "The owned store is not empty")

    let bytes = Data([0, 255, 128, 0])
    let original = try await writer.save(expectedGeneration: nil, payload: bytes)
    guard let generation = original.generation else {
      throw AcceptanceFailure(message: "The native save did not return a generation")
    }
    let reopened = try await ConfigurationStore.openExisting(configuration: configuration)
    let loaded = try await reopened.load()
    try require(
      loaded == original && loaded.payload == bytes, "Native round trip changed the bytes")

    let preparation = try await writer.prepareBackup(expectedGeneration: generation)
    let backup = try await writer.createBackup(
      expectedGeneration: generation, token: preparation.token)
    let observedBackup = try await reopened.readBackup()
    try require(observedBackup == backup, "Equal native backup observations compared unequal")

    let page = try await writer.listSnapshotCandidates()
    let observedPage = try await reopened.listSnapshotCandidates()
    try require(observedPage == page, "Equal candidate pages compared unequal")
    guard let candidateID = page.candidates.first(where: { $0.isSelected == true })?.id else {
      throw AcceptanceFailure(message: "The native listing did not include a selected candidate")
    }
    let candidate = try await writer.readSnapshotCandidate(id: candidateID)
    let observedCandidate = try await reopened.readSnapshotCandidate(id: candidateID)
    try require(observedCandidate == candidate, "Equal candidate observations compared unequal")

    let newer = try await reopened.save(expectedGeneration: generation, payload: Data())
    let observed = try await writer.load()
    try require(
      observed == newer && observed.generation != nil && observed.generation != generation
        && observed.payload == Data(),
      "The writer did not observe the initialized empty snapshot")
    do {
      _ = try await writer.save(expectedGeneration: generation, payload: Data([2]))
      throw AcceptanceFailure(message: "A stale generation replaced the newer snapshot")
    } catch let error as ConfigurationStorageError {
      try require(error.code == .conflict, "Stale rejection lost its public conflict error")
    }
    do {
      _ = try await writer.restoreBackup(token: backup.token)
      throw AcceptanceFailure(message: "A stale backup token replaced the newer snapshot")
    } catch let error as ConfigurationStorageError {
      try require(
        error.code == .backupChanged, "Stale restore lost its public backup-changed error")
    }
    let retained = try await reopened.load()
    try require(retained == newer, "A rejected stale operation changed the stored snapshot")

    guard let newerGeneration = newer.generation,
      let oldBackup = page.candidates.first(where: { $0.source == .backup && $0.isSelected == true }
      )
    else {
      throw AcceptanceFailure(message: "The checkpoint fixture could not prepare reconstruction")
    }
    let rebuild = try await reopened.prepareBackupRebuild(expectedGeneration: newerGeneration)
    let rebuilt = try await reopened.rebuildBackup(
      expectedGeneration: newerGeneration, token: rebuild)
    let previous = try await reopened.readSnapshotCandidate(id: oldBackup.id)
    try require(
      rebuilt.snapshot == newer && previous.snapshot == backup.snapshot
        && previous.isSelected == false,
      "Explicit reconstruction did not retain the earlier opaque checkpoint")
  }

  private static func exerciseRecoveryCopy(in directory: URL) async throws {
    let destination = directory.appendingPathComponent("portable.copy")
    let bytes = Data([0, 255, 128])
    try await ConfigurationRecoveryCopy.write(
      payload: bytes, to: destination, maximumPayloadBytes: bytes.count)
    let reviewed = try await ConfigurationRecoveryCopy.read(
      from: destination, maximumPayloadBytes: bytes.count)
    try require(reviewed.payload == bytes, "Native portable copy changed the payload")

    let configuration = ConfigurationStore.Configuration(
      directory: directory.appendingPathComponent("portable-restore", isDirectory: true),
      owner: "com.example.portable-restore")
    let store = try await ConfigurationStore.open(configuration: configuration)
    let token = try await store.prepareRestore(payload: reviewed.payload)
    let restored = try await store.restoreSnapshot(payload: reviewed.payload, token: token)
    let reopened = try await ConfigurationStore.openExisting(configuration: configuration)
    let loaded = try await reopened.load()
    try require(
      restored.generation != nil && loaded == restored && loaded.payload == bytes,
      "Restoration did not persist the reviewed payload")
  }

  @MainActor
  private static func exerciseSaveQueue() async throws {
    let queue = try SnapshotSaveQueue<Int> { _ in }
    let idle = queue.state
    try require(idle == queue.state, "Equal idle save queue observations compared unequal")

    let revision = try queue.enqueue(1)
    let pending = queue.state
    try require(
      pending == queue.state && pending != idle && pending.pendingRevision == revision
        && pending.hasUnsavedChanges,
      "Save queue observations did not reflect pending work")

    try await queue.flush()
    let committed = queue.state
    try require(
      committed == queue.state && committed != pending && committed.committedRevision == revision
        && !committed.hasUnsavedChanges,
      "Save queue observations did not reflect the committed revision")
  }
}
