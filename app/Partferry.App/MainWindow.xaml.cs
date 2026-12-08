using System.Globalization;
using System.Security.Principal;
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
    private IReadOnlyList<Disk> _disks = [];
    private readonly List<string> _imagePaths = [];
    private readonly List<Disk> _images = [];

    /// <summary>Currently selected partition or free region (reference identity).</summary>
    private object? _selected;
    private Disk? _selectedDisk;
    private readonly Dictionary<object, List<Control>> _selectables = new(ReferenceEqualityComparer.Instance);

    public MainWindow()
    {
        InitializeComponent();
        ExtendsContentIntoTitleBar = true;
        SetTitleBar(AppTitleBar);
        AppWindow.Resize(new Windows.Graphics.SizeInt32(1360, 860));
        Root.ActualThemeChanged += (_, _) => Render();
        BuildLegend();
        _ = LoadAsync();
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
            VersionText.Text = $"v{version} · nur lesend";
            _disks = disks;
            _images.Clear();
            _images.AddRange(images);
            if (!IsElevated())
                ShowMessage(InfoBarSeverity.Informational, "Ohne Administratorrechte",
                    "Die Übersicht ist vollständig. Dateisysteme von Partitionen ohne Laufwerk " +
                    "(z. B. EFI oder Wiederherstellung) werden nur mit Administratorrechten erkannt.");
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

        // Keep the selection across refreshes when the partition still exists.
        _selected = FindEquivalent(_selected);
        Render();
    }

    private object? FindEquivalent(object? old)
    {
        foreach (var disk in _disks.Concat(_images))
        {
            switch (old)
            {
                case Partition p when _selectedDisk?.Path == disk.Path:
                    var np = disk.Partitions.FirstOrDefault(x => x.Number == p.Number && x.StartBytes == p.StartBytes);
                    if (np is not null) { _selectedDisk = disk; return np; }
                    break;
                case Region r when _selectedDisk?.Path == disk.Path:
                    var nr = disk.Unallocated.FirstOrDefault(x => x.StartBytes == r.StartBytes);
                    if (nr is not null) { _selectedDisk = disk; return nr; }
                    break;
            }
        }
        _selectedDisk = null;
        return null;
    }

    private static bool IsElevated()
    {
        using var identity = WindowsIdentity.GetCurrent();
        return new WindowsPrincipal(identity).IsInRole(WindowsBuiltInRole.Administrator);
    }

    private void ShowMessage(InfoBarSeverity severity, string title, string message)
    {
        MessageBar.Severity = severity;
        MessageBar.Title = title;
        MessageBar.Message = message;
        MessageBar.IsOpen = true;
    }

    private async void Refresh_Click(object sender, RoutedEventArgs e) => await LoadAsync();

    private async void OpenImage_Click(object sender, RoutedEventArgs e)
    {
        var picker = new FileOpenPicker { SuggestedStartLocation = PickerLocationId.DocumentsLibrary };
        picker.FileTypeFilter.Add(".img");
        picker.FileTypeFilter.Add(".bin");
        picker.FileTypeFilter.Add(".raw");
        picker.FileTypeFilter.Add("*");
        WinRT.Interop.InitializeWithWindow.Initialize(picker, WinRT.Interop.WindowNative.GetWindowHandle(this));
        var file = await picker.PickSingleFileAsync();
        if (file is null || _imagePaths.Contains(file.Path))
            return;
        _imagePaths.Add(file.Path);
        await LoadAsync();
    }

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
        foreach (var disk in _disks.Concat(_images))
            DiskPanel.Children.Add(BuildDiskCard(disk));
        ApplySelection();
        RenderDetails();

        var partitions = _disks.Sum(d => d.Partitions.Count(p => p.Role != PartitionRole.Extended));
        StatusText.Text = $"{_disks.Count} Datenträger · {partitions} Partitionen" +
                          (_images.Count > 0 ? $" · {_images.Count} Image(s)" : "") +
                          " · Meilenstein 1: nur Anzeige, keine Änderungen";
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

        // Header
        var header = new StackPanel { Orientation = Orientation.Horizontal, Spacing = 10 };
        header.Children.Add(new FontIcon { Glyph = disk.Removable ? "" : "", FontSize = 18 });
        header.Children.Add(new TextBlock { Text = disk.Title, Style = ThemeStyle("SubtitleTextBlockStyle") });
        if (disk.IsSystemDisk)
            header.Children.Add(Badge("System"));
        if (disk.Number is null)
            header.Children.Add(Badge("Image"));
        stack.Children.Add(header);

        var facts = new[]
        {
            disk.Model, disk.BusType, ByteSize.Format(disk.SizeBytes),
            disk.Style.ToString().ToUpperInvariant(), $"{disk.SectorSize} B/Sektor",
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
            var stripe = new Rectangle { Fill = new SolidColorBrush(color) };
            content.Children.Add(stripe);

            // Used space shading, like GParted.
            if (p.UsedFraction is { } used)
            {
                var usage = new Grid();
                usage.ColumnDefinitions.Add(new ColumnDefinition { Width = new GridLength(Math.Max(used, 0.001), GridUnitType.Star) });
                usage.ColumnDefinitions.Add(new ColumnDefinition { Width = new GridLength(Math.Max(1 - used, 0.001), GridUnitType.Star) });
                var fill = new Rectangle { Fill = new SolidColorBrush(color) { Opacity = 0.22 } };
                usage.Children.Add(fill);
                Grid.SetRow(usage, 1);
                content.Children.Add(usage);
            }
            caption = p.Caption;
            subtitle = $"{ByteSize.Format(p.SizeBytes)} {p.Filesystem}".Trim();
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

    private static Grid TableRow(IEnumerable<string> cells, bool header)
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
            if (seg.Partition is { } p)
            {
                var name = p.MountPoints.FirstOrDefault() is { } mp ? $"#{p.Number}  {mp}" : $"#{p.Number}";
                var used = p.FreeBytes is { } free ? ByteSize.Format(p.SizeBytes - Math.Min(free, p.SizeBytes)) : "–";
                cells = [name, p.Filesystem ?? "–", p.Label ?? p.Name ?? "", ByteSize.Format(p.SizeBytes), used, p.TypeName, Flags(p)];
            }
            else
            {
                cells = [seg.Free!.Logical ? "frei (erweitert)" : "frei", "", "", ByteSize.Format(seg.SizeBytes), "", "Nicht zugeordnet", ""];
            }

            var row = new Button
            {
                Content = TableRow(cells, header: false),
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
                    ("Partition", $"#{p.Number}"),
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
                    ("Ausrichtung", p.StartBytes % (1UL << 20) == 0 ? "1 MiB ✓" : $"{p.StartBytes % (1UL << 20)} B Versatz zu 1 MiB"),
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

        if (_selected is Region)
            DetailsPanel.Children.Add(new InfoBar
            {
                IsOpen = true, IsClosable = false, Severity = InfoBarSeverity.Informational,
                Message = "Neue Partitionen anlegen kommt mit Meilenstein 2.",
            });
    }

    private static string Exact(ulong bytes) =>
        $"{ByteSize.Format(bytes)}  ({bytes.ToString("N0", CultureInfo.GetCultureInfo("de-DE"))} Bytes)";
}
