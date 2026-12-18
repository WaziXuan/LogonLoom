# Publish the version in Cargo.toml as a GitHub release; installed copies then offer it as an update.
#   pwsh scripts/release.ps1 -Notes notes.md            builds and checks only
#   pwsh scripts/release.ps1 -Notes notes.md -Publish   also uploads (public, and every copy will offer it)
# The notes hold "## 中文" and "## English"; the app shows the part in the user's language.
param([Parameter(Mandatory)][string]$Notes, [switch]$Publish)
$ErrorActionPreference = 'Stop'
$Notes = (Resolve-Path $Notes).Path
Set-Location (Join-Path $PSScriptRoot '..')
$ver = [regex]::Match((Get-Content Cargo.toml -Raw), '(?m)^version = "(\d+\.\d+\.\d+)"').Groups[1].Value
if (-not $ver) { throw 'the version must look like 1.2.3' }
$text = Get-Content $Notes -Raw -Encoding UTF8
foreach ($h in '## 中文', '## English') { if ($text -notmatch "(?m)^$h\s*$") { throw "the notes lack '$h'" } }
if (git status --porcelain) { throw 'commit first' }

# A folder of its own, and no path of this PC inside the exe.
$env:RUSTFLAGS = "--remap-path-prefix=$env:USERPROFILE=~"
cargo build --release --locked -j 2 --target-dir target/publish
if ($LASTEXITCODE) { throw 'the build failed' }
$exe = 'target/publish/release/logonloom.exe'
$out = New-TemporaryFile
Start-Process -Wait -NoNewWindow (Resolve-Path $exe) -ArgumentList '--version' -RedirectStandardOutput $out
$says = "$(Get-Content $out -Raw)".Trim()
Remove-Item $out
if ($says -ne $ver) { throw "the exe says '$says', not $ver" }
"$exe  $ver  sha256 $((Get-FileHash $exe).Hash.ToLower())"
if (-not $Publish) { return 'built and checked; nothing uploaded' }

git fetch -q origin
if ((git rev-parse HEAD) -ne (git rev-parse '@{u}')) { throw 'push first: the release must match the public source' }
# A draft becomes visible only once the file is complete.
gh release create "v$ver" $exe --draft --title "LogonLoom $ver" --notes-file $Notes --target (git rev-parse HEAD)
if ($LASTEXITCODE) { throw 'gh failed' }
gh release edit "v$ver" --draft=false --latest
