# Windows Mini handoff. Run from a developer shell after closing Mini.
$ErrorActionPreference = 'Stop'
Push-Location (Join-Path $PSScriptRoot '..')
try {
    if ($env:DRX_SETUP_ROOT -or $env:DRX_MINI_EXE) { throw 'Clear setup test overrides first.' }
    foreach ($package in 'drxwnify-mini','drxwnify-mini-setup') {
        powershell.exe -NoProfile -ExecutionPolicy Bypass -File scripts/build.ps1 cargo build --locked --profile release-mini --target-dir target -p $package
        if ($LASTEXITCODE) { throw "Build failed for $package" }
    }
    if (Get-Process drxwnify-mini -ErrorAction SilentlyContinue) { throw 'Close Mini before installing.' }
    $dir = "$env:LOCALAPPDATA\Programs\Drxwnify Mini"
    $exe = Join-Path $dir 'drxwnify-mini.exe'
    $setup = (Resolve-Path 'target/release-mini/drxwnify-mini-setup.exe').Path
    $hash = (Get-FileHash 'target/release-mini/drxwnify-mini.exe').Hash
    $result = Start-Process -FilePath $setup -ArgumentList '--quiet' -Wait -PassThru
    if ($result.ExitCode -or (Get-FileHash $exe).Hash -ne $hash) { throw 'Installed binary verification failed.' }
    $share = Join-Path ([Environment]::GetFolderPath('Desktop')) 'Drxwnify-Mini-Setup.exe'
    Copy-Item $setup $share -Force
    Start-Process -FilePath $exe -WorkingDirectory $dir
    Write-Output "Installed $exe and copied installer to $share"
} finally {
    Pop-Location
}
