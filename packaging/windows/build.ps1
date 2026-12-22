# Builds the installer from compiled programs.
param(
    [Parameter(Mandatory)] [string] $Version,
    [Parameter(Mandatory)] [string] $Binaries,
    [Parameter(Mandatory)] [string] $Output
)
$ErrorActionPreference = 'Stop'
$iscc = "${env:ProgramFiles(x86)}\Inno Setup 6\ISCC.exe"
if (-not (Test-Path $iscc)) { choco install innosetup --no-progress -y | Out-Host }
$Binaries = (Resolve-Path $Binaries).Path
$Output = (New-Item -ItemType Directory -Force $Output).FullName
& $iscc /Qp "/DVersion=$Version" "/DBinaries=$Binaries" "/DOutput=$Output" "$PSScriptRoot\installer.iss"
if ($LASTEXITCODE) { throw "The installer could not be built" }
