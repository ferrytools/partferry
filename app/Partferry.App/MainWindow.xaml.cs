using System.ComponentModel;
using System.Diagnostics;
using System.Globalization;
using System.Security.Principal;
using System.Text.Json;
using Microsoft.UI;
using Microsoft.UI.Text;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Controls;
using Microsoft.UI.Xaml.Media;
using Microsoft.UI.Xaml.Shapes;
using Partferry.Core;
using Windows.Storage.Pickers;
using Color = Windows.UI.Color;

namespace Partferry.App;

public sealed partial class MainWindow : Window
{
    private const ulong MiB = 1024 * 1024;

    /// <summary>Layout as read from the system.</summary>
    private IReadOnlyList<Disk> _liveDisks = [];
    private readonly List<string> _imagePaths = [];
    private readonly List<Disk> _images = [];

    /// <summary>Queued operations and the engine's preview of their result.</summary>
    private readonly List<Operation> _queue = [];
    private PlanResult? _plan;
    /// <summary>Experimental boot mode was enabled for the current queue.</summary>
    private bool _allowBootMode;

    /// <summary>Currently selected partition or free region (reference identity) and its disk.</summary>
    private object? _selected;
    private Disk? _selectedDisk;
    private readonly Dictionary<object, List<Button>> _selectables = new(ReferenceEqualityComparer.Instance);

    private IReadOnlyList<Disk> Displayed => _queue.Count > 0 && _plan is not null ? _plan.Disks : _liveDisks;

    public MainWindow()
    {
        InitializeComponent();
        ExtendsContentIntoTitleBar = true;
        SetTitleBar(AppTitleBar);
        AppWindow.Resize(new Windows.Graphics.SizeInt32(1400, 900));
        SetLogo();
        Root.ActualThemeChanged += (_, _) => Render();
        BuildLegend();
        _ = LoadAsync();
    }

    /// <summary>Window/taskbar icon and title-bar logo; a missing file must never stop the app.</summary>
    private void SetLogo()
    {
        var assets = System.IO.Path.Combine(AppContext.BaseDirectory, "Assets");
        try
        {
            var ico = System.IO.Path.Combine(assets, "partferry.ico");
            if (File.Exists(ico))
                AppWindow.SetIcon(ico);
            var png = System.IO.Path.Combine(assets, "partferry-64.png");
            if (File.Exists(png))
                TitleIcon.Source = new Microsoft.UI.Xaml.Media.Imaging.BitmapImage(new Uri(png));
        }
        catch (Exception ex)
        {
            App.LogCrash("Logo", ex);
        }
    }

    // ---------------------------------------------------------------- loading

    private async Task LoadAsync()
    {
        Busy.IsActive = true;
        RefreshButton.IsEnabled = false;
        MessageBar.IsOpen = false;
        try
        {
            var (version, disks, images) = await Task.Run(() =>
            {
                var v = Engine.Version();
                var d = Engine.EnumerateDisks();
                var i = _imagePaths.Select(Engine.InspectImage).ToList();
                return (v, d, i);
            });
            VersionText.Text = $"v{version}";
            _liveDisks = disks;
            _images.Clear();
            _images.AddRange(images);
            Replan();
            if (Engine.ReadJournal(Engine.JournalPath) is { } journal)
                ShowResumeOffer(journal);
            else if (File.Exists(BootFiles.ResultPath))
                ShowBootResult();
            else if (File.Exists(BootFiles.PlanPath))
                ShowBootPending();
            else if (!IsElevated())
                ShowMessage(InfoBarSeverity.Informational, "Ohne Administratorrechte",
                    "Die Anzeige funktioniert vollständig. Dateisysteme von Partitionen ohne Laufwerk " +
                    "(z. B. EFI) werden nur mit Administratorrechten erkannt. Zum Anwenden fragt Windows nach Adminrechten.");
        }
        catch (DllNotFoundException)
        {
            ShowMessage(InfoBarSeverity.Error, "Engine nicht gefunden",
                "partferry_engine.dll fehlt neben Partferry.exe. Bitte zuerst 'cargo build --release' im Ordner engine ausführen.");
        }
        catch (EngineException ex)
        {
            ShowMessage(InfoBarSeverity.Error, "Fehler beim Lesen der Datenträger", ex.Message);
        }
        finally
        {
            Busy.IsActive = false;
            RefreshButton.IsEnabled = true;
        }
        RefreshSelection();
        Render();
    }

    private static bool IsElevated()
    {
        using var identity = WindowsIdentity.GetCurrent();
        return new WindowsPrincipal(identity).IsInRole(WindowsBuiltInRole.Administrator);
    }

    private void ShowMessage(InfoBarSeverity severity, string title, string message)
    {
        MessageBar.ActionButton = null;
        MessageBar.Content = null;
        MessageBar.Severity = severity;
        MessageBar.Title = title;
        MessageBar.Message = message;
        MessageBar.IsOpen = true;
    }

    private async void Refresh_Click(object sender, RoutedEventArgs e)
    {
        if (_queue.Count > 0 && !await ConfirmAsync("Aktualisieren",
                "Beim Aktualisieren werden die ausstehenden Operationen verworfen.", "Verwerfen und aktualisieren"))
            return;
        _queue.Clear();
        await LoadAsync();
    }

    private async void OpenImage_Click(object sender, RoutedEventArgs e)
    {
        var picker = new FileOpenPicker { SuggestedStartLocation = PickerLocationId.DocumentsLibrary };
        foreach (var ext in new[] { ".img", ".bin", ".raw", "*" })
            picker.FileTypeFilter.Add(ext);
        WinRT.Interop.InitializeWithWindow.Initialize(picker, WinRT.Interop.WindowNative.GetWindowHandle(this));
        var file = await picker.PickSingleFileAsync();
        if (file is null || _imagePaths.Contains(file.Path))
            return;
        _imagePaths.Add(file.Path);
        await LoadAsync();
    }

    // ------------------------------------------------------------------ queue

    /// <summary>Recomputes the preview. Returns the engine's error for the queue, if any.</summary>
    private PlanError? Replan()
    {
        if (_queue.Count == 0)
        {
            _plan = null;
            return null;
        }
        _plan = Engine.Plan(_liveDisks, _queue, _allowBootMode);
        return _plan.Error;
    }

    /// <summary>Adds an operation if the engine accepts it on top of the current queue.</summary>
    private void Enqueue(Operation op)
    {
        _queue.Add(op);
        PlanError? error;
        try
        {
            error = Replan();
        }
        catch (EngineException ex)
        {
            error = new PlanError(_queue.Count - 1, ex.Message);
        }
        if (error is not null)
        {
            _queue.RemoveAt(_queue.Count - 1);
            Replan();
            ShowMessage(InfoBarSeverity.Warning, "Nicht möglich", error.Message);
        }
        else
        {
            MessageBar.IsOpen = false;
        }
        RefreshSelection();
        Render();
    }

    private void Undo_Click(object sender, RoutedEventArgs e)
    {
        if (_queue.Count == 0)
            return;
        _queue.RemoveAt(_queue.Count - 1);
        Replan();
        RefreshSelection();
        Render();
    }

    private void ClearQueue_Click(object sender, RoutedEventArgs e)
    {
        _queue.Clear();
        _allowBootMode = false;
        Replan();
        RefreshSelection();
        Render();
    }

