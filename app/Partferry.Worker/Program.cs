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
//
// --resume continues an interrupted partition move from its journal.

string? planPath = null, resultPath = null;
var resume = args.Contains("--resume");
for (var i = 0; i < args.Length - 1; i++)
{
    if (args[i] == "--plan") planPath = args[i + 1];
    if (args[i] == "--result") resultPath = args[i + 1];
}
if ((planPath is null && !resume) || resultPath is null)
{
    Console.Error.WriteLine("usage: Partferry.Worker (--plan <plan.json> | --resume) --result <result.json>");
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

    if (Engine.ReadJournal(Engine.JournalPath) is not null)
        throw new StorageException("Es gibt eine unterbrochene Verschiebung. Bitte zuerst fortsetzen.");

    var plan = JsonSerializer.Deserialize<PlanFile>(File.ReadAllText(planPath!), EngineJson.Options)
               ?? throw new StorageException("Leere Plandatei");

    var live = Engine.EnumerateDisks();
    var check = Engine.Plan(live, plan.Operations);
    if (check.Error is { } err)
        throw new StorageException($"Schritt {err.Index + 1} ist auf dem aktuellen Stand nicht mehr gültig: {err.Message}");
    foreach (var (disk, fingerprint) in check.Fingerprints)
    {
        if (!plan.Fingerprints.TryGetValue(disk, out var expected) || expected != fingerprint)
            throw new StorageException(
                $"Das Layout von Datenträger {disk} hat sich seit der Planung geändert. Es wurde nichts verändert. " +
                "Bitte aktualisieren und die Operationen erneut einplanen.");
    }

    using var storage = new StorageApi { LiveDisks = live };
    foreach (var step in check.Steps)
    {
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
