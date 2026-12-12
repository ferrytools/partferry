using System.Diagnostics;
using System.Text.Json;
using System.Text.RegularExpressions;
using Partferry.Core;

namespace Partferry.Worker;

/// <summary>
/// Experimental boot mode: prepares a copy of the local WinRE with pfboot.exe,
/// boots it once from a RAM disk and lets it run the operations that cannot
/// run while Windows is running (moving the Windows partition).
///
/// Safety net: the RAM-disk entry is started with <c>bcdedit /bootsequence</c>
/// (one time only). If anything goes wrong before pfboot changes the disk,
/// the next start is plain Windows again.
/// </summary>
public sealed partial class BootMode
{
    private static readonly string Dir = BootFiles.Directory;
    private static string WimPath => Path.Combine(Dir, "pfboot.wim");
    private static string SdiPath => Path.Combine(Dir, "boot.sdi");
    private static string MountDir => Path.Combine(Dir, "mount");

    /// <summary>Paths relative to the Windows partition, as BCD needs them.</summary>
    private static string Relative(string path) => path[2..]; // "C:\ProgramData\…" → "\ProgramData\…"

    private static string SystemDrive => Environment.GetEnvironmentVariable("SystemDrive") ?? "C:";

    private readonly List<string> _createdBcdObjects = [];

    [GeneratedRegex(@"\{[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}\}")]
    private static partial Regex GuidPattern();

    [GeneratedRegex(@"\\\\\?\\GLOBALROOT\\device\\harddisk\d+\\partition\d+\\\S*", RegexOptions.IgnoreCase)]
    private static partial Regex WinRePathPattern();

    /// <summary>Prepares the boot environment. With <paramref name="selfTest"/> everything is built,
    /// verified and removed again without scheduling a restart.</summary>
    public string Prepare(IReadOnlyList<Operation> bootOps, IReadOnlyList<Operation> remaining, IReadOnlyList<Disk> live, bool selfTest)
    {
        if (File.Exists(BootFiles.PlanPath))
            throw new StorageException("Es ist bereits ein Boot-Modus vorbereitet. Bitte neu starten oder aufräumen.");

        var current = Run("bcdedit", "/enum {current}");
        if (!current.Contains("winload.efi", StringComparison.OrdinalIgnoreCase))
            throw new StorageException("Der Boot-Modus benötigt ein UEFI-System (winload.efi).");

        var diskRefs = new List<DiskRef>();
        foreach (var number in bootOps.Select(o => o.Disk).Distinct())
        {
            var disk = live.FirstOrDefault(d => d.Number == number) ?? throw new StorageException($"Datenträger {number} nicht gefunden");
            if (disk.Style != PartitionStyle.Gpt || disk.DiskId is null)
                throw new StorageException("Der Boot-Modus unterstützt nur GPT-Datenträger.");
            if (!disk.Partitions.Any(p => p.Role == PartitionRole.EfiSystem))
                throw new StorageException($"Auf Datenträger {number} gibt es keine EFI-Systempartition für das Journal.");
            diskRefs.Add(new DiskRef(number, disk.DiskId));
        }

        var pfboot = Path.Combine(AppContext.BaseDirectory, "pfboot.exe");
        if (!File.Exists(pfboot))
            throw new StorageException($"{pfboot} fehlt.");

        Directory.CreateDirectory(Dir);
        try
        {
            Console.WriteLine("WinRE-Abbild wird kopiert …");
            File.Copy(FindWinRe(), WimPath, overwrite: true);
            File.SetAttributes(WimPath, FileAttributes.Normal);

            Console.WriteLine("Partferry wird in das Abbild eingebaut …");
            InjectPfboot(pfboot);

            var sdi = Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.Windows), @"Boot\DVD\EFI\boot.sdi");
            if (!File.Exists(sdi))
                throw new StorageException($"{sdi} fehlt.");
            File.Copy(sdi, SdiPath, overwrite: true);

            Console.WriteLine("Starteintrag wird angelegt …");
            var windowsLoader = FirstGuid(Run("bcdedit", "/enum {default} /v"))
                                ?? throw new StorageException("Windows-Starteintrag nicht gefunden.");
            var ramdisk = CreateBcdObject("/create /d \"Partferry RAM-Disk\" /device");
            Bcd($"/set {ramdisk} ramdisksdidevice partition={SystemDrive}");
            Bcd($"/set {ramdisk} ramdisksdipath {Relative(SdiPath)}");
            var entry = CreateBcdObject("/create /d \"Partferry Boot-Modus\" /application osloader");
            var device = $"ramdisk=[{SystemDrive}]{Relative(WimPath)},{ramdisk}";
            Bcd($"/set {entry} device {device}");
            Bcd($"/set {entry} osdevice {device}");
            Bcd($"/set {entry} path \\Windows\\System32\\winload.efi");
            Bcd($"/set {entry} systemroot \\Windows");
            Bcd($"/set {entry} winpe yes");
            Bcd($"/set {entry} detecthal yes");
            Run("bcdedit", $"/enum {entry}");

            if (selfTest)
            {
                Rollback();
                return "Selbsttest erfolgreich: WinRE-Abbild, pfboot und Starteintrag ließen sich anlegen (wieder entfernt).";
            }

            var plan = new BootPlan
            {
                Operations = bootOps,
                Disks = diskRefs,
                WindowsLoader = windowsLoader,
                BootEntry = entry,
                RamdiskOptions = ramdisk,
                Remaining = remaining,
            };
            File.WriteAllText(BootFiles.PlanPath, JsonSerializer.Serialize(plan, EngineJson.Options));