    /// <summary>Re-finds the selected partition/region in the currently displayed layout.</summary>
    private void RefreshSelection()
    {
        var old = _selected;
        var path = _selectedDisk?.Path;
        _selected = null;
        _selectedDisk = null;
        if (old is null || path is null)
            return;
        var disk = Displayed.Concat(_images).FirstOrDefault(d => d.Path == path);
        if (disk is null)
            return;
        _selectedDisk = disk;
        _selected = old switch
        {
            Partition p => (object?)disk.Partitions.FirstOrDefault(x => x.StartBytes == p.StartBytes && x.Role != PartitionRole.Extended)
                           ?? disk.Unallocated.FirstOrDefault(r => r.StartBytes <= p.StartBytes && p.StartBytes < r.EndBytes),
            Region r => (object?)disk.Unallocated.FirstOrDefault(x => x.StartBytes <= r.StartBytes && r.StartBytes < x.EndBytes)
                        ?? disk.Partitions.FirstOrDefault(x => x.StartBytes == r.StartBytes),
            _ => null,
        };
        if (_selected is null)
            _selectedDisk = null;
    }

    // ------------------------------------------------------------- commands

    private void UpdateCommands()
    {
        var disk = _selectedDisk;
        var editable = disk?.Number is not null;
        var partition = _selected as Partition;
        var region = _selected as Region;

        InitButton.IsEnabled = editable && disk!.Style == PartitionStyle.Raw && disk.Partitions.Count == 0;
        NewButton.IsEnabled = editable && region is { Logical: false } && disk!.Style != PartitionStyle.Raw;
        DeleteButton.IsEnabled = editable && partition is not null && !partition.IsSystem;
        FormatButton.IsEnabled = editable && partition is not null && !partition.IsSystem
                                 && partition.Role != PartitionRole.MicrosoftReserved;
        ResizeButton.IsEnabled = editable && partition?.Filesystem == "NTFS";
        MoveButton.IsEnabled = editable && partition is { Logical: false } && partition.Pending != PendingChange.New
                               && (!partition.IsSystem || disk!.Style == PartitionStyle.Gpt)
                               && partition.Role is not (PartitionRole.Extended or PartitionRole.MicrosoftReserved)
                               && !(disk!.IsSystemDisk && partition.Role == PartitionRole.EfiSystem);

        CopyButton.IsEnabled = editable && partition is { IsSystem: false } && partition.Pending != PendingChange.New
                               && partition.Filesystem is "NTFS" or "FAT32" or "exFAT";
        PropertiesButton.IsEnabled = editable && partition?.Filesystem is "NTFS" or "FAT32" or "exFAT";

        UndoButton.IsEnabled = _queue.Count > 0;
        ApplyButton.IsEnabled = _queue.Count > 0 && _plan?.Error is null;
        ApplyButton.Label = _queue.Count > 0 ? $"Anwenden ({_queue.Count})" : "Anwenden";
    }

    private async void Init_Click(object sender, RoutedEventArgs e)
    {
        if (_selectedDisk is not { Number: { } number } disk)
            return;
        var style = new ComboBox
        {
            Header = "Partitionsstil",
            ItemsSource = new[] { "GPT (empfohlen)", "MBR (für sehr alte Systeme)" },
            SelectedIndex = 0,
            HorizontalAlignment = HorizontalAlignment.Stretch,
        };
        var content = Form(
            Hint($"{disk.Title} ({ByteSize.Format(disk.SizeBytes)}) hat noch keine Partitionstabelle."),
            style);
        if (await ShowDialogAsync("Datenträger initialisieren", content, "Einplanen"))
            Enqueue(Operation.Initialize(number, style.SelectedIndex == 0 ? "gpt" : "mbr"));
    }

    private static readonly string[] FileSystems = ["NTFS", "exFAT", "FAT32"];

    private static NumberBox MegabyteBox(string header, ulong min, ulong max, ulong value) => new()
    {
        Header = header,
        Minimum = min, Maximum = max, Value = value,
        SmallChange = 1, LargeChange = 1024,
        SpinButtonPlacementMode = NumberBoxSpinButtonPlacementMode.Inline,
        NumberFormatter = new Windows.Globalization.NumberFormatting.DecimalFormatter { FractionDigits = 0 },
    };

    private async void New_Click(object sender, RoutedEventArgs e)
    {
        if (_selectedDisk is not { Number: { } number } || _selected is not Region region)
            return;
        var maxMiB = region.SizeBytes / MiB;
        var size = MegabyteBox($"Größe in MB (höchstens {maxMiB:N0})", 1, maxMiB, maxMiB);
        var fs = new ComboBox
        {
            Header = "Dateisystem",
            ItemsSource = FileSystems.Append("Unformatiert").ToArray(),
            SelectedIndex = 0,
            HorizontalAlignment = HorizontalAlignment.Stretch,
        };
        var label = new TextBox { Header = "Bezeichnung", PlaceholderText = "z. B. Daten" };
        var letters = DriveLetterChoices();
        var letter = new ComboBox
        {
            Header = "Laufwerksbuchstabe",
            ItemsSource = letters,
            SelectedIndex = 0,
            HorizontalAlignment = HorizontalAlignment.Stretch,
        };
        var content = Form(
            Hint($"Freier Bereich: {ByteSize.Format(region.SizeBytes)}. Die Partition beginnt am Anfang des Bereichs."),
            size, fs, label, letter);

        if (!await ShowDialogAsync("Neue Partition", content, "Einplanen"))
            return;
        var sizeMiB = double.IsNaN(size.Value) ? maxMiB : (ulong)Math.Clamp(Math.Round(size.Value), 1, maxMiB);
        var fsName = fs.SelectedIndex < FileSystems.Length ? FileSystems[fs.SelectedIndex] : null;
        var letterValue = letter.SelectedIndex switch
        {
            0 => "auto",
            1 => "none",
            _ => letters[letter.SelectedIndex][..1],
        };
        Enqueue(Operation.Create(number, region.StartBytes, sizeMiB * MiB, fsName, label.Text.Trim(), letterValue));
    }

    private async void Format_Click(object sender, RoutedEventArgs e)
    {
        if (_selectedDisk is not { Number: { } number } || _selected is not Partition p)
            return;
        var fs = new ComboBox
        {
            Header = "Dateisystem",
            ItemsSource = FileSystems,
            SelectedIndex = Math.Max(0, Array.IndexOf(FileSystems, p.Filesystem)),
            HorizontalAlignment = HorizontalAlignment.Stretch,
        };
        var label = new TextBox { Header = "Bezeichnung", Text = p.Label ?? "" };
        var content = Form(Warning($"Alle Daten auf {Describe(p)} gehen verloren."), fs, label);
        if (await ShowDialogAsync("Formatieren", content, "Einplanen"))
            Enqueue(Operation.Format(number, p.StartBytes, FileSystems[fs.SelectedIndex], label.Text.Trim()));
    }

