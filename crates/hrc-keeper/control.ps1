# Preserve the scheduler's quoting and custom --root. Only the verb changes.
function Invoke-KeeperControl($Action, $Verb) {
    $info = [Diagnostics.ProcessStartInfo]::new()
    $info.FileName = $Action.Command
    $info.Arguments = $Action.Arguments -replace '^ensure ', "$Verb "
    $info.UseShellExecute = $false
    $info.RedirectStandardOutput = $true
    $info.RedirectStandardError = $true
    $info.StandardOutputEncoding = [Text.Encoding]::UTF8
    $process = [Diagnostics.Process]::Start($info)
    try {
        $output = $process.StandardOutput.ReadToEndAsync()
        $errorText = $process.StandardError.ReadToEnd()
        $process.WaitForExit()
        if ($process.ExitCode) { throw "Keeper $Verb failed. $errorText" }
        $output.Result | ConvertFrom-Json
    } finally {
        $process.Dispose()
    }
}

function Wait-Keeper($Action) {
    $elapsed = [Diagnostics.Stopwatch]::StartNew()
    while ($true) {
        try { return Invoke-KeeperControl $Action status }
        catch {
            if ($elapsed.Elapsed.TotalSeconds -ge 15) { throw }
            Start-Sleep -Milliseconds 200
        }
    }
}
