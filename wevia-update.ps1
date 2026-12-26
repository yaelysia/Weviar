param(
    [ValidateSet('check','install')][string]$WeviaUpdateOperation,
    [string]$WeviaUpdateState,
    [int]$WeviaUpdateNodePid,
    [string]$WeviaUpdateVersion,
    [switch]$WeviaUpdateWorkbench
)

function Read-WeviaUpdateFile([string]$file) {
    if (!(Test-Path -LiteralPath $file -PathType Leaf)) { return }
    $share = [IO.FileShare]::ReadWrite -bor [IO.FileShare]::Delete
    $stream = [IO.File]::Open($file,[IO.FileMode]::Open,[IO.FileAccess]::Read,$share)
    $reader = [IO.StreamReader]::new($stream,[Text.Encoding]::UTF8)
    try { $reader.ReadToEnd() | ConvertFrom-Json }
    finally { $reader.Dispose() }
}

function Write-WeviaUpdateFile([string]$file,$value) {
    $temp = "$file.$PID.tmp"
    try {
        [IO.File]::WriteAllText($temp,(ConvertTo-Json -InputObject $value -Compress),[Text.UTF8Encoding]::new($false))
        if ([IO.File]::Exists($file)) { [IO.File]::Replace($temp,$file,[NullString]::Value) }
        else { [IO.File]::Move($temp,$file) }
    } finally { Remove-Item -LiteralPath $temp -ErrorAction SilentlyContinue }
}

# An already selected slot may be Alpha. The release discovery and install
# paths still accept stable releases only.
function ConvertTo-WeviaVersionKey([string]$value) {
    if ($value -cnotmatch '^(0|[1-9][0-9]{0,5})\.(0|[1-9][0-9]{0,5})\.(0|[1-9][0-9]{0,5})(?:-alpha\.([1-9][0-9]{0,5}))?\z') {
        throw '发布版本号无效。'
    }
    $rank = if ($Matches[4]) { [int]$Matches[4] } else { 1000000 }
    [version]::new([int]$Matches[1], [int]$Matches[2], [int]$Matches[3], $rank)
}

function Get-WeviaReleaseTarget([string]$root,[string]$expected='') {
    $root = [IO.Path]::GetFullPath($root)
    $legacy = Join-Path $root 'workbench-node.ps1'
    if (Test-Path -LiteralPath $legacy -PathType Leaf) {
        $app = $root
        $runtime = 'legacy'
        $launcher = $legacy
        $pidName = 'nodes.pid'
    } else {
        $app = Join-Path $root 'app'
        $runtime = 'rust'
        $launcher = Join-Path $root 'Wevia.exe'
        $pidName = 'node.pid'
    }
    $manifest = Read-WeviaUpdateFile (Join-Path $app 'wevia-release.json')
    $null = ConvertTo-WeviaVersionKey $manifest.version
    if (!$manifest -or
        ($expected -and $manifest.version -cne $expected) -or
        ($runtime -eq 'rust' -and $manifest.node_runtime -cne 'rust') -or
        !(Test-Path -LiteralPath $launcher -PathType Leaf)) {
        throw '安装目录缺少匹配版本的节点运行程序。'
    }
    @{root=$root;app=$app;runtime=$runtime;launcher=$launcher;pid_name=$pidName;version=$manifest.version}
}

function Get-WeviaUpdateTarget([string]$state) {
    $folder = Join-Path $state 'updates'
    try {
        $pointer = Read-WeviaUpdateFile (Join-Path $folder 'current.json')
        $baseline = (Read-WeviaUpdateFile (Join-Path $PSScriptRoot 'wevia-release.json')).version
        if ($pointer.slot -is [string] -and $pointer.version -is [string] -and
            $pointer.slot -cmatch '^v[0-9.]+(?:-alpha\.[0-9]+)?-[0-9a-f]{32}\z' -and
            $pointer.slot.Substring(0, $pointer.slot.Length - 33) -ceq "v$($pointer.version)" -and
            (ConvertTo-WeviaVersionKey $pointer.version) -ge (ConvertTo-WeviaVersionKey $baseline)) {
            $candidate = Join-Path $folder "versions\$($pointer.slot)"
            return Get-WeviaReleaseTarget $candidate $pointer.version
        }
    } catch { Write-Verbose "Skipping unreadable update pointer: $_" }
    Get-WeviaReleaseTarget $PSScriptRoot
}