            // BitLocker would ask for the recovery key after the changed boot path.
            TryRun("manage-bde", $"-protectors -disable {SystemDrive} -RebootCount 2");

            // One-time start: the following start is Windows again unless pfboot decides otherwise.
            Bcd($"/bootsequence {entry}");
            return "Boot-Modus vorbereitet. Beim nächsten Neustart werden die Schritte ausgeführt.";
        }
        catch
        {
            Rollback();
            throw;
        }
    }

    /// <summary>Removes everything Prepare created (BCD entries, files).</summary>
    public void Rollback()
    {
        if (Directory.Exists(MountDir))
            TryRun("dism", $"/Unmount-Image /MountDir:\"{MountDir}\" /Discard");
        foreach (var id in Enumerable.Reverse(_createdBcdObjects))
            TryRun("bcdedit", $"/delete {id}");
        _createdBcdObjects.Clear();
        TryDeleteDirectory();
    }

    /// <summary>After the restart: read pfboot's result and remove the boot environment.</summary>
    public static BootResult? Cleanup()
    {
        BootResult? result = null;
        if (File.Exists(BootFiles.ResultPath))
            result = JsonSerializer.Deserialize<BootResult>(File.ReadAllText(BootFiles.ResultPath), EngineJson.Options);

        // pfboot removes its BCD entries when it finishes. If Windows is running
        // while the plan still exists, pfboot never ran or stopped before
        // changing anything (a half-done move keeps pfboot as boot default),
        // so the entries can be removed here.
        if (File.Exists(BootFiles.PlanPath))
        {
            var plan = JsonSerializer.Deserialize<BootPlan>(File.ReadAllText(BootFiles.PlanPath), EngineJson.Options);
            if (plan is not null)
            {
                TryRun("bcdedit", $"/delete {plan.BootEntry}");
                TryRun("bcdedit", $"/delete {plan.RamdiskOptions}");
                result ??= new BootResult { Ok = false, Error = "Der Boot-Modus wurde nicht ausgeführt.", Remaining = plan.Remaining };
            }
        }
        TryDeleteDirectory();
        return result;
    }

    private static void TryDeleteDirectory()
    {
        try
        {
            if (Directory.Exists(Dir))
                Directory.Delete(Dir, recursive: true);
        }
        catch (Exception ex) when (ex is IOException or UnauthorizedAccessException)
        {
            Console.Error.WriteLine($"Boot-Verzeichnis konnte nicht vollständig gelöscht werden: {ex.Message}");
        }
    }

    private static string FindWinRe()
    {
        var info = TryRun("reagentc", "/info");
        var match = WinRePathPattern().Match(info);
        if (match.Success)
        {
            var candidate = Path.Combine(match.Value.TrimEnd('\\'), "Winre.wim");
            if (File.Exists(candidate))
                return candidate;
        }
        var local = Path.Combine(Environment.SystemDirectory, @"Recovery\Winre.wim");
        if (File.Exists(local))
            return local;
        throw new StorageException("Kein WinRE-Abbild gefunden (reagentc /info). Ohne WinRE ist der Boot-Modus nicht möglich.");
    }

    private static void InjectPfboot(string pfboot)
    {
        if (Directory.Exists(MountDir))
            TryRun("dism", $"/Unmount-Image /MountDir:\"{MountDir}\" /Discard");
        Directory.CreateDirectory(MountDir);
        Run("dism", $"/Mount-Image /ImageFile:\"{WimPath}\" /Index:1 /MountDir:\"{MountDir}\"");
        try
        {
            var system32 = Path.Combine(MountDir, @"Windows\System32");
            File.Copy(pfboot, Path.Combine(system32, "pfboot.exe"), overwrite: true);
            // Replaces WinRE's own shell (recenv) with pfboot.
            File.WriteAllText(Path.Combine(system32, "winpeshl.ini"),
                "[LaunchApps]\r\n%SYSTEMROOT%\\System32\\pfboot.exe\r\n");
            Run("dism", $"/Unmount-Image /MountDir:\"{MountDir}\" /Commit");
        }
        catch
        {
            TryRun("dism", $"/Unmount-Image /MountDir:\"{MountDir}\" /Discard");
            throw;
        }
        Directory.Delete(MountDir, recursive: true);
    }

    private string CreateBcdObject(string args)
    {
        var id = FirstGuid(Run("bcdedit", args)) ?? throw new StorageException($"bcdedit {args}: keine ID erhalten");
        _createdBcdObjects.Add(id);
        return id;
    }

    private static void Bcd(string args) => Run("bcdedit", args);

    private static string? FirstGuid(string text) => GuidPattern().Match(text) is { Success: true } m ? m.Value : null;

    private static string Run(string exe, string args)
    {
        var (code, output) = Exec(exe, args);
        if (code != 0)
            throw new StorageException($"{exe} {args} fehlgeschlagen (Code {code}): {output.Trim()}");
        return output;
    }

    private static string TryRun(string exe, string args)
    {
        try
        {
            return Exec(exe, args).Output;
        }
        catch (System.ComponentModel.Win32Exception)
        {
            return "";
        }
    }

    private static (int Code, string Output) Exec(string exe, string args)
    {
        var psi = new ProcessStartInfo(exe, args)
        {
            UseShellExecute = false,
            CreateNoWindow = true,
            RedirectStandardOutput = true,
            RedirectStandardError = true,
        };
        using var p = Process.Start(psi) ?? throw new StorageException($"{exe} konnte nicht gestartet werden");
        var stdout = p.StandardOutput.ReadToEndAsync();
        var stderr = p.StandardError.ReadToEndAsync();
        p.WaitForExit();
        return (p.ExitCode, stdout.Result + stderr.Result);
    }
}
