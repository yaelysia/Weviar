$ErrorActionPreference = 'Stop'
$profilePath = $env:LOCALAPPDATA
if (!$profilePath) { $profilePath = Join-Path $env:USERPROFILE 'AppData\Local' }
$locator = Join-Path $profilePath 'ClaudeWorkbench\node-management-__PORT__.json'
$name = (Get-Content -LiteralPath $locator -Raw | ConvertFrom-Json).pipe
if ($name -cnotmatch '\A[A-Za-z0-9_-]{22}\z') { throw 'Invalid node management pipe locator.' }

$rights = [IO.Pipes.PipeAccessRights]::ReadWrite -bor [IO.Pipes.PipeAccessRights]::ReadPermissions
$client = [IO.Pipes.NamedPipeClientStream]::new('.', "wevia-manage-$name", $rights,
    [IO.Pipes.PipeOptions]::Asynchronous, [Security.Principal.TokenImpersonationLevel]::Identification,
    [IO.HandleInheritability]::None)
try {
    $client.Connect(5000)
    $owner = $client.GetAccessControl().GetOwner([Security.Principal.SecurityIdentifier])
    if (!$owner.Equals([Security.Principal.WindowsIdentity]::GetCurrent().User)) {
        throw 'Invalid node management pipe owner.'
    }
    $upload = [Console]::OpenStandardInput().CopyToAsync($client)
    $output = [Console]::OpenStandardOutput()
    $download = $client.CopyToAsync($output)
    $finished = [Threading.Tasks.Task]::WaitAny([Threading.Tasks.Task[]] @($upload, $download))
    if ($finished -eq 0) { [void]$upload.GetAwaiter().GetResult() }
    else { [void]$download.GetAwaiter().GetResult() }
    $output.Flush()
} finally {
    $client.Dispose()
}