    private async void Delete_Click(object sender, RoutedEventArgs e)
    {
        if (_selectedDisk is not { Number: { } number } || _selected is not Partition p)
            return;
        var text = p.Pending == PendingChange.New
            ? "Die geplante neue Partition wird wieder entfernt."
            : $"Alle Daten auf {Describe(p)} gehen verloren.";
        if (await ConfirmAsync("Partition löschen", text, "Löschen einplanen"))
            Enqueue(Operation.Delete(number, p.StartBytes));
    }

    private async void Resize_Click(object sender, RoutedEventArgs e)
    {
        if (_selectedDisk is not { Number: { } number } disk || _selected is not Partition p)
            return;

        // Grow into directly following free space only (moving comes with milestone 3).
        var following = disk.Unallocated.FirstOrDefault(r =>
            r.Logical == p.Logical && r.StartBytes >= p.EndBytes && r.StartBytes - p.EndBytes < MiB);
        var maxBytes = following is null ? p.SizeBytes : following.EndBytes - p.StartBytes;
        var minBytes = p.FreeBytes is { } free ? p.SizeBytes - Math.Min(free, p.SizeBytes) + 64 * MiB : 8 * MiB;
        var currentMiB = p.SizeBytes / MiB;
        var minMiB = Math.Min((minBytes + MiB - 1) / MiB, currentMiB);
        var maxMiB = Math.Max(maxBytes / MiB, currentMiB);

        var slider = new Slider { Minimum = minMiB, Maximum = maxMiB, Value = currentMiB, StepFrequency = 1 };
        var box = MegabyteBox("Neue Größe in MB", minMiB, maxMiB, currentMiB);
        var summary = Hint("");
        void Sync(double v)
        {
            var delta = (long)Math.Round(v) - (long)currentMiB;
            summary.Text = delta switch
            {
                0 => "Unverändert.",
                > 0 => $"+{ByteSize.Format((ulong)delta * MiB)} aus dem folgenden freien Bereich",
                _ => $"−{ByteSize.Format((ulong)(-delta) * MiB)}, wird zu freiem Platz",
            };
        }
        slider.ValueChanged += (_, args) =>
        {
            if (Math.Abs(box.Value - args.NewValue) >= 1)
                box.Value = args.NewValue;
            Sync(args.NewValue);
        };
        box.ValueChanged += (_, args) =>
        {
            if (double.IsNaN(args.NewValue))
                return;
            slider.Value = args.NewValue;
            Sync(args.NewValue);
        };
        Sync(currentMiB);

        var range = $"Möglich: {ByteSize.Format(minMiB * MiB)} bis {ByteSize.Format(maxMiB * MiB)}";
        if (following is null)
            range += ". Direkt nach der Partition ist kein freier Platz, sie kann nur verkleinert werden.";
        var content = Form(Hint(range), slider, box, summary);
        if (!await ShowDialogAsync($"Größe ändern: {Describe(p)}", content, "Einplanen"))
            return;
        var newMiB = (ulong)Math.Round(double.IsNaN(box.Value) ? currentMiB : box.Value);
        if (newMiB == currentMiB)
            return;
        Enqueue(Operation.Resize(number, p.StartBytes, newMiB * MiB));
    }

    private async void Move_Click(object sender, RoutedEventArgs e)
    {
        if (_selectedDisk is not { Number: { } number } disk || _selected is not Partition p)
            return;

        // Free space directly before and after the partition (within 1 MiB alignment slack).
        var before = disk.Unallocated.FirstOrDefault(r => !r.Logical && r.EndBytes <= p.StartBytes && p.StartBytes - r.EndBytes < MiB);
        var after = disk.Unallocated.FirstOrDefault(r => !r.Logical && r.StartBytes >= p.EndBytes && r.StartBytes - p.EndBytes < MiB);
        if (before is null && after is null)
        {
            ShowMessage(InfoBarSeverity.Warning, "Kein Platz zum Verschieben",
                "Direkt vor oder nach der Partition ist kein freier Bereich.");
            return;
        }
        var lowest = (before?.StartBytes ?? p.StartBytes + MiB - 1) / MiB * MiB;
        var highest = ((after?.EndBytes ?? p.EndBytes) - p.SizeBytes) / MiB * MiB;
        if (highest < lowest)
        {
            ShowMessage(InfoBarSeverity.Warning, "Kein Platz zum Verschieben", "Der angrenzende freie Bereich ist zu klein.");
            return;
        }
        // Partitions that do not start on a MiB boundary are aligned by the move.
        var currentBeforeMiB = p.StartBytes > lowest ? (p.StartBytes - lowest) / MiB : 0;
        var maxBeforeMiB = (highest - lowest) / MiB;

        var box = MegabyteBox("Freier Platz davor (MB)", 0, maxBeforeMiB, currentBeforeMiB);
        var slider = new Slider { Minimum = 0, Maximum = maxBeforeMiB, Value = currentBeforeMiB, StepFrequency = 1 };
        var summary = Hint("");
        void Sync(double v)
        {
            var beforeMiB = (ulong)Math.Round(v);
            summary.Text = $"Davor: {ByteSize.Format(beforeMiB * MiB)} frei · danach: {ByteSize.Format((maxBeforeMiB - beforeMiB) * MiB)} frei";
        }
        slider.ValueChanged += (_, args) =>
        {
            if (Math.Abs(box.Value - args.NewValue) >= 1)
                box.Value = args.NewValue;
            Sync(args.NewValue);
        };
        box.ValueChanged += (_, args) =>
        {
            if (double.IsNaN(args.NewValue))
                return;
            slider.Value = args.NewValue;
            Sync(args.NewValue);
        };
        Sync(currentBeforeMiB);

        var bootMode = new CheckBox
        {
            Content = "Experimentellen Boot-Modus verwenden (Neustart, nur nach Test in einer VM)",
            Visibility = p.IsSystem ? Visibility.Visible : Visibility.Collapsed,
        };
        var content = Form(
            Hint($"{Describe(p)} ({ByteSize.Format(p.SizeBytes)}) wird innerhalb des angrenzenden freien Platzes verschoben."),
            p.IsSystem
                ? Warning("Das ist die laufende Windows-Partition. Sie kann nur nach einem Neustart im experimentellen " +
                          "Boot-Modus verschoben werden. Vorher unbedingt ein vollständiges Backup anlegen.")
                : Hint(""),
            bootMode,
            slider, box, summary,
            Hint("Tipp: Um C: zu vergrößern, die Wiederherstellungspartition ganz nach hinten schieben " +
                 "(„Freier Platz davor“ auf das Maximum) und danach C: vergrößern."));
        if (!await ShowDialogAsync($"Verschieben: {Describe(p)}", content, "Einplanen"))
            return;
        if (p.IsSystem)
        {
            if (bootMode.IsChecked != true)
            {
                ShowMessage(InfoBarSeverity.Warning, "Nicht eingeplant",
                    "Die Windows-Partition kann nur im experimentellen Boot-Modus verschoben werden.");
                return;
            }
            _allowBootMode = true;
        }
        var newBefore = (ulong)Math.Round(double.IsNaN(box.Value) ? currentBeforeMiB : box.Value);
        var newStart = lowest + newBefore * MiB;
        if (newStart == p.StartBytes)
            return;
        Enqueue(Operation.Move(number, p.StartBytes, newStart));
    }

