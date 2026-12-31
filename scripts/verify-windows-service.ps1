# Inspect final artifacts without executing either the app or the elevated host.
param([Parameter(Mandatory)][ValidateSet('x64','arm64')][string]$Arch)
$ErrorActionPreference = 'Stop'
$exe = 'apps/desktop/src-tauri/service/zephyr-service.exe'
$bytes = [IO.File]::ReadAllBytes((Resolve-Path $exe))
$machine = [BitConverter]::ToUInt16($bytes, [BitConverter]::ToInt32($bytes, 60) + 4)
if ($machine -ne @{ x64 = 0x8664; arm64 = 0xaa64 }[$Arch]) { throw 'Wrong service architecture' }
$expected = (Get-FileHash $exe).Hash
foreach ($suffix in 'full.msi', 'lite.msi', 'setup-full.exe', 'setup-lite.exe', 'portable.zip') {
    $files = @(Get-ChildItem dist-artifacts -File -Filter "*-$suffix")
    if ($files.Count -ne 1) { throw "Expected exactly one $suffix package" }
    $file = $files[0].FullName
    $out = (New-Item -ItemType Directory "inspect-$suffix").FullName
    if ($file.EndsWith('.msi')) {
        $process = Start-Process msiexec.exe -Wait -PassThru -ArgumentList "/a `"$file`" /qn TARGETDIR=`"$out`""
        if ($process.ExitCode -ne 0) { throw "MSI administrative extraction failed: $file ($($process.ExitCode))" }
    } else {
        & 7z x -y "-o$out" $file
        if ($LASTEXITCODE -ne 0) { throw "Cannot unpack $file" }
    }
    $apps = @(Get-ChildItem $out -File -Recurse -Filter Zephyr.exe)
    if ($apps.Count -ne 1) { throw "Missing or ambiguous app root in $file" }
    $relative = if ($suffix -eq 'portable.zip') { 'zephyr-service.exe' } else { 'service/zephyr-service.exe' }
    $service = Join-Path $apps[0].DirectoryName $relative
    if ((Get-FileHash $service).Hash -ne $expected) { throw "Wrong service in $file" }
    Write-Host "Verified $relative in $file"
}
