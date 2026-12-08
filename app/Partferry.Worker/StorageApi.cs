using Microsoft.Management.Infrastructure;
using Partferry.Core;

namespace Partferry.Worker;

public sealed class StorageException(string message) : Exception(message);

/// <summary>
/// Executes operations through the Windows Storage Management API
/// (root\Microsoft\Windows\Storage, the same provider behind Get-Partition,
/// Resize-Partition and Format-Volume). Partitions are identified by disk
/// number + byte offset, which stays stable across these operations.
/// </summary>
public sealed class StorageApi : IDisposable
{
    private const string Ns = @"root\Microsoft\Windows\Storage";
    private readonly CimSession _session = CimSession.Create(null);

    public void Dispose() => _session.Dispose();

    // ------------------------------------------------------------ operations

    public string Execute(Operation op) => op.Op switch
    {
        "initialize" => Initialize(op.Disk, op.Style ?? throw new StorageException("Partitionsstil fehlt")),
        "create" => Create(op),
        "delete" => Delete(op.Disk, Required(op.StartBytes)),
        "format" => Format(FindPartition(op.Disk, Required(op.StartBytes)), op.Filesystem!, op.Label),
        "resize" => Resize(op.Disk, Required(op.StartBytes), Required(op.NewSizeBytes)),
        "move" => MovePartition(op),
        _ => throw new StorageException($"Unbekannte Operation „{op.Op}“"),
    };

    private string Initialize(uint diskNumber, string style)
    {
        var disk = FindDisk(diskNumber);
        if (Prop<bool>(disk, "IsOffline"))
        {
            Invoke(disk, "Online");
            disk = FindDisk(diskNumber);
        }
        if (Prop<bool>(disk, "IsReadOnly"))
            Invoke(disk, "SetAttributes", ("IsReadOnly", false, CimType.Boolean));

        ushort partitionStyle = style.Equals("mbr", StringComparison.OrdinalIgnoreCase) ? (ushort)1 : (ushort)2;
        Invoke(disk, "Initialize", ("PartitionStyle", partitionStyle, CimType.UInt16));
        return $"Datenträger {diskNumber} als {style.ToUpperInvariant()} initialisiert";
    }

    private string Create(Operation op)
    {
        var disk = FindDisk(op.Disk);
        var args = new List<(string, object, CimType)>
        {
            ("Offset", Required(op.StartBytes), CimType.UInt64),
            ("Size", Required(op.SizeBytes), CimType.UInt64),
        };
        switch (op.DriveLetter)
        {
            case null or "" or "auto":
                args.Add(("AssignDriveLetter", true, CimType.Boolean));
                break;
            case "none":
                break;
            default:
                args.Add(("DriveLetter", char.ToUpperInvariant(op.DriveLetter[0]), CimType.Char16));
                break;
        }
        if (Prop<ushort>(disk, "PartitionStyle") == 1)
            args.Add(("MbrType", (ushort)(op.Filesystem?.Equals("FAT32", StringComparison.OrdinalIgnoreCase) == true ? 12 : 7), CimType.UInt16));

        Invoke(disk, "CreatePartition", [.. args]);
        var text = $"Partition mit {ByteSize.Format(Required(op.SizeBytes))} angelegt";

        if (op.Filesystem is { } fs)
        {
            UpdateCache();
            text += "; " + Format(FindPartition(op.Disk, Required(op.StartBytes)), fs, op.Label);
        }
        return text;
    }

    private string Delete(uint diskNumber, ulong offset)
    {
        Invoke(FindPartition(diskNumber, offset), "DeleteObject");
        return "Partition gelöscht";
    }

    private string Format(CimInstance partition, string fs, string? label)
    {
        var volume = WaitForVolume(partition);
        var args = new List<(string, object, CimType)>
        {
            ("FileSystem", fs, CimType.String),
            ("Full", false, CimType.Boolean),
            ("Force", true, CimType.Boolean),
        };
        if (!string.IsNullOrEmpty(label))
            args.Add(("FileSystemLabel", label, CimType.String));
        Invoke(volume, "Format", [.. args]);
        return $"als {fs} formatiert";
    }

