# A legacy private state directory grants OWNER RIGHTS. An elevated SFTP
# session can create files owned by Administrators instead of the node user.
$ErrorActionPreference = 'Stop'
$dir = Get-Item -LiteralPath $env:WEVIAR_UPDATE_STAGE -Force
$root = if ($dir.Name -match '^[a-f0-9]{32}$') { $dir.Parent } else { $dir }
if ($root.Name -ne 'incoming' -or $root.Parent.Name -ne 'updates') { throw 'Unexpected update directory' }
foreach ($part in @($dir, $root, $root.Parent)) {
    if ($part -isnot [IO.DirectoryInfo] -or ($part.Attributes -band [IO.FileAttributes]::ReparsePoint)) { throw 'Unexpected update link' }
}
$user = [Security.Principal.WindowsIdentity]::GetCurrent().User
$acl = Get-Acl -LiteralPath $dir.FullName
$rules = $acl.GetAccessRules($true, $true, [Security.Principal.SecurityIdentifier])
# Do not alter custom grants or denials, or take ownership of an existing folder.
if ($rules.Count -ne 3 -or $acl.GetOwner([Security.Principal.SecurityIdentifier]).Value -ne $user.Value) { return }
foreach ($sid in @('S-1-3-4','S-1-5-18','S-1-5-32-544')) {
    if ($sid -notin $rules.IdentityReference.Value) { return }
}
foreach ($rule in $rules) {
    if (!$rule.IsInherited -or $rule.AccessControlType -ne 'Allow' -or $rule.FileSystemRights -ne 'FullControl' -or
        $rule.InheritanceFlags -ne 'ContainerInherit,ObjectInherit' -or $rule.PropagationFlags -ne 'None') { return }
}
# Only the current node account, only files below this directory. The node
# still seals and verifies the upload before admitting it to the updater.
$acl.AddAccessRule([Security.AccessControl.FileSystemAccessRule]::new($user,'Read','ObjectInherit','InheritOnly','Allow'))
Set-Acl -LiteralPath $dir.FullName -AclObject $acl
