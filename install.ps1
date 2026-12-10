# Thegan installer for Windows — https://thegan.klauslochmann.com
#   irm https://thegan.klauslochmann.com/install.ps1 | iex
# Env: THEGAN_VERSION (default: latest, e.g. v0.5.0)
#      THEGAN_INSTALL_DIR (default: %LOCALAPPDATA%\Programs\thegan)
$ErrorActionPreference = "Stop"
$repo = "klauslochmann/thegan"

if ($env:PROCESSOR_ARCHITECTURE -eq "ARM64") {
    throw "thegan: no prebuilt Windows on ARM binary yet (x86_64 only)"
}
$target = "x86_64-pc-windows-msvc"

$dir = if ($env:THEGAN_INSTALL_DIR) { $env:THEGAN_INSTALL_DIR } else { Join-Path $env:LOCALAPPDATA "Programs\thegan" }
$base = if ($env:THEGAN_VERSION) {
    "https://github.com/$repo/releases/download/$($env:THEGAN_VERSION)"
} else {
    "https://github.com/$repo/releases/latest/download"
}
$name = "thegan-$target"

$tmp = Join-Path $env:TEMP ("thegan-" + [guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Force -Path $tmp | Out-Null
try {
    $tgz = Join-Path $tmp "$name.tar.gz"
    Write-Host "thegan: downloading $name ..."
    Invoke-WebRequest -UseBasicParsing "$base/$name.tar.gz" -OutFile $tgz

    $sumText = $null
    try { $sumText = (Invoke-WebRequest -UseBasicParsing "$base/$name.tar.gz.sha256").Content } catch { }
    if ($sumText) {
        $want = ($sumText -split "\s+")[0].ToLower()
        if ($want -notmatch '^[0-9a-f]{64}$') { throw "thegan: malformed checksum file" }
        $got = (Get-FileHash $tgz -Algorithm SHA256).Hash.ToLower()
        if ($want -ne $got) { throw "thegan: checksum mismatch" }
        Write-Host "thegan: checksum verified"
    } elseif ($env:THEGAN_ALLOW_UNVERIFIED -eq "1") {
        Write-Host "thegan: WARNING: checksum unavailable, installing unverified (THEGAN_ALLOW_UNVERIFIED=1)"
    } else {
        throw "thegan: checksum file unavailable, refusing to install (set THEGAN_ALLOW_UNVERIFIED=1 to override)"
    }

    tar xzf $tgz -C $tmp
    if ($LASTEXITCODE -ne 0) {
        throw "thegan: extraction failed (tar exit code $LASTEXITCODE)"
    }
    New-Item -ItemType Directory -Force -Path $dir | Out-Null
    $exe = Get-ChildItem -Path $tmp -Recurse -Filter thegan.exe | Select-Object -First 1
    if ($null -eq $exe) {
        throw "thegan: thegan.exe was not found in the extracted archive"
    }
    Copy-Item $exe.FullName (Join-Path $dir "thegan.exe") -Force
    Write-Host "thegan: installed to $dir\thegan.exe"
    $userPath = [Environment]::GetEnvironmentVariable("Path", "User")
    if ($userPath -notlike "*$dir*") { Write-Host "thegan: add $dir to your PATH" }
    Write-Host "thegan: next — set TELEGRAM_TOKEN, OPENROUTER_API_KEY and THEGAN_CHAT for your user, e.g."
    Write-Host "  [Environment]::SetEnvironmentVariable('TELEGRAM_TOKEN','123456:ABC…','User')"
    Write-Host "thegan: your chat id comes from @userinfobot in Telegram; then run: thegan --serve"
} finally {
    Remove-Item -Recurse -Force $tmp -ErrorAction SilentlyContinue
}
