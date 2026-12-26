# Downloads a portable NASM into .tools/ (needed once to build rav1e / rav1d assembly).
# .cargo/config.toml points the NASM variable at it, so nothing is installed system-wide.
$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $PSScriptRoot
$dest = Join-Path $root ".tools"
if (Test-Path (Join-Path $dest "nasm-2.16.03\nasm.exe")) { Write-Host "NASM already present."; exit 0 }
New-Item -ItemType Directory -Force $dest | Out-Null
$zip = Join-Path $dest "nasm.zip"
Invoke-WebRequest -UseBasicParsing "https://www.nasm.us/pub/nasm/releasebuilds/2.16.03/win64/nasm-2.16.03-win64.zip" -OutFile $zip
Expand-Archive $zip -DestinationPath $dest -Force
Remove-Item $zip
Write-Host "NASM ready in $dest"
