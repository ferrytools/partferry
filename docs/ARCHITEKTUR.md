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
| `pf_move(input)` | Partition verschieben (Adminrechte, blockiert bis fertig) |
| `pf_resume(path)` | unterbrochene Verschiebung fortsetzen |
| `pf_format_fat32(input)` | FAT32 mit eigenem Formatierer (für Partitionen über 32 GB) |
| `pf_copy(input)` | Inhalt einer Partition sektorweise in eine neue Partition kopieren |
| `pf_journal(path)` | Journal lesen (Fortschritt, Fortsetzen-Hinweis; ohne Adminrechte) |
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

## Verschieben (Meilenstein 3)

Partitionen werden absturzsicher verschoben (`engine/src/mover.rs`, `engine/src/windows_move.rs`):

1. Volume sperren und aushängen; sind Dateien geöffnet, Abbruch ohne Änderung.
2. Journal `%ProgramData%\Partferry\move-journal.json` schreiben, dann den Partitionstyp auf
   eine eigene Kennung „Verschiebung läuft“ setzen (GPT `7A3D9F51-6C2E-4B8A-9E1D-50415254464D`,
   MBR `0x7F`). Windows hängt die Partition dann weder während der Verschiebung noch nach einem
   Absturz ein; auch chkdsk lässt sie in Ruhe.
3. Kopieren mit drei Regeln, die ein Fortsetzen nach einem Stromausfall an jeder Stelle sicher
   machen:
   - **Richtung:** nach vorne von vorn nach hinten kopieren, nach hinten von hinten nach vorn;
   - **Blockgröße ≤ Verschiebestrecke:** ein halb geschriebener Block zerstört nie seine eigene Quelle;
   - **Checkpoint-Abstand ≤ Verschiebestrecke:** alle seit dem letzten Checkpoint wiederholten
     Blöcke haben noch intakte Quelldaten.
   Das Journal wird erst nach dem Flush der Daten aktualisiert (atomar per Umbenennen).
4. Bootsektor-Feld „Hidden Sectors“ (NTFS, FAT32, jeweils inkl. Sicherungskopie) anpassen,
   Tabelle mit neuer Position und ursprünglichem Typ schreiben, Journal löschen.
5. Der Worker stellt Laufwerksbuchstaben wieder her. Bei der Wiederherstellungspartition des
   Systemlaufwerks wird WinRE vorher mit `reagentc /disable` deaktiviert und danach wieder aktiviert.

Die Unit-Tests simulieren Abstürze an jeder Blockgrenze, mit und ohne halb geschriebenen Block;
jede der drei Regeln einzeln verletzt lässt sie fehlschlagen. Die CI verschiebt auf einer VHDX
echte Daten (mit Prüfsummen und chkdsk), einmal mit simuliertem Absturz und Fortsetzen.

## Boot-Modus (experimentell, Meilenstein 4)

Die laufende Windows-Partition lässt sich nicht im Betrieb verschieben – etwa um C: nach links in
freien Platz zu vergrößern. Dafür startet Partferry einmalig eine eigene Umgebung:

1. Der Worker kopiert das lokale **WinRE-Abbild** (`reagentc /info`), baut `pfboot.exe` mit DISM
   ein (`winpeshl.ini` startet pfboot statt der Wiederherstellungsoberfläche) und legt das
   Abbild samt `boot.sdi` unter `%ProgramData%\Partferry\boot` ab.
2. Er legt einen BCD-Eintrag für den Start aus einer **RAM-Disk** an und aktiviert ihn nur per
   `bcdedit /bootsequence` (einmalig). Geht vor dem eigentlichen Verschieben etwas schief, startet
   der Rechner danach wieder ganz normal Windows. Ist BitLocker aktiv, wird der Schutz für zwei
   Neustarts ausgesetzt.
3. `pfboot` liest den Boot-Plan, ordnet Datenträger über ihre GPT-Kennung zu (Nummern können sich
   in WinPE ändern) und verschiebt mit derselben Engine wie im Betrieb. Das Journal liegt auf der
   EFI-Systempartition, die nie verschoben wird. Solange eine Verschiebung läuft, macht sich
   pfboot zum BCD-Standard – nach einem Stromausfall wird also fortgesetzt statt ein halb
   verschobenes Windows zu starten.
4. Danach wird Windows wieder Standard, die Partferry-Einträge werden entfernt, das Ergebnis
   gespeichert und neu gestartet. Partferry zeigt das Ergebnis an, räumt auf und plant die
   übrigen Operationen (z. B. „C: vergrößern“) erneut zur Bestätigung ein.

Grenzen: nur UEFI/GPT; nur „Verschieben“ im Boot-Modus; ein zusammenhängender Block von Schritten
mit Neustart pro Durchgang (normale Schritte davor laufen sofort, die danach nach dem Neustart). Die CI testet pfboot im Testmodus gegen eine VHDX und baut WinRE-Abbild
und BCD-Eintrag zur Probe (falls der Runner WinRE hat) – einen echten Neustart kann sie nicht
testen. **Vor dem Einsatz auf echter Hardware in einer VM testen.**

## Was online geht – und was nicht

| Operation | Online | Hinweis |
|---|---|---|
| NTFS verkleinern (auch C:) | ✅ | `FSCTL_SHRINK_VOLUME`; unverschiebbare Dateien (Pagefile, VSS, MFT-Zone) begrenzen |
| NTFS vergrößern (auch C:) | ✅ | `FSCTL_EXTEND_VOLUME`, nur nach rechts in freien Platz |
| Partition anlegen / löschen / formatieren | ✅ | FAT32 > 32 GB mit eigenem Formatter |
| Datenpartition verschieben | ✅ | siehe oben |
| Partition kopieren | ✅ | Quelle wird gesperrt, Ziel-Partition per Storage API angelegt, Inhalt sektorweise kopiert |
| FAT32 über 32 GB | ✅ | eigener Formatierer bis 2 TB (`engine/src/fat32.rs`, gegen `fsck.fat` und `chkdsk` getestet) |
| Bezeichnung / Laufwerksbuchstabe ändern | ✅ | `SetVolumeLabelW`, `MSFT_Partition.Add/RemoveAccessPath` |
| Wiederherstellungspartition verschieben | ✅ | `reagentc /disable`, verschieben, `reagentc /enable` |
| Systempartition nach links vergrößern | ⚠️ | experimenteller Boot-Modus: C: nach links verschieben, danach online vergrößern |
| Volumes mit gesperrten Dateien verschieben | ❌ | Boot-Modus |

## Roadmap

1. **Meilenstein 1 – Anzeige** ✅: Datenträger, Partitionen, freier Platz, Details, Images
2. **Meilenstein 2 – Basisoperationen** ✅: Worker mit Adminrechten, Warteschlange mit Vorschau,
   initialisieren, anlegen, löschen, formatieren (NTFS, FAT32, exFAT), verkleinern, vergrößern;
   End-to-End-Tests gegen VHDX in der CI
3. **Meilenstein 3 – Verschieben** ✅: Datenpartitionen und Wiederherstellungspartition verschieben,
   Journal mit Fortsetzen nach Unterbrechung
4. **Meilenstein 4 – Boot-Modus** ⚠️ experimentell: WinRE-RAM-Disk mit pfboot (statt nativer
   `BootExecute`-Anwendung, weil dort die volle Engine samt Journal läuft)
5. **Später**: logische MBR-Partitionen, weitere Dateisysteme (ext4 u. a.),
   MBR↔GPT-Konvertierung, Klonen ganzer Datenträger
