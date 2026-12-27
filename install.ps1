[CmdletBinding()]
param (
  [string]$InstallDir = "$env:LOCALAPPDATA\previewproxy\bin",
  [string]$Version = "latest"
)

$ErrorActionPreference = "Stop"
$Repo = "vigrise/previewproxy"
$BinName = "previewproxy.exe"

# Detect architecture
$Arch = switch ($env:PROCESSOR_ARCHITECTURE) {
  "AMD64" { "x86_64" }
  "ARM64" { "arm64" }
  default { Write-Error "Unsupported architecture: $env:PROCESSOR_ARCHITECTURE"; exit 1 }
}

$Artifact = "previewproxy-windows-$Arch.exe"
$UrlBase = if ($Version -eq "latest") {
  "https://github.com/$Repo/releases/latest/download"
} else {
  "https://github.com/$Repo/releases/download/$Version"
}
$Dest = Join-Path $InstallDir $BinName

if (-not (Test-Path $InstallDir)) {
  New-Item -ItemType Directory -Path $InstallDir | Out-Null
}

Write-Host "Downloading $Artifact..."
$Download = New-TemporaryFile
$ChecksumsFile = New-TemporaryFile
try {
  Invoke-WebRequest -Uri "$UrlBase/$Artifact" -OutFile $Download -UseBasicParsing

  # Releases up to v1.8.0 publish no checksums.
  $HasChecksums = $true
  try {
    Invoke-WebRequest -Uri "$UrlBase/SHA256SUMS" -OutFile $ChecksumsFile -UseBasicParsing
  } catch {
    $HasChecksums = $false
    Write-Warning "This release publishes no checksums, so the download is not verified"
  }
  if ($HasChecksums) {
    $Expected = Get-Content $ChecksumsFile |
      ForEach-Object { , ($_ -split '\s+') } |
      Where-Object { $_[1] -eq $Artifact } |
      ForEach-Object { $_[0] }
    if (-not $Expected -or $Expected -ne (Get-FileHash $Download -Algorithm SHA256).Hash) {
      throw "Checksum of $Artifact does not match"
    }
  }
  Copy-Item $Download $Dest -Force
} finally {
  Remove-Item $Download, $ChecksumsFile -ErrorAction SilentlyContinue
}

# Add to PATH for current user if not already present
$UserPath = [Environment]::GetEnvironmentVariable("PATH", "User")
if ($UserPath -notlike "*$InstallDir*") {
  [Environment]::SetEnvironmentVariable("PATH", "$UserPath;$InstallDir", "User")
  Write-Host "Added $InstallDir to PATH (restart your shell to apply)"
}

Write-Host "Installed to $Dest"
& $Dest --version
