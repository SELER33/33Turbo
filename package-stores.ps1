$ErrorActionPreference = 'Stop'
$manifest = Get-Content "$PSScriptRoot/extension/manifest.json" -Raw | ConvertFrom-Json
$out = Join-Path $PSScriptRoot 'target/store'
$stage = Join-Path $out ([guid]::NewGuid().ToString())
New-Item -ItemType Directory -Path $stage -Force | Out-Null
Copy-Item "$PSScriptRoot/extension/*" -Destination $stage -Recurse
foreach ($browser in 'Chrome','Edge') {
    # Keep the public key for the existing unpacked ID when preparing Chrome's first submission.
    if ($browser -eq 'Edge') { $manifest.PSObject.Properties.Remove('key') }
    $manifest | ConvertTo-Json -Depth 20 | Set-Content "$stage/manifest.json" -Encoding utf8NoBOM
    $file = Join-Path $out "33Turbo-$browser-Store-v$($manifest.version).zip"
    [IO.Compression.ZipFile]::CreateFromDirectory($stage, "$file.tmp")
    Move-Item -LiteralPath "$file.tmp" -Destination $file -Force
    Write-Output $file
}
