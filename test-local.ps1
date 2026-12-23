param([switch]$Offline)
$ErrorActionPreference = 'Stop'
$previousProfile = $env:TEST_PROFILE
Push-Location $PSScriptRoot
try {
    $flags = @('--locked')
    if ($Offline) { $flags += '--offline' }
    cargo test @flags
    if ($LASTEXITCODE -ne 0) { throw 'Rust tests failed' }
    cargo build @flags
    if ($LASTEXITCODE -ne 0) { throw 'Debug build failed' }
    $env:TEST_PROFILE = 'debug'
    node --test tests/extension.test.cjs tests/mcp.test.cjs tests/engine.test.cjs
    if ($LASTEXITCODE -ne 0) { throw 'Extension or MCP tests failed' }
} finally {
    $env:TEST_PROFILE = $previousProfile
    Pop-Location
}