    private async void Copy_Click(object sender, RoutedEventArgs e)
    {
        if (_selectedDisk is not { Number: { } number } || _selected is not Partition p)
            return;
        // Every free region on any real disk that can hold the copy.
        var targets = Displayed
            .Where(d => d.Number is not null && d.Style != PartitionStyle.Raw)
            .SelectMany(d => d.Unallocated.Where(r => !r.Logical && r.SizeBytes >= p.SizeBytes).Select(r => (Disk: d, Region: r)))
            .ToList();
        if (targets.Count == 0)
        {
            ShowMessage(InfoBarSeverity.Warning, "Kein Platz zum Kopieren",
                $"Kein freier Bereich ist groß genug für {ByteSize.Format(p.SizeBytes)}.");
            return;
        }
        var target = new ComboBox
        {
            Header = "Ziel",
            ItemsSource = targets.Select(t => $"{t.Disk.Title}: frei {ByteSize.Format(t.Region.SizeBytes)} ab {ByteSize.Format(t.Region.StartBytes)}").ToList(),
            SelectedIndex = 0,
            HorizontalAlignment = HorizontalAlignment.Stretch,
        };
        var letters = DriveLetterChoices();
        var letter = new ComboBox
        {
            Header = "Laufwerksbuchstabe der Kopie",
            ItemsSource = letters,
            SelectedIndex = 0,
            HorizontalAlignment = HorizontalAlignment.Stretch,
        };
        var content = Form(
            Hint($"{Describe(p)} ({ByteSize.Format(p.SizeBytes)}, {p.Filesystem}) wird sektorweise kopiert. " +
                 "Die Kopie beginnt am Anfang des gewählten freien Bereichs."),
            target, letter);
        if (!await ShowDialogAsync($"Kopieren: {Describe(p)}", content, "Einplanen"))
            return;
        var chosen = targets[target.SelectedIndex];
        var letterValue = letter.SelectedIndex switch { 0 => "auto", 1 => "none", _ => letters[letter.SelectedIndex][..1] };
        Enqueue(Operation.Copy(number, p.StartBytes, chosen.Disk.Number!.Value, chosen.Region.StartBytes, letterValue));
    }

    private async void Properties_Click(object sender, RoutedEventArgs e)
    {
        if (_selectedDisk is not { Number: { } number } || _selected is not Partition p)
            return;
        var label = new TextBox { Header = "Bezeichnung", Text = p.Label ?? "" };
        var currentLetter = p.MountPoints.FirstOrDefault(m => m.Length == 3 && m[1] == ':');
        var letters = DriveLetterChoices().Skip(1).ToList(); // "Keiner", D:, E:, …
        if (currentLetter is not null)
            letters.Insert(1, currentLetter.TrimEnd('\\'));
        var letter = new ComboBox
        {
            Header = "Laufwerksbuchstabe",
            ItemsSource = letters,
            SelectedIndex = currentLetter is null ? 0 : 1,
            IsEnabled = !p.IsSystem,
            HorizontalAlignment = HorizontalAlignment.Stretch,
        };
        var content = Form(label, letter);
        if (!await ShowDialogAsync($"Eigenschaften: {Describe(p)}", content, "Einplanen"))
            return;

        var newLabel = label.Text.Trim();
        if (newLabel != (p.Label ?? ""))
            Enqueue(Operation.SetLabel(number, p.StartBytes, newLabel));
        var chosen = letters[Math.Max(0, letter.SelectedIndex)];
        var oldValue = currentLetter?.TrimEnd('\\') ?? "Keiner";
        if (!p.IsSystem && chosen != oldValue)
            Enqueue(Operation.SetDriveLetter(number, p.StartBytes, chosen == "Keiner" ? "none" : chosen[..1]));
    }

    private void ShowResumeOffer(MoveJournal journal)
    {
        ShowMessage(InfoBarSeverity.Warning, "Unterbrochene Verschiebung",
            $"Auf Datenträger {journal.DiskNumber} wurde eine Verschiebung unterbrochen ({journal.Progress:P0} kopiert). " +
            "Die Partition ist bis zum Abschluss ausgeblendet. Bitte jetzt fortsetzen.");
        var button = new Button { Content = "Fortsetzen" };
        button.Click += async (_, _) => await RunWorkerAsync(["--resume"], "Verschiebung wird fortgesetzt …");
        MessageBar.ActionButton = button;
    }

    /// <summary>Shows the move progress from the journal while the worker runs.</summary>
    private async Task WatchProgressAsync(Process process)
    {
        ProgressBar? bar = null;
        (ulong Done, DateTime At)? first = null;
        while (!process.HasExited)
        {
            await Task.Delay(500);
            MoveJournal? journal = null;
            try
            {
                journal = Engine.ReadJournal(Engine.JournalPath);
            }
            catch (EngineException)
            {
                // Journal is being replaced right now; try again.
            }
            if (journal is null)
                continue;

            if (bar is null)
            {
                bar = new ProgressBar { Minimum = 0, Maximum = 100, Margin = new Thickness(0, 0, 0, 12) };
                MessageBar.Content = bar;
            }
            bar.Value = journal.Progress * 100;

            // Speed and remaining time from what was copied while we watched.
            first ??= (journal.Done, DateTime.UtcNow);
            var seconds = (DateTime.UtcNow - first.Value.At).TotalSeconds;
            var copied = journal.Done - Math.Min(journal.Done, first.Value.Done);
            var eta = "";
            if (seconds >= 2 && copied > 0)
            {
                var rate = copied / seconds;
                var remaining = TimeSpan.FromSeconds((journal.Plan.Size - journal.Done) / rate);
                eta = $" · {ByteSize.Format((ulong)rate)}/s · noch ca. " +
                      (remaining.TotalMinutes < 1 ? "1 min" : remaining.TotalHours >= 1
                          ? $"{(int)remaining.TotalHours} h {remaining.Minutes:00} min"
                          : $"{Math.Ceiling(remaining.TotalMinutes)} min");
            }
            MessageBar.Message = $"Verschiebe Partition auf Datenträger {journal.DiskNumber}: {journal.Progress:P0} " +
                                 $"({ByteSize.Format(journal.Done)} von {ByteSize.Format(journal.Plan.Size)}){eta}. " +
                                 "Rechner bitte nicht ausschalten.";
        }
    }

    private async void Apply_Click(object sender, RoutedEventArgs e)
    {
        if (_plan is null || _queue.Count == 0 || _plan.Error is not null)
            return;
        if (File.Exists(BootFiles.PlanPath))
        {
            ShowBootPending();
            return;
        }

        var list = new StackPanel { Spacing = 8 };
        list.Children.Add(Hint("Folgende Operationen werden jetzt ausgeführt. Windows fragt dafür nach Administratorrechten."));
        foreach (var step in _plan.Steps)
        {
            list.Children.Add(new TextBlock { Text = $"{step.Index + 1}. {step.Description}", TextWrapping = TextWrapping.Wrap });
            foreach (var w in step.Warnings)
                list.Children.Add(Warning(w));
        }
        list.Children.Add(Hint("Bitte vorher ein Backup wichtiger Daten anlegen."));
        if (!await ShowDialogAsync("Operationen anwenden?", new ScrollViewer { Content = list, MaxHeight = 420 }, "Jetzt anwenden"))
            return;

        var dir = System.IO.Path.Combine(System.IO.Path.GetTempPath(), "Partferry");
        Directory.CreateDirectory(dir);
        var planPath = System.IO.Path.Combine(dir, $"plan-{Guid.NewGuid():N}.json");
        await File.WriteAllTextAsync(planPath, JsonSerializer.Serialize(
            new PlanFile { Operations = _queue.ToList(), Fingerprints = _plan.Fingerprints, AllowBootMode = _allowBootMode },
            EngineJson.Options));
        WorkerResult? applied;
        try
        {
            applied = await RunWorkerAsync(["--plan", planPath], "Wird angewendet …");
        }
        finally
        {
            TryDelete(planPath);
        }
        if (applied is { RebootRequired: true })
            await OfferRestartAsync();
    }

