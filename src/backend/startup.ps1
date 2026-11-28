# Fixed script. UTF-8 JSON on stdin supplies a selected identity and expected state.
$admin = ([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
$rows = [Collections.Generic.List[object]]::new()
$notes = [Collections.Generic.List[string]]::new()
$target = $null
function Add-StartupRow($kind,$id,$name,$details,$enabled,$editable,$why,$native) {
    $row = [pscustomobject]@{kind=$kind; id=$id; name=$name; details=$details; enabled=[bool]$enabled; editable=[bool]$editable; reason=$why}
    $rows.Add($row)
    if ($request -and $kind -ceq $request.kind -and $id -ceq $request.id) {
        $script:target = [pscustomobject]@{row=$row; native=$native}
    }
}
try {
    foreach ($task in (Get-ScheduledTask -ErrorAction Stop)) {
        if ($task.TaskPath -like '\Microsoft\*') {continue}
        if (!($task.Triggers | Where-Object { $_.CimClass.CimClassName -in 'MSFT_TaskBootTrigger','MSFT_TaskLogonTrigger' })) {continue}
        $id = $task.TaskPath + $task.TaskName
        $command = ($task.Actions | ForEach-Object { $_.Execute }) -join ', '
        Add-StartupRow 'Scheduled task' $id $task.TaskName "$id  $command" $task.Settings.Enabled $true '' $task
    }
} catch {$notes.Add("Task Scheduler: " + $_.Exception.Message)}
try {
    foreach ($svc in (Get-CimInstance Win32_Service -OperationTimeoutSec 12)) {
        $cmd = [Environment]::ExpandEnvironmentVariables([string]$svc.PathName)
        if ($cmd -notmatch '^\s*"?([a-z]:\\.+?\.exe)(?:"|\s|$)') {continue}
        $exe = $Matches[1]
        if ($exe.StartsWith($env:SystemRoot.TrimEnd('\')+'\',[StringComparison]::OrdinalIgnoreCase)) {continue}
        if ($svc.StartMode -notin 'Auto','Disabled') {continue}
        $key = Get-Item -LiteralPath ('HKLM:\SYSTEM\CurrentControlSet\Services\'+$svc.Name) -ErrorAction SilentlyContinue
        $protected = !$key -or $key.GetValue('LaunchProtected',0) -ne 0 -or $svc.ServiceType -notlike '*Own Process*'
        $delayed = $key -and $key.GetValue('DelayedAutoStart',0) -ne 0
        $reason = if ($protected) {'Windows-managed service'} elseif ($delayed) {'Managed in Windows Services (delayed start)'} elseif (!$admin) {'Administrator rights required'} else {''}
        Add-StartupRow 'Service' $svc.Name $svc.DisplayName $cmd ($svc.StartMode -eq 'Auto') (!$reason) $reason $svc
    }
} catch {$notes.Add("Services: " + $_.Exception.Message)}
if ($request) {
    if (!$target -or !$target.row.editable -or $target.row.enabled -ne $request.enabled -or $target.row.details -cne $request.details) {throw 'The entry changed or requires additional permissions. Refresh Startup.'}
    if ($target.row.kind -eq 'Scheduled task') {
        if ($request.enabled) { $null = Disable-ScheduledTask -InputObject $target.native } else { $null = Enable-ScheduledTask -InputObject $target.native }
        $state = Get-ScheduledTask -TaskPath ([WildcardPattern]::Escape($target.native.TaskPath)) -TaskName ([WildcardPattern]::Escape($target.native.TaskName))
        if ($null -eq $state -or [bool]$state.Settings.Enabled -eq $request.enabled) {throw 'Windows did not confirm the scheduled task change.'}
    } else {
        $mode = if ($request.enabled) {'Disabled'} else {'Automatic'}
        $result = Invoke-CimMethod -InputObject $target.native -MethodName ChangeStartMode -Arguments @{StartMode=$mode}
        if ($result.ReturnValue -ne 0) {throw "Service configuration returned Windows code $($result.ReturnValue)."}
        $fresh = Get-CimInstance -InputObject $target.native
        if (($fresh.StartMode -eq 'Auto') -eq $request.enabled) {throw 'Windows did not confirm the service change.'}
    }
    $target.row.enabled = !$request.enabled
}
[pscustomobject]@{entries=$rows.ToArray();notes=$notes.ToArray()} | ConvertTo-Json -Depth 4 -Compress
