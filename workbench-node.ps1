param(
    [ValidateSet('Start','Stop','Serve','InstallAgent')][string]$Action = 'Start',
    [string]$StateDirectory,
    [ValidateRange(0,65535)][int]$SshPort = 0,
    [switch]$Workbench,
    [ValidateSet('claude-code','codex')][string]$Agent
)
$ErrorActionPreference = 'Stop'
[Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)
if (!$StateDirectory) {
    $StateDirectory = if ($Workbench) { Join-Path $PSScriptRoot '.state\pigeons' }
    else { Join-Path $env:LOCALAPPDATA 'ClaudeWorkbench\pigeons' }
}
$state = [IO.Path]::GetFullPath($StateDirectory)
$helper = Join-Path $PSScriptRoot 'pigeons-peer.ps1'
$exe = Join-Path $env:WINDIR 'System32\WindowsPowerShell\v1.0\powershell.exe'
$origin = 'http://127.0.0.1:18769'
$version = (Get-Content -LiteralPath (Join-Path $PSScriptRoot 'wevia-release.json') -Raw | ConvertFrom-Json).version
$registry = Join-Path $state 'nodes.json'
$pidFile = Join-Path $state 'nodes.pid'
$utf8 = [Text.UTF8Encoding]::new($false)
$token = [Guid]::NewGuid().ToString('N')
$peers = [ordered]@{}
$jobs = @{}
$nodeJob = $null
$nodeError = ''
$localSnapshot = $null
$localReadAt = [DateTimeOffset]::MinValue
$mode = if ($Workbench) { 'workbench' } else { 'node' }
$terminalDirectory = Join-Path $env:LOCALAPPDATA 'ClaudeWorkbench\terminal'
$terminalProgram = Join-Path $terminalDirectory 'workbench-terminal.exe'
$terminalCapability = 'terminal.sessions'
$agentIndex = Join-Path $state 'agent-devices.tsv'
$codexProvider = Join-Path $env:LOCALAPPDATA 'ClaudeWorkbench\bin\workbench.exe'
$agentSkillDirs = [ordered]@{'claude-code'='.claude\skills'; 'codex'='.agents\skills'}
$agentSkillName = 'weviar'
$legacyAgentSkillName = 'workbench-remote'
$agentSkillMarker = '<!-- Managed by Claude Workbench -->'
$claudeJob = $null
$claudeAt = [DateTimeOffset]::MinValue
$claudeDiscovery = @{label='正在检测 Claude Code';message='';ready=$false}
$weviaUpdateJob = $null
. (Join-Path $PSScriptRoot 'wevia-mcp.ps1')
. (Join-Path $PSScriptRoot 'wevia-directory.ps1')
. (Join-Path $PSScriptRoot 'wevia-update.ps1')
. (Join-Path $PSScriptRoot 'wevia-loopback.ps1')
$nodeAccountSid = [Security.Principal.WindowsIdentity]::GetCurrent().User

function Update-ClaudeDiscovery {
    if ($script:claudeJob -and $script:claudeJob.State -in 'Completed','Failed','Stopped') {
        try {
            $result = Receive-Job $script:claudeJob -ErrorAction Stop
            if (!$result) { throw 'Claude Code probe returned no status' }
            $script:claudeDiscovery = $result
        } catch {
            $script:claudeDiscovery = @{label='Claude Code 检测失败';message='请查看节点日志。';ready=$false}
            Add-Content -LiteralPath (Join-Path $state 'nodes.log') -Value $_.Exception.Message -Encoding UTF8
        } finally {
            Remove-Job $script:claudeJob -Force
            $script:claudeJob = $null
            $script:localSnapshot = $null
            $script:nextDirectoryProbe = [DateTimeOffset]::MinValue
        }
    }
    $now = [DateTimeOffset]::UtcNow
    if ($script:claudeJob -or $now -lt $script:claudeAt) { return }
    $script:claudeAt = $now.AddSeconds(60)
    $script:claudeJob = Start-Job -ArgumentList $PSScriptRoot,$state,$version -ScriptBlock {
        param($root,$state,$version)
        $ErrorActionPreference = 'Stop'
        $python = Get-Command python.exe -CommandType Application -ErrorAction SilentlyContinue | Select-Object -First 1
        if (!$python -or $python.Source -like '*\Microsoft\WindowsApps\*') {
            $cli = Get-Command $(if ($env:WEVIA_CLAUDE_CLI) { $env:WEVIA_CLAUDE_CLI } else { 'claude.exe','claude.cmd' }) -CommandType Application -ErrorAction SilentlyContinue | Select-Object -First 1
            $installed = $cli -or (Test-Path -LiteralPath (Join-Path $env:USERPROFILE '.local\bin\claude.exe'))
            if (!$installed) { return @{label='未找到 Claude Code';message='请检查该节点账户的 CLI 安装。';ready=$false} }
            return @{label='已找到 Claude Code';message='启动控制台需要此节点可用的 Python。';ready=$false}
        }
        $arch = if ($env:PROCESSOR_ARCHITECTURE -eq 'ARM64') { 'arm64' } else { 'x86_64' }
        $program = Join-Path $state "managed\workbench-terminal-$version.exe"
        $source = @('terminal-bin','output/terminal' | ForEach-Object {
            Join-Path $root "$_/windows-$arch/workbench-terminal.exe"
        } | Where-Object { Test-Path -LiteralPath $_ -PathType Leaf } | Select-Object -First 1)
        if ($source.Count -and !(Test-Path -LiteralPath $program -PathType Leaf)) {
            [IO.Directory]::CreateDirectory((Split-Path -Parent $program)) | Out-Null
            Copy-Item -LiteralPath $source[0] -Destination $program
        }
        $profile = Join-Path (Split-Path -Parent $state) 'claude-console'
        $output = & $python.Source -B (Join-Path $root 'wevia_claude.py') $profile $program
        if ($LASTEXITCODE) { throw 'Claude Code probe failed' }
        $output | ConvertFrom-Json
    }
}

