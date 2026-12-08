using System.Text.Json;
using System.Text.Json.Serialization;

namespace Partferry.Core;

// Mirrors engine/src/model.rs. JSON uses camelCase; enums are lowercase / camelCase strings.

[JsonConverter(typeof(JsonStringEnumConverter<PartitionStyle>))]
public enum PartitionStyle
{
    [JsonStringEnumMemberName("gpt")] Gpt,
    [JsonStringEnumMemberName("mbr")] Mbr,
    [JsonStringEnumMemberName("raw")] Raw,
}

[JsonConverter(typeof(JsonStringEnumConverter<PartitionRole>))]
public enum PartitionRole
{
    [JsonStringEnumMemberName("data")] Data,
    [JsonStringEnumMemberName("efiSystem")] EfiSystem,
    [JsonStringEnumMemberName("microsoftReserved")] MicrosoftReserved,
    [JsonStringEnumMemberName("recovery")] Recovery,
    [JsonStringEnumMemberName("extended")] Extended,
    [JsonStringEnumMemberName("protective")] Protective,
    [JsonStringEnumMemberName("linux")] Linux,
    [JsonStringEnumMemberName("swap")] Swap,
    [JsonStringEnumMemberName("other")] Other,
}

[JsonConverter(typeof(JsonStringEnumConverter<PendingChange>))]
public enum PendingChange
{
    [JsonStringEnumMemberName("new")] New,
    [JsonStringEnumMemberName("formatted")] Formatted,
    [JsonStringEnumMemberName("resized")] Resized,
    [JsonStringEnumMemberName("moved")] Moved,
}

public sealed record Region(ulong StartBytes, ulong SizeBytes, bool Logical = false)
{
    public ulong EndBytes => StartBytes + SizeBytes;
}

public sealed record Partition
{
    public uint Number { get; init; }
    public ulong StartBytes { get; init; }
    public ulong SizeBytes { get; init; }
    public string TypeId { get; init; } = "";
    public string TypeName { get; init; } = "";
    public PartitionRole Role { get; init; }
    public string? Name { get; init; }
    public string? UniqueId { get; init; }
    public ulong? GptAttributes { get; init; }
    public bool Active { get; init; }
    public bool Logical { get; init; }
    public string? Filesystem { get; init; }
    public string? Label { get; init; }
    public IReadOnlyList<string> MountPoints { get; init; } = [];
    public ulong? FreeBytes { get; init; }
    public bool IsSystem { get; init; }
    /// <summary>Only set in plan previews.</summary>
    public PendingChange? Pending { get; init; }

    public ulong EndBytes => StartBytes + SizeBytes;

    /// <summary>Fraction of the partition in use (0..1), if the free space is known.</summary>
    public double? UsedFraction =>
        FreeBytes is { } free && SizeBytes > 0 ? Math.Clamp(1.0 - (double)free / SizeBytes, 0, 1) : null;

    /// <summary>Short caption for the partition bar: drive letter, label or type.</summary>
    public string Caption
    {
        get
        {
            var letter = MountPoints.FirstOrDefault(m => m.Length == 3 && m[1] == ':');
            if (letter is not null)
                return Label is { Length: > 0 } ? $"{letter.TrimEnd('\\')} {Label}" : letter.TrimEnd('\\');
            return Label ?? Name ?? TypeName;
        }
    }
}

public sealed record Disk
{
    public uint? Number { get; init; }
    public string Path { get; init; } = "";
    public string? Model { get; init; }
    public string? BusType { get; init; }
    public bool Removable { get; init; }
    public ulong SizeBytes { get; init; }
    public uint SectorSize { get; init; }
    public PartitionStyle Style { get; init; }
    public string? DiskId { get; init; }
    public bool IsSystemDisk { get; init; }
    public IReadOnlyList<Partition> Partitions { get; init; } = [];
    public IReadOnlyList<Region> Unallocated { get; init; } = [];

    public string Title => Number is { } n ? $"Datenträger {n}" : System.IO.Path.GetFileName(Path);

    /// <summary>
    /// Partitions and free space in disk order, as shown in the partition bar.
    /// Extended containers are omitted (their logical partitions are shown).
    /// </summary>
    public IReadOnlyList<DiskSegment> Segments()
    {
        var items = Partitions
            .Where(p => p.Role is not (PartitionRole.Extended or PartitionRole.Protective))
            .Select(p => new DiskSegment(p.StartBytes, p.SizeBytes, p, null))
            .Concat(Unallocated.Select(r => new DiskSegment(r.StartBytes, r.SizeBytes, null, r)))
            .OrderBy(s => s.StartBytes)
            .ToList();
        return items;
    }
}

/// <summary>One block of the partition bar: either a partition or unallocated space.</summary>
public sealed record DiskSegment(ulong StartBytes, ulong SizeBytes, Partition? Partition, Region? Free)
{
    public bool IsFree => Partition is null;
}

internal sealed class EngineEnvelope<T>
{
    public bool Ok { get; init; }
    public T? Data { get; init; }
    public string? Error { get; init; }
}

public static class EngineJson
{
    public static readonly JsonSerializerOptions Options = new(JsonSerializerDefaults.Web)
    {
        DefaultIgnoreCondition = JsonIgnoreCondition.WhenWritingNull,
    };

    /// <summary>Unwraps the engine's <c>{"ok":..,"data":..,"error":..}</c> envelope.</summary>
    public static T Unwrap<T>(string json)
    {
        var env = JsonSerializer.Deserialize<EngineEnvelope<T>>(json, Options)
                  ?? throw new EngineException("Leere Antwort der Engine");
        if (!env.Ok || env.Data is null)
            throw new EngineException(env.Error ?? "Unbekannter Fehler der Engine");
        return env.Data;
    }

    /// <summary>Like <see cref="Unwrap{T}"/>, but <c>"data": null</c> is a valid result.</summary>
    public static T? UnwrapNullable<T>(string json) where T : class
    {
        var env = JsonSerializer.Deserialize<EngineEnvelope<T>>(json, Options)
                  ?? throw new EngineException("Leere Antwort der Engine");
        if (!env.Ok)
            throw new EngineException(env.Error ?? "Unbekannter Fehler der Engine");
        return env.Data;
    }
}

public sealed class EngineException(string message) : Exception(message);
