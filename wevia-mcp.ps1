$weviaCapabilities = [IO.File]::ReadAllText((Join-Path $PSScriptRoot 'wevia-capabilities.json'),$utf8) | ConvertFrom-Json
$weviaTools = @(foreach ($tool in ([IO.File]::ReadAllText((Join-Path $PSScriptRoot 'wevia-mcp-tools.json'),$utf8) | ConvertFrom-Json)) {
    $tool
})
$claudeCapability = 'agent.claude-code.console'
$weviaTunnels = @{}

function Invoke-WeviaRequest([string]$base, [string]$path, $payload = $null, [string]$csrf = '', [int]$timeout = 15000) {
    $request = [Net.HttpWebRequest]::Create($base + $path)
    $request.Proxy = $null
    $request.Timeout = $timeout
    $request.ReadWriteTimeout = $timeout
    $request.AllowAutoRedirect = $false
    if ($null -ne $payload) {
        $request.Method = 'POST'
        $request.ContentType = 'application/json'
        $request.Headers['Origin'] = $base
        $request.Headers['X-Workspace-Token'] = $csrf
        $data = $utf8.GetBytes((ConvertTo-Json -InputObject $payload -Depth 40 -Compress))
        $request.ContentLength = $data.Length
        $writer = $request.GetRequestStream()
        try { $writer.Write($data,0,$data.Length) } finally { $writer.Dispose() }
    }
    try { $response = $request.GetResponse() }
    catch {
        $failure = $_.Exception.GetBaseException().Response
        if ($failure) {
            try {
                $reader = [IO.StreamReader]::new($failure.GetResponseStream(),$utf8)
                $buffer = [char[]]::new(8192)
                $count = $reader.ReadBlock($buffer,0,$buffer.Length)
                $detail = try { ([string]::new($buffer,0,$count) | ConvertFrom-Json).error } catch { $null }
                if ($detail -is [string] -and $detail) { throw $detail }
            } finally { $failure.Dispose() }
        }
        throw
    }
    try {
        $reader = [IO.StreamReader]::new($response.GetResponseStream(),$utf8)
        $reader.ReadToEnd() | ConvertFrom-Json
    } finally { $response.Dispose() }
}

function Test-WeviaComponent([string]$base, $definition, [string]$account = '') {
    try {
        $health = Invoke-WeviaRequest $base '/health' -timeout 750
        $health.app -ceq $definition.application -and (!$account -or $health.owner -ceq $account)
    }
    catch { $false }
}

$script:accountProxy = $null
function Close-WeviaAccountProxy {
    $child = $script:accountProxy
    $script:accountProxy = $null
    if (!$child) { return }
    try {
        if (!$child.HasExited) {
            $child.StandardInput.Close()
            if (!$child.WaitForExit(3000)) { $child.Kill() }
        }
    } finally { $child.Dispose() }
}

function Get-WeviaAccountProxy {
    if ($script:accountProxy -and $script:accountProxy.HasExited) { Close-WeviaAccountProxy }
    if (!$script:accountProxy) {
        $python = Get-Command python.exe -CommandType Application -ErrorAction SilentlyContinue | Select-Object -First 1
        if (!$python -or $python.Source -like '*\Microsoft\WindowsApps\*') { throw '本机控制台需要可用的 Python，请更新织域节点。' }
        $start = [Diagnostics.ProcessStartInfo]::new()
        $start.FileName = $python.Source
        $profilePath = Join-Path (Split-Path -Parent $state) 'claude-console'
        $start.Arguments = '-B -X utf8 "{0}" --console-proxy "{1}"' -f (Join-Path $PSScriptRoot 'wevia_claude.py'),$profilePath
        $start.RedirectStandardInput = $true
        $start.RedirectStandardOutput = $true
        $start.UseShellExecute = $false
        $start.CreateNoWindow = $true
        $script:accountProxy = [Diagnostics.Process]::Start($start)
    }
    try {
        $script:accountProxy.StandardInput.WriteLine('open')
        $script:accountProxy.StandardInput.Flush()
        $reply = $script:accountProxy.StandardOutput.ReadLineAsync()
        if (!$reply.Wait(25000)) { throw '控制台代理启动超时。' }
        $value = $reply.Result | ConvertFrom-Json
        if ($value.error) { throw $value.error }
        if ($value.url -cnotmatch '^http://127\.0\.0\.1:[0-9]+$') { throw '控制台代理未启动，请更新织域节点。' }
        return $value.url
    } catch {
        Close-WeviaAccountProxy
        throw
    }
}