    private async Task OfferRestartAsync()
    {
        ShowBootPending();
        var restart = await ShowDialogAsync("Neustart erforderlich",
            Form(Hint("Der Boot-Modus ist vorbereitet. Beim nächsten Start läuft Partferry vor Windows und führt die " +
                      "Schritte aus; danach startet Windows normal. Den Rechner währenddessen nicht ausschalten."),
                 Hint("Alle Programme schließen und Daten speichern.")),
            "Jetzt neu starten");
        if (restart)
            Process.Start(new ProcessStartInfo("shutdown.exe", "/r /t 5 /c \"Partferry Boot-Modus\"") { UseShellExecute = false, CreateNoWindow = true });
    }

    private void ShowBootPending()
    {
        ShowMessage(InfoBarSeverity.Warning, "Neustart ausstehend",
            "Der Boot-Modus ist vorbereitet und läuft beim nächsten Neustart. Abbrechen entfernt ihn wieder, ohne etwas zu ändern.");
        var cancel = new Button { Content = "Boot-Modus abbrechen" };
        cancel.Click += async (_, _) => await FinishBootModeAsync();
        MessageBar.ActionButton = cancel;
    }

    private void ShowBootResult()
    {
        BootResult? boot = null;
        try
        {
            boot = JsonSerializer.Deserialize<BootResult>(File.ReadAllText(BootFiles.ResultPath), EngineJson.Options);
        }
        catch (Exception ex) when (ex is IOException or JsonException or UnauthorizedAccessException)
        {
        }
        var text = boot switch
        {
            { Ok: true } => "Die Schritte im Boot-Modus wurden erfolgreich ausgeführt.",
            { } failed => $"Der Boot-Modus meldet einen Fehler: {failed.Error}",
            null => "Der Boot-Modus ist gelaufen.",
        };
        if (boot is { Remaining.Count: > 0 })
            text += $" {boot.Remaining.Count} weitere Operation(en) stehen danach noch an.";
        ShowMessage(boot is { Ok: false } ? InfoBarSeverity.Error : InfoBarSeverity.Success, "Boot-Modus abgeschlossen", text);
        var finish = new Button { Content = "Abschließen" };
        finish.Click += async (_, _) => await FinishBootModeAsync();
        MessageBar.ActionButton = finish;
    }

    /// <summary>Removes the boot environment and queues the remaining online operations.</summary>
    private async Task FinishBootModeAsync()
    {
        var result = await RunWorkerAsync(["--boot-cleanup"], "Boot-Modus wird abgeschlossen …");
        if (result is { Remaining.Count: > 0 })
        {
            _allowBootMode = false;
            _queue.Clear();
            _queue.AddRange(result.Remaining);
            Replan();
            RefreshSelection();
            Render();
            ShowMessage(InfoBarSeverity.Informational, "Weitere Operationen",
                _plan?.Error is { } err
                    ? $"Die übrigen Operationen passen nicht mehr zum aktuellen Stand: {err.Message}"
                    : "Die übrigen Operationen sind wieder eingeplant. Bitte prüfen und anwenden.");
        }
    }

    /// <summary>Starts the elevated worker, waits for it and reloads the layout.</summary>
    private async Task<WorkerResult?> RunWorkerAsync(string[] arguments, string title)
    {
        var worker = System.IO.Path.Combine(AppContext.BaseDirectory, "Partferry.Worker.exe");
        if (!File.Exists(worker))
        {
            ShowMessage(InfoBarSeverity.Error, "Worker fehlt", $"{worker} wurde nicht gefunden.");
            return null;
        }
        var dir = System.IO.Path.Combine(System.IO.Path.GetTempPath(), "Partferry");
        Directory.CreateDirectory(dir);
        var resultPath = System.IO.Path.Combine(dir, $"result-{Guid.NewGuid():N}.json");
        var args = string.Join(" ", arguments.Select(a => a.StartsWith("--", StringComparison.Ordinal) ? a : $"\"{a}\""))
                   + $" --result \"{resultPath}\"";

        Busy.IsActive = true;
        ApplyButton.IsEnabled = false;
        ShowMessage(InfoBarSeverity.Informational, title, "Bitte warten, bis alle Operationen abgeschlossen sind.");
        (InfoBarSeverity Severity, string Title, string Message)? outcome = null;
        WorkerResult? result = null;
        try
        {
            using var process = Process.Start(new ProcessStartInfo(worker)
            {
                UseShellExecute = true,
                Verb = "runas",
                Arguments = args,
                WindowStyle = ProcessWindowStyle.Hidden,
            }) ?? throw new InvalidOperationException("Worker konnte nicht gestartet werden.");
            await Task.WhenAll(process.WaitForExitAsync(), WatchProgressAsync(process));

            result = File.Exists(resultPath)
                ? JsonSerializer.Deserialize<WorkerResult>(await File.ReadAllTextAsync(resultPath), EngineJson.Options)
                : null;
            if (result is { Ok: true, RebootRequired: true })
            {
                outcome = (InfoBarSeverity.Warning, "Neustart erforderlich",
                    "Der Boot-Modus ist vorbereitet. Die Schritte laufen beim nächsten Neustart.");
            }
            else if (result is { Ok: true })
            {
                var details = string.Join(" ", result.Steps.Select(s => s.Message).Where(m => !string.IsNullOrEmpty(m)));
                outcome = (InfoBarSeverity.Success, "Fertig",
                    $"{result.Steps.Count} Operation(en) erfolgreich ausgeführt. {details}".Trim());
            }
            else
            {
                var done = result?.Steps.Count(s => s.Ok) ?? 0;
                outcome = (InfoBarSeverity.Error, "Fehler beim Anwenden",
                    $"{result?.Error ?? $"Worker beendet mit Code {process.ExitCode}."} " +
                    (done > 0 ? $"{done} Operation(en) wurden vorher erfolgreich ausgeführt." : ""));
            }
            _queue.Clear();
            _allowBootMode = false;
        }
        catch (Win32Exception ex) when (ex.NativeErrorCode == 1223)
        {
            ShowMessage(InfoBarSeverity.Informational, "Abgebrochen", "Die Administratorrechte wurden nicht erteilt. Es wurde nichts verändert.");
        }
        catch (Exception ex) when (ex is Win32Exception or InvalidOperationException or IOException or JsonException)
        {
            ShowMessage(InfoBarSeverity.Error, "Fehler beim Anwenden", ex.Message);
        }
        finally
        {
            Busy.IsActive = false;
            TryDelete(resultPath);
            UpdateCommands();
        }

        if (outcome is { } o)
        {
            await LoadAsync();
            // An interrupted move takes precedence over the result message.
            if (Engine.ReadJournal(Engine.JournalPath) is { } journal)
                ShowResumeOffer(journal);
            else if (result is not { RebootRequired: true })
                ShowMessage(o.Severity, o.Title, o.Message);
        }
        return result;
    }

