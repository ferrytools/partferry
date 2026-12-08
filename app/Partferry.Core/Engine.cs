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
    public static PlanResult Plan(IReadOnlyList<Disk> disks, IReadOnlyList<Operation> operations)
    {
        var input = System.Text.Json.JsonSerializer.Serialize(new PlanInput(disks, operations), EngineJson.Options);
        return EngineJson.Unwrap<PlanResult>(Take(pf_plan(input)));
    }
}
