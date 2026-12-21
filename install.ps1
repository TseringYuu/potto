<#
.SYNOPSIS
  potto installer for Windows x64 (Zero Node.js or Python required).

.EXAMPLE
  .\install.ps1
  .\install.ps1 -Version v0.6.0
  .\install.ps1 -FromSource
  .\install.ps1 -SkillsOnly
#>
param(
  [string]$Version = "",
  [string]$Repo = "TseringYuu/potto",
  [string]$InstallDir = "$env:LOCALAPPDATA\potto\bin",
  [switch]$FromSource,
  [switch]$SkillsOnly,
  [switch]$NoSkills
)

$ErrorActionPreference = "Stop"
$ScriptDir = if ($MyInvocation.MyCommand.Path) { Split-Path -Parent $MyInvocation.MyCommand.Path } else { "" }

function Write-Info([string]$Msg) { Write-Host "[potto] $Msg" -ForegroundColor Cyan }
function Write-Warn([string]$Msg) { Write-Warning "[potto] $Msg" }

function Install-Skills {
  $srcSkills = if ($ScriptDir) { Join-Path $ScriptDir "skills" } else { "" }
  $tmpDir = $null
  if (-not $srcSkills -or -not (Test-Path (Join-Path $srcSkills "potto\SKILL.md"))) {
    if (-not (Get-Command git -ErrorAction SilentlyContinue)) {
      Write-Warn "git not found; skipping Agent Skills install."
      return
    }
    $tmpDir = Join-Path ([System.IO.Path]::GetTempPath()) ("potto-skills-" + [guid]::NewGuid().ToString("N"))
    Write-Info "Fetching potto Agent Skills from https://github.com/$Repo ..."
    git clone --depth 1 "https://github.com/$Repo.git" $tmpDir | Out-Null
    $srcSkills = Join-Path $tmpDir "skills"
  }

  $targets = @(
    (Join-Path $HOME ".claude\skills"),
    (Join-Path $HOME ".codex\skills"),
    (Join-Path $HOME ".agents\skills"),
    (Join-Path $HOME ".gemini\antigravity\skills")
  )
  foreach ($root in $targets) {
    $parent = Split-Path -Parent $root
    if ((Test-Path $parent) -or ($root -eq (Join-Path $HOME ".agents\skills"))) {
      New-Item -ItemType Directory -Force -Path $root | Out-Null
      foreach ($name in @("potto", "potto-migrate")) {
        $src = Join-Path $srcSkills $name
        if (Test-Path $src) {
          $dst = Join-Path $root $name
          if (Test-Path $dst) { Remove-Item -Recurse -Force $dst }
          Copy-Item -Recurse -Force $src $dst
        }
      }
      Write-Info "Installed skills (potto, potto-migrate) -> $root"
    }
  }
  if ($tmpDir -and (Test-Path $tmpDir)) { Remove-Item -Recurse -Force $tmpDir }
}

function Install-FromSource {
  if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
    throw "Rust toolchain (cargo) not found. Install from https://rustup.rs"
  }
  if (-not $ScriptDir -or -not (Test-Path (Join-Path $ScriptDir "Cargo.toml"))) {
    throw "-FromSource must be run from a cloned potto repository."
  }
  Push-Location $ScriptDir
  try {
    Write-Info "Building potto.exe + potto-runtime.exe + official zero-Node plugins (tailwind, sass, vue) from source..."
    cargo build --release --bin potto --bin potto-tailwind --bin potto-plugin-vue
    cargo build --release --features plugin-sass --bin potto-plugin-sass
    cargo build --release --no-default-features --features sqlite-bundled --bin potto-runtime
    New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
    Copy-Item -Force "target\release\potto.exe" (Join-Path $InstallDir "potto.exe")
    Copy-Item -Force "target\release\potto-runtime.exe" (Join-Path $InstallDir "potto-runtime.exe")
    Copy-Item -Force "target\release\potto-tailwind.exe" (Join-Path $InstallDir "potto-tailwind.exe")
    Copy-Item -Force "target\release\potto-plugin-sass.exe" (Join-Path $InstallDir "potto-plugin-sass.exe")
    Copy-Item -Force "target\release\potto-plugin-vue.exe" (Join-Path $InstallDir "potto-plugin-vue.exe")
    Write-Info "Installed potto.exe + potto-runtime.exe + plugins -> $InstallDir"
  } finally {
    Pop-Location
  }
}

