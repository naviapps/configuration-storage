using System.Text.Json;
using NaviApps.ConfigurationStorage;

AppContext.SetSwitch("System.Text.Json.JsonSerializer.IsReflectionEnabledByDefault", false);
if (JsonSerializer.IsReflectionEnabledByDefault)
    throw new InvalidOperationException("The fixture requires JSON reflection to be disabled.");

var directory = Path.Combine(Path.GetTempPath(), "configuration-storage-consumer-" + Guid.NewGuid());
try
{
    var configuration = new Configuration(Path.Combine(directory, "store"), "package-test");
    using var store = ConfigurationStore.CreateLazy(configuration);
    if ((await store.LoadAsync()).IsInitialized) throw new InvalidOperationException("Expected an empty store.");

    var input = new byte[] { 0, 255, 42 };
    var writing = store.SaveAsync(null, input);
    input[0] = 99;
    var saved = await writing;
    using var reopened = await ConfigurationStore.OpenExistingAsync(configuration);
    if (await reopened.LoadAsync() != saved || !saved.Payload!.SequenceEqual(new byte[] { 0, 255, 42 }))
        throw new InvalidOperationException("The reopened store lost the saved bytes.");

    var preparation = await store.PrepareBackupAsync(saved.Generation!);
    var backup = await store.CreateBackupAsync(saved.Generation!, preparation.Token);
    var current = await store.SaveAsync(saved.Generation, ReadOnlyMemory<byte>.Empty);
    var observed = await reopened.LoadAsync();
    if (observed != current || !observed.IsInitialized || observed.Generation == saved.Generation
        || observed.Payload is not { Length: 0 })
        throw new InvalidOperationException("The reopened store did not observe the initialized empty snapshot.");
    try
    {
        await reopened.SaveAsync(saved.Generation, input);
        throw new InvalidOperationException("A stale generation overwrote the newer snapshot.");
    }
    catch (StorageException error) when (error.Failure.Code == ErrorCode.Conflict) { }

    try
    {
        await store.RestoreBackupAsync(backup.Token);
        throw new InvalidOperationException("A stale backup token overwrote a newer write.");
    }
    catch (StorageException error) when (error.Failure.Code == ErrorCode.BackupChanged) { }
    if (await reopened.LoadAsync() != current)
        throw new InvalidOperationException("A rejected stale operation changed the stored snapshot.");

    var reviewed = await store.ReadBackupAsync();
    var restored = await store.RestoreBackupAsync(reviewed.Token);
    if (restored.Generation == current.Generation || !restored.Payload!.SequenceEqual(saved.Payload!))
        throw new InvalidOperationException("Restoring the reviewed backup lost opaque bytes.");

    var page = await store.ListSnapshotCandidatesAsync(source: SnapshotCandidateSource.Backup);
    var reference = page.Candidates.Single(candidate => candidate.IsSelected == true);
    var candidate = await store.ReadSnapshotCandidateAsync(reference.Id);
    if (candidate.Snapshot != reviewed.Snapshot)
        throw new InvalidOperationException("The selected backup candidate differs from the reviewed backup.");

    var rebuild = await store.PrepareBackupRebuildAsync(restored.Generation!);
    var rebuilt = await store.RebuildBackupAsync(restored.Generation!, rebuild);
    var previous = await store.ReadSnapshotCandidateAsync(reference.Id);
    if (rebuilt.Snapshot != restored || previous.Snapshot != candidate.Snapshot || previous.IsSelected != false)
        throw new InvalidOperationException("Rebuilding the backup lost the earlier checkpoint.");

    var path = Path.Combine(directory, "portable.copy");
    await ConfigurationRecoveryCopy.WriteAsync(path, candidate.Snapshot.Payload!);
    var portable = await ConfigurationRecoveryCopy.ReadAsync(path);
    var token = await store.PrepareRestoreAsync(portable.Payload);
    var queue = new SnapshotSaveQueue<byte[]>(async payload => { await store.RestoreSnapshotAsync(payload, token); });
    var revision = queue.Enqueue(portable.Payload);
    await queue.FlushAsync();
    var loaded = await reopened.LoadAsync();
    if (queue.State.CommittedRevision != revision || loaded.Generation == restored.Generation
        || !loaded.Payload!.SequenceEqual(saved.Payload!) || await ConfigurationRecoveryCopy.ReadAsync(path) != portable)
        throw new InvalidOperationException("Portable restoration failed to persist the bytes or changed the installed copy.");
}
finally { if (Directory.Exists(directory)) Directory.Delete(directory, true); }
Console.WriteLine("Clean local NuGet consumer passed native save, backup, candidate and portable restoration without JSON reflection.");
