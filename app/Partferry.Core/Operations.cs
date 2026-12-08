using System.Text.Json.Serialization;

namespace Partferry.Core;

/// <summary>
/// One queued operation. Mirrors <c>Operation</c> in engine/src/plan.rs
/// (tagged by <see cref="Op"/>); unused fields stay null and are not serialized.
/// </summary>
public sealed record Operation
{
    public required string Op { get; init; }
    public required uint Disk { get; init; }
    public ulong? StartBytes { get; init; }
    public ulong? SizeBytes { get; init; }
    public ulong? NewSizeBytes { get; init; }
    public ulong? NewStartBytes { get; init; }
    public string? Filesystem { get; init; }
    public string? Label { get; init; }
    /// <summary>"auto", "none" or a single letter.</summary>
    public string? DriveLetter { get; init; }
    /// <summary>For <c>initialize</c>: "gpt" or "mbr".</summary>
    public string? Style { get; init; }

    public static Operation Initialize(uint disk, string style) => new() { Op = "initialize", Disk = disk, Style = style };

    public static Operation Create(uint disk, ulong start, ulong size, string? fs, string? label, string driveLetter) =>
        new()
        {
            Op = "create", Disk = disk, StartBytes = start, SizeBytes = size,
            Filesystem = fs, Label = string.IsNullOrEmpty(label) ? null : label, DriveLetter = driveLetter,
        };

    public static Operation Delete(uint disk, ulong start) => new() { Op = "delete", Disk = disk, StartBytes = start };

    public static Operation Format(uint disk, ulong start, string fs, string? label) =>
        new() { Op = "format", Disk = disk, StartBytes = start, Filesystem = fs, Label = string.IsNullOrEmpty(label) ? null : label };

    public static Operation Resize(uint disk, ulong start, ulong newSize) =>
        new() { Op = "resize", Disk = disk, StartBytes = start, NewSizeBytes = newSize };

    public static Operation Move(uint disk, ulong start, ulong newStart) =>
        new() { Op = "move", Disk = disk, StartBytes = start, NewStartBytes = newStart };
}

public sealed record PlanStep(int Index, string Description, IReadOnlyList<string> Warnings);

public sealed record PlanError(int Index, string Message);

public sealed record PlanResult
{
    public IReadOnlyList<Disk> Disks { get; init; } = [];
    public IReadOnlyList<PlanStep> Steps { get; init; } = [];
    public PlanError? Error { get; init; }
    /// <summary>Layout fingerprints (disk number → fingerprint) of the disks the plan touches.</summary>
    public Dictionary<uint, string> Fingerprints { get; init; } = [];
}

/// <summary>What the UI hands to the elevated worker.</summary>
public sealed record PlanFile
{
    public required IReadOnlyList<Operation> Operations { get; init; }
    public required Dictionary<uint, string> Fingerprints { get; init; }
}

/// <summary>What the worker writes back.</summary>
public sealed record WorkerResult
{
    public bool Ok { get; init; }
    public string? Error { get; init; }
    public List<WorkerStepResult> Steps { get; init; } = [];
}

public sealed record WorkerStepResult(int Index, string Description, bool Ok, string? Message);

internal sealed record PlanInput(IReadOnlyList<Disk> Disks, IReadOnlyList<Operation> Operations);

/// <summary>Request for <see cref="Engine.Move"/> (mirrors MoveRequest in engine/src/windows_move.rs).</summary>
public sealed record MoveRequest(uint Disk, ulong StartBytes, ulong NewStartBytes, string JournalPath, bool ReenableWinre);

public sealed record MoveOutcome
{
    public IReadOnlyList<string> Notes { get; init; } = [];
    public IReadOnlyList<string> MountPoints { get; init; } = [];
    public bool ReenableWinre { get; init; }
    public uint Disk { get; init; }
    public ulong NewStartBytes { get; init; }
}

public sealed record CopyPlan(ulong OldStart, ulong NewStart, ulong Size, uint SectorSize, ulong Chunk, ulong Interval);

/// <summary>State of an interrupted or running move (engine/src/mover.rs).</summary>
public sealed record MoveJournal
{
    public string State { get; init; } = "";
    public uint DiskNumber { get; init; }
    public required CopyPlan Plan { get; init; }
    public ulong Done { get; init; }
    public string? Filesystem { get; init; }
    public IReadOnlyList<string> MountPoints { get; init; } = [];

    public double Progress => Plan.Size == 0 ? 0 : Math.Clamp((double)Done / Plan.Size, 0, 1);
}