function Get-WeviaUpdateRoot([string]$state) {
    (Get-WeviaUpdateTarget $state).root
}

function ConvertTo-WeviaNativeArgument([string]$value) {
    # Windows CRT quoting, including a state directory ending in a backslash.
    $quoted = [Text.StringBuilder]::new('"')
    $slashes = 0
    foreach ($character in $value.ToCharArray()) {
        if ($character -eq '\') { $slashes++; continue }
        if ($character -eq '"') {
            [void]$quoted.Append(('\' * (2 * $slashes + 1)))
        } else { [void]$quoted.Append(('\' * $slashes)) }
        [void]$quoted.Append($character)
        $slashes = 0
    }
    [void]$quoted.Append(('\' * (2 * $slashes)))
    [void]$quoted.Append('"')
    $quoted.ToString()
}

function Invoke-WeviaNativeCommand([string]$program,[string[]]$arguments,[int]$timeout=70) {
    $settings = [Diagnostics.ProcessStartInfo]::new()
    $settings.FileName = $program
    $settings.Arguments = ($arguments | ForEach-Object { ConvertTo-WeviaNativeArgument $_ }) -join ' '
    $settings.UseShellExecute = $false
    $settings.CreateNoWindow = $true
    $settings.RedirectStandardInput = $true
    $settings.RedirectStandardOutput = $true
    $settings.RedirectStandardError = $true
    $settings.StandardOutputEncoding = [Text.Encoding]::UTF8
    $settings.StandardErrorEncoding = [Text.Encoding]::UTF8
    $process = [Diagnostics.Process]::Start($settings)
    try {
        $process.StandardInput.Close()
        $output = $process.StandardOutput.ReadToEndAsync()
        $errorOutput = $process.StandardError.ReadToEndAsync()
        if (!$process.WaitForExit($timeout * 1000)) {
            $process.Kill()
            $process.WaitForExit()
            throw '原生节点命令超时，请先检查实际运行状态。'
        }
        @{exit_code=$process.ExitCode;output=$output.GetAwaiter().GetResult();error=$errorOutput.GetAwaiter().GetResult()}
    } finally { $process.Dispose() }
}

function Get-WeviaNativeStateId($target,[string]$state) {
    $result = Invoke-WeviaNativeCommand $target.launcher @('__state-id',$state) 10
    $identity = $result.output.Trim()
    if ($result.exit_code -ne 0 -or $identity -cnotmatch '^[0-9a-f]{64}$') {
        throw '候选原生节点无法确认原状态目录的身份。'
    }
    $identity
}

function Invoke-WeviaNativeEntry($target,[string]$action,[string]$state,[bool]$workbench,[int]$sshPort,[string]$agent) {
    $nativeAction = @{Start='start';Stop='stop';InstallAgent='agent-install'}[$action]
    if (!$nativeAction) { throw '原生节点兼容入口无效。' }
    $arguments = @($nativeAction,'--state',$state)
    if ($workbench) { $arguments += '--workbench' }
    if ($action -eq 'Start' -and $sshPort) { $arguments += @('--ssh-port',[string]$sshPort) }
    if ($action -eq 'InstallAgent' -and $agent) { $arguments += @('--agent',$agent) }
    $result = Invoke-WeviaNativeCommand $target.launcher $arguments
    if ($result.exit_code -ne 0) {
        if ($result.error) { [Console]::Error.Write($result.error) }
        return $result
    }
    if ($action -eq 'Start') {
        $url = $result.output.Trim()
        if ($url -cnotmatch '^http://127\.0\.0\.1:[0-9]{1,5}/$') {
            throw '原生节点未返回可识别的本机面板地址。'
        }
        $result.output = ConvertTo-Json -InputObject @{url=$url} -Compress
    }
    $result
}

function Get-WeviaUpdateStatus([string]$state) {
    $folder = Join-Path $state 'updates'
    $status = Read-WeviaUpdateFile (Join-Path $folder 'status.json')
    if (!$status.phase) { return @{phase='idle'} }
    if ($status.phase -in 'checking','downloading','switching') {
        try {
            $lock = [IO.File]::Open((Join-Path $folder 'operation.lock'),'OpenOrCreate','ReadWrite','None')
            try {
                $status = Read-WeviaUpdateFile (Join-Path $folder 'status.json')
                if (!$status.phase) { return @{phase='idle'} }
                if ($status.phase -in 'checking','downloading','switching') {
                    return @{phase='error';message='上次更新已中断，可以重新检查。'}
                }
            } finally { $lock.Dispose() }
        } catch [IO.IOException] { }
    }
    $status
}

function Start-WeviaUpdateWorker([string]$operation,[string]$state,[int]$nodePid,[string]$version,[bool]$compatibility) {
    if ($operation -eq 'install' -and $version -cnotmatch '^(0|[1-9][0-9]{0,5})\.(0|[1-9][0-9]{0,5})\.(0|[1-9][0-9]{0,5})$') {
        throw '发布版本号无效。'
    }
    $folder = Join-Path $state 'updates'
    [IO.Directory]::CreateDirectory($folder) | Out-Null
    $app = Join-Path $PSScriptRoot 'wevia-update.ps1'
    $arguments = '-NoLogo -NoProfile -NonInteractive -File "{0}" -WeviaUpdateOperation {1} -WeviaUpdateState "{2}" -WeviaUpdateNodePid {3}' -f $app,$operation,$state,$nodePid
    if ($version) { $arguments += " -WeviaUpdateVersion $version" }
    if ($compatibility) { $arguments += ' -WeviaUpdateWorkbench' }
    Start-Process -FilePath (Join-Path $PSHOME 'powershell.exe') -ArgumentList $arguments -WindowStyle Hidden -PassThru
}

function Get-WeviaUpdateGitHubCli {
    $command = Get-Command gh.exe -CommandType Application -ErrorAction SilentlyContinue | Select-Object -First 1
    if ($command) { return $command.Source }
    $path = Join-Path $env:ProgramFiles 'GitHub CLI\gh.exe'
    if (Test-Path -LiteralPath $path -PathType Leaf) { $path }
}

function Invoke-WeviaUpdateGitHub([string]$program,[string]$arguments,[int]$timeout) {
    $settings = [Diagnostics.ProcessStartInfo]::new($program,$arguments)
    $settings.UseShellExecute = $false
    $settings.CreateNoWindow = $true
    $settings.RedirectStandardOutput = $true
    $settings.RedirectStandardError = $true
    $settings.RedirectStandardInput = $true
    $settings.StandardOutputEncoding = [Text.Encoding]::UTF8
    $settings.StandardErrorEncoding = [Text.Encoding]::UTF8
    $settings.EnvironmentVariables['GH_PROMPT_DISABLED'] = '1'
    $process = [Diagnostics.Process]::Start($settings)
    try {
        $process.StandardInput.Close()
        $stdout = $process.StandardOutput.ReadToEndAsync()
        $stderr = $process.StandardError.ReadToEndAsync()
        if (!$process.WaitForExit($timeout * 1000)) {
            $process.Kill()
            $process.WaitForExit()
            throw '连接 GitHub 超时，请重试。'
        }
        if ($process.ExitCode -eq 0) { $stdout.GetAwaiter().GetResult() }
    } finally { $process.Dispose() }
}

function Get-WeviaUpdateAsset($release,[string]$installed,[string]$arch,$manifest) {
    if ($release.draft -or $release.prerelease -or $release.tag_name -cnotmatch '^v(0|[1-9][0-9]{0,5})\.(0|[1-9][0-9]{0,5})\.(0|[1-9][0-9]{0,5})$') {
        throw 'GitHub 未返回正式发行版。'
    }
    $version = $release.tag_name.Substring(1)
    if ((ConvertTo-WeviaVersionKey $version) -le (ConvertTo-WeviaVersionKey $installed)) { return @{version=$version} }
    $template = $manifest.archives.PSObject.Properties[$arch].Value
    $asset = $null
    if ($template) {
        $label = $template.Replace('{version}',$version)
        $asset = $release.assets | Where-Object name -CEQ $label | Select-Object -First 1
    }
    if (!$asset) { throw '最新版本暂无此平台的节点包。' }
    if ($asset.digest -cnotmatch '^sha256:[0-9a-f]{64}$') {
        throw 'GitHub 未提供此安装包的 SHA-256，无法安装。'
    }
    @{version=$version;asset=$asset}
}

function Expand-WeviaNodeRelease([string]$archive,[string]$destination,[string]$version,[string]$arch) {
    Add-Type -AssemblyName System.IO.Compression.FileSystem
    $zip = [IO.Compression.ZipFile]::OpenRead($archive)
    try {
        if ($zip.Entries.Count -gt 1000 -or ($zip.Entries | Measure-Object Length -Sum).Sum -gt 250MB) {
            throw '安装包解压后过大。'
        }
        $names = [Collections.Generic.HashSet[string]]::new([StringComparer]::OrdinalIgnoreCase)
        foreach ($entry in $zip.Entries) {
            $name = $entry.FullName.TrimEnd('/')
            if (!$name -or $name.StartsWith('/') -or $name -match '[:\\]' -or
                @($name.Split('/') | Where-Object { !$_.Length -or $_.StartsWith('.') }).Count -or
                !$names.Add($name)) { throw '安装包包含无效路径。' }
        }
    } finally { $zip.Dispose() }
    [IO.Compression.ZipFile]::ExtractToDirectory($archive,$destination)
    $target = Get-WeviaReleaseTarget $destination $version
    $required = if ($target.runtime -eq 'rust') {
        @('web/nodes.html',"terminal-bin/$arch/workbench.exe","terminal-bin/$arch/workbench-terminal.exe")
    } else {
        @('nodes.html','wevia-update.ps1',"terminal-bin/$arch/workbench.exe","terminal-bin/$arch/workbench-terminal.exe")
    }
    foreach ($name in $required) {
        if (!(Test-Path -LiteralPath (Join-Path $target.app $name) -PathType Leaf)) {
            throw '安装包缺少此平台的组件。'
        }
    }
}

function Get-WeviaArchiveHash([string]$archive) {
    $source = [IO.File]::OpenRead($archive)
    $hash = [Security.Cryptography.SHA256]::Create()
    try { [BitConverter]::ToString($hash.ComputeHash($source)).Replace('-','') }
    finally { $hash.Dispose(); $source.Dispose() }
}

function Get-WeviaUpdateHealth([string]$origin='http://127.0.0.1:18769') {
    foreach ($path in '/api/node-health','/api/node-info') {
        try {
            $request = [Net.HttpWebRequest]::Create("$origin$path")
            $request.Proxy = $null
            $request.Timeout = 5000
            $response = $request.GetResponse()
            try {
                $reader = [IO.StreamReader]::new($response.GetResponseStream(),[Text.Encoding]::UTF8)
                return ($reader.ReadToEnd() | ConvertFrom-Json)
            } finally { $response.Dispose() }
        } catch {
            $errorResponse = $_.Exception.GetBaseException().Response
            if (!$errorResponse) { return }
            try {
                if ([int]$errorResponse.StatusCode -ne 404) { return }
            } finally { $errorResponse.Dispose() }
        }
    }
}

function Wait-WeviaUpdatedNode($process,[string]$pidFile,[string]$version,[string]$endpoint,[string]$stateId='') {
    $clock = [Diagnostics.Stopwatch]::StartNew()
    while (!$process.HasExited -and $clock.Elapsed.TotalSeconds -lt 25) {
        $reported = [string](Get-Content -LiteralPath $pidFile -Raw -ErrorAction SilentlyContinue)
        if ($reported -and $reported.Trim() -ceq [string]$process.Id) {
            $health = Get-WeviaUpdateHealth
            if ($health.version -ceq $version -and (!$endpoint -or $endpoint -ceq $health.endpoint) -and
                (!$stateId -or ($health.protocol -eq 1 -and $health.state_id -ceq $stateId)) -and
                !$process.HasExited) {
                return $true
            }
        }
        Start-Sleep -Milliseconds 200
    }
    return $false
}

function Start-WeviaUpdatedNode([string]$root,[string]$state,[bool]$compatibility) {
    $target = Get-WeviaReleaseTarget $root
    if ($target.runtime -eq 'rust') {
        $values = @('serve','--state',$state)
        if ($compatibility) { $values += '--workbench' }
        $arguments = ($values | ForEach-Object { ConvertTo-WeviaNativeArgument $_ }) -join ' '
        return Start-Process -FilePath $target.launcher -ArgumentList $arguments -WorkingDirectory $target.app -WindowStyle Hidden -PassThru
    }
    $script = Join-Path $root 'workbench-node.ps1'
    $arguments = '-NoLogo -NoProfile -NonInteractive -File "{0}" -Action Serve -StateDirectory "{1}"' -f $script,$state
    if ($compatibility) { $arguments += ' -Workbench' }
    Start-Process -FilePath (Join-Path $PSHOME 'powershell.exe') -ArgumentList $arguments -WorkingDirectory $root -WindowStyle Hidden -PassThru
}

function Switch-WeviaNodeRelease([string]$state,[int]$oldPid,[string]$candidate,[string]$slot,[string]$version,[string]$installed,[bool]$compatibility,[string]$expectedState='') {
    # Validate the native protocol before stopping the old PowerShell service.
    $target = Get-WeviaReleaseTarget $candidate $version
    if ($target.runtime -eq 'rust' -and !$expectedState) { $expectedState = Get-WeviaNativeStateId $target $state }
    $before = Get-WeviaUpdateHealth
    $oldScript = Join-Path $PSScriptRoot 'workbench-node.ps1'
    $pidFile = Join-Path $state 'nodes.pid'
    $process = Get-CimInstance Win32_Process -Filter "ProcessId=$oldPid"
    if ($before.version -cne $installed) {
        throw "旧节点健康响应版本与安装版本不符（实际 $($before.version)，预期 $installed）。"
    }
    if (!$process -or (Get-Content -LiteralPath $pidFile -Raw).Trim() -ne [string]$oldPid) {
        throw '旧节点 PID 已变化，请重新检查。'
    }
    # Windows may preserve or omit quotes around individual arguments.
    $arguments = [regex]::Matches($process.CommandLine, '"([^"]*)"|([^\s"]+)') | ForEach-Object {
        if ($_.Groups[1].Success) { $_.Groups[1].Value } else { $_.Groups[2].Value }
    }
    $flags = [string[]]($arguments | ForEach-Object { $_.ToLowerInvariant() })
    $fileIndex = [Array]::IndexOf($flags, '-file')
    $actionIndex = [Array]::IndexOf($flags, '-action')
    $stateIndex = [Array]::IndexOf($flags, '-statedirectory')
    if ($fileIndex -lt 1 -or $actionIndex -le $fileIndex -or $stateIndex -le $fileIndex -or
        $stateIndex + 1 -ge $arguments.Count -or $arguments[$actionIndex + 1] -ine 'Serve') {
        throw 'PID 对应的进程不是旧节点的 Serve 入口。'
    }
    $scriptArg = (Get-Item -LiteralPath $arguments[$fileIndex + 1]).FullName
    $stateArg = (Get-Item -LiteralPath $arguments[$stateIndex + 1]).FullName
    if ($scriptArg -ine (Get-Item -LiteralPath $oldScript).FullName -or
        $stateArg -ine (Get-Item -LiteralPath $state).FullName) {
        throw '旧节点使用的脚本或状态目录与更新请求不一致。'
    }
    $old = Get-Process -Id $oldPid
    try {
        Stop-Process -InputObject $old
        if (!$old.WaitForExit(10000)) { throw '旧版节点仍在退出，暂未切换。' }
    } finally { $old.Dispose() }
    $child = $null
    try {
        $child = Start-WeviaUpdatedNode $candidate $state $compatibility
        $candidatePid = Join-Path $state $target.pid_name
        if (!(Wait-WeviaUpdatedNode $child $candidatePid $version $before.endpoint $expectedState)) {
            throw '新版节点未通过启动验证。'
        }
        Write-WeviaUpdateFile (Join-Path $state 'updates\current.json') @{slot=$slot;version=$version}
    } catch {
        $failure = $_.Exception.Message
        Add-Content -LiteralPath (Join-Path $state 'updates\update.log') -Encoding UTF8 -Value $failure -ErrorAction SilentlyContinue
        if ($child -and !$child.HasExited) {
            if ($target.runtime -eq 'rust') {
                $marker = Join-Path $state "node-stop-$($child.Id)"
                try {
                    [IO.File]::WriteAllText($marker,'')
                    if (!$child.WaitForExit(10000)) { $child.Kill(); $child.WaitForExit() }
                } finally { Remove-Item -LiteralPath $marker -ErrorAction SilentlyContinue }
            }
            # The 0.7 bridge launcher may be waiting on its native Python node.
            $native = if ($target.runtime -eq 'legacy') {
                Get-CimInstance Win32_Process -Filter "ParentProcessId=$($child.Id)" |
                    Where-Object { $_.ExecutablePath -ieq (Join-Path $candidate 'app\runtime\python.exe') }
            } else { @() }
            foreach ($process in $native) {
                $nativeProcess = Get-Process -Id $process.ProcessId -ErrorAction SilentlyContinue
                if ($nativeProcess) {
                    try {
                        $marker = Join-Path $state "node-stop-$($nativeProcess.Id)"
                        [IO.File]::WriteAllText($marker,'')
                        if (!$nativeProcess.WaitForExit(10000)) { $nativeProcess.Kill(); $nativeProcess.WaitForExit() }
                    } finally {
                        $nativeProcess.Dispose()
                        Remove-Item -LiteralPath $marker -ErrorAction SilentlyContinue
                    }
                }
            }
            if (!$child.HasExited) { $child.Kill() }
            $child.WaitForExit()
        }
        $restored = Start-WeviaUpdatedNode $PSScriptRoot $state $compatibility
        try {
            if (!(Wait-WeviaUpdatedNode $restored $pidFile $installed $before.endpoint)) {
                throw "新版节点启动失败：$failure 旧版恢复未通过验证。"
            }
        } finally { $restored.Dispose() }
        Remove-Item -LiteralPath $candidate -Recurse -Force -ErrorAction SilentlyContinue
        throw "新版节点启动失败：$failure 已恢复旧版。"
    } finally {
        if ($child) { $child.Dispose() }
    }
}

function Invoke-WeviaUpdate([string]$operation,[string]$state,[int]$nodePid,[string]$expected,[bool]$compatibility) {
    $folder = Join-Path $state 'updates'
    [IO.Directory]::CreateDirectory($folder) | Out-Null
    try { $lock = [IO.File]::Open((Join-Path $folder 'operation.lock'),'OpenOrCreate','ReadWrite','None') }
    catch [IO.IOException] { return }
    $statusFile = Join-Path $folder 'status.json'
    $temporary = $null
    try {
        Write-WeviaUpdateFile $statusFile @{phase='checking'}
        $manifest = Read-WeviaUpdateFile (Join-Path $PSScriptRoot 'wevia-release.json')
        $repo = $manifest.repository
        $gh = Get-WeviaUpdateGitHubCli
        $data = if ($gh) { Invoke-WeviaUpdateGitHub $gh "api repos/$repo/releases/latest" 40 }
        $authenticated = [bool]$data
        if ($authenticated) {
            try { $release = $data | ConvertFrom-Json }
            catch { throw 'GitHub 返回的版本信息无法解析，请重试。' }
        }
        else {
            [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
            try {
                $release = Invoke-RestMethod "https://api.github.com/repos/$repo/releases/latest" -UserAgent 'Wevia' -TimeoutSec 15
            } catch {
                if ([int]$_.Exception.Response.StatusCode -in 401,404) {
                    throw '请在这台设备的节点账户中使用有仓库读取权限的 GitHub CLI 登录（gh auth login）。'
                }
                throw '检查 GitHub 版本失败，请检查网络后重试。'
            }
        }
        $arch = if ($env:PROCESSOR_ARCHITECTURE -eq 'ARM64') { 'windows-arm64' } else { 'windows-x86_64' }
        $selection = Get-WeviaUpdateAsset $release $manifest.version $arch $manifest
        $version = $selection.version
        $asset = $selection.asset
        if (!$asset) { Write-WeviaUpdateFile $statusFile @{phase='up_to_date';latest=$version}; return }
        if ($operation -eq 'check' -or $version -cne $expected) {
            Write-WeviaUpdateFile $statusFile @{phase='available';latest=$version}
            return
        }
        if ([long]$asset.size -le 0 -or [long]$asset.size -gt 100MB) { throw '安装包大小无效。' }
        Write-WeviaUpdateFile $statusFile @{phase='downloading';latest=$version}
        $ticket = [Guid]::NewGuid().ToString('N')
        $temporary = Join-Path $folder "download-$ticket"
        [IO.Directory]::CreateDirectory($temporary) | Out-Null
        $archive = Join-Path $temporary 'node.zip'
        if ($authenticated) {
            $null = Invoke-WeviaUpdateGitHub $gh ('release download v{0} --repo {1} --pattern {2} --output "{3}"' -f $version,$repo,$asset.name,$archive) 180
        } else {
            Invoke-WebRequest "https://github.com/$repo/releases/download/v$version/$($asset.name)" -UseBasicParsing -TimeoutSec 90 -OutFile $archive
        }
        if (!(Test-Path -LiteralPath $archive -PathType Leaf)) { throw 'GitHub 安装包下载失败。' }
        if ((Get-Item -LiteralPath $archive).Length -ne $asset.size -or
            (Get-WeviaArchiveHash $archive) -ne $asset.digest.Substring(7)) {
            throw '安装包与 GitHub 发布的 SHA-256 不一致。'
        }
        $stage = Join-Path $temporary 'node'
        Expand-WeviaNodeRelease $archive $stage $version $arch
        $target = Get-WeviaReleaseTarget $stage $version
        $expectedState = if ($target.runtime -eq 'rust') { Get-WeviaNativeStateId $target $state } else { '' }
        $slot = "v$version-$ticket"
        $versions = Join-Path $folder 'versions'
        [IO.Directory]::CreateDirectory($versions) | Out-Null
        $candidate = Join-Path $versions $slot
        [IO.Directory]::Move($stage,$candidate)
        Write-WeviaUpdateFile $statusFile @{phase='switching';latest=$version}
        $previous = (Read-WeviaUpdateFile (Join-Path $folder 'current.json')).slot
        Switch-WeviaNodeRelease $state $nodePid $candidate $slot $version $manifest.version $compatibility $expectedState
        Write-WeviaUpdateFile $statusFile @{phase='complete';latest=$version}
        try {
            $active = ((Get-CimInstance Win32_Process).CommandLine -join "`n")
            foreach ($item in Get-ChildItem -LiteralPath $versions -Directory) {
                if ($item.Name -cmatch '^v[0-9.]+(?:-alpha\.[1-9][0-9]{0,5})?-[0-9a-f]{32}\z' -and $item.Name -notin $slot,$previous -and
                    !$item.Attributes.HasFlag([IO.FileAttributes]::ReparsePoint) -and !$active.Contains($item.Name)) {
                    Remove-Item -LiteralPath $item.FullName -Recurse -Force -ErrorAction SilentlyContinue
                }
            }
        } catch { Write-Verbose "Skipping older release cleanup: $_" }
    } catch {
        Write-WeviaUpdateFile $statusFile @{phase='error';message=$_.Exception.Message}
    } finally {
        if ($temporary -and [IO.Path]::GetDirectoryName([IO.Path]::GetFullPath($temporary)) -ceq [IO.Path]::GetFullPath($folder)) {
            Remove-Item -LiteralPath $temporary -Recurse -Force -ErrorAction SilentlyContinue
        }
        $lock.Dispose()
    }
}

if ($WeviaUpdateOperation) {
    $ErrorActionPreference = 'Stop'
    Invoke-WeviaUpdate $WeviaUpdateOperation $WeviaUpdateState $WeviaUpdateNodePid $WeviaUpdateVersion ([bool]$WeviaUpdateWorkbench)
}
