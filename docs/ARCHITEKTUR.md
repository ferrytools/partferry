# Architektur

## Überblick

```
┌────────────────────────────────┐   Plan-Datei   ┌──────────────────────────────┐
│ Partferry.App (WinUI 3)        │ ─────────────▶ │ Partferry.Worker (UAC)       │
│ ohne Adminrechte               │ ◀───────────── │ nur während „Anwenden“       │
│ Anzeige, Warteschlange, Vorschau│  Ergebnis     │ Storage Management API       │
└───────────────┬────────────────┘                └──────────────┬───────────────┘
                │ C-ABI (JSON)                                   │ C-ABI
                ▼                                                ▼
        ┌─────────────────────────────────────────────────────────────┐
        │ partferry_engine (Rust)                                     │
        │ Erkennung · GPT/MBR · Planer/Validierung · (später) Journal │
        └─────────────────────────────────────────────────────────────┘
                                   ▲
                                   │ dieselbe Engine, für das Native-Subsystem gebaut
                     ┌─────────────┴─────────────┐
                     │ Boot-Modus (später)       │
                     └───────────────────────────┘
```

**Warum die Engine in Rust:** Worker und Boot-Modus nutzen dieselbe Engine. Der Boot-Modus
läuft als native NT-Anwendung ohne .NET, deshalb liegt die Logik nicht in C#.

**Warum ein Worker statt eines Dienstes:** Ein dauerhaft laufender SYSTEM-Dienst müsste
Anfragen der nicht erhöhten UI annehmen. Die Named Pipe ließe sich dann nicht auf Admins
beschränken (ein nicht erhöhtes Admin-Token besteht keine Admin-ACL), und jeder lokale
Benutzer könnte Partitionen löschen. Der Worker wird nur bei „Anwenden“ per UAC gestartet,
genau wie GParted unter Linux pkexec nutzt.

## Ablauf beim Anwenden

1. Die UI hält eine Warteschlange von Operationen. Nach jeder Änderung simuliert die Engine
   (`pf_plan`) die gesamte Warteschlange auf dem aktuellen Layout, prüft jeden Schritt und
   liefert Vorschau, Warnungen und **Fingerprints** der betroffenen Datenträger.
2. „Anwenden“ schreibt Operationen und Fingerprints in eine Plan-Datei und startet
   `Partferry.Worker.exe --plan … --result …` mit Adminrechten.
3. Der Worker liest das Layout neu ein, lässt die Engine den Plan **erneut prüfen** und
   vergleicht die Fingerprints. Hat sich ein Datenträger seit der Planung verändert,
   bricht er ab, bevor irgendetwas geschieht.
4. Die Schritte laufen über die Windows Storage Management API
   (`MSFT_Disk.Initialize/CreatePartition`, `MSFT_Partition.Resize/GetSupportedSize/DeleteObject`,
   `MSFT_Volume.Format`). Nach jedem Schritt wird das Ergebnis geschrieben, damit die UI
   bei einem Fehler genau weiß, was schon ausgeführt wurde.

### Regeln des Planers (Auszug)

- Die Windows-Systempartition sowie EFI, MSR und Wiederherstellung auf dem Systemdatenträger
  werden weder gelöscht noch formatiert.
- Neue Partitionen nur in freiem Bereich und 1-MiB-ausgerichtet; MBR höchstens 4 primäre,
  GPT höchstens 128 Einträge. GPT-Initialisierung berücksichtigt die 16-MB-MSR-Partition,
  die Windows dabei anlegt.
- FAT32 von 33 MB bis 32 GB (Grenze des Windows-Formatierers), Bezeichnungen je
  Dateisystem, Konflikte bei Laufwerksbuchstaben.
- Vergrößern nur in direkt folgenden freien Platz, Verkleinern nicht unter den belegten
  Platz plus Reserve. Die echte Mindestgröße prüft der Worker per `GetSupportedSize`.

## C-ABI

