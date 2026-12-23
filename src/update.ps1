$ErrorActionPreference = 'Stop'
$target = $env:TURBO_UPDATE_EXE
$version = $env:TURBO_UPDATE_VERSION
$port = [int]$env:TURBO_UPDATE_PORT
$root = Join-Path $env:USERPROFILE '.turbo-dl'
$base = "http://127.0.0.1:$port/api"
$stage = "$target.$([guid]::NewGuid()).new"
$backup = "$stage.old"
$mutex = New-Object Threading.Mutex($false, 'Local\33TurboUpdateV1')
if (!$mutex.WaitOne(0)) { exit 0 }
function Write-Status($state) {
    [IO.File]::WriteAllText((Join-Path $root 'update-status.txt'), "$version $state")
}
function Invoke-Local($route, $method) {
    $token = [IO.File]::ReadAllText((Join-Path $root 'session.token')).Trim()
    Invoke-RestMethod -Uri "$base/$route" -Headers @{Authorization="Bearer $token"} -Method $method -MaximumRedirection 0 -TimeoutSec 3
}
function Install-Engine {
    $process = Start-Process -FilePath $target -ArgumentList @('install','--silent','--port',"$port") -WindowStyle Hidden -PassThru -Wait
    if ($process.ExitCode -ne 0) { throw 'Installation failed' }
}
function Verify-Package($file, $signature, $keyXml) {
    $hash = (Get-FileHash -LiteralPath $file -Algorithm SHA256).Hash.ToLowerInvariant()
    $data = [Text.Encoding]::ASCII.GetBytes("33Turbo v$version $hash")
    $rsa = [Security.Cryptography.RSA]::Create()
    try {
        $rsa.FromXmlString($keyXml)
        if (!$rsa.VerifyData($data,$signature,[Security.Cryptography.HashAlgorithmName]::SHA256,[Security.Cryptography.RSASignaturePadding]::Pkcs1)) {
            throw 'Signature mismatch'
        }
    } finally { $rsa.Dispose() }
}
function Apply-Package($sig) {
    $stopped = $false
    try {
        Verify-Package $stage $sig $env:TURBO_UPDATE_KEY
        $engine = Get-Process -Id ([int]$env:TURBO_UPDATE_PID)
        Write-Status 'waiting'
        $null = Invoke-Local 'update/idle' 'Post'
        if (!$engine.WaitForExit(15000)) { throw 'Busy' }
        $stopped = $true
        [IO.File]::Replace($stage,$target,$backup)
        Verify-Package $target $sig $env:TURBO_UPDATE_KEY
        Install-Engine
        $health = Invoke-Local 'health' 'Get'
        if ($health.version -ne $version -or $health.engine -ne 'turbo-dl') { throw 'Health check failed' }
    } catch {
        if (!$stopped) { throw }
        try { Write-Status 'repair' } catch {}
        if ([IO.File]::Exists($backup)) {
            try { $null = Invoke-Local 'update/idle' 'Post' } catch {}
            for ($i=0; $i -lt 30; $i++) {
                try { [IO.File]::Replace($backup,$target,$stage); break }
                catch { Start-Sleep -Milliseconds 300 }
            }
            if ([IO.File]::Exists($backup)) { return }
        }
        Install-Engine
        Write-Status 'rollback'
        return
    }
    Write-Status 'installed'
    Remove-Item -LiteralPath $backup -ErrorAction SilentlyContinue
}
try {
    Write-Status 'checking'
    $release = "https://github.com/SELER33/33Turbo/releases/download/v$version"
    [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
    $client = New-Object Net.WebClient
    $client.Headers['User-Agent'] = '33Turbo-Updater'
    $sig = $client.DownloadData("$release/33Turbo.exe.sig")
    $client.DownloadFile("$release/33Turbo.exe", $stage)
    Apply-Package $sig
} catch {
    if (![IO.File]::Exists($backup)) { Write-Status 'deferred' }
    exit 1
} finally {
    if ([IO.File]::Exists($stage)) { Remove-Item -LiteralPath $stage -ErrorAction SilentlyContinue }
    $mutex.ReleaseMutex()
    $mutex.Dispose()
}
