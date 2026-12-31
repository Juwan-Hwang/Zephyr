# Inspect final artifacts without executing either the app or the elevated host.
$ErrorActionPreference = 'Stop'
$expected = (Get-FileHash 'signed-service/zephyr-service.exe').Hash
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