function Start-TerminalService {
    $arch = if ($env:PROCESSOR_ARCHITECTURE -eq 'ARM64') { 'arm64' } else { 'x86_64' }
    foreach ($folder in 'terminal-bin','output/terminal') {
        $source = Join-Path $PSScriptRoot "$folder/windows-$arch/workbench-terminal.exe"
        if (!(Test-Path -LiteralPath $terminalProgram) -and (Test-Path -LiteralPath $source -PathType Leaf)) {
            [IO.Directory]::CreateDirectory($terminalDirectory) | Out-Null
            Copy-Item -LiteralPath $source -Destination $terminalProgram
        }
    }
    if (Test-Path -LiteralPath $terminalProgram -PathType Leaf) {
        & $terminalProgram ensure
        if ($LASTEXITCODE) { throw '终端会话服务未能启动。请查看终端目录内的 server.log。' }
    }
}

function Invoke-Pigeons {
    $raw = & $exe -NoLogo -NoProfile -NonInteractive -File $helper -StateDirectory $state @args
    if ($LASTEXITCODE) { throw '设备连接组件执行失败。' }
    $raw | ConvertFrom-Json
}

function Get-Health {
    try {
        $request = [Net.HttpWebRequest]::Create("$origin/api/node-info")
        $request.Proxy = $null
        $request.Timeout = 2500
        $response = $request.GetResponse()
        try {
            $reader = [IO.StreamReader]::new($response.GetResponseStream(),$utf8)
            $reader.ReadToEnd() | ConvertFrom-Json
        } finally { $response.Dispose() }
    } catch { }
}

function Get-OwnProcess {
    if (!(Test-Path -LiteralPath $pidFile)) { return }
    $id = 0
    if (!([int]::TryParse((Get-Content -LiteralPath $pidFile -Raw).Trim(),[ref]$id))) { return }
    $process = Get-CimInstance Win32_Process -Filter "ProcessId=$id"
    if ($process -and $process.CommandLine.Contains('"' + $PSCommandPath + '"') -and
        $process.CommandLine.Contains('"' + $state + '"') -and $process.CommandLine -match '\s-Action Serve(?:\s|$)') {
        $process
    }
}

function Write-AtomicText($destination, [string]$text) {
    $path = "$destination.$PID.tmp"
    try {
        [IO.File]::WriteAllText($path,$text,$utf8)
        if (Test-Path -LiteralPath $destination) { [IO.File]::Replace($path,$destination,[NullString]::Value) }
        else { [IO.File]::Move($path,$destination) }
    } finally { Remove-Item -LiteralPath $path -ErrorAction SilentlyContinue }
}

function Save-AgentDevices {
    $lines = foreach ($peer in $peers.Values) {
        if (!$peer.ssh_user) { continue }
        $node = if ($peer.result.node) { $peer.result.node } else { $peer.last_node }
        $name = if ($peer.name) { $peer.name } elseif ($node.name) { $node.name } else { $peer.endpoint.Substring(0,12) }
        $capabilities = @('terminal.ssh'; $node.capabilities) | Where-Object { $_ } | Select-Object -Unique
        $fields = @($peer.endpoint,$peer.ssh_user,$name,[string]$node.platform,($capabilities -join ','))
        ($fields | ForEach-Object { ([string]$_) -replace '[\x00-\x1f\x7f-\x9f]',' ' }) -join "`t"
    }
    Write-AtomicText $agentIndex ($lines -join "`n")
}

function Save-Peers {
    Write-AtomicText $registry (ConvertTo-Json -InputObject @($peers.Values) -Depth 7)
    Save-AgentDevices
}

function Get-AgentSkillFile([string]$agent, [string]$skillName = $agentSkillName) {
    Join-Path $HOME (Join-Path $agentSkillDirs[$agent] "$skillName\SKILL.md")
}

function Install-NodeCli {
    $arch = if ($env:PROCESSOR_ARCHITECTURE -eq 'ARM64') { 'arm64' } else { 'x86_64' }
    $source = foreach ($folder in 'terminal-bin','output/terminal') {
        $candidate = Join-Path $PSScriptRoot "$folder/windows-$arch/workbench.exe"
        if (Test-Path -LiteralPath $candidate -PathType Leaf) { $candidate; break }
    }
    if (!$source) { throw '节点包缺少此平台的 Workbench CLI。' }
    $program = Join-Path $state 'agent-bin\workbench.exe'
    $sourceHash = (Get-FileHash -LiteralPath $source).Hash
    foreach ($destination in $program,$codexProvider) {
        if ((Test-Path -LiteralPath $destination) -and (Get-FileHash -LiteralPath $destination).Hash -eq $sourceHash) { continue }
        [IO.Directory]::CreateDirectory((Split-Path -Parent $destination)) | Out-Null
        $temp = "$destination.$PID.tmp"
        try {
            Copy-Item -LiteralPath $source -Destination $temp
            if (Test-Path -LiteralPath $destination) { [IO.File]::Replace($temp,$destination,[NullString]::Value) }
            else { [IO.File]::Move($temp,$destination) }
        } finally { Remove-Item -LiteralPath $temp -ErrorAction SilentlyContinue }
    }
    $program
}