    private string Resize(uint diskNumber, ulong offset, ulong newSize)
    {
        var partition = FindPartition(diskNumber, offset);
        var oldSize = Prop<ulong>(partition, "Size");
        var supported = Invoke(partition, "GetSupportedSize");
        var min = Convert.ToUInt64(supported.OutParameters["SizeMin"].Value);
        var max = Convert.ToUInt64(supported.OutParameters["SizeMax"].Value);
        if (newSize < min)
            throw new StorageException(
                $"Windows kann die Partition derzeit nur bis {ByteSize.Format(min)} verkleinern " +
                "(begrenzt durch unverschiebbare Dateien wie Auslagerungsdatei oder Schattenkopien).");
        if (newSize > max)
            throw new StorageException($"Die Partition kann höchstens {ByteSize.Format(max)} groß werden.");

        Invoke(partition, "Resize", ("Size", newSize, CimType.UInt64));
        return $"Größe von {ByteSize.Format(oldSize)} auf {ByteSize.Format(newSize)} geändert";
    }

    /// <summary>Layout at worker start; used to recognise recovery partitions.</summary>
    public IReadOnlyList<Disk> LiveDisks { get; init; } = [];

    private string MovePartition(Operation op)
    {
        var start = Required(op.StartBytes);
        var disk = LiveDisks.FirstOrDefault(d => d.Number == op.Disk);
        var partition = disk?.Partitions.FirstOrDefault(p => p.StartBytes == start);
        var winre = disk is { IsSystemDisk: true } && partition?.Role == PartitionRole.Recovery;
        if (winre)
            RunReagentc("/disable", mustSucceed: true);

        MoveOutcome outcome;
        try
        {
            outcome = Engine.Move(new MoveRequest(op.Disk, start, Required(op.NewStartBytes), Engine.JournalPath, winre));
        }
        catch (EngineException ex) when (ex.Message == "SIMULATED_CRASH")
        {
            // Test hook: behave like a power loss – no clean-up at all.
            Console.Error.WriteLine("Simulierter Absturz während des Verschiebens.");
            Environment.Exit(99);
            throw;
        }
        catch (EngineException ex)
        {
            if (winre && Engine.ReadJournal(Engine.JournalPath) is null)
                RunReagentc("/enable", mustSucceed: false); // nothing changed, restore WinRE
            throw new StorageException(ex.Message);
        }
        return "verschoben; " + AfterMove(outcome);
    }

    /// <summary>Restores drive letters and WinRE after a (possibly resumed) move.</summary>
    public string AfterMove(MoveOutcome outcome)
    {
        var notes = new List<string>(outcome.Notes);
        UpdateCache();
        try
        {
            notes.Add(RestoreDriveLetters(outcome.Disk, outcome.NewStartBytes, outcome.MountPoints));
        }
        catch (StorageException ex)
        {
            notes.Add($"Laufwerksbuchstaben bitte prüfen: {ex.Message}");
        }
        if (outcome.ReenableWinre)
            notes.Add(RunReagentc("/enable", mustSucceed: false));
        return string.Join("; ", notes.Where(n => n.Length > 0));
    }

    private string RestoreDriveLetters(uint disk, ulong offset, IReadOnlyList<string> wanted)
    {
        var letters = wanted.Where(IsDriveLetter).Select(l => l.ToUpperInvariant()).ToList();
        CimInstance? partition = null;
        // The volume arrives asynchronously after the partition table changed.
        for (var attempt = 0; attempt < 20 && partition is null; attempt++)
        {
            try
            {
                partition = FindPartition(disk, offset);
            }
            catch (StorageException)
            {
                Thread.Sleep(500);
                UpdateCache();
            }
        }
        if (partition is null)
            throw new StorageException("Partition nach dem Verschieben nicht gefunden");

        var current = (partition.CimInstanceProperties["AccessPaths"]?.Value as string[] ?? [])
            .Where(IsDriveLetter).Select(l => l.ToUpperInvariant()).ToList();
        foreach (var extra in current.Except(letters))
            Invoke(partition, "RemoveAccessPath", ("AccessPath", extra, CimType.String));
        foreach (var missing in letters.Except(current))
            Invoke(FindPartition(disk, offset), "AddAccessPath", ("AccessPath", missing, CimType.String));
        return letters.Count > 0 ? $"Laufwerksbuchstabe {string.Join(", ", letters.Select(l => l.TrimEnd('\\')))} beibehalten" : "";
    }

    private static bool IsDriveLetter(string path) => path.Length == 3 && path[1] == ':' && path[2] == '\\';

