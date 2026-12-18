# Build a Windows x64 Skill+CLI archive.
#
# Archive content is deterministic for a given source revision (same file
# set, same bytes, SHA256SUMS verifies it), but PS 5.1 `Compress-Archive`
# writes backslash entry separators and current timestamps, so the zip
# bytes themselves are NOT reproducible across runs; the sole consumer
# (install.ps1) unpacks it fine on both PowerShell editions.
# Layout matches the standard Skill directory contract:
#   ocrx/
#     SKILL.md
#     bin/ocrx.exe
#     bin/pdfium.dll
#     bin/ (VC++ runtime DLLs: msvcp140, vcruntime140, vcruntime140_1)
#     licenses/
#     LICENSE
#     THIRD_PARTY_NOTICES.md
#     INSTALL.txt
# Model weights are never included.
[CmdletBinding()]
param(
  [string]$OutDir,
  [string]$Version,
  # W4.2 (2026-10-30 gate report): a Vulkan build may ship alongside the CPU
  # baseline. The GPU variant is opt-in per profile: -GpuPackages vulkan
  # builds `--features vulkan` (requires VULKAN_SDK with glslc) and packages
  # bin/ocrx-vulkan.exe next to the CPU binary; install.ps1 picks it when the
  # machine reports a Vulkan driver and `--device auto` prefers it.
  [string[]]$GpuPackages = @(),
  # A10 / decision 8 (npm-primary-distribution v0.3 §5.9): `vulkan` produces
  # ONLY the Vulkan build, copied DIRECTLY to bin/ocrx.exe — the npm platform
  # package ships exactly one executable. Skips the CPU baseline and the
  # GpuPackages side-by-side layout entirely. Requires VULKAN_SDK and a
  # Vulkan loader DLL (see -LoaderDll).
  [ValidateSet('cpu', 'vulkan')]
  [string]$BinaryProfile = 'cpu',
  # A10/decision 9: source of the bundled Vulkan loader (bin/vulkan-1.dll).
  # Resolution order: -LoaderDll, OCRX_VULKAN_LOADER_DLL, <VULKAN_SDK>\Bin.
  # CI pins the official source and records version + SHA-256 (requirement
  # §5.9); the file is never committed to the repository.
  [string]$LoaderDll
)

$ErrorActionPreference = 'Stop'
$RootDir = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
if (-not $OutDir) { $OutDir = Join-Path $RootDir 'dist' }
if (-not $Version) {
  # Workspace Cargo.toml is the version source of truth (`ocrx version`
  # reads CARGO_PKG_VERSION from it); OCRX_VERSION stays as an override.
  # The former hardcoded '0.1.0' fallback let archive names drift away from
  # the shipped binary version.
  if ($env:OCRX_VERSION) {
    $Version = $env:OCRX_VERSION
  } else {
    $Manifest = Join-Path $RootDir 'Cargo.toml'
    # Tempered dot keeps the match inside the [workspace.package] section
    # (a lazy . across sections could steal a dependency's version key),
    # and the lookbehind rejects the suffix of keys like 'rust-version'.
    $Version = [regex]::Match((Get-Content $Manifest -Raw),
      '(?s)\[workspace\.package\](?:(?!\[).)*?(?<![\w-])version\s*=\s*"([^"]+)"').Groups[1].Value
  }
  if (-not $Version) {
    throw 'cannot detect the workspace version from Cargo.toml; set -Version or $env:OCRX_VERSION'
  }
}
$Archive = Join-Path $OutDir "ocrx-$Version-windows-x64.zip"
# Top-level directory name must be the skill id so agents can drop it into skills/.
$Stage = Join-Path $OutDir 'ocrx'
$LegacyStage = Join-Path $OutDir "ocrx-$Version-windows-x64"

function Fail([string]$Message, [int]$Code) {
  [Console]::Error.WriteLine($Message)
  exit $Code
}

