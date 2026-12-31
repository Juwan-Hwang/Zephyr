# Read the MSI database without installing or running custom actions. Cabinet
# members use File keys, not the target names shown in the install directory.
param([Parameter(Mandatory)][string]$Package, [Parameter(Mandatory)][string]$ExpectedHash)
$ErrorActionPreference = 'Stop'
$installer = New-Object -ComObject WindowsInstaller.Installer
$db = $installer.OpenDatabase((Resolve-Path -LiteralPath $Package).Path, 0)
$view = $db.OpenView('SELECT `File`.`File`, `File`.`FileName`, `Component`.`Directory_` FROM `File`, `Component` WHERE `File`.`Component_` = `Component`.`Component`')
$view.Execute()
$binaries = @{}
while ($row = $view.Fetch()) {
    $name = ($row.StringData(2) -split '\|')[-1]
    if ($name -in 'Zephyr.exe', 'zephyr-service.exe') {
        if ($binaries.ContainsKey($name)) { throw "Ambiguous $name in $Package" }
        $binaries[$name] = @{ Key = $row.StringData(1); Directory = $row.StringData(3) }
    }
}
$view.Close()
if ($binaries.Count -ne 2) { throw "Missing app or service in $Package" }
$service = $binaries['zephyr-service.exe']
$view = $db.OpenView('SELECT `Directory`, `Directory_Parent`, `DefaultDir` FROM `Directory`')
$view.Execute()
$correctPath = $false
while ($row = $view.Fetch()) {
    if ($row.StringData(1) -eq $service.Directory) {
        $target = (($row.StringData(3) -split ':')[0] -split '\|')[-1]
        $correctPath = $target -eq 'service' -and $row.StringData(2) -eq $binaries['Zephyr.exe'].Directory
    }
}
$view.Close()
if (-not $correctPath) { throw "Wrong service directory in $Package" }

$out = Join-Path ([IO.Path]::GetTempPath()) ([guid]::NewGuid().ToString())
New-Item -ItemType Directory -Path $out | Out-Null
try {
    # Tauri embeds app.cab. Force the compound reader even for a single CAB.
    & 7z x -tCompound -y "-o$out" $Package | Out-Null
    if ($LASTEXITCODE -ne 0) { throw "Cannot unpack $Package" }
    $cabs = @(Get-ChildItem -LiteralPath $out -Recurse -File | Where-Object {
        $head = [byte[]]::new(4)
        $stream = [IO.File]::OpenRead($_.FullName)
        try { $read = $stream.Read($head, 0, 4) } finally { $stream.Dispose() }
        $read -eq 4 -and [Text.Encoding]::ASCII.GetString($head) -eq 'MSCF'
    })
    if ($cabs.Count -ne 1) { throw "Expected one embedded cabinet in $Package" }
    & 7z x -tCab -y "-o$out/files" $cabs[0].FullName $service.Key | Out-Null
    if ($LASTEXITCODE -ne 0) { throw "Cannot unpack service in $Package" }
    $path = Join-Path "$out/files" $service.Key
    if ((Get-FileHash -LiteralPath $path -Algorithm SHA256).Hash -ne $ExpectedHash) {
        throw "Wrong service in $Package"
    }
    Write-Host "Verified service/zephyr-service.exe in $Package"
} finally {
    Remove-Item -LiteralPath $out -Recurse -Force
}
