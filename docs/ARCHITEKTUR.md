# Architektur

## Überblick

```
┌──────────────────────────┐      ┌───────────────────────────┐
│ Partferry.App (WinUI 3)  │      │ Partferry-Dienst (ab M2)  │
│ läuft ohne Adminrechte   │─────▶│ läuft als SYSTEM          │
│ Anzeige, Vorschau, Queue │ Pipe │ führt Operationen aus     │
└────────────┬─────────────┘      └─────────────┬─────────────┘
             │ C-ABI (JSON)                     │ C-ABI
             ▼                                  ▼
       ┌───────────────────────────────────────────────┐
       │ partferry_engine (Rust)                       │
       │ GPT/MBR · IOCTLs · Dateisysteme · Journal     │
       └───────────────────────────────────────────────┘
                              ▲
                              │ dieselbe Engine, für das Native-Subsystem gebaut
                ┌─────────────┴─────────────┐
                │ Boot-Modus (später)       │
                │ BootExecute, vor Winlogon │
                └───────────────────────────┘
```

**Warum die Engine in Rust:** Dienst und Boot-Modus nutzen dieselbe Engine. Der Boot-Modus
läuft als native NT-Anwendung ohne .NET, deshalb kann die Logik nicht in C# liegen, wenn sie
nur einmal geschrieben und getestet werden soll.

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
| `pf_free_string(s)` | Speicher freigeben |

## Datenträger-Erkennung unter Windows (Meilenstein 1)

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

1. **Meilenstein 1 – Anzeige** *(dieser Stand)*: Datenträger, Partitionen, freier Platz, Details, Images
2. **Meilenstein 2 – Basisoperationen**: Dienst mit erhöhten Rechten, Operations-Warteschlange mit
   Vorschau, anlegen / löschen / formatieren (NTFS, FAT32, exFAT), verkleinern / vergrößern
3. **Meilenstein 3 – Verschieben**: Datenpartitionen und Wiederherstellungspartition verschieben,
   Journal für Unterbrechungssicherheit, Tests gegen VHDX-Datenträger in der CI
4. **Meilenstein 4 – Boot-Modus**: native NT-Anwendung über `BootExecute`
5. **Später**: weitere Dateisysteme (ext4 u. a.), MBR↔GPT-Konvertierung, Klonen