function Get-WeviaComponent([string]$id, [string]$capability) {
    $definition = $weviaCapabilities.PSObject.Properties[$capability].Value
    if (!$definition) { throw '未知的 Wevia 能力。' }
    if (!$id) { throw '请选择 Wevia 节点。' }
    if ($id -ceq 'local' -or $id -ceq (Get-DirectorySelf (Get-LocalNode))) {
        if ($capability -cne $claudeCapability) { throw '旧版面板不支持此组件，请更新织域节点。' }
        return Get-WeviaAccountProxy
    }
    if ($id -cnotmatch '^[a-f0-9]{64}$' -or !$peers.Contains($id)) { throw '请选择已配对的 Wevia 节点。' }
    $peer = $peers[$id]
    if ($capability -cnotin $peer.result.node.capabilities) { throw '对端未公布此能力，请重新探测。' }
    $account = [string]$peer.ssh_user
    if ($account -cnotmatch '^[a-zA-Z0-9_][a-zA-Z0-9_.-]{0,63}$') { throw 'SSH 账号无效。' }
    $key = "$id/$account/$capability"
    $old = $weviaTunnels[$key]
    if ($old) {
        if (!$old.process.HasExited) {
            if (Test-WeviaComponent $old.base $definition $account) { return $old.base }
            $old.process.Kill()
            $old.process.WaitForExit()
        }
        $old.process.Dispose()
        $weviaTunnels.Remove($key)
    }
    $config = Join-Path $state "peer-$id-$account.conf"
    if (!(Test-Path -LiteralPath $config -PathType Leaf)) { throw '请先探测设备以建立配对 SSH 配置。' }
    $listener = [Net.Sockets.TcpListener]::new([Net.IPAddress]::Loopback,0)
    $listener.Start()
    try { $port = $listener.LocalEndpoint.Port } finally { $listener.Stop() }
    $base = "http://127.0.0.1:$port"
    $forward = '127.0.0.1:{0}:127.0.0.1:{1}' -f $port,$definition.port
    $sshProgram = Join-Path $env:WINDIR 'System32\OpenSSH\ssh.exe'
    $arguments = '-F "{0}" -n -N -T -o ExitOnForwardFailure=yes -L {1} peer' -f $config,$forward
    $process = Start-Process -FilePath $sshProgram -ArgumentList $arguments -WindowStyle Hidden -PassThru
    try {
        $deadline = [DateTimeOffset]::UtcNow.AddSeconds(18)
        while (!$process.HasExited -and [DateTimeOffset]::UtcNow -lt $deadline) {
            if (Test-WeviaComponent $base $definition $account) {
                $weviaTunnels[$key] = @{process=$process;base=$base}
                return $base
            }
            Start-Sleep -Milliseconds 150
        }
        throw '兼容面板无法连接对端控制台。新版账户代理需要使用原生织域节点，请更新本机节点后重新探测。'
    } finally {
        if (!$weviaTunnels.ContainsKey($key)) {
            if (!$process.HasExited) { $process.Kill() }
            $process.Dispose()
        }
    }
}

function Close-WeviaPeerComponents([string]$id = '') {
    if (!$id) { Close-WeviaAccountProxy }
    foreach ($key in @($weviaTunnels.Keys)) {
        if (!$id -or $key.StartsWith($id + '/', [StringComparison]::Ordinal)) {
            $process = $weviaTunnels[$key].process
            if (!$process.HasExited) { $process.Kill() }
            $process.Dispose()
            $weviaTunnels.Remove($key)
        }
    }
}

function Invoke-WeviaCapability($provided) {
    $capability = [string]$provided.capability
    $definition = $weviaCapabilities.PSObject.Properties[$capability].Value
    $action = $definition.actions.PSObject.Properties[[string]$provided.operation].Value
    if (!$action) { throw '未知的 Wevia 能力操作。' }
    $body = @{}
    foreach ($field in $action.defaults.PSObject.Properties) { $body[$field.Name] = $field.Value }
    $required = @($action.required | Where-Object { $_ })
    $allowed = $required + @($action.optional | Where-Object { $_ })
    foreach ($field in $provided.arguments.PSObject.Properties) {
        if ($field.Name -cnotin $allowed) { throw '能力参数不匹配，请先查询能力说明。' }
        $body[$field.Name] = $field.Value
    }
    foreach ($field in $required) {
        if (!$body.ContainsKey($field)) { throw '能力参数不匹配，请先查询能力说明。' }
    }
    $base = Get-WeviaComponent ([string]$provided.device) $capability
    if ($action.method -ceq 'GET') {
        $parts = @($body.GetEnumerator() | ForEach-Object {
            [Uri]::EscapeDataString($_.Key) + '=' + [Uri]::EscapeDataString([string]$_.Value)
        })
        $path = if ($parts.Count) { $action.path + '?' + ($parts -join '&') } else { $action.path }
        $result = Invoke-WeviaRequest $base $path
        if ($action.path -ceq '/api/projects') { $result.PSObject.Properties.Remove('csrf') }
        return $result
    }
    $csrf = (Invoke-WeviaRequest $base '/api/projects').csrf
    Invoke-WeviaRequest $base $action.path $body $csrf
}

