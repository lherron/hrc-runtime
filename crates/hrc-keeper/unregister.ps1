param([Parameter(Mandatory)][ValidatePattern('^[a-zA-Z0-9_-]+$')][string]$Name)
$ErrorActionPreference = 'Stop'
. "$PSScriptRoot\control.ps1"
$scheduler = New-Object -ComObject Schedule.Service
$scheduler.Connect()
$folder = $scheduler.GetFolder('\')
$registered = $folder.GetTask($Name)
[xml]$task = $registered.Xml
$action = $task.Task.Actions.Exec
if ($task.Task.Actions.ChildNodes.Count -ne 1 -or
    [IO.Path]::GetFileName($action.Command) -ne 'hrc-keeper.exe' -or
    $action.Arguments -notlike "ensure --name $Name *") {
    throw "Not a keeper registration for $Name"
}
$status = Wait-Keeper $action
if ($status.doorOnly) {
    if (!$status.stopped) { throw 'Use prae node stop before unregistering HRC' }
} else {
    $status = Invoke-KeeperControl $action stop
}
$elapsed = [Diagnostics.Stopwatch]::StartNew()
while ($null -ne $status.servicePid) {
    if (!$status.stopped -or $elapsed.Elapsed.TotalSeconds -gt $status.graceSeconds + 5) {
        throw 'Service must be stopped before unregistering'
    }
    Start-Sleep -Milliseconds 100
    $status = Invoke-KeeperControl $action status
}
# The keeper checks the marker and child together, even if start raced us.
$null = Invoke-KeeperControl $action exit
$folder.DeleteTask($Name, 0)
