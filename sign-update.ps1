param(
    [Parameter(Mandatory)][string]$Binary,
    [Parameter(Mandatory)][string]$Version
)
$ErrorActionPreference = 'Stop'
if ($Version -notmatch '^\d+\.\d+\.\d+$') { throw 'Invalid version' }
$key = [Security.Cryptography.CngKey]::Open('33Turbo.Update.v1')
$rsa = [Security.Cryptography.RSACng]::new($key)
try {
    $public = [IO.File]::ReadAllText("$PSScriptRoot/src/update-public.xml").Trim()
    if ($rsa.ToXmlString($false) -cne $public) { throw 'Unexpected release key' }
    $hash = (Get-FileHash -LiteralPath $Binary -Algorithm SHA256).Hash.ToLowerInvariant()
    $data = [Text.Encoding]::ASCII.GetBytes("33Turbo v$Version $hash")
    $sig = $rsa.SignData($data,[Security.Cryptography.HashAlgorithmName]::SHA256,[Security.Cryptography.RSASignaturePadding]::Pkcs1)
    [IO.File]::WriteAllBytes("$((Resolve-Path -LiteralPath $Binary).Path).sig",$sig)
} finally {
    $rsa.Dispose()
    $key.Dispose()
}