    private static string RunReagentc(string argument, bool mustSucceed)
    {
        var psi = new System.Diagnostics.ProcessStartInfo(Path.Combine(Environment.SystemDirectory, "reagentc.exe"), argument)
        {
            UseShellExecute = false,
            CreateNoWindow = true,
            RedirectStandardOutput = true,
            RedirectStandardError = true,
        };
        try
        {
            using var p = System.Diagnostics.Process.Start(psi) ?? throw new StorageException("reagentc konnte nicht gestartet werden");
            var output = p.StandardOutput.ReadToEnd() + p.StandardError.ReadToEnd();
            p.WaitForExit();
            if (p.ExitCode == 0)
                return argument == "/enable" ? "WinRE wieder aktiviert" : "WinRE deaktiviert";
            var message = $"reagentc {argument} meldet Code {p.ExitCode}: {output.Trim()}";
            if (mustSucceed)
                throw new StorageException(message + ". Es wurde nichts verändert.");
            return message;
        }
        catch (System.ComponentModel.Win32Exception ex)
        {
            if (mustSucceed)
                throw new StorageException($"reagentc nicht verfügbar: {ex.Message}");
            return $"reagentc nicht verfügbar: {ex.Message}";
        }
    }

    // ---------------------------------------------------------------- lookup

    private CimInstance FindDisk(uint number) =>
        _session.QueryInstances(Ns, "WQL", $"SELECT * FROM MSFT_Disk WHERE Number = {number}").FirstOrDefault()
        ?? throw new StorageException($"Datenträger {number} nicht gefunden");

    private CimInstance FindPartition(uint disk, ulong offset) =>
        _session.QueryInstances(Ns, "WQL", $"SELECT * FROM MSFT_Partition WHERE DiskNumber = {disk}")
            .FirstOrDefault(p => Prop<ulong>(p, "Offset") == offset)
        ?? throw new StorageException($"Keine Partition bei Offset {offset} auf Datenträger {disk}");

    /// <summary>A freshly created partition gets its volume asynchronously.</summary>
    private CimInstance WaitForVolume(CimInstance partition)
    {
        var disk = Prop<uint>(partition, "DiskNumber");
        var offset = Prop<ulong>(partition, "Offset");
        for (var attempt = 0; attempt < 20; attempt++)
        {
            var current = FindPartition(disk, offset);
            var volume = _session
                .EnumerateAssociatedInstances(Ns, current, "MSFT_PartitionToVolume", "MSFT_Volume", "Partition", "Volume")
                .FirstOrDefault();
            if (volume is not null)
                return volume;
            Thread.Sleep(500);
            UpdateCache();
        }
        throw new StorageException("Windows hat für die Partition kein Volume bereitgestellt.");
    }

    private static T Prop<T>(CimInstance instance, string name)
    {
        var value = instance.CimInstanceProperties[name]?.Value
                    ?? throw new StorageException($"Eigenschaft {name} fehlt");
        return (T)Convert.ChangeType(value, typeof(T), System.Globalization.CultureInfo.InvariantCulture);
    }

    private static ulong Required(ulong? value) => value ?? throw new StorageException("Pflichtangabe fehlt");

    // ------------------------------------------------------------ invocation

    private CimMethodResult Invoke(CimInstance instance, string method, params (string Name, object Value, CimType Type)[] args)
    {
        var parameters = new CimMethodParametersCollection();
        foreach (var (name, value, type) in args)
            parameters.Add(CimMethodParameter.Create(name, value, type, CimFlags.In));

        CimMethodResult result;
        try
        {
            result = _session.InvokeMethod(Ns, instance, method, parameters);
        }
        catch (CimException ex)
        {
            throw new StorageException($"{method}: {ex.Message}");
        }

        var code = Convert.ToUInt32(result.ReturnValue.Value);
        if (code != 0)
            throw new StorageException($"{method} fehlgeschlagen: {Describe(code, result)}");
        UpdateCache();
        return result;
    }

    private void UpdateCache()
    {
        try
        {
            _session.InvokeMethod(Ns, "MSFT_StorageSetting", "UpdateHostStorageCache", new CimMethodParametersCollection());
        }
        catch (CimException)
        {
            // Best effort – older systems refresh on their own.
        }
    }

    private static string Describe(uint code, CimMethodResult result)
    {
        string? extended = null;
        try
        {
            if (result.OutParameters["ExtendedStatus"]?.Value is CimInstance status)
                extended = status.CimInstanceProperties["Message"]?.Value as string;
        }
        catch (CimException)
        {
        }

        var text = code switch
        {
            1 or 40000 => "Wird nicht unterstützt",
            2 => "Unbekannter Fehler",
            3 => "Zeitüberschreitung",
            4 => "Fehlgeschlagen",
            5 => "Ungültiger Parameter",
            40001 => "Zugriff verweigert",
            40002 => "Nicht genügend Ressourcen",
            _ => "Fehler",
        };
        return extended is { Length: > 0 } ? $"{text} (Code {code}): {extended}" : $"{text} (Code {code})";
    }
}