function Write-AgentSkillFiles($templateRoot, $destination, $invocation) {
    $entry = [IO.File]::ReadAllText((Join-Path $templateRoot 'SKILL.md'),$utf8)
    $references = @(Get-ChildItem -LiteralPath (Join-Path $templateRoot 'references') -File -Filter '*.md')
    if (!$references.Count) { throw '节点包缺少 Skill 参考文件' }
    foreach ($link in [regex]::Matches($entry,'\]\(references/([^)]*)\)')) {
        if ($link.Groups[1].Value -cnotin $references.Name) { throw "节点包缺少 Skill 参考文件：$link" }
    }
    $files = @($references | ForEach-Object { 'references/' + $_.Name }) + @('SKILL.md')
    $targets = @($destination) + @((@('references') + $files) | ForEach-Object { Join-Path $destination $_ })
    foreach ($target in $targets) {
        $item = Get-Item -LiteralPath $target -Force -ErrorAction SilentlyContinue
        if ($item -and ($item.Attributes -band [IO.FileAttributes]::ReparsePoint)) {
            throw "已存在用户链接，请保留或重命名后再接入：$($item.FullName)"
        }
    }
    $pending = [ordered]@{}
    foreach ($relative in $files) {
        $target = Join-Path $destination $relative
        $content = [IO.File]::ReadAllText((Join-Path $templateRoot $relative),$utf8)
        if (!$content.Contains($agentSkillMarker)) { throw "Skill 模板缺少托管标识：$relative" }
        $content = $content.Replace('__WORKBENCH_COMMAND__',$invocation)
        if (Test-Path -LiteralPath $target) {
            $previous = [IO.File]::ReadAllText($target,$utf8)
            if (!$previous.Contains($agentSkillMarker)) { throw "已存在用户文件，请保留或重命名后再接入：$target" }
            if ($previous -ceq $content) { continue }
        }
        $pending[$target] = $content
    }
    foreach ($target in $pending.Keys) {
        [IO.Directory]::CreateDirectory((Split-Path -Parent $target)) | Out-Null
        Write-AtomicText $target $pending[$target]
    }
}

function Install-AgentSkill([string]$agent) {
    if ($agent -cnotin 'claude-code','codex') { throw '请选择 Claude Code 或 Codex。' }
    $skill = Get-AgentSkillFile $agent
    $program = Install-NodeCli
    Save-AgentDevices
    $invocation = "& '" + $program.Replace("'","''") + "'"
    $templateRoot = Join-Path $PSScriptRoot "skills/$agentSkillName"
    try {
        Write-AgentSkillFiles $templateRoot (Split-Path -Parent $skill) $invocation
        @{accepted=$true; installed=$true; skill=$skill}
    } catch [UnauthorizedAccessException] {
        $staged = Join-Path $state "agent-skills/$agentSkillName/SKILL.md"
        Write-AgentSkillFiles $templateRoot (Split-Path -Parent $staged) $invocation
        $command = "& '" + $PSCommandPath.Replace("'","''") + "' -Action InstallAgent -Agent $agent -StateDirectory '" + $state.Replace("'","''") + "'"
        @{accepted=$true; installed=$false; skill=$skill; staged_skill=$staged; command=$command;
          message='当前进程无权写入 Agent 的用户级 Skill 目录。请从普通 PowerShell 执行下面的安装命令。'}
    }
}

function New-Peer($id,$user,$name) {
    [ordered]@{
        endpoint = $id; ssh_user = $user; name = $name
        result = $null; last_node = $null; last_checked = $null; last_seen = $null; error = ''
    }
}

function Read-Peers {
    if (Test-Path -LiteralPath $registry) {
        foreach ($value in (Get-Content -LiteralPath $registry -Raw -Encoding UTF8 | ConvertFrom-Json)) {
            if ($null -eq $value) { continue }
            $entry = New-Peer $value.endpoint $value.ssh_user $value.name
            # Match the legacy probe's capability set even for imported records.
            foreach ($node in @($value.result.node, $value.last_node)) {
                if ($node -and $node.capabilities) {
                    $node.capabilities = @($node.capabilities | Where-Object { $_ -notlike 'android.*' })
                }
            }
            $entry.result = $value.result
            $entry.last_node = if ($value.result.node) { $value.result.node } else { $value.last_node }
            $entry.last_checked = $value.last_checked
            $entry.last_seen = $value.last_seen
            $entry.error = $value.error
            $peers[$entry.endpoint] = $entry
        }
        return
    }
    foreach ($file in (Get-ChildItem -LiteralPath $state -Filter 'peer-*.conf' -File)) {
        if ($file.Name -match '^peer-([0-9a-f]{64})-([A-Za-z0-9_][A-Za-z0-9_.-]{0,63})\.conf$') {
            $peers[$Matches[1]] = New-Peer $Matches[1] $Matches[2] ''
        }
    }
    Save-Peers
}