    private static void TryDelete(string path)
    {
        try
        {
            File.Delete(path);
        }
        catch (Exception ex) when (ex is IOException or UnauthorizedAccessException)
        {
            // Temp file; nothing to do.
        }
    }

    private List<string> DriveLetterChoices()
    {
        var used = new HashSet<char>(Displayed.SelectMany(d => d.Partitions).SelectMany(p => p.MountPoints)
            .Where(m => m.Length == 3 && m[1] == ':').Select(m => char.ToUpperInvariant(m[0])));
        foreach (var drive in DriveInfo.GetDrives())
            used.Add(char.ToUpperInvariant(drive.Name[0]));
        var list = new List<string> { "Automatisch", "Keiner" };
        for (var c = 'D'; c <= 'Z'; c++)
            if (!used.Contains(c))
                list.Add($"{c}:");
        return list;
    }

    private static string Describe(Partition p)
    {
        var letter = p.MountPoints.FirstOrDefault(m => m.Length == 3 && m[1] == ':');
        var name = p.Pending == PendingChange.New ? "neue Partition" : $"Partition #{p.Number}";
        return letter is null ? name : $"{name} ({letter.TrimEnd('\\')})";
    }

    // --------------------------------------------------------------- dialogs

    private async Task<bool> ShowDialogAsync(string title, UIElement content, string primary)
    {
        var dialog = new ContentDialog
        {
            Title = title,
            Content = content,
            PrimaryButtonText = primary,
            CloseButtonText = "Abbrechen",
            DefaultButton = ContentDialogButton.Primary,
            XamlRoot = Root.XamlRoot,
            RequestedTheme = Root.ActualTheme,
        };
        return await dialog.ShowAsync() == ContentDialogResult.Primary;
    }

    private Task<bool> ConfirmAsync(string title, string text, string primary) =>
        ShowDialogAsync(title, Form(Hint(text)), primary);

    private static StackPanel Form(params UIElement[] children)
    {
        var panel = new StackPanel { Spacing = 12, MinWidth = 380 };
        foreach (var c in children)
            panel.Children.Add(c);
        return panel;
    }

    private static TextBlock Hint(string text) => new() { Text = text, TextWrapping = TextWrapping.Wrap };

    private static InfoBar Warning(string text) => new()
    {
        IsOpen = true, IsClosable = false, Severity = InfoBarSeverity.Warning, Message = text,
    };

    // -------------------------------------------------------------- rendering

    private static Brush ThemeBrush(string key) => (Brush)Application.Current.Resources[key];
    private static Style ThemeStyle(string key) => (Style)Application.Current.Resources[key];

    private static Color Hex(uint rgb) =>
        ColorHelper.FromArgb(0xFF, (byte)(rgb >> 16), (byte)(rgb >> 8), (byte)rgb);

    private static readonly (string Name, Color Color)[] LegendItems =
    [
        ("NTFS", Hex(0x2F6FDE)), ("FAT32", Hex(0x2E9E5B)), ("exFAT", Hex(0x1AA3A3)),
        ("EFI", Hex(0x8E44AD)), ("MSR", Hex(0x7F8C8D)), ("Wiederherstellung", Hex(0xE67E22)),
        ("Linux", Hex(0xB5651D)), ("Sonstige", Hex(0x95A5A6)),
    ];

    private static Color ColorFor(Partition p) => p.Role switch
    {
        PartitionRole.EfiSystem => Hex(0x8E44AD),
        PartitionRole.MicrosoftReserved => Hex(0x7F8C8D),
        PartitionRole.Recovery => Hex(0xE67E22),
        _ => p.Filesystem switch
        {
            "NTFS" => Hex(0x2F6FDE),
            "FAT32" or "FAT16" or "FAT12" => Hex(0x2E9E5B),
            "exFAT" => Hex(0x1AA3A3),
            "ReFS" => Hex(0x6B5BD6),
            _ => p.Role is PartitionRole.Linux or PartitionRole.Swap ? Hex(0xB5651D) : Hex(0x95A5A6),
        },
    };

    private static string? PendingText(Partition p) => p.Pending switch
    {
        PendingChange.New => "neu",
        PendingChange.Formatted => "wird formatiert",
        PendingChange.Resized => "Größe geändert",
        PendingChange.Moved => "verschoben",
        _ => null,
    };

    private void BuildLegend()
    {
        Legend.Children.Clear();
        foreach (var (name, color) in LegendItems)
        {
            var item = new StackPanel { Orientation = Orientation.Horizontal, Spacing = 6 };
            item.Children.Add(new Rectangle
            {
                Width = 12, Height = 12, RadiusX = 3, RadiusY = 3,
                Fill = new SolidColorBrush(color), VerticalAlignment = VerticalAlignment.Center,
            });
            item.Children.Add(new TextBlock { Text = name, Style = ThemeStyle("CaptionTextBlockStyle") });
            Legend.Children.Add(item);
        }
    }

    private void Render()
    {
        _selectables.Clear();
        DiskPanel.Children.Clear();
        foreach (var disk in Displayed.Concat(_images))
            DiskPanel.Children.Add(BuildDiskCard(disk));
        ApplySelection();
        RenderDetails();
        RenderQueue();
        UpdateCommands();

        var partitions = _liveDisks.Sum(d => d.Partitions.Count(p => p.Role != PartitionRole.Extended));
        StatusText.Text = $"{_liveDisks.Count} Datenträger · {partitions} Partitionen" +
                          (_images.Count > 0 ? $" · {_images.Count} Image(s)" : "") +
                          (_queue.Count > 0 ? " · Vorschau: Änderungen sind noch nicht angewendet" : "");
    }

    private void RenderQueue()
    {
        QueuePanel.Children.Clear();
        QueueTitle.Text = _queue.Count > 0 ? $"Ausstehende Operationen ({_queue.Count})" : "Ausstehende Operationen";
        ClearQueueButton.Visibility = _queue.Count > 0 ? Visibility.Visible : Visibility.Collapsed;
        if (_queue.Count == 0 || _plan is null)
        {
            QueuePanel.Children.Add(new TextBlock
            {
                Text = "Keine. Partition oder freien Bereich auswählen und eine Aktion wählen.",
                Foreground = ThemeBrush("TextFillColorSecondaryBrush"), TextWrapping = TextWrapping.Wrap,
            });
            return;
        }
        foreach (var step in _plan.Steps)
        {
            var item = new StackPanel { Spacing = 2 };
            item.Children.Add(new TextBlock { Text = $"{step.Index + 1}. {step.Description}", TextWrapping = TextWrapping.Wrap });
            foreach (var w in step.Warnings)
                item.Children.Add(new TextBlock
                {
                    Text = "⚠ " + w, TextWrapping = TextWrapping.Wrap, Style = ThemeStyle("CaptionTextBlockStyle"),
                    Foreground = ThemeBrush("SystemFillColorCautionBrush"),
                });
            QueuePanel.Children.Add(item);
        }
    }