function Invoke-WeviaMcp($request) {
    $inputValue = Read-NodeInput $request (4 * 1024 * 1024) -Mcp
    if ($inputValue.jsonrpc -cne '2.0') { throw '仅接受 JSON-RPC 对象。' }
    if (!$inputValue.PSObject.Properties['id']) { return }
    $reply = @{jsonrpc='2.0';id=$inputValue.id}
    $params = $inputValue.params
    $stateless = $params._meta.'io.modelcontextprotocol/protocolVersion' -ceq '2026-07-28'
    switch -CaseSensitive ($inputValue.method) {
        'server/discover' {
            $reply.result = @{resultType='complete';supportedVersions=@('2026-07-28');capabilities=@{tools=@{}}
                _meta=@{'io.modelcontextprotocol/serverInfo'=@{name='wevia';version=$version}}
                ttlMs=60000;cacheScope='private'}
        }
        'initialize' {
            $protocol = if ($params.protocolVersion -in '2025-06-18','2025-11-25') { $params.protocolVersion } else { '2025-11-25' }
            $reply.result = @{protocolVersion=$protocol;capabilities=@{tools=@{}};serverInfo=@{name='wevia';version=$version}}
        }
        'tools/list' { $reply.result = @{tools=$weviaTools} }
        'ping' { $reply.result = @{} }
        'tools/call' {
            $failed = $false
            $provided = $params.arguments
            try {
                $tool = $weviaTools | Where-Object { $_.name -ceq $params.name } | Select-Object -First 1
                if (!$tool) { throw '未知的 Wevia 工具。' }
                if ($params.PSObject.Properties['arguments'] -and $provided -isnot [pscustomobject]) {
                    throw '工具参数应为对象。'
                }
                $schema = $tool.inputSchema
                foreach ($field in $provided.PSObject.Properties) {
                    $property = if ($schema.properties) { $schema.properties.PSObject.Properties[$field.Name] }
                    if (!$property -or ($property.Value.type -eq 'string' -and $field.Value -isnot [string]) -or
                        ($property.Value.type -eq 'object' -and $field.Value -isnot [pscustomobject])) {
                        throw '工具参数无效。'
                    }
                }
                foreach ($required in $schema.required) {
                    if (!$provided.PSObject.Properties[$required]) { throw '工具参数不完整。' }
                }
                $data = switch -CaseSensitive ($params.name) {
                    'list_capabilities' {
                        @{devices=@(Get-WeviaDevices)
                            mcp_capabilities=@($weviaCapabilities.PSObject.Properties.Name | Sort-Object)}
                    }
                    'describe_capability' {
                        $definition = $weviaCapabilities.PSObject.Properties[[string]$provided.capability].Value
                        if (!$definition) { throw '此能力暂未开放为 Wevia MCP 操作。' }
                        $operations = @{}
                        foreach ($entry in $definition.actions.PSObject.Properties) {
                            $properties = @{}
                            foreach ($field in @($entry.Value.required) + @($entry.Value.optional)) {
                                if ($field) { $properties[$field] = $definition.parameters.PSObject.Properties[$field].Value }
                            }
                            $operations[$entry.Name] = @{description=$entry.Value.description
                                inputSchema=@{type='object';additionalProperties=$false;properties=$properties
                                    required=@($entry.Value.required | Where-Object { $_ })}
                                required=@($entry.Value.required | Where-Object { $_ })
                                optional=@($entry.Value.optional | Where-Object { $_ })}
                        }
                        @{title=$definition.title;operations=$operations}
                    }
                    'call_capability' { Invoke-WeviaCapability $provided }
                    default { throw '未知的 Wevia 工具。' }
                }
            } catch {
                $failed = $true
                $data = @{error=$_.Exception.Message}
            }
            $reply.result = @{content=@(@{type='text';text=(ConvertTo-Json -InputObject $data -Depth 40 -Compress)})
                structuredContent=$data;isError=$failed}
        }
        default { $reply.error = @{code=-32601;message='Method not found'} }
    }
    if ($stateless -and $reply.result -and $inputValue.method -in 'tools/list','tools/call') {
        $reply.result.resultType = 'complete'
    }
    $reply
}
