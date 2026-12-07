param(
    [ValidateSet('Status','Start','Stop','Run','Test','Probe','Terminal','Session')][string]$Action = 'Status',
    [string]$StateDirectory = (Join-Path $PSScriptRoot '.state\pigeons'),
    [ValidateRange(1,65535)][int]$SshPort = 22,
    [ValidatePattern('^(?:[0-9a-f]{64})?$')][string]$Peer = '',
    [ValidatePattern('^(?:[A-Za-z0-9_][A-Za-z0-9_.-]{0,63})?$')][string]$SshUser = '',
    [ValidateSet('list','new','attach','close')][string]$SessionAction = 'list',
    [ValidateSet('windows','linux','darwin')][string]$TargetPlatform = 'linux',
    [ValidatePattern('^(?:[a-f0-9]{16})?$')][string]$SessionId = '',
    [string]$DirectorySnapshot = ''
)
$ErrorActionPreference = 'Stop'
[Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)
$state = [IO.Path]::GetFullPath($StateDirectory)
$binary = Join-Path $state 'pigeons.exe'
$identity = Join-Path $state 'ssh_ed25519'
$pidFile = Join-Path $state 'roost.pid'
$roostLog = Join-Path $state 'roost.out'
$roostErrors = Join-Path $state 'roost.err'
$windowsSsh = Join-Path $env:WINDIR 'System32\OpenSSH'
$ssh = Join-Path $windowsSsh 'ssh.exe'

function Get-Roost {
    if (!(Test-Path -LiteralPath $pidFile)) { return }
    $roostPid = 0
    if (![int]::TryParse((Get-Content -LiteralPath $pidFile -Raw).Trim(), [ref]$roostPid)) { return }
    $process = Get-CimInstance Win32_Process -Filter "ProcessId=$roostPid"
    if ($process.ExecutablePath -eq $binary -and $process.CommandLine -match '\sroost\s+--ssh-port\s+(\d+)(?:\s|$)') {
        return [pscustomobject]@{pid=$roostPid; port=[int]$Matches[1]}
    }
}

function Get-Status {
    $roost = Get-Roost
    $endpoint = ''
    if ($roost -and (Test-Path -LiteralPath $roostLog)) {
        $text = Get-Content -LiteralPath $roostLog -Raw
        if ($text -match 'roost is running! id:\s*([0-9a-f]{64})') { $endpoint = $Matches[1] }
    }
    $publicKey = if (Test-Path -LiteralPath "$identity.pub") { (Get-Content -LiteralPath "$identity.pub" -Raw).Trim() }
    [ordered]@{
        installed = (Test-Path -LiteralPath $binary -PathType Leaf)
        running = [bool]$roost
        endpoint = $endpoint
        ssh_port = if ($roost) { $roost.port } else { $SshPort }
        ssh_user = $env:USERNAME
        ssh_public_key = $publicKey
    }
}

function Install-Pigeons {
    if (Test-Path -LiteralPath $binary -PathType Leaf) { return }
    if ($env:PROCESSOR_ARCHITECTURE -ne 'AMD64') { throw '当前协作台的 Pigeons 安装包支持 Windows x64。' }
    $version = 'v0.2.4'
    $sha256 = '7ded7b7362e74d3c327596e9f8ad145d94bebfa9592fd0ce4de15014852e6b8b'
    $url = "https://github.com/n0-computer/pigeons/releases/download/$version/pigeons-$version-windows-x86_64.zip"
    $archive = Join-Path $state 'pigeons.download.zip'
    $pending = Join-Path $state 'pigeons.pending.exe'
    try {
        $ProgressPreference = 'SilentlyContinue'
        Invoke-WebRequest -UseBasicParsing -Uri $url -OutFile $archive -TimeoutSec 40
        if ((Get-FileHash -LiteralPath $archive -Algorithm SHA256).Hash -ne $sha256) {
            throw '官方 Pigeons 安装包的 SHA-256 不一致。'
        }
        Add-Type -AssemblyName System.IO.Compression.FileSystem
        $zip = [IO.Compression.ZipFile]::OpenRead($archive)
        try {
            $entries = @($zip.Entries | Where-Object Name -eq 'pigeons.exe')
            if ($entries.Count -ne 1) { throw '安装包中找不到唯一的 pigeons.exe。' }
            [IO.Compression.ZipFileExtensions]::ExtractToFile($entries[0],$pending,$true)
        } finally { $zip.Dispose() }
        Move-Item -LiteralPath $pending -Destination $binary
    } finally {
        Remove-Item -LiteralPath $archive,$pending -ErrorAction SilentlyContinue
    }
}

function Initialize-Identity {
    if (Test-Path -LiteralPath $identity) { return }
    $keygen = Join-Path $windowsSsh 'ssh-keygen.exe'
    if (!(Test-Path -LiteralPath $keygen)) { throw '本机找不到 Windows OpenSSH。' }
    $argsLine = '-q -t ed25519 -N "" -C "Claude-Workbench-{0}" -f "{1}"' -f $env:COMPUTERNAME,$identity
    $created = Start-Process -FilePath $keygen -ArgumentList $argsLine -WindowStyle Hidden -Wait -PassThru
    if ($created.ExitCode -ne 0) { throw '无法生成协作台设备的 SSH 密钥。' }
}