    private UIElement BuildDiskCard(Disk disk)
    {
        var card = new Border
        {
            CornerRadius = new CornerRadius(8),
            Padding = new Thickness(16),
            BorderThickness = new Thickness(1),
            Background = ThemeBrush("CardBackgroundFillColorDefaultBrush"),
            BorderBrush = ThemeBrush("CardStrokeColorDefaultBrush"),
        };
        var stack = new StackPanel { Spacing = 12 };
        card.Child = stack;

        var header = new StackPanel { Orientation = Orientation.Horizontal, Spacing = 10 };
        header.Children.Add(new FontIcon { Glyph = disk.Removable ? "" : "", FontSize = 18 });
        header.Children.Add(new TextBlock { Text = disk.Title, Style = ThemeStyle("SubtitleTextBlockStyle") });
        if (disk.IsSystemDisk)
            header.Children.Add(Badge("System"));
        if (disk.Number is null)
            header.Children.Add(Badge("Image · nur Anzeige"));
        if (disk.Number is { } n && _queue.Any(o => o.Disk == n))
            header.Children.Add(Badge("Änderungen geplant"));
        stack.Children.Add(header);

        var facts = new[]
        {
            disk.Model, disk.BusType, ByteSize.Format(disk.SizeBytes),
            disk.Style == PartitionStyle.Raw ? "nicht initialisiert" : disk.Style.ToString().ToUpperInvariant(),
            $"{disk.SectorSize} B/Sektor",
        };
        stack.Children.Add(new TextBlock
        {
            Text = string.Join("  ·  ", facts.Where(f => !string.IsNullOrEmpty(f))),
            Foreground = ThemeBrush("TextFillColorSecondaryBrush"),
            TextTrimming = TextTrimming.CharacterEllipsis,
        });

        stack.Children.Add(BuildBar(disk));
        stack.Children.Add(BuildTable(disk));
        return card;
    }

    private static Border Badge(string text) => new()
    {
        CornerRadius = new CornerRadius(4),
        Padding = new Thickness(6, 1, 6, 2),
        VerticalAlignment = VerticalAlignment.Center,
        Background = ThemeBrush("SubtleFillColorSecondaryBrush"),
        Child = new TextBlock { Text = text, Style = ThemeStyle("CaptionTextBlockStyle") },
    };

    /// <summary>GParted-style bar: one block per partition / free region, width proportional to size.</summary>
    private Grid BuildBar(Disk disk)
    {
        var bar = new Grid { Height = 72, ColumnSpacing = 3 };
        var segments = disk.Segments();
        if (segments.Count == 0)
        {
            bar.Children.Add(new TextBlock
            {
                Text = "Kein Medium / keine Partitionstabelle",
                VerticalAlignment = VerticalAlignment.Center,
                Foreground = ThemeBrush("TextFillColorSecondaryBrush"),
            });
            return bar;
        }

        // Tiny partitions (MSR, EFI) get a minimum width so they stay clickable.
        var total = (double)Math.Max(1, disk.SizeBytes);
        for (var i = 0; i < segments.Count; i++)
        {
            var weight = Math.Max(segments[i].SizeBytes / total, 0.04);
            bar.ColumnDefinitions.Add(new ColumnDefinition { Width = new GridLength(weight, GridUnitType.Star) });
            var block = BuildSegment(disk, segments[i]);
            Grid.SetColumn(block, i);
            bar.Children.Add(block);
        }
        return bar;
    }

    private Button BuildSegment(Disk disk, DiskSegment seg)
    {
        var content = new Grid();
        content.RowDefinitions.Add(new RowDefinition { Height = new GridLength(6) });
        content.RowDefinitions.Add(new RowDefinition { Height = new GridLength(1, GridUnitType.Star) });

        string caption, subtitle;
        if (seg.Partition is { } p)
        {
            var color = ColorFor(p);
            content.Children.Add(new Rectangle
            {
                Fill = new SolidColorBrush(color),
                Opacity = p.Pending is null ? 1 : 0.55,
            });

            if (p.UsedFraction is { } used)
            {
                var usage = new Grid();
                usage.ColumnDefinitions.Add(new ColumnDefinition { Width = new GridLength(Math.Max(used, 0.001), GridUnitType.Star) });
                usage.ColumnDefinitions.Add(new ColumnDefinition { Width = new GridLength(Math.Max(1 - used, 0.001), GridUnitType.Star) });
                usage.Children.Add(new Rectangle { Fill = new SolidColorBrush(color) { Opacity = 0.22 } });
                Grid.SetRow(usage, 1);
                content.Children.Add(usage);
            }
            caption = p.Caption;
            subtitle = $"{ByteSize.Format(p.SizeBytes)} {p.Filesystem}".Trim();
            if (PendingText(p) is { } pending)
                subtitle = $"{subtitle} · {pending}";
        }
        else
        {
            caption = "Nicht zugeordnet";
            subtitle = ByteSize.Format(seg.SizeBytes);
        }

        var text = new StackPanel { Padding = new Thickness(8, 4, 8, 4), VerticalAlignment = VerticalAlignment.Center };
        text.Children.Add(new TextBlock
        {
            Text = caption, FontWeight = FontWeights.SemiBold,
            FontStyle = seg.Partition?.Pending is null ? Windows.UI.Text.FontStyle.Normal : Windows.UI.Text.FontStyle.Italic,
            TextTrimming = TextTrimming.CharacterEllipsis, TextWrapping = TextWrapping.NoWrap,
        });
        text.Children.Add(new TextBlock
        {
            Text = subtitle, Style = ThemeStyle("CaptionTextBlockStyle"),
            TextTrimming = TextTrimming.CharacterEllipsis, TextWrapping = TextWrapping.NoWrap,
        });
        Grid.SetRow(text, 1);
        content.Children.Add(text);

        var button = new Button
        {
            Content = content,
            Padding = new Thickness(0),
            CornerRadius = new CornerRadius(6),
            HorizontalAlignment = HorizontalAlignment.Stretch,
            VerticalAlignment = VerticalAlignment.Stretch,
            HorizontalContentAlignment = HorizontalAlignment.Stretch,
            VerticalContentAlignment = VerticalAlignment.Stretch,
            BorderThickness = new Thickness(seg.IsFree ? 1 : 0),
        };
        ToolTipService.SetToolTip(button, $"{caption}\n{subtitle}");
        Register(seg.Partition ?? (object)seg.Free!, disk, button);
        return button;
    }

    private static readonly string[] Columns = ["Partition", "Dateisystem", "Bezeichnung", "Größe", "Belegt", "Typ", "Merkmale"];
    private static readonly double[] ColumnWidths = [1.0, 1.0, 1.6, 1.0, 1.0, 1.6, 1.4];

    private static Grid TableRow(IEnumerable<string> cells, bool header, bool pending = false)
    {
        var grid = new Grid { ColumnSpacing = 8, Padding = new Thickness(8, 4, 8, 4) };
        var i = 0;
        foreach (var cell in cells)
        {
            grid.ColumnDefinitions.Add(new ColumnDefinition { Width = new GridLength(ColumnWidths[i], GridUnitType.Star) });
            var tb = new TextBlock { Text = cell, TextTrimming = TextTrimming.CharacterEllipsis };
            if (header)
            {
                tb.Style = ThemeStyle("CaptionTextBlockStyle");
                tb.Foreground = ThemeBrush("TextFillColorSecondaryBrush");
            }
            else if (pending)
            {
                tb.FontStyle = Windows.UI.Text.FontStyle.Italic;
            }
            Grid.SetColumn(tb, i++);
            grid.Children.Add(tb);
        }
        return grid;
    }

