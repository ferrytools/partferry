using System.Security.Principal;
using System.Text.Json;
using Partferry.Core;
using Partferry.Worker;

// Partferry.Worker – executes a queued plan with administrator rights.
//
//   Partferry.Worker.exe --plan <plan.json> --result <result.json>
//
// The plan is validated again by the engine against the *live* layout before
// anything is changed. If any touched disk changed since the UI built the plan
// (fingerprint mismatch), nothing is executed.

//   Partferry.Worker.exe --resume --result <result.json>
//   Partferry.Worker.exe --boot-cleanup --result <result.json>
//   Partferry.Worker.exe --boot-selftest --result <result.json>
//
// --resume continues an interrupted partition move from its journal.
// --boot-cleanup reads the boot-mode result after the restart and removes the boot environment.
// --boot-selftest builds the boot environment and removes it again (no restart).

string? planPath = null, resultPath = null;
var resume = args.Contains("--resume");
var bootCleanup = args.Contains("--boot-cleanup");
var bootSelfTest = args.Contains("--boot-selftest");
for (var i = 0; i < args.Length - 1; i++)
{
    if (args[i] == "--plan") planPath = args[i + 1];
    if (args[i] == "--result") resultPath = args[i + 1];
}
if ((planPath is null && !resume && !bootCleanup && !bootSelfTest) || resultPath is null)
{
    Console.Error.WriteLine("usage: Partferry.Worker (--plan <plan.json> | --resume | --boot-cleanup | --boot-selftest) --result <result.json>");
    return 2;
}

var result = new WorkerResult();
void Save() => File.WriteAllText(resultPath, JsonSerializer.Serialize(result, EngineJson.Options));

try
{
    using (var identity = WindowsIdentity.GetCurrent())
    {
        if (!new WindowsPrincipal(identity).IsInRole(WindowsBuiltInRole.Administrator))
            throw new StorageException("Der Worker benötigt Administratorrechte.");
    }

    if (resume)
    {
        Console.WriteLine("Unterbrochene Verschiebung wird fortgesetzt …");
        var outcome = Engine.Resume(Engine.JournalPath);
        string message;
        if (outcome is null)
        {
            message = "Es gab keine unterbrochene Verschiebung.";
        }
        else
        {
            using var api = new StorageApi();
            message = "Verschiebung abgeschlossen; " + api.AfterMove(outcome);
        }
        result.Steps.Add(new WorkerStepResult(0, "Unterbrochene Verschiebung fortsetzen", true, message));
        result = result with { Ok = true };
        Save();
        Console.WriteLine(message);
        return 0;
    }

    if (bootCleanup)
    {
        var boot = BootMode.Cleanup();
        var text = boot is null ? "Kein Boot-Modus vorbereitet." : boot.Ok ? "Boot-Modus erfolgreich abgeschlossen." : $"Boot-Modus: {boot.Error}";
        foreach (var bootStep in boot?.Steps ?? [])
            result.Steps.Add(new WorkerStepResult(result.Steps.Count, bootStep.Description, bootStep.Ok, bootStep.Message));
        result = result with { Ok = boot?.Ok ?? true, Error = boot is { Ok: false } ? boot.Error : null, Remaining = boot?.Remaining ?? [] };
        Save();
        Console.WriteLine(text);
        return result.Ok ? 0 : 1;
    }

    if (bootSelfTest)
    {
        var message = new BootMode().Prepare([], [], Engine.EnumerateDisks(), selfTest: true);
        result.Steps.Add(new WorkerStepResult(0, "Boot-Modus-Selbsttest", true, message));
        result = result with { Ok = true };
        Save();
        Console.WriteLine(message);
        return 0;
    }

    if (Engine.ReadJournal(Engine.JournalPath) is not null)
        throw new StorageException("Es gibt eine unterbrochene Verschiebung. Bitte zuerst fortsetzen.");
    if (File.Exists(BootFiles.PlanPath))
        throw new StorageException("Ein Boot-Modus ist vorbereitet und wartet auf den Neustart.");

    var plan = JsonSerializer.Deserialize<PlanFile>(File.ReadAllText(planPath!), EngineJson.Options)
               ?? throw new StorageException("Leere Plandatei");

    var live = Engine.EnumerateDisks();
    var check = Engine.Plan(live, plan.Operations, plan.AllowBootMode);
    if (check.Error is { } err)
        throw new StorageException($"Schritt {err.Index + 1} ist auf dem aktuellen Stand nicht mehr gültig: {err.Message}");
    foreach (var (disk, fingerprint) in check.Fingerprints)
    {
        if (!plan.Fingerprints.TryGetValue(disk, out var expected) || expected != fingerprint)
            throw new StorageException(
                $"Das Layout von Datenträger {disk} hat sich seit der Planung geändert. Es wurde nichts verändert. " +
                "Bitte aktualisieren und die Operationen erneut einplanen.");
    }

    // Online steps run now. When the first boot-mode step is reached, the boot
    // environment is prepared for that block and everything after it is handed
    // over for after the restart (the engine allows only one such block).
    using var storage = new StorageApi { LiveDisks = live };
    for (var i = 0; i < check.Steps.Count; i++)
    {
        var step = check.Steps[i];
        if (step.RequiresReboot)
        {
            var bootSteps = check.Steps.Skip(i).TakeWhile(planned => planned.RequiresReboot).ToList();
            var bootOps = bootSteps.Select(planned => plan.Operations[planned.Index]).ToList();
            var remaining = plan.Operations.Skip(bootSteps[^1].Index + 1).ToList();
            var current = i == 0 ? live : Engine.EnumerateDisks();
            var bootMessage = new BootMode().Prepare(bootOps, remaining, current, selfTest: false);
            foreach (var planned in bootSteps)
                result.Steps.Add(new WorkerStepResult(planned.Index, planned.Description, true, "wird nach dem Neustart ausgeführt"));
            result = result with { Ok = true, RebootRequired = true };
            Save();
            Console.WriteLine(bootMessage);
            return 0;
        }

        Console.WriteLine($"[{step.Index + 1}/{check.Steps.Count}] {step.Description}");
        try
        {
            var message = storage.Execute(plan.Operations[step.Index]);
            result.Steps.Add(new WorkerStepResult(step.Index, step.Description, true, message));
            Save();
        }
        catch (StorageException ex)
        {
            result.Steps.Add(new WorkerStepResult(step.Index, step.Description, false, ex.Message));
            throw new StorageException($"Schritt {step.Index + 1} fehlgeschlagen: {ex.Message}");
        }
    }

    result = result with { Ok = true };
    Save();
    Console.WriteLine("Fertig.");
    return 0;
}
catch (Exception ex)
{
    result = result with { Ok = false, Error = ex.Message };
    Save();
    Console.Error.WriteLine(ex.Message);
    return 1;
}
