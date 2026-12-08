<#
.SYNOPSIS
  End-to-end test of the Partferry worker against a temporary VHDX.
  Needs administrator rights. Never touches any other disk: every operation
  targets the disk number of the freshly attached VHDX only.

.EXAMPLE
  ./tests/vhdx-integration.ps1 -Worker app/Partferry.Worker/bin/Release/.../Partferry.Worker.exe -Pfcli engine/target/release/pfcli.exe
#>
param(
    [Parameter(Mandatory)] [string] $Worker,
    [Parameter(Mandatory)] [string] $Pfcli
)
$ErrorActionPreference = 'Stop'
$Worker = (Resolve-Path $Worker).Path
$Pfcli = (Resolve-Path $Pfcli).Path
$work = Join-Path ([IO.Path]::GetTempPath()) "partferry-it-$PID"
New-Item -ItemType Directory -Path $work | Out-Null
$vhd = Join-Path $work 'test.vhdx'
$MiB = 1MB

function Invoke-Diskpart([string[]] $lines) {
    $script = Join-Path $work 'diskpart.txt'
    $lines | Set-Content -Path $script -Encoding ascii
    diskpart /s $script | Out-Host
    if ($LASTEXITCODE -ne 0) { throw "diskpart failed ($LASTEXITCODE)" }
}

function Get-TestDisk {
    $all = & $Pfcli list --json | ConvertFrom-Json
    $d = $all | Where-Object { $_.number -eq $script:diskNumber }
    if (-not $d) { throw "Testdatenträger $script:diskNumber nicht gefunden" }
    return $d
}

# Builds the plan exactly like the UI does: validate with the engine, keep the fingerprints.
function Invoke-Plan([object[]] $ops, [switch] $ExpectFailure, [string] $ReusePlan) {
    $opsFile = Join-Path $work 'ops.json'
    ConvertTo-Json -InputObject @($ops) -Depth 5 | Set-Content $opsFile -Encoding utf8
    $planFile = Join-Path $work "plan-$([guid]::NewGuid()).json"
    if ($ReusePlan) {
        $planFile = $ReusePlan
    } else {
        $planOut = & $Pfcli plan $opsFile | ConvertFrom-Json
        if ($planOut.error) { throw "Plan ungültig: $($planOut.error.message)" }
        $planOut.steps | ForEach-Object { Write-Host "  - $($_.description)" }
        @{ operations = @($ops); fingerprints = $planOut.fingerprints } |
            ConvertTo-Json -Depth 5 | Set-Content $planFile -Encoding utf8
    }
    $resultFile = Join-Path $work 'result.json'
    & $Worker --plan $planFile --result $resultFile | Out-Host
    $exit = $LASTEXITCODE
    $result = Get-Content $resultFile -Raw | ConvertFrom-Json
    if ($ExpectFailure) {
        if ($exit -eq 0 -or $result.ok) { throw 'Worker hätte fehlschlagen müssen' }
        return $result
    }
    if ($exit -ne 0 -or -not $result.ok) { throw "Worker fehlgeschlagen: $($result.error)" }
    return $planFile
}

function Get-DataPartitions {
    @((Get-TestDisk).partitions | Where-Object { $_.role -eq 'data' } | Sort-Object { [uint64]$_.startBytes })
}

function Get-Letter($partition) {
    $mp = @($partition.mountPoints | Where-Object { $_ -match '^[A-Z]:\\$' })
    if ($mp.Count -eq 0) { return $null }
    return $mp[0]
}

function Get-Hashes([string] $root) {
    Get-ChildItem $root -File | Sort-Object Name | ForEach-Object { "$($_.Name)=$((Get-FileHash $_.FullName -Algorithm SHA256).Hash)" }
}

function Assert-VolumeHealthy([string] $letter) {
    $state = Repair-Volume -DriveLetter $letter[0] -Scan
    Assert ($state -eq 'NoErrorsFound') "chkdsk-Scan auf $letter ohne Fehler ($state)"
}

function Assert($condition, [string] $message) {
    if (-not $condition) { throw "Assertion failed: $message" }
    Write-Host "  ok: $message" -ForegroundColor Green
}

