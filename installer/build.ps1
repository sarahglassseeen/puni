# Builds the PUNI setup: installer\build.ps1 (after cargo build --release -p punibot).
# Needs Inno Setup 6 (https://jrsoftware.org/isinfo.php).
# Output: target\installer\PUNI-Setup-<version>.exe and its SHA-256.
$ErrorActionPreference = 'Stop'
$root = Split-Path $PSScriptRoot -Parent
$exe = Join-Path $root 'target\release\PUNI.exe'
if (-not (Test-Path $exe)) { throw "Build PUNI first: cargo build --release -p punibot" }
$version = (Select-String -Path (Join-Path $root 'Cargo.toml') -Pattern '^version\s*=\s*"([^"]+)"' | Select-Object -First 1).Matches[0].Groups[1].Value
$iscc = @(
    (Get-Command ISCC.exe -ErrorAction SilentlyContinue).Source,
    "$env:LOCALAPPDATA\Programs\Inno Setup 6\ISCC.exe",
    "${env:ProgramFiles(x86)}\Inno Setup 6\ISCC.exe",
    "$env:ProgramFiles\Inno Setup 6\ISCC.exe"
) | Where-Object { $_ -and (Test-Path $_) } | Select-Object -First 1
if (-not $iscc) { throw "Inno Setup 6 (ISCC.exe) not found: https://jrsoftware.org/isinfo.php" }
& $iscc "/DAppVersion=$version" (Join-Path $PSScriptRoot 'puni.iss')
if ($LASTEXITCODE -ne 0) { throw "ISCC failed ($LASTEXITCODE)" }
$out = Join-Path $root "target\installer\PUNI-Setup-$version.exe"
Get-Item $out | Select-Object Name, Length
(Get-FileHash $out -Algorithm SHA256).Hash.ToLower()
