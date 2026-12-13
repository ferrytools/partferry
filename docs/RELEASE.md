# Release erstellen

**Am einfachsten auf GitHub:** *Actions → Release → Run workflow* (Branch `main`), bei
**tag** die neue Version eintragen, z. B. `v1.0.1`, und starten. Der Workflow

1. setzt die Versionsnummer (Engine, App, Worker, Installer),
2. baut Engine, App und Worker **self-contained** für x64 – auf dem Zielrechner muss kein .NET
   installiert sein,
3. signiert alle Programmdateien und den Installer mit **Azure Artifact Signing**,
4. erstellt Installer (Inno Setup), portables ZIP und `SHA256SUMS.txt`,
5. legt erst dann den **Tag** an und erstellt einen **Release-Entwurf** mit allen Dateien.

Den Entwurf auf GitHub prüfen und veröffentlichen – fertig. Schlägt ein Schritt fehl (z. B. das
Signing), entsteht weder Tag noch Release, und der Lauf kann einfach wiederholt werden.

Alternativ startet auch ein lokal gepushter Tag den Workflow:

```powershell
git tag -a v1.0.1 -m "Partferry 1.0.1"
git push origin v1.0.1
```

## Release nachträglich bauen

*Run workflow* mit einem **bereits vorhandenen** Tag (z. B. `v1.0.0`) baut genau diesen Stand
neu, signiert ihn und hängt die Dateien an das bestehende Release an.

Ohne Tag baut der Workflow nur ein Testpaket (Artefakt); bei Pull Requests mit Änderungen an
Installer, App oder Workflow passiert das automatisch.

## Code-Signing einrichten (einmalig)

Voraussetzung: ein Azure-Artifact-Signing-Konto mit Zertifikatprofil (Public Trust).

Der Release-Job läuft in der GitHub-Umgebung **`release`** (wird beim ersten Lauf automatisch
angelegt). Dadurch meldet sich GitHub bei Azure immer mit derselben Kennung an – **eine**
Verbundanmeldeinformation genügt für alle Tags, Pull Requests und manuellen Läufe.

1. **App-Registrierung** in Entra ID anlegen (z. B. „partferry-release“).
2. Unter *Zertifikate & Geheimnisse → Verbundanmeldeinformationen* hinzufügen:
   - Szenario **Anderer Aussteller**
   - Aussteller `https://token.actions.githubusercontent.com`
   - Typ **Explizite Betreffzuordnung**, Wert
     `repo:ferrytools@356587010/partferry@1488057142:environment:release`
     (GitHub verwendet für dieses Repository Kennungen mit IDs; die Vorlage „GitHub Actions“
     im Portal erzeugt das Namensformat und passt deshalb nicht.)
   - Zielgruppe `api://AzureADTokenExchange`
3. Der App-Registrierung auf dem Zertifikatprofil die Rolle
   **„Artifact Signing Certificate Profile Signer“** zuweisen.
4. In GitHub unter *Settings → Secrets and variables → Actions* eintragen:

   | Art | Name | Wert |
   |---|---|---|
   | Secret | `AZURE_CLIENT_ID` | Anwendungs-ID der App-Registrierung |
   | Secret | `AZURE_TENANT_ID` | Verzeichnis-ID |
   | Secret | `AZURE_SUBSCRIPTION_ID` | Abonnement des Signing-Kontos |
   | Variable | `ARTIFACT_SIGNING_ENDPOINT` | z. B. `https://weu.codesigning.azure.net/` (Region des Kontos) |
   | Variable | `ARTIFACT_SIGNING_ACCOUNT` | Name des Signing-Kontos |
   | Variable | `ARTIFACT_SIGNING_PROFILE` | Name des Zertifikatprofils |

Optional lässt sich die Umgebung `release` unter *Settings → Environments* absichern, z. B. mit
einer Freigabe durch dich vor jedem Signieren.

Schlägt das Signing bei einem Release fehl, bricht der Lauf ab – es entsteht nie ein unsigniertes
Release. Bei Testpaketen (Pull Requests, manuelle Läufe ohne Tag) wird dann unsigniert weitergebaut.