Alle Funktionen geben einen UTF-8-JSON-String zurück, der mit `pf_free_string` freigegeben wird:

```json
{ "ok": true,  "data": ... }
{ "ok": false, "error": "Meldung" }
```

Panics werden in der Engine abgefangen und als Fehler gemeldet.

| Funktion | Zweck |
|---|---|
| `pf_version()` | Engine-Version |
| `pf_enumerate_disks()` | alle Datenträger mit Partitionen und Volumes |
| `pf_inspect_image(path)` | Partitionstabelle eines Disk-Images |
| `pf_plan(input)` | Warteschlange simulieren und prüfen, Vorschau und Fingerprints |
| `pf_free_string(s)` | Speicher freigeben |

## Datenträger-Erkennung unter Windows

Ohne Adminrechte, nur IOCTLs mit `FILE_ANY_ACCESS`:

- `\\.\PhysicalDriveN` mit Zugriffsmaske 0 öffnen
- `IOCTL_DISK_GET_DRIVE_GEOMETRY_EX`: Größe, Sektorgröße
- `IOCTL_STORAGE_QUERY_PROPERTY`: Modell, Bustyp, Wechselmedium
- `IOCTL_DISK_GET_DRIVE_LAYOUT_EX`: Partitionstabelle (GPT/MBR inkl. logischer Partitionen)
- Volumes über `FindFirstVolumeW` und `IOCTL_STORAGE_GET_DEVICE_NUMBER` den Partitionen zuordnen,
  dazu Dateisystem, Bezeichnung, Laufwerksbuchstaben und freien Platz

Mit Adminrechten wird zusätzlich der Bootsektor von Partitionen ohne Volume gelesen (EFI,
Wiederherstellung, fremde Partitionen), um das Dateisystem zu erkennen.

Der eigene GPT/MBR-Parser (`engine/src/table.rs`) wird für Images, Tests und künftig zur
Prüfung vor und nach jeder Schreiboperation verwendet. Er prüft CRCs, fällt bei defektem
primärem GPT-Header auf den Backup-Header zurück und erkennt 512- und 4096-Byte-Sektoren.

## Was online geht – und was nicht

| Operation | Online | Hinweis |
|---|---|---|
| NTFS verkleinern (auch C:) | ✅ | `FSCTL_SHRINK_VOLUME`; unverschiebbare Dateien (Pagefile, VSS, MFT-Zone) begrenzen |
| NTFS vergrößern (auch C:) | ✅ | `FSCTL_EXTEND_VOLUME`, nur nach rechts in freien Platz |
| Partition anlegen / löschen / formatieren | ✅ | FAT32 > 32 GB mit eigenem Formatter |
| Datenpartition verschieben / kopieren | ✅ | Volume sperren und aushängen, Sektoren kopieren, Tabelle neu schreiben |
| Wiederherstellungspartition verschieben | ✅ | `reagentc /disable`, verschieben, `reagentc /enable` |
| Systempartition nach links vergrößern | ❌ | Startsektor von C: ändert sich → Boot-Modus |
| Volumes mit gesperrten Dateien verschieben | ❌ | Boot-Modus |

## Roadmap

1. **Meilenstein 1 – Anzeige** ✅: Datenträger, Partitionen, freier Platz, Details, Images
2. **Meilenstein 2 – Basisoperationen** ✅: Worker mit Adminrechten, Warteschlange mit Vorschau,
   initialisieren, anlegen, löschen, formatieren (NTFS, FAT32, exFAT), verkleinern, vergrößern;
   End-to-End-Tests gegen VHDX in der CI
3. **Meilenstein 3 – Verschieben**: Datenpartitionen und Wiederherstellungspartition verschieben,
   Journal für Unterbrechungssicherheit, Laufwerksbuchstaben und Bezeichnungen ändern
4. **Meilenstein 4 – Boot-Modus**: native NT-Anwendung über `BootExecute`
5. **Später**: weitere Dateisysteme (ext4 u. a.), MBR↔GPT-Konvertierung, Klonen
