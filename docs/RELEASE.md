# Release erstellen

Ein Release entsteht automatisch, sobald ein Tag `vX.Y.Z` gepusht wird
(`.github/workflows/release.yml`):

1. Engine (`cargo build --release`), App und Worker werden **self-contained** für x64 gebaut –
   auf dem Zielrechner muss kein .NET installiert sein.
2. Programmdateien werden mit **Azure Artifact Signing** signiert (nur wenn eingerichtet, siehe unten).
3. Installer mit Inno Setup (`installer/partferry.iss`), ebenfalls signiert, plus portable ZIP
   und `SHA256SUMS.txt`.
4. Ein **Entwurf** des GitHub-Releases wird angelegt. Er wird erst sichtbar, wenn er auf GitHub
   veröffentlicht wird.

```powershell
# Versionsnummern in engine/Cargo.toml und den .csproj-Dateien vorher anpassen
git tag v0.4.0
git push origin v0.4.0
```

Ohne Tag baut der Workflow nur die Pakete und lädt sie als Artefakt hoch: bei Pull Requests
(mit Änderungen an Installer, App oder Workflow) signiert, bei manuellem Start unsigniert –
die Verbundanmeldeinformationen in Azure gelten nur für Tags und Pull Requests.

## Release nachträglich bauen

Ist ein Release-Lauf fehlgeschlagen (z. B. weil das Signing noch nicht eingerichtet war):
*Actions → Release → Run workflow*, bei **tag** den vorhandenen Tag eintragen (z. B. `v1.0.0`).
Der Lauf baut genau diesen Stand, signiert ihn und hängt die Dateien an das bestehende Release
an. Der Tag muss dafür nicht neu gesetzt werden.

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