function Install-FromRelease {
  if ([string]::IsNullOrWhiteSpace($Version)) {
    Write-Info "Resolving latest release tag for $Repo..."
    try {
      $rel = Invoke-RestMethod -Uri "https://api.github.com/repos/$Repo/releases/latest" -Headers @{ "User-Agent" = "potto-installer" }
      $Version = $rel.tag_name
    } catch {
      if ($ScriptDir -and (Test-Path (Join-Path $ScriptDir "Cargo.toml")) -and (Get-Command cargo -ErrorAction SilentlyContinue)) {
        Write-Warn "No published GitHub Release found yet; falling back to -FromSource."
        Install-FromSource
        return
      }
      throw "No GitHub Release found for $Repo yet. Clone the repo and run: .\install.ps1 -FromSource"
    }
  }

  $archive = "potto-$Version-x86_64-pc-windows-msvc.zip"
  $baseUrl = "https://github.com/$Repo/releases/download/$Version"
  $tmpDir = Join-Path ([System.IO.Path]::GetTempPath()) ("potto-inst-" + [guid]::NewGuid().ToString("N"))
  New-Item -ItemType Directory -Force -Path $tmpDir | Out-Null
  try {
    $zipPath = Join-Path $tmpDir $archive
    Write-Info "Downloading $archive ..."
    Invoke-WebRequest -Uri "$baseUrl/$archive" -OutFile $zipPath

    $sumsPath = Join-Path $tmpDir "SHA256SUMS.txt"
    $hasSums = $false
    try {
      Invoke-WebRequest -Uri "$baseUrl/SHA256SUMS.txt" -OutFile $sumsPath
      $hasSums = $true
    } catch {
      Write-Warn "SHA256SUMS.txt not found for $Version; skipping checksum verification."
    }
    if ($hasSums) {
      $line = Get-Content $sumsPath | Where-Object { $_ -match ("\s+\*?" + [regex]::Escape($archive) + "$") } | Select-Object -First 1
      if ($line) {
        $expected = ($line -split '\s+')[0].ToLowerInvariant()
        $actual = (Get-FileHash -Algorithm SHA256 $zipPath).Hash.ToLowerInvariant()
        if ($actual -ne $expected) {
          throw "SHA-256 mismatch for $archive (expected $expected, got $actual)"
        }
        Write-Info "SHA-256 verified: $actual"
      }
    }

    Expand-Archive -Path $zipPath -DestinationPath $tmpDir -Force
    New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
    Copy-Item -Force (Join-Path $tmpDir "potto.exe") (Join-Path $InstallDir "potto.exe")
    Copy-Item -Force (Join-Path $tmpDir "potto-runtime.exe") (Join-Path $InstallDir "potto-runtime.exe")
    foreach ($pluginExe in @("potto-tailwind.exe", "potto-plugin-sass.exe", "potto-plugin-vue.exe")) {
      $p = Join-Path $tmpDir $pluginExe
      if (Test-Path $p) {
        Copy-Item -Force $p (Join-Path $InstallDir $pluginExe)
      }
    }
    Write-Info "Installed potto $Version + potto-runtime.exe (+ bundled plugins) -> $InstallDir"
  } finally {
    if (Test-Path $tmpDir) { Remove-Item -Recurse -Force $tmpDir }
  }
}

if (-not $SkillsOnly) {
  if ($FromSource) { Install-FromSource } else { Install-FromRelease }
  $userPath = [Environment]::GetEnvironmentVariable("Path", "User")
  $pathEntries = if ($userPath) { $userPath -split ';' } else { @() }
  if ($pathEntries -notcontains $InstallDir) {
    Write-Info "Add $InstallDir to your User PATH to run 'potto' globally:"
    Write-Host "  `$u = [Environment]::GetEnvironmentVariable('Path', 'User'); [Environment]::SetEnvironmentVariable('Path', (`$u.TrimEnd(';') + ';$InstallDir').TrimStart(';'), 'User')"
  }
}

if (-not $NoSkills) {
  Install-Skills
}

Write-Info "Done! Run 'potto --help' to get started."
