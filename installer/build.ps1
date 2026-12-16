# Builds everything needed to share MeetRec:
#
#   dist\MeetRec-Setup-<version>.exe      installer (Start menu entry, uninstaller)
#   dist\MeetRec-<version>-portable.zip   the same files, no installation needed
#
# Requires Inno Setup 6 (https://jrsoftware.org/isinfo.php). Run from anywhere:
#
#   powershell -ExecutionPolicy Bypass -File installer\build.ps1

$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $PSScriptRoot
Set-Location $root

$version = (Select-String -Path "Cargo.toml" -Pattern '^version\s*=\s*"([^"]+)"' | Select-Object -First 1).Matches[0].Groups[1].Value
Write-Host "MeetRec $version"

$iscc = @("${env:ProgramFiles(x86)}\Inno Setup 6\ISCC.exe", "$env:ProgramFiles\Inno Setup 6\ISCC.exe", "$env:LOCALAPPDATA\Programs\Inno Setup 6\ISCC.exe") |
    Where-Object { Test-Path $_ } | Select-Object -First 1
if (-not $iscc) { throw "Inno Setup 6 is not installed. Get it from https://jrsoftware.org/isinfo.php" }

# --- 1. the programs --------------------------------------------------------
Write-Host "Building..."
cmd /c "cargo build --release --bins 2>&1" | Select-Object -Last 1 | Write-Host
if ($LASTEXITCODE -ne 0) { throw "cargo build failed" }

$staging = Join-Path $root "dist\staging"
if (Test-Path $staging) { Remove-Item $staging -Recurse -Force }
New-Item -ItemType Directory -Force $staging | Out-Null

# --- 2. open-source notices ---------------------------------------------------
# The licences of the libraries compiled into MeetRec require their notices to
# travel with the program. Collected straight from the sources that were built.
Write-Host "Collecting open-source notices..."
$metadata = cmd /c "cargo metadata --format-version 1 --filter-platform x86_64-pc-windows-msvc 2>nul" | ConvertFrom-Json
$used = @{}; foreach ($node in $metadata.resolve.nodes) { $used[$node.id] = $true }
$packages = $metadata.packages | Where-Object { $used[$_.id] -and $_.name -ne "meetrec" } | Sort-Object name, version

$texts = [ordered]@{}   # licence text -> the components that carry it
foreach ($package in $packages) {
    $dir = Split-Path -Parent $package.manifest_path
    # Some components keep licences in a subfolder (bundled fonts, for example).
    $files = Get-ChildItem $dir -File -Recurse -Depth 2 |
        Where-Object { $_.Name -match '(?i)^(LICEN[SC]E|COPYING|NOTICE|UNLICENSE|COPYRIGHT|OFL|UFL)|-licen[sc]e\.txt$' } |
        Sort-Object FullName
    foreach ($file in $files) {
        $text = ([IO.File]::ReadAllText($file.FullName) -replace "`r`n", "`n").Trim()
        if (-not $text) { continue }
        if (-not $texts.Contains($text)) { $texts[$text] = New-Object System.Collections.Generic.List[string] }
        $texts[$text].Add("$($package.name) $($package.version)")
    }
}

$out = New-Object System.Text.StringBuilder
[void]$out.AppendLine("MeetRec $version - open-source notices")
[void]$out.AppendLine("")
[void]$out.AppendLine("MeetRec is built with the open-source components listed below. Each is used")
[void]$out.AppendLine("under the licence shown; the full licence texts follow the list.")
[void]$out.AppendLine("")
[void]$out.AppendLine("A few components do not ship a licence file in their source package. They are")
[void]$out.AppendLine("used under the licence named next to them in the list, and the standard text")
[void]$out.AppendLine("of each such licence (MIT, Apache-2.0) appears among the texts below; their")
[void]$out.AppendLine("authors and copyright details are at the address given for each.")
[void]$out.AppendLine("")
[void]$out.AppendLine("COMPONENTS")
[void]$out.AppendLine("----------")
foreach ($package in $packages) {
    $licence = if ($package.license) { $package.license } else { "see licence text" }
    [void]$out.AppendLine(("{0} {1}  [{2}]  {3}" -f $package.name, $package.version, $licence, $package.repository))
}
[void]$out.AppendLine("")
[void]$out.AppendLine("LICENCE TEXTS")
[void]$out.AppendLine("-------------")
foreach ($text in $texts.Keys) {
    [void]$out.AppendLine("")
    [void]$out.AppendLine(("=" * 78))
    [void]$out.AppendLine("Applies to: " + (($texts[$text] | Sort-Object -Unique) -join ", "))
    [void]$out.AppendLine(("=" * 78))
    [void]$out.AppendLine($text)
}
[IO.File]::WriteAllText((Join-Path $staging "THIRD-PARTY-NOTICES.txt"), $out.ToString().Replace("`r`n", "`n").Replace("`n", "`r`n"), (New-Object System.Text.UTF8Encoding($true)))
$missing = $packages | Where-Object { $name = "$($_.name) $($_.version)"; -not ($texts.Values | Where-Object { $_ -contains $name }) }
Write-Host ("  {0} components, {1} distinct licence texts" -f @($packages).Count, $texts.Count)
if ($missing) { Write-Host ("  no licence file in the source of: " + (($missing | ForEach-Object { "$($_.name) [$($_.license)]" }) -join ", ")) }

# --- 3. installer -------------------------------------------------------------
Write-Host "Building the installer..."
& $iscc /Qp "/DAppVersion=$version" "installer\meetrec.iss"
if ($LASTEXITCODE -ne 0) { throw "Inno Setup failed" }

# --- 4. portable zip ------------------------------------------------------------
Write-Host "Building the portable zip..."
$portable = Join-Path $staging "MeetRec"
New-Item -ItemType Directory -Force $portable | Out-Null
Copy-Item "target\release\meetrec-gui.exe", "target\release\meetrec.exe", "installer\ReadMe.txt", (Join-Path $staging "THIRD-PARTY-NOTICES.txt") $portable
$zip = Join-Path $root "dist\MeetRec-$version-portable.zip"
if (Test-Path $zip) { Remove-Item $zip -Force }
Compress-Archive -Path $portable -DestinationPath $zip -CompressionLevel Optimal

Remove-Item $staging -Recurse -Force
Write-Host ""
Get-ChildItem (Join-Path $root "dist") -File | ForEach-Object { Write-Host ("{0,-40} {1,6:N1} MB" -f $_.Name, ($_.Length / 1MB)) }