function Start-Check($entry) {
    $id = $entry.endpoint
    if ($jobs.ContainsKey($id) -or $jobs.Count -ge 4) { return }
    $payload = Join-Path $state ("directory-$id-" + [Guid]::NewGuid().ToString('N') + '.tmp')
    Write-AtomicText $payload (ConvertTo-Json -InputObject @{recipient=$id;devices=@(Get-WeviaDirectory)} -Depth 6 -Compress)
    try {
    $jobs[$id] = Start-Job -ArgumentList $exe,$helper,$state,$id,$entry.ssh_user,$payload -ScriptBlock {
        param($exe,$helper,$state,$peer,$user,$payload)
        [Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)
        $raw = & $exe -NoLogo -NoProfile -NonInteractive -File $helper -StateDirectory $state -Action Probe -Peer $peer -SshUser $user -DirectorySnapshot $payload
        if ($LASTEXITCODE -ne 0) { throw 'SSH 握手或登录失败，请检查对端接入和公钥授权。' }
        $raw | ConvertFrom-Json
    }
    $jobs[$id] | Add-Member -NotePropertyName 'DirectoryPayload' -NotePropertyValue $payload
    } catch {
        Remove-Item -LiteralPath $payload -ErrorAction SilentlyContinue
        throw
    }
}

function Receive-Checks {
    $changed = $false
    foreach ($id in @($jobs.Keys)) {
        $job = $jobs[$id]
        if ($job.State -notin 'Completed','Failed','Stopped') { continue }
        $jobs.Remove($id)
        try {
            $entry = $peers[$id]
            if (!$entry) { continue }
            $entry.last_checked = [DateTimeOffset]::UtcNow.ToString('o')
            $changed = $true
            try {
                $value = Receive-Job $job -ErrorAction Stop
                if (!$value.ssh_connected) { throw '未收到 SSH 探测结果。' }
                # Retain only the peer metadata this protocol displays.
                $entry.result = @{
                    ssh_connected = $true; route = $value.route; elapsed_ms = $value.elapsed_ms
                    ssh_command = $value.ssh_command; message = $value.message
                    node = if ($value.node) {
                        @{
                            name=$value.node.name; version=$value.node.version; mode=$value.node.mode
                            platform=$value.node.platform; capabilities=@($value.node.capabilities | Where-Object { $_ -in 'terminal.ssh','terminal.sessions','agent.claude-code','agent.claude-code.console','agent.codex','agent.codex.delegate' })
                        }
                    }
                }
                if ($entry.result.node) { $entry.last_node = $entry.result.node }
                $entry.last_seen = $entry.last_checked
                $entry.error = ''
                if ($null -ne $value.directory) { $null = Get-WeviaDirectory -incoming $value.directory }
                elseif ($value.node -and $value.node.platform -and $value.node.name) {
                    $null = Get-WeviaDirectory -incoming @(@{id=$id;name=$value.node.name
                        platform=$value.node.platform;capabilities=@($value.node.capabilities | Where-Object { $_ });revision=0})
                }
            } catch { $entry.result = $null; $entry.error = $_.Exception.Message }
        } finally {
            if ($job.DirectoryPayload) { Remove-Item -LiteralPath $job.DirectoryPayload -ErrorAction SilentlyContinue }
            Remove-Job $job -Force
        }
    }
    if ($changed) {
        try { Save-Peers }
        catch { $script:nodeError = '无法保存节点状态：' + $_.Exception.Message }
    }
    if ($script:nodeJob -and $script:nodeJob.State -in 'Completed','Failed','Stopped') {
        try { $null = Receive-Job $script:nodeJob -ErrorAction Stop }
        catch { $script:nodeError = $_.Exception.Message }
        finally {
            Remove-Job $script:nodeJob -Force
            $script:nodeJob = $null
            $script:localSnapshot = $null
        }
    }
}

function Get-LocalNode {
    $now = [DateTimeOffset]::UtcNow
    if ($script:localSnapshot -and ($now - $script:localReadAt).TotalSeconds -lt 5) {
        return $script:localSnapshot
    }
    $connection = Invoke-Pigeons -Action Status
    $codexAvailable = $false
    # wevia_claude verifies the current account, TLS descriptor, state and version.
    # The fixed HTTP owner port does not serve the console.
    $claudeAvailable = $script:claudeDiscovery.ready
    if (Test-Path -LiteralPath $codexProvider -PathType Leaf) {
        & $codexProvider codex-provider probe
        $codexAvailable = $LASTEXITCODE -eq 0
    }
    $capabilities = @(
        if ($connection.running) { 'terminal.ssh' }
        if (Test-Path -LiteralPath $terminalProgram -PathType Leaf) {
            try {
                & $terminalProgram ping 2>$null
                if ($LASTEXITCODE -eq 0) { $terminalCapability }
            } catch { }
        }
        if ($codexAvailable) { 'agent.codex'; 'agent.codex.delegate' }
        if ($claudeAvailable) { 'agent.claude-code'; 'agent.claude-code.console' }
    )
    $script:localSnapshot = [ordered]@{
        protocol = 1; endpoint = [string]$connection.endpoint
        name = $(if ($deviceSettings.name) { $deviceSettings.name } else { $env:COMPUTERNAME })
        version = $version; mode = $mode; platform = 'windows'
        capabilities = $capabilities
        running = $connection.running; ssh_port = $connection.ssh_port
        ssh_public_key = $connection.ssh_public_key
    }
    $script:localReadAt = $now
    $script:localSnapshot
}

