using System.Buffers;
using System.Text;
using System.Text.Json;

namespace NaviApps.ConfigurationStorage;

internal delegate T DecodeStorageReply<T>(JsonElement root, Wire.PayloadView payload);

internal static class Wire
{
    internal const int MaximumJsonBytes = 1024 * 1024;
    private static readonly UTF8Encoding StrictUtf8 = new(encoderShouldEmitUTF8Identifier: false, throwOnInvalidBytes: true);

    internal static void ValidateLocalPath(string path)
    {
        if (string.IsNullOrEmpty(path) || !Path.IsPathFullyQualified(path) || path.Contains('\0'))
            throw new StorageException(new(ErrorCode.InvalidConfiguration));
        try
        {
            // JSON would silently replace an unpaired UTF-16 surrogate, selecting a different path.
            _ = StrictUtf8.GetByteCount(path);
        }
        catch (EncoderFallbackException)
        {
            throw new StorageException(new(ErrorCode.InvalidConfiguration));
        }
    }

    internal static byte[] Encode<T>(T value)
    {
        var bytes = JsonSerializer.SerializeToUtf8Bytes(value, StorageJson.Type<T>());
        if (bytes.Length > MaximumJsonBytes) throw new StorageException(new(ErrorCode.InvalidConfiguration));
        return bytes;
    }

    internal static InvalidDataException InvalidReply() => new("Invalid configuration_storage ABI reply.");

    internal readonly ref struct PayloadView
    {
        private readonly ReadOnlySpan<byte> bytes;
        internal bool IsPresent { get; }

        internal unsafe PayloadView(IntPtr pointer, int length)
        {
            IsPresent = pointer != IntPtr.Zero;
            bytes = new(pointer.ToPointer(), length);
        }

        internal byte[]? Copy() => IsPresent ? bytes.ToArray() : null;
    }

    // JsonDocument borrows this memory. Both are disposed before the result owner.
    private sealed unsafe class MetadataMemory(IntPtr pointer, int length) : MemoryManager<byte>
    {
        public override Span<byte> GetSpan() => new(pointer.ToPointer(), length);

        public override MemoryHandle Pin(int elementIndex = 0)
        {
            ArgumentOutOfRangeException.ThrowIfGreaterThan((uint)elementIndex, (uint)length);
            return new((byte*)pointer.ToPointer() + elementIndex);
        }

        public override void Unpin() { }
        protected override void Dispose(bool disposing) { }
    }

    internal static T Consume<T>(IntPtr pointer, IStorageNative native, int maximumPayloadBytes,
        DecodeStorageReply<T> decode)
    {
        if (pointer == IntPtr.Zero || pointer == new IntPtr(-1)) throw InvalidReply();
        try
        {
            return Decode(native.View(pointer), maximumPayloadBytes, decode);
        }
        finally
        {
            native.DestroyResult(pointer);
        }
    }

    private static T Decode<T>(ConfigurationStorageResultView view, int maximumPayloadBytes,
        DecodeStorageReply<T> decode)
    {
        var limit = (nuint)Math.Clamp(maximumPayloadBytes, 0, Configuration.MaximumSupportedPayloadBytes);
        if (view.Code > 1 || view.Data == IntPtr.Zero || view.Length == 0 || view.Length > MaximumJsonBytes
            || view.PayloadLength > limit || (view.Payload == IntPtr.Zero && view.PayloadLength != 0)
            || (view.Code != 0 && view.Payload != IntPtr.Zero))
            throw InvalidReply();
        try
        {
            using var metadata = new MetadataMemory(view.Data, (int)view.Length);
            using var document = JsonDocument.Parse(metadata.Memory);
            var root = document.RootElement;
            if (view.Code != 0)
            {
                if (root.ValueKind != JsonValueKind.Object) throw InvalidReply();
                var code = root.GetProperty("code").GetString() switch
                {
                    "invalidConfiguration" => ErrorCode.InvalidConfiguration,
                    "ownerMismatch" => ErrorCode.OwnerMismatch,
                    "storeMissing" => ErrorCode.StoreMissing,
                    "invalidStoredData" => ErrorCode.InvalidStoredData,
                    "unsupportedFormatVersion" => ErrorCode.UnsupportedFormatVersion,
                    "conflict" => ErrorCode.Conflict,
                    "busy" => ErrorCode.Busy,
                    "notInitialized" => ErrorCode.NotInitialized,
                    "backupMissing" => ErrorCode.BackupMissing,
                    "backupChanged" => ErrorCode.BackupChanged,
                    "invalidRecoveryCopy" => ErrorCode.InvalidRecoveryCopy,
                    "unsupportedRecoveryVersion" => ErrorCode.UnsupportedRecoveryVersion,
                    "restoreChanged" => ErrorCode.RestoreChanged,
                    "snapshotCandidateMissing" => ErrorCode.SnapshotCandidateMissing,
                    "rawRecoveryLimitExceeded" => ErrorCode.RawRecoveryLimitExceeded,
                    "ioFailure" => ErrorCode.IoFailure,
                    _ => throw InvalidReply()
                };
                var recovery = root.TryGetProperty("recoveryDirectory", out var value) ? value.GetString() : null;
                throw new StorageException(new(code, recovery));
            }
            return decode(root, new(view.Payload, (int)view.PayloadLength));
        }
        catch (Exception error) when (error is JsonException or InvalidOperationException or KeyNotFoundException or FormatException)
        {
            throw InvalidReply();
        }
    }