# PE machine type check so a wrong-arch pdfium.dll is rejected at packaging time.
function Assert-PeMachineType([string]$Path, [string]$Label, [uint16]$Expected) {
  $bytes = [System.IO.File]::ReadAllBytes($Path)
  if ($bytes.Length -lt 64) { Fail "$Label is not a valid PE image" 4 }
  $peOffset = [BitConverter]::ToInt32($bytes, 0x3C)
  # The machine type lives at peOffset+4..peOffset+6, so the offset must
  # leave room for two full bytes (m26: `- 4` threw on crafted boundary PEs).
  if ($peOffset -lt 0 -or $peOffset -gt $bytes.Length - 6) { Fail "$Label is not a valid PE image" 4 }
  $machine = [BitConverter]::ToUInt16($bytes, $peOffset + 4)
  if ($machine -ne $Expected) { Fail "$Label is not the expected architecture" 4 }
}

# Locate the VC++ redistributable CRT directory. The release binary links the
# /MD CRT through llama.cpp, so these three DLLs must ship app-local in bin/
# or a clean machine cannot start the binary. Override with OCRX_VC_RUNTIME_DIR.
function Find-VcCrtDir {
  $CrtDlls = @('msvcp140.dll', 'vcruntime140.dll', 'vcruntime140_1.dll')
  if ($env:OCRX_VC_RUNTIME_DIR) { return $env:OCRX_VC_RUNTIME_DIR }
  $Vswhere = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer\vswhere.exe'
  if (-not (Test-Path $Vswhere)) { return $null }
  $VsRoot = & $Vswhere -latest -products * -property installationPath
  if (-not $VsRoot) { return $null }
  $RedistRoot = Join-Path $VsRoot 'VC\Redist\MSVC'
  if (-not (Test-Path $RedistRoot)) { return $null }
  # Sort by the Redist version directory parsed as [version] so 14.40 wins
  # over 14.9 (plain name order is lexicographic and picks 14.9 first).
  # Candidate layout is <root>\<version>\x64\Microsoft.VC*.CRT, so the
  # version name is the CRT dir's grandparent. Unparseable names sort last.
  $Candidates = Get-ChildItem -Directory -Path (Join-Path $RedistRoot '*\x64\Microsoft.VC*.CRT') -ErrorAction SilentlyContinue |
    Sort-Object -Property @{
      Expression = {
        try {
          [version](Split-Path -Leaf (Split-Path -Parent (Split-Path -Parent $_.FullName)))
        } catch { [version]'0.0.0.0' }
      }
      Descending = $true
    }
  foreach ($Candidate in $Candidates) {
    $Complete = $true
    foreach ($Dll in $CrtDlls) {
      if (-not (Test-Path (Join-Path $Candidate.FullName $Dll))) { $Complete = $false; break }
    }
    if ($Complete) { return $Candidate.FullName }
  }
  return $null
}

if ($env:OS -ne 'Windows_NT') { Fail 'requires Windows' 2 }
if ($env:PROCESSOR_ARCHITECTURE -ne 'AMD64') { Fail 'requires x64' 2 }
if (-not (Get-Command cmake -ErrorAction SilentlyContinue)) {
  Fail 'cmake not found on PATH; run from a VS developer prompt or add CMake to PATH' 4
}

if (Test-Path $Stage) { Remove-Item -Recurse -Force $Stage }
if (Test-Path $LegacyStage) { Remove-Item -Recurse -Force $LegacyStage }
New-Item -ItemType Directory -Force -Path (Join-Path $Stage 'bin') | Out-Null

