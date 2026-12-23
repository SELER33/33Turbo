$ErrorActionPreference = 'Stop'
$code = Get-Content "$PSScriptRoot/../src/update.ps1" -Raw
$ast = [scriptblock]::Create($code).Ast
$verify = $ast.Find({param($n) $n -is [Management.Automation.Language.FunctionDefinitionAst] -and $n.Name -eq 'Verify-Package'}, $true)
. ([scriptblock]::Create($verify.Extent.Text))
$rsa = [Security.Cryptography.RSA]::Create()
$file = [IO.Path]::GetTempFileName()
try {
    $version = '1.4.0'
    [IO.File]::WriteAllText($file, 'release')
    $hash = (Get-FileHash -LiteralPath $file).Hash.ToLowerInvariant()
    $data = [Text.Encoding]::ASCII.GetBytes("33Turbo v$version $hash")
    $signature = $rsa.SignData($data,[Security.Cryptography.HashAlgorithmName]::SHA256,[Security.Cryptography.RSASignaturePadding]::Pkcs1)
    $public = $rsa.ToXmlString($false)
    Verify-Package $file $signature $public
    foreach ($case in 'version','bytes','key') {
        $version = if ($case -eq 'version') {'1.4.1'} else {'1.4.0'}
        if ($case -eq 'bytes') { [IO.File]::WriteAllText($file,'modified') }
        if ($case -eq 'key') {
            [IO.File]::WriteAllText($file,'release')
            $public = Get-Content "$PSScriptRoot/../src/update-public.xml" -Raw
        }
        $rejected = $false
        try { Verify-Package $file $signature $public }
        catch { $rejected = $_.Exception.Message -eq 'Signature mismatch' }
        if (!$rejected) { throw "Unexpected verification result for $case" }
    }
    Write-Output 'Signature, version, tamper and wrong-key checks passed'
    $apply = $ast.Find({param($n) $n -is [Management.Automation.Language.FunctionDefinitionAst] -and $n.Name -eq 'Apply-Package'}, $true)
    . ([scriptblock]::Create($apply.Extent.Text))
    function Get-Process { param($Id) [scriptblock]::Create('') | Add-Member ScriptMethod WaitForExit { $true } -PassThru }
    function Install-Engine { $events.Add('install') }
    function Write-Status($value) { $events.Add($value) }
    function Invoke-Local($route, $method) {
        if ($case -eq 'busy') { throw 'Busy' }
        if ($route -eq 'health') { return @{engine='turbo-dl';version=$reported} }
    }
    $oldKey = $env:TURBO_UPDATE_KEY
    $env:TURBO_UPDATE_KEY = $rsa.ToXmlString($false)
    $target = $file
    $stage = "$file.new"
    $backup = "$file.old"
    try {
        foreach ($case in 'success','failure','busy') {
            $events = [Collections.Generic.List[string]]::new()
            $reported = if ($case -eq 'success') { $version } else { '0.0.0' }
            [IO.File]::WriteAllText($target,'original')
            [IO.File]::WriteAllText($stage,'release')
            try { Apply-Package $signature } catch { if ($_.Exception.Message -ne 'Busy') { throw } }
            $expected = if ($case -eq 'success') { 'release' } else { 'original' }
            if ([IO.File]::ReadAllText($target) -ne $expected) { throw "Incorrect file after $case" }
            if ($case -eq 'failure' -and $events[-1] -ne 'rollback') { throw 'Rollback failed' }
            if ($case -eq 'busy' -and $events.Contains('install')) { throw 'Busy install' }
        }
        Write-Output 'File replacement, failed health rollback and busy deferral passed'
    } finally {
        $env:TURBO_UPDATE_KEY = $oldKey
        Remove-Item -LiteralPath $stage,$backup -ErrorAction SilentlyContinue
    }
} finally {
    $rsa.Dispose()
    Remove-Item -LiteralPath $file
}