function Get-Panel {
    $node = Get-LocalNode
    $workbenchEndpoint = $null
    $binding = Join-Path $state 'workbench-endpoint'
    if ($Workbench -and (Test-Path -LiteralPath $binding -PathType Leaf)) {
        $endpoint = (Get-Content -LiteralPath $binding -Raw).Trim().ToLowerInvariant()
        if ($endpoint -match '^[0-9a-f]{64}$' -and $peers.Contains($endpoint)) { $workbenchEndpoint = $endpoint }
    }
    [ordered]@{
        local = $node; directory=@(Get-WeviaDirectory $node); directory_self=(Get-DirectorySelf $node); peers = @(
            foreach ($entry in $peers.Values) {
                $record = [ordered]@{}
                foreach ($key in $entry.Keys) { $record[$key] = $entry[$key] }
                $record.checking = $jobs.ContainsKey($entry.endpoint)
                $record
            }
        )
        csrf = $token; busy = [bool]$nodeJob; message = $nodeError
        custom_name = $deviceSettings.name; claude_discovery = $script:claudeDiscovery
        update = Get-WeviaUpdateStatus $state
        workbench_endpoint = $workbenchEndpoint
        agent_skills = @($agentSkillDirs.Keys | Where-Object {
            $skillFile = Get-AgentSkillFile $_
            (Test-Path -LiteralPath $skillFile -PathType Leaf) -and [IO.File]::ReadAllText($skillFile,$utf8).Contains($agentSkillMarker)
        })
    }
}

function Open-PeerTerminal($entry) {
    if ((Get-Process -Id $PID).SessionId -eq 0) {
        $config = Join-Path $state "peer-$($entry.endpoint)-$($entry.ssh_user).conf"
        $command = '& "{0}" -NoProfile -File "{1}" -Action Terminal -StateDirectory "{2}" -Peer {3} -SshUser {4}' -f $exe,$helper,$state,$entry.endpoint,$entry.ssh_user
        if (Test-Path -LiteralPath $config) { $command = 'ssh -F "{0}" -tt peer' -f $config }
        return @{
            accepted=$true; launched=$false; ssh_command=$command
            message='节点服务在后台会话中。请在这台设备打开节点面板，或从本机终端运行连接命令。'
        }
    }
    $arguments = '-NoLogo -NoProfile -NoExit -File "{0}" -Action Terminal -StateDirectory "{1}" -Peer {2} -SshUser {3}' -f $helper,$state,$entry.endpoint,$entry.ssh_user
    $terminal = Start-Process -FilePath $exe -ArgumentList $arguments -WorkingDirectory $PSScriptRoot -WindowStyle Normal -PassThru
    @{accepted=$true; launched=$true; pid=$terminal.Id}
}

function Invoke-TerminalOperation($request) {
    $operation = $request.action.Substring('terminal-'.Length)
    $id = [string]$request.session_id
    if ($operation -in 'attach','close') {
        if ($id -cnotmatch '^[a-f0-9]{16}$') { throw '终端会话 ID 无效。' }
    } else { $id = '' }
    $local = $request.endpoint -eq 'local'
    if ($local) {
        if (!(Test-Path -LiteralPath $terminalProgram -PathType Leaf)) { throw '此设备尚未安装终端会话服务。' }
        $program = $terminalProgram
        $arguments = "$operation $id".TrimEnd()
    } else {
        if (!$peers.Contains([string]$request.endpoint)) { throw '请选择已配对的节点。' }
        $peer = $peers[$request.endpoint]
        $platform = [string]$peer.result.node.platform
        if ($platform -notin 'windows','linux','darwin' -or $terminalCapability -notin $peer.result.node.capabilities) {
            throw '对端尚未公布终端会话服务。请更新对端并重新探测。'
        }
        $program = $exe
        $arguments = '-NoLogo -NoProfile -File "{0}" -Action Session -StateDirectory "{1}" -Peer {2} -SshUser {3} -TargetPlatform {4} -SessionAction {5}' -f $helper,$state,$peer.endpoint,$peer.ssh_user,$platform,$operation
        if ($id) { $arguments += " -SessionId $id" }
    }
    if ($operation -eq 'attach') {
        if ((Get-Process -Id $PID).SessionId -eq 0) {
            return @{accepted=$true; launched=$false; ssh_command=('& "{0}" {1}' -f $program,$arguments)}
        }
        $p = Start-Process -FilePath $program -ArgumentList $arguments -WindowStyle Normal -PassThru
        return @{accepted=$true; launched=$true; pid=$p.Id}
    }
    $out = Join-Path $state "terminal-$PID.out"
    $err = Join-Path $state "terminal-$PID.err"
    try {
        $p = Start-Process -FilePath $program -ArgumentList $arguments -WindowStyle Hidden -RedirectStandardOutput $out -RedirectStandardError $err -PassThru
        $null = $p.Handle
        if (!$p.WaitForExit(30000)) { $p.Kill(); throw '终端会话请求超时。' }
        if ($p.ExitCode -ne 0) {
            $message = (Get-Content -LiteralPath $err -Raw -Encoding UTF8).Trim()
            if (!$message) { $message = '终端会话服务无响应。' }
            throw $message
        }
        $raw = Get-Content -LiteralPath $out -Raw -Encoding UTF8
        switch ($operation) {
            'list' {
                $decoded = ConvertFrom-Json -InputObject $raw
                $sessions = @(foreach ($record in $decoded) {
                    if ($record.id) { @{id=[string]$record.id; pid=[int]$record.pid; attached=[bool]$record.attached} }
                })
                @{sessions=$sessions}
            }
            'new' { @{session=($raw | ConvertFrom-Json)} }
            'close' { @{accepted=$true} }
        }
    } finally { Remove-Item -LiteralPath $out,$err -ErrorAction SilentlyContinue }
}