Push-Location $RootDir
try {
  if ($BinaryProfile -eq 'vulkan') {
    # A10 / decision 8: ONE executable — the Vulkan build IS bin/ocrx.exe.
    if (-not $env:VULKAN_SDK) { Fail 'BinaryProfile vulkan requires VULKAN_SDK (with Bin/glslc.exe on PATH)' 4 }
    & cargo build --release --locked -p ocrx --features vulkan
    if ($LASTEXITCODE -ne 0) { Fail 'vulkan cargo build failed' 4 }
    $BuiltBinary = Join-Path $RootDir 'target\release\ocrx.exe'
    if (-not (Test-Path $BuiltBinary)) { Fail 'release binary missing' 4 }
    Copy-Item $BuiltBinary (Join-Path $Stage 'bin\ocrx.exe') -Force

    # Bundled loader (decision 9): without vulkan-1.dll next to the exe the
    # binary cannot start on a loader-less machine (0xC0000135 before main).
    $LoaderSource = $LoaderDll
    if (-not $LoaderSource) { $LoaderSource = $env:OCRX_VULKAN_LOADER_DLL }
    if (-not $LoaderSource) {
      $SdkLoader = Join-Path $env:VULKAN_SDK 'Bin\vulkan-1.dll'
      if (Test-Path $SdkLoader) { $LoaderSource = $SdkLoader }
    }
    if (-not $LoaderSource) {
      # The jakoch SDK action with install_runtime installs the Vulkan
      # Runtime system-wide (System32), not into VULKAN_SDK\Bin.
      $SysLoader = Join-Path $env:WINDIR 'System32\vulkan-1.dll'
      if (Test-Path $SysLoader) { $LoaderSource = $SysLoader }
    }
    if (-not $LoaderSource -or -not (Test-Path $LoaderSource)) {
      Fail 'vulkan-1.dll loader source not found: pass -LoaderDll, set OCRX_VULKAN_LOADER_DLL, use VULKAN_SDK\Bin, or System32 (official runtime installed by the SDK action; CI records version + SHA-256, requirement §5.9)' 4
    }
    Assert-PeMachineType -Path $LoaderSource -Label 'vulkan-1.dll' -Expected ([uint16]0x8664)
    Copy-Item $LoaderSource (Join-Path $Stage 'bin\vulkan-1.dll') -Force
    Write-Host ("vulkan-1.dll sha256: " + (Get-FileHash -Algorithm SHA256 $LoaderSource).Hash.ToLower())
    # Loader license + provenance notice (decision 9): Apache-2.0 full text
    # plus SOURCE.txt, staged from assets\licenses\vulkan-loader.
    $VkLicenseDst = Join-Path $Stage 'licenses\vulkan-loader'
    New-Item -ItemType Directory -Force -Path $VkLicenseDst | Out-Null
    foreach ($VkLicenseFile in @('LICENSE', 'SOURCE.txt')) {
      $VkLicenseSource = Join-Path $RootDir "assets\licenses\vulkan-loader\$VkLicenseFile"
      if (-not (Test-Path $VkLicenseSource)) { Fail "vulkan-loader license file missing in repo: $VkLicenseSource" 4 }
      Copy-Item $VkLicenseSource (Join-Path $VkLicenseDst $VkLicenseFile) -Force
    }
  } else {
    & cargo build --release --locked -p ocrx
    if ($LASTEXITCODE -ne 0) { Fail 'cargo build failed' 4 }
    # Copy the CPU baseline before any GPU build: `cargo build --features
    # vulkan` overwrites target\release\ocrx.exe in place.
    $BuiltBinary = Join-Path $RootDir 'target\release\ocrx.exe'
    if (-not (Test-Path $BuiltBinary)) { Fail 'release binary missing' 4 }
    Copy-Item $BuiltBinary (Join-Path $Stage 'bin\ocrx.exe') -Force
    foreach ($GpuProfile in $GpuPackages) {
    switch ($GpuProfile) {
      'vulkan' {
        if (-not $env:VULKAN_SDK) { Fail 'GpuPackages vulkan requires VULKAN_SDK (with Bin/glslc.exe on PATH)' 4 }
        & cargo build --release --locked -p ocrx --features vulkan
        if ($LASTEXITCODE -ne 0) { Fail 'vulkan cargo build failed' 4 }
        Copy-Item $BuiltBinary (Join-Path $Stage 'bin\ocrx-vulkan.exe') -Force
      }
      'cuda' {
        # P2 T1.2 (plan §5): CUDA packaging branch. T1.1 (W4.3 evidence, 2026-
        # 10-31) proved the VS CMake generator fails with 'No CUDA toolset
        # found' (missing VS integration components) and only
        # CMAKE_GENERATOR=Ninja plus a vcvars64-initialized MSVC x64
        # environment builds; this branch therefore enforces that environment
        # itself (v3.10 MAJOR-1) instead of assuming the caller's shell.
        if (-not $env:CUDA_PATH) { Fail 'GpuPackages cuda requires CUDA_PATH (CUDA toolkit >= 12.x)' 4 }
        # Short CARGO_TARGET_DIR: llama-cpp-sys-2's nested CUDA build paths
        # overflow the 250-char Windows limit with long defaults.
        if (-not $env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR = Join-Path $env:TEMP 'ocrx-cuda-tgt' }
        if ($env:CARGO_TARGET_DIR.Length -gt 80) { Fail "CARGO_TARGET_DIR too long for CUDA nested paths (250-char limit): $($env:CARGO_TARGET_DIR)" 4 }
        # Ninja generator: a conflicting value fails loud; otherwise pin it.
        if ($env:CMAKE_GENERATOR -and ($env:CMAKE_GENERATOR -ne 'Ninja')) {
          Fail "cuda build requires CMAKE_GENERATOR=Ninja (got $($env:CMAKE_GENERATOR); the VS generator fails with 'No CUDA toolset found')" 4
        }
        $env:CMAKE_GENERATOR = 'Ninja'
        # MSVC x64 environment: use the caller's when initialized (cl.exe on
        # PATH); otherwise locate vcvars64.bat and drive the build through it.
        $VcvarsBat = $null
        if (-not (Get-Command cl.exe -ErrorAction SilentlyContinue)) {
          $Vswhere = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer\vswhere.exe'
          $VsRoot = $null
          if (Test-Path $Vswhere) { $VsRoot = & $Vswhere -latest -products * -property installationPath }
          if ($VsRoot) {
            $Candidate = Join-Path $VsRoot 'VC\Auxiliary\Build\vcvars64.bat'
            if (Test-Path $Candidate) { $VcvarsBat = $Candidate }
          }
          if (-not $VcvarsBat) {
            Fail 'cuda build needs an MSVC x64 environment: run from a VS x64 developer prompt (vcvars64.bat) or put cl.exe on PATH' 4
          }
        }
        $InvokeCudaBuild = {
          param([string]$Vcvars)
          if ($Vcvars) {
            cmd /c "call `"$Vcvars`" >nul 2>&1 && cargo build --release --locked -p ocrx --features cuda"
          } else {
            & cargo build --release --locked -p ocrx --features cuda
          }
          return $LASTEXITCODE
        }
        $BuildExit = & $InvokeCudaBuild $VcvarsBat
        if ($BuildExit -ne 0) {
          # Dirty-cache retry: a failed attempt (e.g. a leftover VS-generator
          # CMake cache) makes every retry fail immediately; clean the sys
          # crate's build dirs and retry once before giving up.
          Write-Host 'cuda build failed; cleaning llama-cpp-sys-2 build cache and retrying once'
          Get-ChildItem -Path (Join-Path $env:CARGO_TARGET_DIR 'release\build') -Filter 'llama-cpp-sys-2-*' -Directory -ErrorAction SilentlyContinue |
            Remove-Item -Recurse -Force -ErrorAction SilentlyContinue
          $BuildExit = & $InvokeCudaBuild $VcvarsBat
          if ($BuildExit -ne 0) { Fail 'cuda cargo build failed (after cache clean + retry)' 4 }
        }
        $CudaBinary = Join-Path $env:CARGO_TARGET_DIR 'release\ocrx.exe'
        if (-not (Test-Path $CudaBinary)) { Fail 'cuda release binary missing' 4 }
        Copy-Item $CudaBinary (Join-Path $Stage 'bin\ocrx-cuda.exe') -Force
      }
      default { Fail "unsupported GpuPackages entry: $GpuProfile" 4 }
    }
  }
  }
} finally {
  Pop-Location
}

if (-not $env:OCRX_PDFIUM_LIBRARY) {
  Fail 'set OCRX_PDFIUM_LIBRARY to package the required x64 PDFium dll' 4
}
if (-not (Test-Path $env:OCRX_PDFIUM_LIBRARY)) { Fail 'PDFium dll missing' 4 }
# Frozen-baseline pin (M-6): the dll must byte-match the reviewed
# pdfium-windows-release baseline (docs/develop/pdfium-windows-release-
# baseline-2026-08-11.md). PE arch alone would let any renamed x64 binary in.
$PdfiumBaselineSha256 = 'd3d9f4b7c9dabe3363f30779c5c3c715c47332749fa590e4b4a2b8b6780cb1c4'
$ActualPdfiumSha256 = (Get-FileHash -Algorithm SHA256 $env:OCRX_PDFIUM_LIBRARY).Hash.ToLower()
if ($ActualPdfiumSha256 -ne $PdfiumBaselineSha256) {
  if ($env:OCRX_ALLOW_UNPINNED_PDFIUM -eq '1') {
    Write-Host "warning: packaging UNPINNED pdfium.dll (sha256 $ActualPdfiumSha256); a new compatibility-matrix entry is required"
  } else {
    Fail "pdfium.dll does not match the frozen baseline sha256 (got $ActualPdfiumSha256); set OCRX_ALLOW_UNPINNED_PDFIUM=1 only after registering a new baseline entry" 4
  }
}
Assert-PeMachineType -Path $env:OCRX_PDFIUM_LIBRARY -Label 'PDFium dll' -Expected ([uint16]0x8664)
Copy-Item $env:OCRX_PDFIUM_LIBRARY (Join-Path $Stage 'bin\pdfium.dll') -Force

# Bundle the PDFium license set next to the dll (redistribution notice requirement);
# every bundled file is covered by SHA256SUMS below.
$PdfiumRoot = Split-Path (Split-Path $env:OCRX_PDFIUM_LIBRARY -Parent) -Parent
$LicenseSrc = Join-Path $PdfiumRoot 'licenses'
if (-not (Test-Path $LicenseSrc)) { Fail 'PDFium license set missing next to the dll' 4 }
$LicenseDst = Join-Path $Stage 'licenses\pdfium'
New-Item -ItemType Directory -Force -Path $LicenseDst | Out-Null
Copy-Item -Path (Join-Path $LicenseSrc '*') -Destination $LicenseDst -Recurse -Force
if (Test-Path (Join-Path $PdfiumRoot 'LICENSE')) {
  Copy-Item (Join-Path $PdfiumRoot 'LICENSE') $LicenseDst -Force
}

# App-local VC++ runtime: ocrx.exe imports the /MD CRT DLLs, so they ship in
# bin/ alongside the binary (find them, verify arch, hash them via SHA256SUMS).
$VcCrtDir = Find-VcCrtDir
if (-not $VcCrtDir) {
  Fail 'VC++ runtime DLLs not found; set OCRX_VC_RUNTIME_DIR to a Microsoft.VC*.CRT directory' 4
}
foreach ($Dll in @('msvcp140.dll', 'vcruntime140.dll', 'vcruntime140_1.dll')) {
  $CrtSource = Join-Path $VcCrtDir $Dll
  if (-not (Test-Path $CrtSource)) { Fail "VC runtime dll missing: $Dll" 4 }
  Assert-PeMachineType -Path $CrtSource -Label $Dll -Expected ([uint16]0x8664)
  Copy-Item $CrtSource (Join-Path (Join-Path $Stage 'bin') $Dll) -Force
}

# Ship the license set with the archive: the project Apache-2.0 text, the
# third-party notices, the pinned llama.cpp MIT license, and the VC++ runtime
# redistribution notice. Every bundled file is covered by SHA256SUMS below.
foreach ($RepoFile in @('LICENSE', 'THIRD_PARTY_NOTICES.md')) {
  $NoticeSource = Join-Path $RootDir $RepoFile
  if (-not (Test-Path $NoticeSource)) { Fail "license file missing in repo: $RepoFile" 4 }
  Copy-Item $NoticeSource (Join-Path $Stage $RepoFile) -Force
}
$LlamaLicense = Join-Path $RootDir 'assets\licenses\llama.cpp\LICENSE'
if (-not (Test-Path $LlamaLicense)) { Fail 'llama.cpp license missing under assets\licenses' 4 }
$LlamaDst = Join-Path $Stage 'licenses\llama.cpp'
New-Item -ItemType Directory -Force -Path $LlamaDst | Out-Null
Copy-Item $LlamaLicense (Join-Path $LlamaDst 'LICENSE') -Force
$VcNotice = Join-Path $RootDir 'assets\licenses\ms-vc-runtime\README.txt'
if (-not (Test-Path $VcNotice)) { Fail 'VC runtime notice missing under assets\licenses' 4 }
$VcDst = Join-Path $Stage 'licenses\ms-vc-runtime'
New-Item -ItemType Directory -Force -Path $VcDst | Out-Null
Copy-Item $VcNotice (Join-Path $VcDst 'README.txt') -Force

Copy-Item (Join-Path $RootDir 'assets\skills\ocrx\SKILL.md') (Join-Path $Stage 'SKILL.md') -Force
if (-not (Test-Path (Join-Path $Stage 'SKILL.md'))) { Fail 'SKILL.md missing at skill root' 4 }

$installText = @"
This directory is a standard Agent Skill root (SKILL.md) plus the OCR-CLI binary.

Layout:
  ocrx/
    SKILL.md
    bin/ocrx.exe
    bin/pdfium.dll
    bin/msvcp140.dll
    bin/vcruntime140.dll
    bin/vcruntime140_1.dll
    bin/vulkan-1.dll   (Vulkan-profile archives; bundled loader, see licenses/vulkan-loader)
    licenses/
    LICENSE
    THIRD_PARTY_NOTICES.md
    INSTALL.txt

It does not contain model weights. Model installation is explicit.

Agent / drop-in Skill install:
  Copy or symlink this `ocrx/` directory into the host skills folder, e.g.
    %USERPROFILE%\.codex\skills\ocrx
    %USERPROFILE%\.claude\skills\ocrx
    %USERPROFILE%\.cursor\skills\ocrx

CLI install (PATH):
  Put bin\ocrx.exe on PATH, or run: powershell -ExecutionPolicy Bypass -File scripts\install.ps1
  Optional: `$env:OCRX_INSTALL_SKILL=1 to also write host Skill files via `ocrx skill install`.

When invoking the bundled binary from this Skill directory, set:
  OCRX_PDFIUM_LIBRARY=<absolute-path-to-this-dir>\bin\pdfium.dll
"@
Set-Content -Path (Join-Path $Stage 'INSTALL.txt') -Value $installText -Encoding ascii

# Hash manifest mirrors `find . | shasum -a 256 > SHA256SUMS` (SHA256SUMS itself excluded).
# LF line endings: Set-Content would emit CRLF and break `sha256sum -c`.
$sums = Get-ChildItem -File -Recurse $Stage |
  Sort-Object FullName |
  ForEach-Object {
    $hash = (Get-FileHash -Algorithm SHA256 $_.FullName).Hash.ToLower()
    $rel = '.' + (($_.FullName.Substring($Stage.Length)) -replace '\\', '/')
    "$hash  $rel"
  }
[System.IO.File]::WriteAllText((Join-Path $Stage 'SHA256SUMS'), (($sums -join "`n") + "`n"))

if (Test-Path $Archive) { Remove-Item -Force $Archive }
Push-Location $OutDir
try {
  Compress-Archive -Path 'ocrx' -DestinationPath $Archive -Force
} finally {
  Pop-Location
}
Write-Output $Archive
