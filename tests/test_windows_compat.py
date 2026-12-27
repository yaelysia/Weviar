"""Targeted tests for the still-supported PowerShell account and upgrade entry."""
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest
import zipfile

from tests.ports import free_port
from tests.test_wevia_update import WINDOWS_RELEASE, check_powershell, legacy_windows_slot
import wevia_update as update
from wevia_platform import ARCH


@unittest.skipUnless(os.name == 'nt', 'Windows PowerShell and native account APIs')
class WindowsCompatibilityTest(unittest.TestCase):
    def test_update_wait_does_not_read_health_until_complete_matching_pid(self):
        code = r'''
$ErrorActionPreference='Stop'
. (Join-Path $env:WEVIA_TEST_ROOT 'wevia-update.ps1')
$script:pidReads=0
$script:healthReads=0
function Get-Content {
    param($LiteralPath,[switch]$Raw,$ErrorAction)
    $script:pidReads++
    switch ($script:pidReads) {
        1 { return $null }
        2 { return '' }
        3 { return 'truncated' }
        4 { return '12345' }
        default { throw 'Wait did not accept the complete matching PID' }
    }
}
function Start-Sleep { param($Milliseconds) }
function Get-WeviaUpdateHealth {
    $script:healthReads++
    @{version='9.0.0';endpoint=('a'*64)}
}
$process=[pscustomobject]@{HasExited=$false;Id=12345}
if (!(Wait-WeviaUpdatedNode $process 'fixture.pid' '9.0.0' ('a'*64))) { throw 'Complete PID was rejected' }
if ($pidReads -ne 4 -or $healthReads -ne 1) { throw 'Incomplete PID reached the health check' }
'''
        check_powershell(self, code)

    def test_selected_alpha_and_source_fallback_use_the_same_version_order(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            shutil.copy(update.ROOT/'wevia-update.ps1', root)
            (root/'workbench-node.ps1').touch()
            script = r"""
$ErrorActionPreference='Stop'
. (Join-Path $env:WEVIA_TEST_ROOT 'wevia-update.ps1')
$target = Get-WeviaUpdateTarget $env:WEVIA_TEST_ROOT
if ($target.version -cne $env:EXPECTED) { throw "Unexpected version $($target.version)" }
"""
            def check_target(expected):
                check_powershell(self, script, {'WEVIA_TEST_ROOT': str(root), 'EXPECTED': expected})

            for selected, baseline, expected in [('1.2.3-alpha.3', '1.2.2', '1.2.3-alpha.3'),
                                                  ('1.2.3', '1.2.3-alpha.9', '1.2.3'),
                                                  ('1.2.3-alpha.1', '1.2.3-alpha.2', '1.2.3-alpha.2')]:
                update.write_json(root/'wevia-release.json', {'version': baseline})
                slot = f'v{selected}-' + 'a'*32
                app = root / 'updates/versions' / slot / 'app'
                app.mkdir(parents=True)
                (app.parent/'Wevia.exe').touch()
                update.write_json(app/'wevia-release.json', {'version': selected, 'node_runtime': 'rust'})
                update.write_json(root/'updates/current.json', {'slot': slot, 'version': selected})
                check_target(expected)

            # A stable pointer must not accept an Alpha slot with the same leading version.
            update.write_json(app/'wevia-release.json', {'version':'1.2.3', 'node_runtime':'rust'})
            update.write_json(root/'updates/current.json', {'slot':slot, 'version':'1.2.3'})
            check_target(baseline)

    def test_loopback_guard_checks_real_client_tuple_and_sid(self):
        code = r'''
$ErrorActionPreference='Stop'
foreach ($file in 'wevia-update.ps1','workbench-node.ps1','wevia-loopback.ps1') {
    $tokens=$null; $errors=$null
    $null=[Management.Automation.Language.Parser]::ParseFile((Join-Path $env:WEVIA_TEST_ROOT $file),[ref]$tokens,[ref]$errors)
    if ($errors.Count) { throw ($errors | Out-String) }
}
. (Join-Path $env:WEVIA_TEST_ROOT 'wevia-loopback.ps1')
$nodeAccountSid=[Security.Principal.WindowsIdentity]::GetCurrent().User
$listener=[Net.Sockets.TcpListener]::new([Net.IPAddress]::Loopback,0)
$listener.Start()
$client=[Net.Sockets.TcpClient]::new()
$accepted=$null
try {
    $client.Connect($listener.LocalEndpoint)
    $accepted=$listener.AcceptTcpClient()
    $source=$client.Client.LocalEndPoint
    $destination=$client.Client.RemoteEndPoint
    if (![Wevia.NativeLoopback]::IsOwned($source,$destination,$nodeAccountSid)) { throw 'Same-account tuple was rejected' }
    $nobody=[Security.Principal.SecurityIdentifier]::new('S-1-0-0')
    if ([Wevia.NativeLoopback]::IsOwned($source,$destination,$nobody)) { throw 'Wrong expected SID was accepted' }
    $wrong=[Net.IPEndPoint]::new([Net.IPAddress]::Loopback,1)
    if ([Wevia.NativeLoopback]::IsOwned($source,$wrong,$nodeAccountSid)) { throw 'Wrong TCP tuple was accepted' }
    if ([Wevia.NativeLoopback]::IsOwned($null,$destination,$nodeAccountSid)) { throw 'Missing tuple was accepted' }

    $tokens=$null; $errors=$null
    $ast=[Management.Automation.Language.Parser]::ParseFile((Join-Path $env:WEVIA_TEST_ROOT 'workbench-node.ps1'),[ref]$tokens,[ref]$errors)
    foreach ($func in $ast.FindAll({param($item) $item -is [Management.Automation.Language.FunctionDefinitionAst] -and $item.Name -in 'Handle','Get-PanelAssets'},$false)) {
        Invoke-Expression $func.Extent.Text
    }
    $utf8=[Text.UTF8Encoding]::new($false)
    $panelAssets=Get-PanelAssets $env:WEVIA_TEST_ROOT
    $script:panelReads=0
    function Get-Panel { $script:panelReads++; @{csrf='private-fixture'} }
    function Send($response,$status,$type,$body) { $script:lastStatus=$status; $script:lastBody=$body; $script:lastType=$type }
    $request=[pscustomobject]@{UserHostName='127.0.0.1:18769';RemoteEndPoint=$source;LocalEndPoint=$destination;HttpMethod='GET';Url=[uri]'http://127.0.0.1:18769/api/nodes'}
    $context=[pscustomobject]@{Request=$request;Response=[pscustomobject]@{}}
    $nodeAccountSid=$nobody
    Handle $context
    if ($lastStatus -ne 403 -or $panelReads -ne 0) { throw 'Rejected request reached the private panel' }
    $nodeAccountSid=[Security.Principal.WindowsIdentity]::GetCurrent().User
    Handle $context
    if ($lastStatus -ne 200 -or $panelReads -ne 1 -or $lastBody -notmatch 'private-fixture') { throw 'Valid account could not read its panel' }
    $html=[IO.File]::ReadAllText((Join-Path $env:WEVIA_TEST_ROOT 'nodes.html'),$utf8)
    foreach ($link in [regex]::Matches($html,'(?:src|href)="/([^"]+\.(?:js|css))"')) {
        $name=$link.Groups[1].Value
        $request.Url=[uri]"http://127.0.0.1:18769/$name"
        Handle $context
        $type=if ($name.EndsWith('.css')) { 'text/css' } else { 'application/javascript' }
        $body=[IO.File]::ReadAllText((Join-Path $env:WEVIA_TEST_ROOT $name),$utf8)
        if ($lastStatus -ne 200 -or $lastType -ne $type -or $lastBody -cne $body) { throw "Bad panel asset $name" }
    }
    $request.Url=[uri]'http://127.0.0.1:18769/cc.js'
    Handle $context
    if ($lastStatus -ne 404) { throw 'Served a non-panel script' }
} finally {
    if ($accepted) { $accepted.Dispose() }
    $client.Dispose(); $listener.Stop()
}
'''
        check_powershell(self, code)

    def test_ps_migrates_native_slot_and_restores_on_bad_identity(self):
        native = update.ROOT / 'terminal-prototype/target/release/wevia.exe'
        if not native.is_file():
            self.skipTest('Build the native launcher first')
        with tempfile.TemporaryDirectory(prefix='wevia-compat-') as temporary:
            root = Path(temporary).resolve()
            fixture = root / 'fixture.exe'
            subprocess.run(['rustc', str(Path(__file__).parent/'fixtures/native-update-release.rs'),
                            '-o', str(fixture)], check=True, capture_output=True)
            for fault in ('', 'identity', 'pid'):
                with self.subTest(fault=fault):
                    trial = root / ('trial ' + (fault or 'success') + ' 中文')
                    old = legacy_windows_slot(trial)
                    state = trial/'state 中文'
                    state.mkdir()
                    # Exercise the real legacy wrapper in a stable installation,
                    # not against the native Alpha checkout's manifest.
                    compat = trial/'compat'
                    compat.mkdir()
                    for name in ('workbench-node.ps1', 'wevia-mcp.ps1', 'wevia-directory.ps1',
                                 'wevia-update.ps1', 'wevia-loopback.ps1',
                                 'wevia-capabilities.json', 'wevia-mcp-tools.json'):
                        shutil.copyfile(update.ROOT/name, compat/name)
                    shutil.copyfile(old/'wevia-release.json', compat/'wevia-release.json')
                    shutil.copy2(fixture, state/'pigeons.exe')
                    (state/'ssh_ed25519').write_text('fixture')
                    (state/'receiver.json').write_text(json.dumps({'port':22, 'enabled':False, 'member_gateway':True}))
                    archive = trial/'fixture.zip'
                    with zipfile.ZipFile(archive, 'w', zipfile.ZIP_DEFLATED) as out:
                        out.write(fixture if fault else native, 'Wevia.exe')
                        out.writestr('app/wevia-release.json', json.dumps({**update.RELEASE, 'version':'9.0.0', 'node_runtime':'rust'}))
                        out.writestr('app/web/nodes.html', '<title>Fixture</title>')
                        for component in ('workbench', 'workbench-terminal'):
                            out.write(fixture, f'app/terminal-bin/{ARCH}/{component}.exe')
                    asset = {'name':update.RELEASE['archives'][ARCH].format(version='9.0.0'),
                             'size':archive.stat().st_size, 'digest':'sha256:'+hashlib.sha256(archive.read_bytes()).hexdigest()}
                    (trial/'release.json').write_text(json.dumps({'tag_name':'v9.0.0', 'assets':[asset]}))
                    port = free_port()
                    environment = {'WEVIA_TEST_ROOT':str(trial), 'WEVIA_TEST_FIXTURES':str(trial),
                                   'WEVIA_TEST_NATIVE':str(native), 'WEVIA_TEST_COMPAT_NODE':str(compat/'workbench-node.ps1'),
                                   'WEVIA_TEST_FIXTURE':str(fixture), 'WEVIA_TEST_TRIAL_FAILURE':fault,
                                   'WEVIA_TEST_HEALTH_VERSION':'9.0.0',
                                   'WEVIA_TEST_ORIGIN':f'http://127.0.0.1:{port}', 'WEVIA_LOOPBACK_PORT':str(port),
                                   'WORKBENCH_TERMINAL_HOME':str(trial/'terminal'), 'LOCALAPPDATA':str(trial)}
                    check_powershell(self, MIGRATE, environment, timeout=120)


MIGRATE = WINDOWS_RELEASE + r'''
$state=Join-Path $root 'state 中文'
$identity=Invoke-WeviaNativeCommand $env:WEVIA_TEST_NATIVE @('__state-id',$state) 10
if ($identity.exit_code -ne 0) { throw 'Native state identity helper failed' }
[IO.File]::WriteAllText((Join-Path $root 'state-id.txt'),$identity.output.Trim())
$old=Start-WeviaUpdatedNode $oldRoot $state $true
$target=$null
try {
    if (!(Wait-WeviaUpdatedNode $old (Join-Path $state 'nodes.pid') (Get-WeviaReleaseTarget $oldRoot).version ('a'*64))) { throw 'Old fixture was not ready' }
    Invoke-WeviaUpdate install $state $old.Id '9.0.0' $true
    $status=Get-WeviaUpdateStatus $state
    $pointer=Read-WeviaUpdateFile (Join-Path $state 'updates/current.json')
    if ($env:WEVIA_TEST_TRIAL_FAILURE) {
        if ($status.phase -ne 'error' -or $status.message -notmatch '已恢复旧版' -or $pointer) { throw "Missing verified rollback: $($status | ConvertTo-Json -Compress)" }
        if ((Get-WeviaUpdateHealth).version -ne (Get-WeviaReleaseTarget $oldRoot).version) { throw 'Old service did not return' }
        if ((Get-ChildItem (Join-Path $state 'updates/versions')).Count) { throw 'Failed native slot retained' }
    } else {
        if ($status.phase -ne 'complete' -or $pointer.version -ne '9.0.0') { throw "Native migration failed: $($status | ConvertTo-Json -Compress)" }
        $target=Get-WeviaUpdateTarget $state
        if ($target.runtime -ne 'rust' -or (Get-WeviaUpdateRoot $state) -cne $target.root) { throw 'Native pointer was not selected' }
        $running=Get-WeviaUpdateHealth
        if ($running.state_id -cne $identity.output.Trim() -or $running.endpoint -cne ('a'*64)) { throw 'State or endpoint changed' }
        $entry=& $env:WEVIA_TEST_COMPAT_NODE -Action Start -StateDirectory $state -Workbench
        if ($LASTEXITCODE -ne 0 -or ($entry | ConvertFrom-Json).url -cne ($env:WEVIA_TEST_ORIGIN+'/')) { throw 'Source Start JSON contract changed' }
        $mock=@{launcher=$env:WEVIA_TEST_FIXTURE}
        $agent=Invoke-WeviaNativeEntry $mock 'InstallAgent' $state $true 0 'codex'
        $actual=$agent.output.Trim() -split '\r?\n'
        if ($agent.exit_code -ne 23 -or ($actual -join '|') -cne ("agent-install|--state|$state|--workbench|--agent|codex")) { throw 'Native Agent/state mapping changed' }
        $start=Invoke-WeviaNativeEntry $mock 'Start' $state $true 2222 ''
        if ($start.exit_code -ne 0 -or ($start.output | ConvertFrom-Json).url -cne ($env:WEVIA_TEST_ORIGIN+'/')) { throw 'Start wrapper did not preserve JSON' }
        $mapped=Read-WeviaUpdateFile (Join-Path $root 'compat-start.json')
        if (($mapped -join '|') -cne ("start|--state|$state|--workbench|--ssh-port|2222")) { throw "Native SSH port/state mapping changed: $($mapped | ConvertTo-Json -Compress)" }
        # The running service is now native: the next update check uses its updater.
        Copy-Item -LiteralPath $env:WEVIA_TEST_FIXTURE -Destination (Join-Path $root 'gh.exe')
        $env:PATH=$root+';'+$env:PATH
        $release=Read-WeviaUpdateFile (Join-Path $root 'release.json')
        $release.tag_name='v9.0.1'
        $release.assets[0].name=$release.assets[0].name.Replace('9.0.0','9.0.1')
        Write-WeviaUpdateFile (Join-Path $root 'release.json') $release
        $nodePid=(Get-Content -LiteralPath (Join-Path $state 'node.pid') -Raw).Trim()
        $checked=Invoke-WeviaNativeCommand $target.launcher @('__update','check',$state,$nodePid,'9.0.1','--workbench')
        if ($checked.exit_code -ne 0 -or (Get-WeviaUpdateStatus $state).latest -ne '9.0.1') { throw 'Next check did not enter native updater' }
        & $env:WEVIA_TEST_COMPAT_NODE -Action Stop -StateDirectory $state -Workbench
        if ($LASTEXITCODE -ne 0 -or (Test-Path -LiteralPath (Join-Path $state 'node.pid'))) { throw 'Source Stop did not delegate to native node' }
    }
} finally {
    if ($target) { $null=Invoke-WeviaNativeCommand $target.launcher @('stop','--state',$state) }
    if (!$old.HasExited) { $old.Kill(); $old.WaitForExit() }
    $old.Dispose()
    foreach ($name in 'nodes.pid','node.pid','roost.pid') {
        $path=Join-Path $state $name
        if (!(Test-Path -LiteralPath $path)) { continue }
        $id=0
        if (![int]::TryParse((Get-Content -LiteralPath $path -Raw).Trim(),[ref]$id)) { continue }
        $process=Get-CimInstance Win32_Process -Filter "ProcessId=$id"
        if ($process -and ($process.CommandLine.Contains($state) -or $process.ExecutablePath -eq (Join-Path $state 'pigeons.exe'))) {
            Stop-Process -Id $id -ErrorAction SilentlyContinue
            Wait-Process -Id $id -Timeout 5 -ErrorAction SilentlyContinue
        }
    }
}
'''