function Read-NodeInput($request, [int]$maximum = 8192, [switch]$Mcp, [switch]$Directory) {
    $source = $request.Headers['Origin']
    if (($Directory -and $source) -or ($Mcp -and $source -and $source -ne $origin) -or
        (!$Directory -and !$Mcp -and ($source -ne $origin -or $request.Headers['X-Workbench-Node'] -cne $token))) {
        throw [UnauthorizedAccessException]::new('请求来源无效。')
    }
    if ($request.ContentLength64 -lt 1 -or $request.ContentLength64 -gt $maximum -or
        $request.ContentType -notlike 'application/json*') { throw '请求格式无效。' }
    $reader = [IO.StreamReader]::new($request.InputStream,$utf8)
    try { $reader.ReadToEnd() | ConvertFrom-Json }
    finally { $reader.Dispose() }
}

function Read-Operation($request) {
    $inputValue = Read-NodeInput $request
    $id = [string]$inputValue.endpoint
    switch ($inputValue.action) {
        'storage-sources' {
            return @{available=$false;sources=@();warning='当前 PowerShell 节点未提供存储功能，请从原生 Wevia 节点入口打开存储。'}
        }
        'storage-status' { return @{jobs=@()} }
        { $_ -in 'update-check','update-install' } {
            if ($script:weviaUpdateJob -and !$script:weviaUpdateJob.HasExited) { throw '已有更新操作在进行。' }
            if ($script:weviaUpdateJob) { $script:weviaUpdateJob.Dispose() }
            $step = $_.Substring('update-'.Length)
            $expected = if ($step -eq 'install') { [string]$inputValue.version } else { '' }
            $script:weviaUpdateJob = Start-WeviaUpdateWorker $step $state $PID $expected ([bool]$Workbench)
            return @{accepted=$true}
        }
        'rename-node' {
            $deviceSettings.name = Get-ValidDeviceName $inputValue.name
            Write-AtomicText $devicePath (ConvertTo-Json -InputObject $deviceSettings -Compress)
            $script:localSnapshot = $null
            $null = Get-WeviaDirectory
            $script:nextDirectoryProbe = [DateTimeOffset]::MinValue
            return @{accepted=$true}
        }
        { $_ -in 'enable','disable' } {
            if ($script:nodeJob) { throw '本机接入正在更新。' }
            $port = 22
            if ($_ -eq 'enable' -and (![int]::TryParse([string]$inputValue.ssh_port,[ref]$port) -or
                $port -lt 1 -or $port -gt 65535)) { throw 'SSH 端口必须在 1 到 65535 之间。' }
            $verb = if ($_ -eq 'enable') { 'Start' } else { 'Stop' }
            $script:nodeError = ''
            $script:nodeJob = Start-Job -ArgumentList $exe,$helper,$state,$verb,$port -ScriptBlock {
                param($exe,$helper,$state,$verb,$port)
                [Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)
                $raw = & $exe -NoLogo -NoProfile -NonInteractive -File $helper -StateDirectory $state -Action $verb -SshPort $port
                if ($LASTEXITCODE) { throw '无法更新本机节点接入，请检查本机 SSH 和 Pigeons。' }
                $raw
            }
        }
        'save' {
            $id = $id.ToLowerInvariant()
            $user = [string]$inputValue.ssh_user
            $name = ([string]$inputValue.name).Trim()
            if ($id -notmatch '^[0-9a-f]{64}$') { throw '请输入完整的 Pigeons 设备 ID。' }
            if ($user -notmatch '^[A-Za-z0-9_][A-Za-z0-9_.-]{0,63}$') { throw '请输入有效的 SSH 用户名。' }
            if ($name.Length -gt 80) { throw '设备名称最多 80 个字符。' }
            if ($id -eq (Get-DirectorySelf (Get-LocalNode))) { throw '这是本机节点。' }
            if ($jobs.ContainsKey($id)) { throw '此节点正在探测。' }
            if ($peers.Contains($id) -and $peers[$id].ssh_user -ceq $user) { $peers[$id].name = $name }
            else {
                if ($peers.Contains($id)) {
                    Remove-Item -LiteralPath (Join-Path $state "peer-$id-$($peers[$id].ssh_user).conf") -ErrorAction SilentlyContinue
                }
                Close-WeviaPeerComponents $id
                $peers[$id] = New-Peer $id $user $name
            }
            Save-Peers
            Start-Check $peers[$id]
        }
        'forget' {
            if ($jobs.ContainsKey($id)) { throw '此节点正在探测。' }
            if (!$peers.Contains($id)) { throw '节点不存在。' }
            Remove-Item -LiteralPath (Join-Path $state "peer-$id-$($peers[$id].ssh_user).conf") -ErrorAction SilentlyContinue
            $peers.Remove($id)
            Close-WeviaPeerComponents $id
            Save-Peers
        }
        'check' {
            if (!$peers.Contains($id)) { throw '节点不存在。' }
            if ($jobs.Count -ge 4 -and !$jobs.ContainsKey($id)) { throw '正在核验其他节点，请稍后再试。' }
            Start-Check $peers[$id]
        }
        'terminal' {
            if (!$peers.Contains($id)) { throw '请选择已配对的节点。' }
            return Open-PeerTerminal $peers[$id]
        }
        'claude-open' { return @{url=(Get-WeviaComponent $id $claudeCapability) + '/'} }
        'detect-claude' {
            $script:claudeAt = [DateTimeOffset]::MinValue
            $script:claudeDiscovery.label = '正在检测 Claude Code'
            $null = Update-ClaudeDiscovery
        }
        'agent-install' { return Install-AgentSkill $inputValue.agent }
        {$_ -in 'terminal-list','terminal-new','terminal-attach','terminal-close'} {
            return Invoke-TerminalOperation $inputValue
        }
        { $_ -in 'refresh','recheck' } {
            $before = [DateTimeOffset]::UtcNow.AddMinutes(-1)
            foreach ($entry in $peers.Values) {
                if ($_ -eq 'recheck' -or !$entry.last_checked -or [DateTimeOffset]::Parse($entry.last_checked) -lt $before) {
                    Start-Check $entry
                }
            }
        }
        default { throw '未知节点操作。' }
    }
    @{accepted=$true}
}

