# A legacy private installation grants OWNER RIGHTS. An elevated update can
# create children owned by Administrators that the same user's desktop cannot run.
$ErrorActionPreference = 'Stop'
$identity = [Security.Principal.WindowsIdentity]::GetCurrent()
if (-not ([Security.Principal.WindowsPrincipal]::new($identity)).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) { return }
$root = [IO.Path]::GetFullPath($env:WEVIAR_PROGRAM_ROOT)
foreach ($path in @($env:WEVIAR_PROGRAM_FILE, $env:WEVIAR_PROGRAM_APP)) {
    if (-not $path) { continue }
    $item = Get-Item -LiteralPath $path -Force
    if (-not $item.FullName.StartsWith($root + '\', [StringComparison]::OrdinalIgnoreCase)) { throw 'Unexpected program path' }
    $acl = Get-Acl -LiteralPath $item.FullName
    if ($acl.GetOwner([Security.Principal.SecurityIdentifier]).Value -ne 'S-1-5-32-544') { continue }
    $rules = $acl.GetAccessRules($true, $true, [Security.Principal.SecurityIdentifier])
    # Only the inherited legacy allow list is eligible. Preserve custom ACLs.
    if ($rules.Count -ne 3 -or ($rules | Where-Object {
        -not $_.IsInherited -or $_.AccessControlType -ne 'Allow' -or
        $_.FileSystemRights -ne 'FullControl' -or
        $_.IdentityReference.Value -notin @('S-1-3-4','S-1-5-18','S-1-5-32-544')
    }) -or 'S-1-3-4' -notin $rules.IdentityReference.Value) { continue }
    for ($part = $item.FullName; $part -ne $root; $part = Split-Path -Parent $part) {
        if ((Get-Item -LiteralPath $part -Force).Attributes -band [IO.FileAttributes]::ReparsePoint) { throw 'Unexpected program link' }
    }
    $inherit = 'None'
    if ($item.PSIsContainer) {
        if (Get-ChildItem -LiteralPath $path -Force -Recurse -Attributes ReparsePoint) { throw 'Unexpected package link' }
        $inherit = 'ContainerInherit,ObjectInherit'
    }
    $acl.AddAccessRule([Security.AccessControl.FileSystemAccessRule]::new($identity.User,'ReadAndExecute',$inherit,'None','Allow'))
    Set-Acl -LiteralPath $item.FullName -AclObject $acl
}
