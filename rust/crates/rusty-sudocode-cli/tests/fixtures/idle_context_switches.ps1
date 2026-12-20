param(
    [uint32]$TerminalProcessId,
    [string]$Executable
)
# Prints one line for each thread of the agent a terminal runs: the thread's
# id, a space, and the context switches it has made since it started.
$ErrorActionPreference = 'Stop'
# Use only this executable's builtin modules: a PowerShell 7 parent can leave
# its own module path in the environment.
$env:PSModulePath = [System.IO.Path]::Combine($PSHOME, 'Modules')

# The terminal starts a shell, and a Windows shell keeps its own process when
# it runs a native executable. The agent is the nearest descendant of the
# terminal's process that runs the executable's file.
$Image = [System.IO.Path]::GetFileName($Executable)
$Processes = @{}
foreach ($Process in Get-CimInstance -Query 'SELECT ProcessId, ParentProcessId, Name, CreationDate FROM Win32_Process') {
    $Processes[[uint32]$Process.ProcessId] = $Process
}
$Agent = $null
$Nearest = [int]::MaxValue
foreach ($Process in $Processes.Values) {
    if (![String]::Equals($Process.Name, $Image, [StringComparison]::OrdinalIgnoreCase)) { continue }
    $Cursor = $Process
    $Steps = 0
    while ($Cursor -and $Cursor.ProcessId -ne $TerminalProcessId -and $Steps -lt 64) {
        $Parent = $Processes[[uint32]$Cursor.ParentProcessId]
        # A parent that started later is another process that reuses the id.
        if ($Parent -and $Parent.CreationDate -gt $Cursor.CreationDate) { $Parent = $null }
        $Cursor = $Parent
        $Steps += 1
    }
    if ($Cursor -and $Cursor.ProcessId -eq $TerminalProcessId -and $Steps -lt $Nearest) {
        $Agent = $Process
        $Nearest = $Steps
    }
}
if (!$Agent) { throw "No $Image process descends from terminal process $TerminalProcessId" }

# One read of the Thread category returns every thread on the host with its
# id, its process and its running total of context switches. The collections
# key their entries by lower-case name.
$Threads = [System.Diagnostics.PerformanceCounterCategory]::new('Thread').ReadCategory()
$Owners = $Threads['id process']
$Ids = $Threads['id thread']
$Switches = $Threads['context switches/sec']
$Count = 0
foreach ($Name in @($Owners.Keys)) {
    if ($Owners[$Name].RawValue -eq $Agent.ProcessId) {
        [Console]::Out.WriteLine(('{0} {1}' -f $Ids[$Name].RawValue, $Switches[$Name].RawValue))
        $Count += 1
    }
}
if ($Count -eq 0) { throw "Process $($Agent.ProcessId) has no threads in the performance data" }
