<img src="app/Partferry.App/Assets/partferry-256.png" alt="Partferry-Logo" width="96" align="right">

# Partferry

**Ein Partitionsmanager für Windows wie GParted, der im laufenden Betrieb arbeitet.**
*A GParted-like partition manager for Windows that works on the running system.*

Partferry ist Teil der [ferrytools](https://github.com/ferrytools) und Open Source (GPL-3.0).

Partferry kann Datenträger initialisieren und Partitionen anlegen, löschen, formatieren,
kopieren, in der Größe ändern und absturzsicher verschieben – mit Vorschau wie bei GParted.

> ⚠️ Partitionsänderungen können Daten kosten. **Vor jeder Änderung ein Backup anlegen.**
> Der **Boot-Modus** (Windows-Partition verschieben) ist **experimentell** und sollte zuerst in
> einer virtuellen Maschine getestet werden.

## Ziele

- Native, moderne Oberfläche (WinUI 3, Fluent, Hell/Dunkel)
- Alles, was Windows online erlaubt, **ohne Neustart**: Partitionen verkleinern,
  vergrößern, anlegen, löschen und formatieren, Datenpartitionen verschieben,
  die Wiederherstellungspartition aus dem Weg räumen
- Wie bei GParted: Operationen erst sammeln, als Vorschau anzeigen, dann anwenden
- Unterbrechungssicheres Verschieben mit Journal
- Später: Boot-Modus für Operationen, die online nicht möglich sind (z. B. C: nach links vergrößern)

## Aufbau

| Ordner | Inhalt |
|---|---|
| `engine/` | Rust-Engine: GPT/MBR, Windows-IOCTLs, Dateisystem-Erkennung, C-ABI (`partferry_engine.dll`), CLI `pfcli` |
| `app/Partferry.Core/` | .NET-Anbindung an die Engine und Datenmodell |
| `app/Partferry.App/` | WinUI-3-Oberfläche (läuft ohne Adminrechte) |
| `app/Partferry.Worker/` | Helfer mit Adminrechten, führt geplante Operationen aus |
| `app/Partferry.Core.Tests/` | Tests für Modell und JSON-Schnittstelle |
| `tests/` | End-to-End-Test gegen eine temporäre VHDX |
| `docs/` | Architektur und Roadmap |

Details: [docs/ARCHITEKTUR.md](docs/ARCHITEKTUR.md)

## Bauen

Voraussetzungen: Windows 10/11 x64, [Rust](https://rustup.rs) (stable, MSVC), .NET 10 SDK,
optional Visual Studio 2022 17.14+ / 2026 mit dem Workload „WinUI-Anwendungsentwicklung“.

```powershell
# Engine
cd engine
cargo test
cargo build --release

# Nur die Engine ausprobieren
.\target\release\pfcli.exe list

# App (kopiert partferry_engine.dll automatisch mit)
cd ..
dotnet build app/Partferry.App/Partferry.App.csproj -c Release -p:Platform=x64
```

Die Engine-Tests laufen auch unter Linux (`cargo test`), dort mit Images statt echter Datenträger.

End-to-End-Test (PowerShell als Administrator, legt eine temporäre VHDX an und ändert nur diese):

```powershell
dotnet build app/Partferry.Worker/Partferry.Worker.csproj -c Release
./tests/vhdx-integration.ps1 `
  -Worker app/Partferry.Worker/bin/Release/net10.0-windows10.0.19041.0/win-x64/Partferry.Worker.exe `
  -Pfcli engine/target/release/pfcli.exe
```

## Installation

Fertige Installer und portable ZIP-Archive gibt es unter
[Releases](https://github.com/ferrytools/partferry/releases). Wie ein Release entsteht und wie das
Code-Signing eingerichtet wird, steht in [docs/RELEASE.md](docs/RELEASE.md).

## Sicherheit

Partferry wird mit Partitionstabellen arbeiten. Bis eine Version als stabil markiert ist:
nur auf Testsystemen oder virtuellen Datenträgern (VHDX) verwenden und immer ein Backup haben.

## Lizenz

GPL-3.0, siehe [LICENSE](LICENSE).