    private StackPanel BuildTable(Disk disk)
    {
        var table = new StackPanel { Spacing = 2 };
        table.Children.Add(TableRow(Columns, header: true));

        foreach (var seg in disk.Segments())
        {
            string[] cells;
            var pending = false;
            if (seg.Partition is { } p)
            {
                var id = p.Pending == PendingChange.New ? "neu" : $"#{p.Number}";
                var name = p.MountPoints.FirstOrDefault() is { } mp ? $"{id}  {mp}" : id;
                var used = p.FreeBytes is { } free ? ByteSize.Format(p.SizeBytes - Math.Min(free, p.SizeBytes)) : "–";
                var flags = string.Join(", ", new[] { Flags(p), PendingText(p) }.Where(f => !string.IsNullOrEmpty(f)));
                cells = [name, p.Filesystem ?? "–", p.Label ?? p.Name ?? "", ByteSize.Format(p.SizeBytes), used, p.TypeName, flags];
                pending = p.Pending is not null;
            }
            else
            {
                cells = [seg.Free!.Logical ? "frei (erweitert)" : "frei", "", "", ByteSize.Format(seg.SizeBytes), "", "Nicht zugeordnet", ""];
            }

            var row = new Button
            {
                Content = TableRow(cells, header: false, pending),
                Padding = new Thickness(0),
                HorizontalAlignment = HorizontalAlignment.Stretch,
                HorizontalContentAlignment = HorizontalAlignment.Stretch,
                Background = new SolidColorBrush(Colors.Transparent),
                BorderThickness = new Thickness(0),
            };
            Register(seg.Partition ?? (object)seg.Free!, disk, row);
            table.Children.Add(row);
        }
        return table;
    }

    private static string Flags(Partition p)
    {
        var flags = new List<string>();
        if (p.IsSystem) flags.Add("System");
        if (p.Active) flags.Add("aktiv");
        if (p.Logical) flags.Add("logisch");
        if (p.GptAttributes is { } a && (a & 0x8000000000000000) != 0) flags.Add("kein Laufwerksbuchst.");
        if (p.GptAttributes is { } b && (b & 0x1) != 0) flags.Add("erforderlich");
        return string.Join(", ", flags);
    }

    // -------------------------------------------------------------- selection

    private void Register(object item, Disk disk, Button control)
    {
        if (!_selectables.TryGetValue(item, out var list))
            _selectables[item] = list = [];
        list.Add(control);
        control.Click += (_, _) =>
        {
            _selected = item;
            _selectedDisk = disk;
            ApplySelection();
            RenderDetails();
            UpdateCommands();
        };
    }

    private void ApplySelection()
    {
        foreach (var (item, controls) in _selectables)
        {
            var selected = ReferenceEquals(item, _selected);
            foreach (var c in controls)
            {
                if (selected)
                {
                    c.BorderBrush = ThemeBrush("AccentFillColorDefaultBrush");
                    c.BorderThickness = new Thickness(2);
                }
                else
                {
                    c.ClearValue(Control.BorderBrushProperty);
                    var isBarFree = item is Region && c.Content is Grid g && g.RowDefinitions.Count > 0;
                    c.BorderThickness = new Thickness(isBarFree ? 1 : 0);
                }
            }
        }
    }

    private void RenderDetails()
    {
        DetailsPanel.Children.Clear();
        DetailsPanel.Children.Add(new TextBlock { Text = "Details", Style = ThemeStyle("SubtitleTextBlockStyle") });

        if (_selectedDisk is null || _selected is null)
        {
            DetailsPanel.Children.Add(new TextBlock
            {
                Text = "Partition oder freien Bereich auswählen.",
                Foreground = ThemeBrush("TextFillColorSecondaryBrush"), TextWrapping = TextWrapping.Wrap,
            });
            return;
        }

        var d = _selectedDisk;
        var rows = new List<(string, string?)> { ("Datenträger", d.Title) };
        switch (_selected)
        {
            case Partition p:
                rows.AddRange(
                [
                    ("Partition", p.Pending == PendingChange.New ? "neu (geplant)" : $"#{p.Number}"),
                    ("Geplante Änderung", PendingText(p)),
                    ("Typ", p.TypeName),
                    ("Typ-ID", p.TypeId),
                    ("Dateisystem", p.Filesystem),
                    ("Bezeichnung", p.Label),
                    ("GPT-Name", p.Name),
                    ("Bereitstellung", p.MountPoints.Count > 0 ? string.Join("\n", p.MountPoints) : null),
                    ("Größe", Exact(p.SizeBytes)),
                    ("Belegt", p.FreeBytes is { } f ? $"{ByteSize.Format(p.SizeBytes - Math.Min(f, p.SizeBytes))} ({p.UsedFraction:P0})" : null),
                    ("Frei", p.FreeBytes is { } f2 ? ByteSize.Format(f2) : null),
                    ("Start", Exact(p.StartBytes)),
                    ("Ende", Exact(p.EndBytes)),
                    ("Ausrichtung", p.StartBytes % MiB == 0 ? "1 MiB ✓" : $"{p.StartBytes % MiB} B Versatz zu 1 MiB"),
                    ("Partitions-GUID", p.UniqueId),
                    ("GPT-Attribute", p.GptAttributes is { } a ? $"0x{a:X16}" : null),
                    ("Merkmale", Flags(p) is { Length: > 0 } fl ? fl : null),
                ]);
                break;
            case Region r:
                rows.AddRange(
                [
                    ("Bereich", r.Logical ? "Frei (innerhalb erweiterter Partition)" : "Nicht zugeordnet"),
                    ("Größe", Exact(r.SizeBytes)),
                    ("Start", Exact(r.StartBytes)),
                    ("Ende", Exact(r.EndBytes)),
                ]);
                break;
        }

        foreach (var (key, value) in rows.Where(r => !string.IsNullOrEmpty(r.Item2)))
        {
            var block = new StackPanel { Spacing = 1 };
            block.Children.Add(new TextBlock
            {
                Text = key, Style = ThemeStyle("CaptionTextBlockStyle"),
                Foreground = ThemeBrush("TextFillColorSecondaryBrush"),
            });
            block.Children.Add(new TextBlock { Text = value, IsTextSelectionEnabled = true, TextWrapping = TextWrapping.Wrap });
            DetailsPanel.Children.Add(block);
        }

        if (d.Number is null)
            DetailsPanel.Children.Add(Hint("Images werden nur angezeigt und nicht verändert."));
        else if (_selected is Region { Logical: true })
            DetailsPanel.Children.Add(Hint("Logische Partitionen anlegen wird noch nicht unterstützt."));
    }

    private static string Exact(ulong bytes) =>
        $"{ByteSize.Format(bytes)}  ({bytes.ToString("N0", CultureInfo.GetCultureInfo("de-DE"))} Bytes)";
}
