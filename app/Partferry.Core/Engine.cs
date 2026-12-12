using System.Runtime.InteropServices;

namespace Partferry.Core;

/// <summary>Thin wrapper around the native partferry_engine.dll (Rust, C ABI).</summary>
public static partial class Engine
{
    private const string Lib = "partferry_engine";

    [LibraryImport(Lib)]
    private static partial IntPtr pf_version();

    [LibraryImport(Lib)]
    private static partial IntPtr pf_enumerate_disks();

    [LibraryImport(Lib, StringMarshalling = StringMarshalling.Utf8)]
    private static partial IntPtr pf_inspect_image(string path);

    [LibraryImport(Lib, StringMarshalling = StringMarshalling.Utf8)]
    private static partial IntPtr pf_plan(string input);

    [LibraryImport(Lib, StringMarshalling = StringMarshalling.Utf8)]
    private static partial IntPtr pf_move(string input);

    [LibraryImport(Lib, StringMarshalling = StringMarshalling.Utf8)]
    private static partial IntPtr pf_resume(string journalPath);

    [LibraryImport(Lib, StringMarshalling = StringMarshalling.Utf8)]
    private static partial IntPtr pf_format_fat32(string input);

    [LibraryImport(Lib, StringMarshalling = StringMarshalling.Utf8)]
    private static partial IntPtr pf_copy(string input);

    [LibraryImport(Lib, StringMarshalling = StringMarshalling.Utf8)]
    private static partial IntPtr pf_journal(string journalPath);

    [LibraryImport(Lib)]
    private static partial void pf_free_string(IntPtr s);

    private static string Take(IntPtr p)
    {
        if (p == IntPtr.Zero)
            throw new EngineException("Engine lieferte keinen Rückgabewert");
        try
        {
            return Marshal.PtrToStringUTF8(p) ?? "";
        }
        finally
        {
            pf_free_string(p);
        }
    }

    public static string Version() => EngineJson.Unwrap<string>(Take(pf_version()));

    /// <summary>All disks of this computer. Read-only; works without admin rights.</summary>
    public static IReadOnlyList<Disk> EnumerateDisks() =>
        EngineJson.Unwrap<List<Disk>>(Take(pf_enumerate_disks()));

    /// <summary>Partition layout of a raw disk image (.img).</summary>
    public static Disk InspectImage(string path) =>
        EngineJson.Unwrap<Disk>(Take(pf_inspect_image(path)));

    /// <summary>Simulates and validates an operation queue against the given layout.</summary>
    public static PlanResult Plan(IReadOnlyList<Disk> disks, IReadOnlyList<Operation> operations, bool allowBootMode = false)
    {
        var input = System.Text.Json.JsonSerializer.Serialize(new PlanInput(disks, operations, allowBootMode), EngineJson.Options);
        return EngineJson.Unwrap<PlanResult>(Take(pf_plan(input)));
    }

    /// <summary>Where the elevated worker keeps the move journal (readable without admin rights).</summary>
    public static string JournalPath { get; } = System.IO.Path.Combine(
        Environment.GetFolderPath(Environment.SpecialFolder.CommonApplicationData), "Partferry", "move-journal.json");

    /// <summary>Moves a partition. Needs administrator rights; blocks until done.</summary>
    public static MoveOutcome Move(MoveRequest request) =>
        EngineJson.Unwrap<MoveOutcome>(Take(pf_move(System.Text.Json.JsonSerializer.Serialize(request, EngineJson.Options))));

    /// <summary>Continues an interrupted move; null if there was nothing to resume.</summary>
    public static MoveOutcome? Resume(string journalPath) =>
        EngineJson.UnwrapNullable<MoveOutcome>(Take(pf_resume(journalPath)));

    /// <summary>Reads the move journal; null if no move is pending.</summary>
    public static MoveJournal? ReadJournal(string journalPath) =>
        EngineJson.UnwrapNullable<MoveJournal>(Take(pf_journal(journalPath)));

    /// <summary>Formats a partition as FAT32 with the engine's own formatter (for volumes over 32 GB).</summary>
    public static RawOutcome FormatFat32(FormatRequest request) =>
        EngineJson.Unwrap<RawOutcome>(Take(pf_format_fat32(System.Text.Json.JsonSerializer.Serialize(request, EngineJson.Options))));

    /// <summary>Copies a partition's content into an existing target partition.</summary>
    public static RawOutcome Copy(CopyRequest request) =>
        EngineJson.Unwrap<RawOutcome>(Take(pf_copy(System.Text.Json.JsonSerializer.Serialize(request, EngineJson.Options))));
}