function Get-PeerConfig {
    if (!$Peer -or !$SshUser) { throw '请填写对端设备 ID 和 SSH 用户。' }
    Install-Pigeons
    Initialize-Identity
    $identityPath = $identity.Replace('\','/')
    $program = $binary.Replace('\','/')
    $knownHosts = (Join-Path $state 'known_hosts').Replace('\','/')
    $cfg = Join-Path $state "peer-$Peer-$SshUser.conf"
    $config = @"
Host peer
    HostName $Peer
    HostKeyAlias pigeons-$Peer
    User $SshUser
    ProxyCommand "$program" fly --stdio $Peer
    BatchMode yes
    IdentitiesOnly yes
    IdentityFile "$identityPath"
    UserKnownHostsFile "$knownHosts"
    StrictHostKeyChecking accept-new
    ConnectTimeout 22
    ServerAliveInterval 15
    ServerAliveCountMax 2
"@
    $temporary = "$cfg.$PID.tmp"
    try {
        [IO.File]::WriteAllText($temporary,$config + "`n",[Text.UTF8Encoding]::new($false))
        if (Test-Path -LiteralPath $cfg) { [IO.File]::Replace($temporary,$cfg,[NullString]::Value) }
        else { Move-Item -LiteralPath $temporary -Destination $cfg }
    } finally { Remove-Item -LiteralPath $temporary -ErrorAction SilentlyContinue }
    $cfg
}

function Test-Ssh {
    $cfg = Get-PeerConfig
    $log = if ($Action -eq 'Probe') { Join-Path $state "probe-$Peer-$SshUser" } else { Join-Path $state 'peer-test' }
    $out = "$log.out"
    $err = "$log.err"
    $env:RUST_LOG = 'iroh=debug'
    $remoteCommand = if ($Action -eq 'Probe') {
        'curl --fail --silent --show-error --noproxy 127.0.0.1 --max-time 5 http://127.0.0.1:18769/api/node-info'
    } else { 'hostname' }
    $clock = [Diagnostics.Stopwatch]::StartNew()
    $check = Start-Process -FilePath $ssh -ArgumentList ('-F "{0}" -n -T peer {1}' -f $cfg,$remoteCommand) -WindowStyle Hidden -RedirectStandardOutput $out -RedirectStandardError $err -PassThru
    $null = $check.Handle
    if (!$check.WaitForExit(30000)) {
        $check.Kill()
        throw 'SSH 测试超时。'
    }
    if ($check.ExitCode -eq 255 -or ($Action -eq 'Test' -and $check.ExitCode -ne 0)) {
        $detail = (Get-Content -LiteralPath $err -Tail 12 | Where-Object { $_ -notmatch 'DEBUG|TRACE' }) -join [Environment]::NewLine
        throw "SSH 连接失败（退出码 $($check.ExitCode)）。$detail"
    }
    $trace = (Get-Content -LiteralPath $err -Raw) -replace '\x1b\[[0-?]*[ -/]*[@-~]',''
    $paths = [regex]::Matches([string]$trace,'iroh::_events::path::selected:[^\r\n]*?network_path=(Ip|Relay)\(')
    $route = if ($paths.Count) { if ($paths[$paths.Count - 1].Groups[1].Value -eq 'Ip') { 'direct' } else { 'relay' } }
    if ($Action -eq 'Probe') {
        $info = $null
        if ($check.ExitCode -eq 0) {
            try { $info = Get-Content -LiteralPath $out -Raw -Encoding UTF8 | ConvertFrom-Json } catch { }
        }
        $problem = if (!$info) { 'SSH 已连接，未收到节点服务信息。' }
        elseif ($info.protocol -ne 1 -or $info.endpoint -ne $Peer) { '节点协议或设备 ID 不匹配。' }
        if ($problem) { $info = $null }
        $directory = $null
        if ($info.directory_version -eq 1 -and $DirectorySnapshot) {
            $reply = "$DirectorySnapshot.reply"
            $failure = "$DirectorySnapshot.err"
            $exchange = $null
            try {
                $post = 'curl --fail --silent --show-error --noproxy 127.0.0.1 --max-time 8 -H Content-Type:application/json --data-binary @- http://127.0.0.1:18769/api/directory'
                $exchange = Start-Process -FilePath $ssh -ArgumentList ('-F "{0}" -T peer {1}' -f $cfg,$post) -WindowStyle Hidden -RedirectStandardInput $DirectorySnapshot -RedirectStandardOutput $reply -RedirectStandardError $failure -PassThru
                $null = $exchange.Handle
                if (!$exchange.WaitForExit(22000)) { $exchange.Kill(); $exchange.WaitForExit() }
                elseif ($exchange.ExitCode -eq 0) {
                    $result = Get-Content -LiteralPath $reply -Raw -Encoding UTF8 | ConvertFrom-Json
                    if ($result.endpoint -ceq $Peer) { $directory = @($result.devices) }
                }
            } catch { }
            finally {
                if ($exchange) { $exchange.Dispose() }
                Remove-Item -LiteralPath $reply,$failure -ErrorAction SilentlyContinue
            }
        }
        [ordered]@{
            ssh_connected = $true; route = [string]$route; node = $info
            directory = $directory
            message = [string]$problem; elapsed_ms = $clock.ElapsedMilliseconds
            ssh_command = ('ssh -F "{0}" peer' -f $cfg)
        } | ConvertTo-Json -Depth 12 -Compress
        return
    }
    [ordered]@{
        host = (Get-Content -LiteralPath $out -Raw).Trim()
        peer = $Peer
        ssh_user = $SshUser
        ssh_command = ('ssh -F "{0}" peer' -f $cfg)
        route = [string]$route
    } | ConvertTo-Json -Compress
}

try {
    if ($Action -in 'Start','Run','Test','Probe','Terminal','Session') { [IO.Directory]::CreateDirectory($state) | Out-Null }
    switch ($Action) {
        'Status' { Get-Status | ConvertTo-Json -Compress }
        'Run' {
            $child = Start-Process -FilePath $binary -ArgumentList @('roost','--ssh-port',"$SshPort") -WindowStyle Hidden -RedirectStandardOutput $roostLog -RedirectStandardError $roostErrors -PassThru
            Set-Content -LiteralPath $pidFile -Value $child.Id -Encoding ASCII
            $child.WaitForExit()
            exit $child.ExitCode
        }
        'Start' {
            $existing = Get-Roost
            if ($existing) {
                if ($existing.port -ne $SshPort) { throw '请先停止本机接入再更改 SSH 端口。' }
            } else {
                $listener = [Net.Sockets.TcpClient]::new()
                try { $listener.Connect([Net.IPAddress]::Loopback,$SshPort) }
                catch { throw "本机 127.0.0.1:$SshPort 没有可连接的 SSH 服务。" }
                finally { $listener.Dispose() }
                Install-Pigeons
                Initialize-Identity
                Remove-Item -LiteralPath $roostLog,$roostErrors,$pidFile -ErrorAction SilentlyContinue
                $powershell = Join-Path $env:WINDIR 'System32\WindowsPowerShell\v1.0\powershell.exe'
                $line = '"{0}" -NoLogo -NoProfile -NonInteractive -WindowStyle Hidden -File "{1}" -Action Run -StateDirectory "{2}" -SshPort {3}' -f $powershell,$PSCommandPath,$state,$SshPort
                $created = Invoke-CimMethod -ClassName Win32_Process -MethodName Create -Arguments @{CommandLine=$line;CurrentDirectory=$state}
                if ($created.ReturnValue -ne 0) { throw "Pigeons 启动失败（$($created.ReturnValue)）。" }
            }
            for ($attempt=0; $attempt -lt 45; $attempt++) {
                $value = Get-Status
                if ($value.endpoint) { $value | ConvertTo-Json -Compress; exit 0 }
                Start-Sleep -Milliseconds 200
            }
            throw 'Pigeons 尚未报告设备 ID，请检查网络后重试。'
        }
        'Stop' {
            $roost = Get-Roost
            if ($roost) { Stop-Process -Id $roost.pid }
            Remove-Item -LiteralPath $pidFile -ErrorAction SilentlyContinue
            Get-Status | ConvertTo-Json -Compress
        }
        'Test' { Test-Ssh }
        'Probe' { Test-Ssh }
        'Session' {
            $cfg = Get-PeerConfig
            $tail = if ($SessionId) { ' ' + $SessionId } else { '' }
            $remote = if ($TargetPlatform -eq 'windows') {
                'powershell.exe -NoLogo -NoProfile -NonInteractive -Command "& (Join-Path ([Environment]::GetFolderPath(''LocalApplicationData'')) ''ClaudeWorkbench\terminal\workbench-terminal.exe'') {0}{1}"' -f $SessionAction,$tail
            } else {
                'exec "$HOME/.local/share/claude-workbench/terminal/workbench-terminal" {0}{1}' -f $SessionAction,$tail
            }
            # Windows PowerShell uses legacy native argv serialization.
            if ($PSVersionTable.PSVersion.Major -lt 7) { $remote = $remote.Replace('"', '\"') }
            if ($SessionAction -eq 'attach') { & $ssh -F $cfg -tt peer $remote }
            else { & $ssh -F $cfg -n -T peer $remote }
            exit $LASTEXITCODE
        }
        'Terminal' {
            $cfg = Get-PeerConfig
            & $ssh -F $cfg -tt peer
            if ($LASTEXITCODE) { Write-Host "SSH 已退出（$LASTEXITCODE）。可在节点面板重新连接。" }
            exit $LASTEXITCODE
        }
    }
} catch {
    [Console]::Error.WriteLine($_.Exception.Message)
    exit 1
}