    internal static string ReviewToken(JsonElement root, PayloadView payload)
    {
        return payload.IsPresent ? throw InvalidReply() : NonEmptyString(root);
    }

    internal static ConfigurationRecoveryCopy RecoveryCopy(JsonElement root, PayloadView payload)
    {
        var digest = root.GetProperty("digest").GetString();
        var modifiedAt = root.GetProperty("modifiedAt").GetDouble();
        if (root.TryGetProperty("payload", out _) || !payload.IsPresent || digest is not { Length: 64 }
            || !digest.All(char.IsAsciiHexDigitLower) || !double.IsFinite(modifiedAt))
            throw InvalidReply();
        return new(payload.Copy()!, digest, modifiedAt);
    }

    private static string? SnapshotGeneration(JsonElement root, PayloadView payload)
    {
        var generation = root.GetProperty("generation").GetString();
        if (root.TryGetProperty("payload", out _) || payload.IsPresent != (generation is not null)
            || generation is { Length: 0 })
            throw InvalidReply();
        return generation;
    }

    internal static Snapshot Snapshot(JsonElement root, PayloadView payload)
        => new(SnapshotGeneration(root, payload), payload.Copy());

    internal static BackupSnapshot Backup(JsonElement root, PayloadView payload)
    {
        var generation = SnapshotGeneration(root.GetProperty("snapshot"), payload);
        var token = root.GetProperty("token").GetString();
        var modifiedAt = root.GetProperty("modifiedAt").GetDouble();
        if (generation is null || string.IsNullOrEmpty(token) || !double.IsFinite(modifiedAt))
            throw InvalidReply();
        return new(new(generation, payload.Copy()), token, modifiedAt);
    }

    internal static BackupPreparation BackupPreparation(JsonElement root, PayloadView payload)
    {
        if (root.ValueKind != JsonValueKind.Object) throw InvalidReply();
        var backupFields = 0;
        var tokenFields = 0;
        foreach (var property in root.EnumerateObject())
        {
            if (property.Name == "backup") backupFields++;
            else if (property.Name == "token") tokenFields++;
        }
        if (backupFields != 1 || tokenFields != 1) throw InvalidReply();
        var token = NonEmptyString(root.GetProperty("token"));
        var backup = root.GetProperty("backup");
        if (backup.ValueKind == JsonValueKind.Null)
            return payload.IsPresent ? throw InvalidReply() : new(null, token);
        return new(Backup(backup, payload), token);
    }

    private static string NonEmptyString(JsonElement value)
    {
        if (value.GetString() is { Length: > 0 } text) return text;
        throw InvalidReply();
    }

    private static SnapshotCandidateSource CandidateSource(JsonElement value) => value.GetString() switch
    {
        "generation" => SnapshotCandidateSource.Generation,
        "backup" => SnapshotCandidateSource.Backup,
        _ => throw InvalidReply()
    };

    private static bool? CandidateSelection(JsonElement value) => value.ValueKind switch
    {
        JsonValueKind.True => true,
        JsonValueKind.False => false,
        JsonValueKind.Null => null,
        _ => throw InvalidReply()
    };

    internal static SnapshotCandidatePage CandidatePage(JsonElement root, PayloadView payload)
    {
        var values = root.GetProperty("candidates");
        var count = values.GetArrayLength();
        if (payload.IsPresent || count > 256) throw InvalidReply();
        var candidates = new SnapshotCandidateReference[count];
        for (var index = 0; index < count; index++)
        {
            var value = values[index];
            var id = NonEmptyString(value.GetProperty("id"));
            var isSelected = CandidateSelection(value.GetProperty("isSelected"));
            if (index > 0 && string.CompareOrdinal(candidates[index - 1].Id, id) >= 0)
                throw InvalidReply();
            candidates[index] = new(id, CandidateSource(value.GetProperty("source")), isSelected);
        }
        var cursor = root.GetProperty("nextCursor");
        var nextCursor = cursor.ValueKind == JsonValueKind.Null ? null : NonEmptyString(cursor);
        if (nextCursor is not null && (count == 0 || nextCursor != candidates[^1].Id))
            throw InvalidReply();
        return new(candidates, nextCursor);
    }

    internal static SnapshotCandidate Candidate(JsonElement root, PayloadView payload)
    {
        var id = NonEmptyString(root.GetProperty("id"));
        var generation = SnapshotGeneration(root.GetProperty("snapshot"), payload);
        var modifiedAt = root.GetProperty("modifiedAt").GetDouble();
        var isSelected = CandidateSelection(root.GetProperty("isSelected"));
        if (generation is null || !double.IsFinite(modifiedAt)) throw InvalidReply();
        return new(id, CandidateSource(root.GetProperty("source")), new(generation, payload.Copy()), modifiedAt, isSelected);
    }
}
