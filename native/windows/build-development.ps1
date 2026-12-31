param([string]$Output = "dist/windows-development")
$ErrorActionPreference = "Stop"
$repo = (Resolve-Path (Join-Path $PSScriptRoot "../..")).Path
Set-Location $repo
$arch = [Runtime.InteropServices.RuntimeInformation]::OSArchitecture.ToString().ToLowerInvariant()
if ($arch -notin @('x64', 'arm64')) { throw "Unsupported Windows architecture: $arch" }
$out = [System.IO.Path]::GetFullPath($Output)
if (Test-Path -LiteralPath $out) { throw 'Output already exists' }
& cargo rustc --locked --lib --crate-type cdylib
if ($LASTEXITCODE -ne 0) { throw 'Native engine build failed' }
& cargo build --locked -p hypermesh-visor-client --bins
if ($LASTEXITCODE -ne 0) { throw 'Inverse MCP build failed' }
$version = [regex]::Match((Get-Content Cargo.toml -Raw), '(?m)^version = "(\d+\.\d+\.\d+)"').Groups[1].Value
if (!$version) { throw 'Cannot read the recorded package version' }
& dotnet publish native/windows/app/HypermeshVisor.csproj -c Release -r "win-$arch" --self-contained true -p:RestoreLockedMode=true "-p:Version=$version" -o $out
if ($LASTEXITCODE -ne 0) { throw 'Native companion build failed' }
Copy-Item -LiteralPath target/debug/hypermesh_visor.dll -Destination $out
Copy-Item -LiteralPath target/debug/hypermesh-acp.exe -Destination $out
Copy-Item -LiteralPath target/debug/hypermesh-desktop-mcp-client.exe -Destination (Join-Path $out 'hypermesh-desktop-mcp.exe')
$cliStage = Join-Path $out '.build-cli'
New-Item -ItemType Directory -Path $cliStage -Force | Out-Null
& bash "$repo/packaging/build-hypermesh-cli.sh" $cliStage
if ($LASTEXITCODE -ne 0) { throw 'Bundled CLI build failed' }
Copy-Item -LiteralPath (Join-Path $cliStage 'bundled-cli-version.txt') -Destination $out
$cliBuilt = Get-ChildItem -LiteralPath $cliStage -File | Where-Object { $_.Name -like 'hypermesh*' -and $_.Name -notlike '*.txt' } | Select-Object -First 1
if (-not $cliBuilt) { throw 'Bundled CLI binary is missing' }
Copy-Item -LiteralPath $cliBuilt.FullName -Destination (Join-Path $out 'hypermesh.exe')
Push-Location native/windows/launcher
try {
    & go build -mod=readonly -buildvcs=false -trimpath -ldflags '-H windowsgui' -o (Join-Path $out 'hypermesh-visor.exe') .
    if ($LASTEXITCODE -ne 0) { throw 'Windows launcher build failed' }
} finally { Pop-Location }
$conductorStage = Join-Path $out '.build-conductor'
New-Item -ItemType Directory -Path $conductorStage -Force | Out-Null
& bash "$repo/packaging/build-conductor.sh" (Join-Path $conductorStage 'conductor')
if ($LASTEXITCODE -ne 0) { throw 'Conductor build failed' }
Copy-Item -LiteralPath (Join-Path $conductorStage 'bundled-conductor-version.txt'), (Join-Path $conductorStage 'bundled-conductor-release-tag.txt') -Destination $out
$conductorBuilt = Get-ChildItem -LiteralPath $conductorStage -File | Where-Object { $_.Name -like 'conductor*' -and $_.Name -notlike '*.txt' } | Select-Object -First 1
if (-not $conductorBuilt) { throw 'Bundled Conductor binary is missing' }
Copy-Item -LiteralPath $conductorBuilt.FullName -Destination (Join-Path $out 'conductor.exe')
& git rev-parse HEAD | Set-Content (Join-Path $out 'visor-source-revision.txt') -Encoding ascii
'Unsigned development bundle. Native signing remains deferred.' | Set-Content (Join-Path $out 'UNSIGNED.txt') -Encoding ascii
Copy-Item -LiteralPath native/windows/README.md -Destination (Join-Path $out 'README.md')
if (!$env:HYPERMESH_CRASH_SDK_PATH) { throw 'HYPERMESH_CRASH_SDK_PATH must select the matching CI SDK artifact' }
$visorRevision = (& git rev-parse HEAD).Trim()
& python3 native/crash/stage-runtime.py $env:HYPERMESH_CRASH_SDK_PATH (Join-Path $out 'crash-sdk') --platform windows --revision $visorRevision
if ($LASTEXITCODE -ne 0) { throw 'Native crash SDK staging failed' }
$files = Get-ChildItem -LiteralPath $out -Recurse -File | Sort-Object FullName
$manifest = foreach ($file in $files) {
    $relative = [IO.Path]::GetRelativePath($out, $file.FullName).Replace('\', '/')
    '{0} *{1}' -f (Get-FileHash -LiteralPath $file.FullName -Algorithm SHA256).Hash.ToLowerInvariant(), $relative
}
$manifest | Set-Content (Join-Path $out 'SHA256SUMS') -Encoding ascii
