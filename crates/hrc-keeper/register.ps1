# Register a new per-user keeper. Command strings use Windows argv quoting.
param(
    [Parameter(Mandatory)][ValidatePattern('^[a-zA-Z0-9_-]+$')][string]$Name,
    [Parameter(Mandatory)][string]$Keeper,
    [Parameter(Mandatory)][string]$ServiceCommand,
    [string]$KeeperOptions = '',
    [string]$WorkingDirectory = (Split-Path -Parent $Keeper)
)
$ErrorActionPreference = 'Stop'
[xml]$task = Get-Content -LiteralPath "$PSScriptRoot\logon.xml" -Raw
$sid = [Security.Principal.WindowsIdentity]::GetCurrent().User.Value
$task.Task.Triggers.LogonTrigger.UserId = $sid
$task.Task.Principals.Principal.UserId = $sid
$task.Task.Actions.Exec.Command = $Keeper
$task.Task.Actions.Exec.Arguments = "run --name $Name $KeeperOptions -- $ServiceCommand"
$task.Task.Actions.Exec.WorkingDirectory = $WorkingDirectory
$task.Task.Triggers.TimeTrigger.StartBoundary = (Get-Date).ToString('yyyy-MM-ddTHH:mm:ss')
Register-ScheduledTask -TaskName $Name -Xml $task.OuterXml