function Send($response,[int]$status,[string]$type,[string]$body) {
    $bytes = $utf8.GetBytes($body)
    try {
        $response.StatusCode = $status
        $response.ContentType = "$type; charset=utf-8"
        $response.Headers['Cache-Control'] = 'no-store'
        $response.Headers['X-Content-Type-Options'] = 'nosniff'
        $response.Headers['Content-Security-Policy'] = "default-src 'self'; frame-ancestors 'none'; base-uri 'none'; script-src 'self' 'nonce-$token'; style-src 'self' 'unsafe-inline'; img-src 'self' data:"
        $response.ContentLength64 = $bytes.Length
        $response.OutputStream.Write($bytes,0,$bytes.Length)
    } catch {
        # HttpListener can wrap a closed client in several .NET exceptions.
        # Failure to send this response must not stop the node listener.
    }
    finally {
        try { $response.Close() } catch { }
    }
}

function Handle($context) {
    $r = $context.Request
    $response = $context.Response
    if ($r.UserHostName -ne '127.0.0.1:18769' -or !(Test-WeviaLoopbackOwner $r)) {
        Send $response 403 'text/plain' 'Node account required'
        return
    }
    $asset = $null
    $type = 'application/json'
    $status = 200
    try {
        $value = switch ("$($r.HttpMethod) $($r.Url.AbsolutePath)") {
            'GET /' { $asset = 'nodes.html'; $type = 'text/html' }
            'GET /projects.js' { $asset = 'projects.js'; $type = 'application/javascript' }
            'GET /console-ui.js' { $asset = 'console-ui.js'; $type = 'application/javascript' }
            'GET /projects.css' { $asset = 'projects.css'; $type = 'text/css' }
            'GET /resources.css' { $asset = 'resources.css'; $type = 'text/css' }
            'GET /messages.js' { $asset = 'messages.js'; $type = 'application/javascript' }
            'GET /messages.css' { $asset = 'messages.css'; $type = 'text/css' }
            'GET /android-control.js' { $asset = 'android-control.js'; $type = 'application/javascript' }
            'GET /vendor/markdown-it.min.js' { $asset = 'vendor/markdown-it.min.js'; $type = 'application/javascript' }
            'GET /agents.js' { $asset = 'agents.js'; $type = 'application/javascript' }
            'GET /streaming-markdown.js' { $asset = 'streaming-markdown.js'; $type = 'application/javascript' }
            'GET /ai-runtime.js' { $asset = 'ai-runtime.js'; $type = 'application/javascript' }
            'GET /ai-runtime.css' { $asset = 'ai-runtime.css'; $type = 'text/css' }
            'GET /agent-tools.js' { $asset = 'agent-tools.js'; $type = 'application/javascript' }
            'GET /agents.css' { $asset = 'agents.css'; $type = 'text/css' }
            'GET /management.js' { $asset = 'management.js'; $type = 'application/javascript' }
            'GET /nodes.js' { $asset = 'nodes.js'; $type = 'application/javascript' }
            'GET /storage.css' { $asset = 'storage.css'; $type = 'text/css' }
            'GET /storage.js' { $asset = 'storage.js'; $type = 'application/javascript' }
            'GET /wevia-ui.css' { $asset = 'wevia-ui.css'; $type = 'text/css' }
            'GET /nodes.css' { $asset = 'nodes.css'; $type = 'text/css' }
            'GET /favicon.ico' { $status = 204; $type = 'image/x-icon' }
            'GET /mcp' { $status = 405; @{error='Use JSON-RPC POST'} }
            'GET /api/node-info' {
                $local = Get-LocalNode
                @{
                    protocol=$local.protocol; endpoint=$local.endpoint; name=$local.name; version=$local.version
                    mode=$local.mode; platform=$local.platform; capabilities=$local.capabilities; directory_version=1
                }
            }
            'GET /api/nodes' { Get-Panel }
            'POST /api/nodes' { Read-Operation $r }
            'POST /api/directory' {
                $inputValue = Read-NodeInput $r (4 * 1024 * 1024) -Directory
                $local = Get-LocalNode
                if (!$local.endpoint -or $inputValue.recipient -cne $local.endpoint -or $inputValue.devices -isnot [array]) {
                    throw '共享目录请求无效。'
                }
                @{endpoint=$local.endpoint;devices=@(Get-WeviaDirectory $local $inputValue.devices)}
            }
            'POST /mcp' {
                $rpc = Invoke-WeviaMcp $r
                if ($null -eq $rpc) { $status = 202 } else { $rpc }
            }
            default { $status = 404; @{error='入口不存在。'} }
        }
        $body = if ($asset) { [IO.File]::ReadAllText((Join-Path $PSScriptRoot $asset),$utf8) }
        elseif ($status -in 202,204) { '' }
        else { ConvertTo-Json -InputObject $value -Depth 40 -Compress }
    } catch {
        $status = if ($_.Exception -is [UnauthorizedAccessException]) { 403 } else { 400 }
        $type = 'application/json'
        $body = ConvertTo-Json @{error=$_.Exception.Message} -Compress
    }
    Send $response $status $type $body
}