try {
    Write-Host '== VHDX anlegen'
    Invoke-Diskpart @("create vdisk file=`"$vhd`" maximum=2048 type=expandable", "select vdisk file=`"$vhd`"", 'attach vdisk')
    $script:diskNumber = (Get-DiskImage -ImagePath $vhd | Get-Disk).Number
    Write-Host "  Testdatenträger: $script:diskNumber"
    $d = Get-TestDisk
    Write-Host ($d | ConvertTo-Json -Depth 4)
    Assert ($d.style -eq 'raw') "neuer Datenträger ist RAW (gemeldet: $($d.style))"

    Write-Host '== 1. Initialisieren'
    Invoke-Plan @(@{ op = 'initialize'; disk = $diskNumber; style = 'gpt' }) | Out-Null
    $d = Get-TestDisk
    Assert ($d.style -eq 'gpt') 'GPT initialisiert'
    $start = [uint64]$d.unallocated[0].startBytes

    Write-Host '== 2. Drei Partitionen anlegen'
    $ops = @(
        @{ op = 'create'; disk = $diskNumber; startBytes = $start; sizeBytes = 512 * $MiB; filesystem = 'NTFS'; label = 'Daten'; driveLetter = 'none' },
        @{ op = 'create'; disk = $diskNumber; startBytes = $start + 512 * $MiB; sizeBytes = 256 * $MiB; filesystem = 'exFAT'; label = 'TAUSCH'; driveLetter = 'none' },
        @{ op = 'create'; disk = $diskNumber; startBytes = $start + 768 * $MiB; sizeBytes = 200 * $MiB; filesystem = 'FAT32'; label = 'BOOT'; driveLetter = 'none' }
    )
    $stalePlan = Invoke-Plan $ops
    $d = Get-TestDisk
    $data = @($d.partitions | Where-Object { $_.role -eq 'data' } | Sort-Object startBytes)
    Assert ($data.Count -eq 3) 'drei Datenpartitionen'
    Assert (($data | ForEach-Object filesystem) -join ',' -eq 'NTFS,exFAT,FAT32') 'Dateisysteme NTFS, exFAT, FAT32'
    Assert ($data[0].label -eq 'Daten' -and $data[2].label -eq 'BOOT') 'Bezeichnungen gesetzt'

    Write-Host '== 3. Veralteter Plan wird abgelehnt'
    $r = Invoke-Plan $ops -ExpectFailure -ReusePlan $stalePlan
    Assert ($r.error -match 'nicht mehr gültig|geändert') "Abbruch: $($r.error)"
    Assert (@((Get-TestDisk).partitions | Where-Object { $_.role -eq 'data' }).Count -eq 3) 'nichts verändert'

    Write-Host '== 4. Löschen, verkleinern, vergrößern, formatieren'
    $ops = @(
        @{ op = 'delete'; disk = $diskNumber; startBytes = [uint64]$data[1].startBytes },
        @{ op = 'resize'; disk = $diskNumber; startBytes = [uint64]$data[0].startBytes; newSizeBytes = 300 * $MiB },
        @{ op = 'resize'; disk = $diskNumber; startBytes = [uint64]$data[0].startBytes; newSizeBytes = 700 * $MiB },
        @{ op = 'format'; disk = $diskNumber; startBytes = [uint64]$data[2].startBytes; filesystem = 'exFAT'; label = 'NEU' }
    )
    Invoke-Plan $ops | Out-Null
    $d = Get-TestDisk
    $data = @($d.partitions | Where-Object { $_.role -eq 'data' } | Sort-Object startBytes)
    Assert ($data.Count -eq 2) 'exFAT-Partition gelöscht'
    Assert ([uint64]$data[0].sizeBytes -eq 700 * $MiB) 'NTFS auf 700 MB vergrößert'
    Assert ($data[1].filesystem -eq 'exFAT' -and $data[1].label -eq 'NEU') 'FAT32 als exFAT neu formatiert'

    Write-Host '== 5. Ungültige Operation wird vom Planer abgelehnt'
    $opsFile = Join-Path $work 'bad.json'
    ConvertTo-Json -InputObject @(@{ op = 'resize'; disk = $diskNumber; startBytes = [uint64]$data[0].startBytes; newSizeBytes = 2000 * $MiB }) |
        Set-Content $opsFile -Encoding utf8
    & $Pfcli plan $opsFile | Out-Null
    Assert ($LASTEXITCODE -eq 1) 'Vergrößern über das Ende hinaus abgelehnt'

    Write-Host '== 6. Testdaten für das Verschieben vorbereiten'
    $data = Get-DataPartitions
    $ops = @($data | ForEach-Object { @{ op = 'delete'; disk = $diskNumber; startBytes = [uint64]$_.startBytes } })
    $ops += @{ op = 'create'; disk = $diskNumber; startBytes = $start; sizeBytes = 100 * $MiB; filesystem = 'NTFS'; driveLetter = 'none' }
    $ops += @{ op = 'create'; disk = $diskNumber; startBytes = $start + 100 * $MiB; sizeBytes = 400 * $MiB; filesystem = 'NTFS'; label = 'VERSCHIEBEN'; driveLetter = 'auto' }
    Invoke-Plan $ops | Out-Null
    $b = (Get-DataPartitions)[1]
    $letter = Get-Letter $b
    Assert ($null -ne $letter) "Partition B hat Laufwerksbuchstaben $letter"
    $buffer = New-Object byte[] (40MB)
    foreach ($i in 1..4) {
        [System.Security.Cryptography.RandomNumberGenerator]::Fill($buffer)
        [IO.File]::WriteAllBytes((Join-Path $letter "daten$i.bin"), $buffer)
    }
    Set-Content -Path (Join-Path $letter 'notiz.txt') -Value 'Erfundene Testdatei für Partferry'
    $hashes = Get-Hashes $letter
    Assert ($hashes.Count -eq 5) 'Testdateien geschrieben'

    Write-Host '== 7. Nach vorne verschieben (überlappend)'
    $a = (Get-DataPartitions)[0]
    Invoke-Plan @(
        @{ op = 'delete'; disk = $diskNumber; startBytes = [uint64]$a.startBytes },
        @{ op = 'move'; disk = $diskNumber; startBytes = [uint64]$b.startBytes; newStartBytes = $start }
    ) | Out-Null
    $b = (Get-DataPartitions)[0]
    Assert ([uint64]$b.startBytes -eq $start) 'Partition B beginnt jetzt am Anfang'
    Assert ((Get-Letter $b) -eq $letter) "Laufwerksbuchstabe $letter beibehalten"
    Assert (((Get-Hashes $letter) -join ';') -eq ($hashes -join ';')) 'Prüfsummen unverändert'
    Assert-VolumeHealthy $letter

    Write-Host '== 8. Nach hinten verschieben mit simuliertem Absturz und Fortsetzen'
    # 300 MB shift < 400 MB size: source and destination overlap during the crash.
    $target = $start + 300 * $MiB
    $env:PARTFERRY_TEST_MODE = '1'
    $env:PARTFERRY_TEST_CRASH_AFTER = "$(150 * $MiB)"
    try {
        $opsFile = Join-Path $work 'ops.json'
        ConvertTo-Json -InputObject @(@{ op = 'move'; disk = $diskNumber; startBytes = $start; newStartBytes = $target }) |
            Set-Content $opsFile -Encoding utf8
        $planOut = & $Pfcli plan $opsFile | ConvertFrom-Json
        $planFile = Join-Path $work 'crash-plan.json'
        @{ operations = @(@{ op = 'move'; disk = $diskNumber; startBytes = $start; newStartBytes = $target }); fingerprints = $planOut.fingerprints } |
            ConvertTo-Json -Depth 5 | Set-Content $planFile -Encoding utf8
        & $Worker --plan $planFile --result (Join-Path $work 'crash-result.json') | Out-Host
        Assert ($LASTEXITCODE -eq 99) "Worker simuliert Absturz (Code $LASTEXITCODE)"
    }
    finally {
        Remove-Item Env:PARTFERRY_TEST_MODE, Env:PARTFERRY_TEST_CRASH_AFTER -ErrorAction SilentlyContinue
    }
    $journalPath = Join-Path $env:ProgramData 'Partferry\move-journal.json'
    Assert (Test-Path $journalPath) 'Journal nach Absturz vorhanden'
    $hidden = @((Get-TestDisk).partitions | Where-Object { $_.typeName -like 'Partferry*' })
    Assert ($hidden.Count -eq 1 -and $hidden[0].mountPoints.Count -eq 0) 'Partition während der Unterbrechung ausgeblendet'

    $plain = Invoke-Plan @(@{ op = 'delete'; disk = $diskNumber; startBytes = $start }) -ExpectFailure -ReusePlan $planFile
    Assert ($plain.error -match 'unterbrochene') 'Neue Pläne werden bis zum Fortsetzen abgelehnt'

    & $Worker --resume --result (Join-Path $work 'resume.json') | Out-Host
    Assert ($LASTEXITCODE -eq 0) 'Fortsetzen erfolgreich'
    Assert (-not (Test-Path $journalPath)) 'Journal entfernt'
    $b = (Get-DataPartitions)[0]
    Assert ([uint64]$b.startBytes -eq $target) 'Partition B an der Zielposition'
    Assert ((Get-Letter $b) -eq $letter) "Laufwerksbuchstabe $letter beibehalten"
    Assert (((Get-Hashes $letter) -join ';') -eq ($hashes -join ';')) 'Prüfsummen nach Absturz und Fortsetzen unverändert'
    Assert-VolumeHealthy $letter

    Write-Host '== 9. Fortsetzen ohne Journal'
    & $Worker --resume --result (Join-Path $work 'resume2.json') | Out-Host
    Assert ($LASTEXITCODE -eq 0) 'Fortsetzen ohne Journal ist harmlos'

    Write-Host 'Alle Integrationstests bestanden.' -ForegroundColor Green
}
finally {
    try { Invoke-Diskpart @("select vdisk file=`"$vhd`"", 'detach vdisk') } catch { Write-Warning $_ }
    Remove-Item -Recurse -Force $work -ErrorAction SilentlyContinue
}
