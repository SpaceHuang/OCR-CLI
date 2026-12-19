# Functional smoke of install.ps1 for the single-executable archive shape
# (decision 8/9, npm-primary-distribution v0.3 §5.9): ONE ocrx.exe — the
# Vulkan build with the CPU backend — plus the bundled loader. Builds a
# minimal fake release archive (staged skill root, bin/ set, SHA256SUMS),
# runs install.ps1 in a child PowerShell, and asserts the contract:
#   - the binary, loader, and pdfium are installed under <prefix>\bin;
#   - NO variant executables (ocrx-cpu.exe / ocrx-vulkan.exe …) appear —
#     the promotion chain is gone;
#   - a foreign file already in the shared bin/ survives the upgrade
#     (2026-11-05 shared-bin safety).

$ErrorActionPreference = 'Stop'
$RootDir = Split-Path -Parent $PSScriptRoot
$InstallScript = Join-Path $PSScriptRoot 'install.ps1'
$Work = Join-Path ([System.IO.Path]::GetTempPath()) ("ocrx-install-smoke-" + [System.Guid]::NewGuid().ToString('N'))
$Prefix = Join-Path $Work 'prefix'

function Fail([string]$Message) {
  [Console]::Error.WriteLine($Message)
  Remove-Item -Recurse -Force $Work -ErrorAction SilentlyContinue
  exit 1
}

# Fake archive: real executable so the staged binary is plausible; the
# installer does not launch it (no promotion chain anymore).
$Stage = Join-Path $Work 'ocrx'
New-Item -ItemType Directory -Force -Path (Join-Path $Stage 'bin') | Out-Null
Copy-Item "$env:WINDIR\System32\hostname.exe" (Join-Path $Stage 'bin\ocrx.exe')
Set-Content -Path (Join-Path $Stage 'bin\vulkan-1.dll') -Value 'fake loader'
Set-Content -Path (Join-Path $Stage 'bin\pdfium.dll') -Value 'fake pdfium'
foreach ($Crt in @('msvcp140.dll', 'vcruntime140.dll', 'vcruntime140_1.dll')) {
  Set-Content -Path (Join-Path $Stage "bin\$Crt") -Value "fake $Crt"
}
Set-Content -Path (Join-Path $Stage 'SKILL.md') -Value 'fake skill'
$Sums = Join-Path $Stage 'SHA256SUMS'
$Lines = @()
Get-ChildItem -File -Recurse -Path $Stage | ForEach-Object {
  $Hash = (Get-FileHash -Algorithm SHA256 $_.FullName).Hash.ToLower()
  $Relative = './' + $_.FullName.Substring($Stage.Length).TrimStart('\').Replace('\', '/')
  $Lines += "$Hash  $Relative"
}
Set-Content -Path $Sums -Value $Lines
$Zip = Join-Path $Work 'release.zip'
for ($Attempt = 1; $Attempt -le 5; $Attempt++) {
  try {
    Compress-Archive -Path $Stage -DestinationPath $Zip -Force
    break
  } catch {
    if ($Attempt -eq 5) { Fail "Compress-Archive failed: $_" }
    Start-Sleep -Milliseconds 200
  }
}

# A foreign file already living in the shared bin/ must survive.
$BinDir = Join-Path $Prefix 'bin'
New-Item -ItemType Directory -Force -Path $BinDir | Out-Null
Set-Content -Path (Join-Path $BinDir 'some-other-tool.exe') -Value 'foreign tool'

$env:OCRX_RELEASE_ARCHIVE = $Zip
$env:OCRX_RELEASE_SHA256 = (Get-FileHash -Algorithm SHA256 $Zip).Hash.ToLower()
$env:OCRX_INSTALL_PREFIX = $Prefix
try {
  # Child process: install.ps1 ends with `exit <code>`, which would
  # terminate THIS process if run in-line.
  & powershell -NoProfile -ExecutionPolicy Bypass -File $InstallScript
  if ($LASTEXITCODE -ne 0) { Fail "install.ps1 exited $LASTEXITCODE" }
} catch {
  Fail "install.ps1 threw: $_"
} finally {
  Remove-Item Env:\OCRX_RELEASE_ARCHIVE, Env:\OCRX_RELEASE_SHA256, Env:\OCRX_INSTALL_PREFIX -ErrorAction SilentlyContinue
}

foreach ($Name in @('ocrx.exe', 'vulkan-1.dll', 'pdfium.dll', 'msvcp140.dll')) {
  if (-not (Test-Path (Join-Path $BinDir $Name) -PathType Leaf)) { Fail "installed bin/ misses $Name" }
}
foreach ($Forbidden in @('ocrx-cpu.exe', 'ocrx-vulkan.exe', 'ocrx-cuda.exe')) {
  if (Test-Path (Join-Path $BinDir $Forbidden)) { Fail "variant executable appeared: $Forbidden (promotion chain must stay gone)" }
}
if (-not (Test-Path (Join-Path $BinDir 'some-other-tool.exe') -PathType Leaf)) {
  Fail 'the foreign file was orphaned by the upgrade'
}

Remove-Item -Recurse -Force $Work -ErrorAction SilentlyContinue
Write-Host 'install smoke ok: single executable + loader installed, foreign file preserved'