try {
    if ($Action -in 'Start','Stop','InstallAgent') {
        $target = Get-WeviaUpdateTarget $state
        if ($target.runtime -eq 'rust') {
            $result = Invoke-WeviaNativeEntry $target $Action $state ([bool]$Workbench) $SshPort $Agent
            if ($result.output) { $result.output }
            exit $result.exit_code
        }
        $selected = $target.root
        if ($selected -ne $PSScriptRoot) {
            $forward = @('-NoLogo','-NoProfile','-NonInteractive','-File',(Join-Path $selected 'workbench-node.ps1'),
                         '-Action',$Action,'-StateDirectory',$state)
            if ($SshPort) { $forward += @('-SshPort',$SshPort) }
            if ($Workbench) { $forward += '-Workbench' }
            if ($Agent) { $forward += @('-Agent',$Agent) }
            & $exe @forward
            exit $LASTEXITCODE
        }
    }
    if ($Action -eq 'Stop') {
        $process = Get-OwnProcess
        if ($process) {
            Stop-Process -Id $process.ProcessId
            Remove-Item -LiteralPath $pidFile -ErrorAction SilentlyContinue
        }
        exit 0
    }
    [IO.Directory]::CreateDirectory($state) | Out-Null
    if ($Action -eq 'InstallAgent') {
        Read-Peers
        Read-WeviaDirectory
        $result = Install-AgentSkill $Agent
        $result | ConvertTo-Json -Compress
        if ($result.installed) { exit 0 }
        exit 1
    }
    if ($Action -eq 'Start') {
        if ($SshPort) { $null = Invoke-Pigeons -Action Start -SshPort $SshPort }
        if ((Get-Process -Id $PID).SessionId -ne 0) {
            $background = Get-OwnProcess
            if ($background -and $background.SessionId -eq 0) {
                Stop-Process -Id $background.ProcessId
                Wait-Process -Id $background.ProcessId -Timeout 5 -ErrorAction SilentlyContinue
            }
        }
        if (!(Get-Health)) {
            $command = '"{0}" -NoLogo -NoProfile -NonInteractive -WindowStyle Hidden -File "{1}" -Action Serve -StateDirectory "{2}"' -f $exe,$PSCommandPath,$state
            if ($Workbench) { $command += ' -Workbench' }
            $created = Invoke-CimMethod -ClassName Win32_Process -MethodName Create -Arguments @{CommandLine=$command;CurrentDirectory=$PSScriptRoot}
            if ($created.ReturnValue -ne 0) { throw "无法启动节点服务（$($created.ReturnValue)）。" }
            for ($attempt = 0; $attempt -lt 30; $attempt++) {
                if (Get-Health) { break }
                Start-Sleep -Milliseconds 200
            }
        }
        if (!(Get-Health)) { throw '节点面板未能启动，请查看 nodes.log。' }
        @{url="$origin/"} | ConvertTo-Json -Compress
        exit 0
    }

    $listener = [Net.HttpListener]::new()
    $listener.IgnoreWriteExceptions = $true
    $listener.Prefixes.Add("$origin/")
    $listener.Start()
    try {
        try { Start-TerminalService } catch { Add-Content -LiteralPath (Join-Path $state 'nodes.log') -Value $_.Exception.Message -Encoding UTF8 }
        Set-Content -LiteralPath $pidFile -Value $PID -Encoding Ascii
        Read-Peers
        Read-WeviaDirectory
        try {
            $program = Install-NodeCli
            $invocation = "& '" + $program.Replace("'","''") + "'"
            foreach ($agent in $agentSkillDirs.Keys) {
                $entry = Get-AgentSkillFile $agent
                $registered = if (Test-Path -LiteralPath $entry) { $entry } else { Get-AgentSkillFile $agent $legacyAgentSkillName }
                if (!(Test-Path -LiteralPath $registered -PathType Leaf)) { continue }
                $text = [IO.File]::ReadAllText($registered,$utf8)
                if ($text.Contains($agentSkillMarker) -and
                        [regex]::IsMatch($text, '(?m)^' + [regex]::Escape($invocation) + ' ')) {
                    try { Write-AgentSkillFiles (Join-Path $PSScriptRoot "skills/$agentSkillName") (Split-Path -Parent $entry) $invocation }
                    catch { Add-Content -LiteralPath (Join-Path $state 'nodes.log') -Value $_.Exception.Message -Encoding UTF8 }
                }
            }
        } catch { Add-Content -LiteralPath (Join-Path $state 'nodes.log') -Value $_.Exception.Message -Encoding UTF8 }
        Save-AgentDevices
        $next = $listener.GetContextAsync()
        while ($listener.IsListening) {
            Receive-Checks
            Update-ClaudeDiscovery
            Start-DirectoryProbe
            if (!$next.Wait(500)) { continue }
            Handle ($next.GetAwaiter().GetResult())
            $next = $listener.GetContextAsync()
        }
    } finally {
        $listener.Close()
        Close-WeviaPeerComponents
        foreach ($job in $jobs.Values) {
            Remove-Job $job -Force
            if ($job.DirectoryPayload) { Remove-Item -LiteralPath $job.DirectoryPayload -ErrorAction SilentlyContinue }
        }
        if ($nodeJob) { Remove-Job $nodeJob -Force }
        if ($script:claudeJob) { Remove-Job $script:claudeJob -Force }
        Remove-Item -LiteralPath $pidFile -ErrorAction SilentlyContinue
    }
} catch {
    $message = $_.Exception.Message
    if ($Action -eq 'Serve') { Add-Content -LiteralPath (Join-Path $state 'nodes.log') -Value $message -Encoding UTF8 }
    [Console]::Error.WriteLine($message)
    exit 1
}
