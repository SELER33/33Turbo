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
    $process = Start-Process -FilePath $target -ArgumentList @('install','--silent','--port',"$port") -WindowStyle Hidden -PassThru
    if (!$process.WaitForExit(15000)) { throw "Install timed out" }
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
function Get-UpdatePackage {
    $dir = Join-Path (Join-Path $root 'updates') $version
    $package = Join-Path $dir '33Turbo.exe'
    try {
        $worker = Start-Process -FilePath $target -ArgumentList @('fetch-update',$version) -WindowStyle Hidden -PassThru
        if (!$worker.WaitForExit(120000)) {
            $worker.Kill()
            $worker.WaitForExit()
            throw 'Engine timeout'
        }
        if ($worker.ExitCode -ne 0) { throw 'Engine transfer failed' }
        $signature = [IO.File]::ReadAllBytes("$package.sig")
        [IO.File]::Copy($package,$stage)
        Verify-Package $stage $signature $env:TURBO_UPDATE_KEY
    } catch {
        Write-Status 'fallback'
        if ([IO.File]::Exists($stage)) { [IO.File]::Delete($stage) }
        $client = New-Object Net.WebClient
        try {
            $client.Headers['User-Agent'] = '33Turbo-Updater'
            $signature = $client.DownloadData("$release/33Turbo.exe.sig")
            $client.DownloadFile("$release/33Turbo.exe", $stage)
        } finally { $client.Dispose() }
    }
    return ,$signature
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
    foreach ($name in '33Turbo.exe','33Turbo.exe.sig') {
        $cached = Join-Path $root "updates/$version/$name"
        Remove-Item -LiteralPath $cached,"$cached.turbodl",(Join-Path $root "checkpoints/update-$version-$name.json") -ErrorAction SilentlyContinue
    }
    Remove-Item -LiteralPath $backup -ErrorAction SilentlyContinue
}
try {
    Write-Status 'checking'
    $release = "https://github.com/SELER33/33Turbo/releases/download/v$version"
    [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
    $sig = Get-UpdatePackage
    Apply-Package $sig
} catch {
    if (![IO.File]::Exists($backup)) { Write-Status 'deferred' }
    exit 1
} finally {
    if ([IO.File]::Exists($stage)) { Remove-Item -LiteralPath $stage -ErrorAction SilentlyContinue }
    $mutex.ReleaseMutex()
    $mutex.Dispose()
}
