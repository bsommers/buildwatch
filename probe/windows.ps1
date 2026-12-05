# buildwatch Windows probe. Owned by WP4.
#
# Sent on stdin to `powershell -NoProfile -Command -`; contains no interpolated values. Works in
# Windows PowerShell 5.1 and PowerShell 7. Read-only: it writes no files and changes no state.
#
# `-Command -` reads stdin like typed input, so every multi-line statement below is followed by
# a blank line, and `try { ... } catch { ... }` keeps `catch` on the closing line of `try`.
#
# Output (docs/PLAN.md section 4): sections introduced by `@@bw section=<name> v=<n>`, each
# ending in `@end`; a failure inside a section prints `@error <message>` before `@end`.
# Formats (v=1), parsed by src/probe/parse_windows.rs:
#   metrics       one JSON object: cpus, load_pct, mem_total_kb, mem_free_kb, disks[mount,total,avail]
#   procs         one JSON array: pid, ppid, elapsed (s), start (UTC ISO-8601), cmd
#   claude_files  `<pid>\t<json>` per %USERPROFILE%\.claude\sessions\<pid>.json (first 16 KiB,
#                 newlines removed). `*.key` files are never read.

$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
try { [Console]::OutputEncoding = New-Object System.Text.UTF8Encoding $false } catch { }

function BwError($e) { '@error ' + ($e.Exception.Message -replace '[\r\n\t]+', ' ') }

'@@bw section=metrics v=1'
try {
    $os = Get-CimInstance -ClassName Win32_OperatingSystem
    $cpu = @(Get-CimInstance -ClassName Win32_Processor)
    $cpus = ($cpu | Measure-Object -Property NumberOfLogicalProcessors -Sum).Sum
    $pct = ($cpu | Where-Object { $null -ne $_.LoadPercentage } | Measure-Object -Property LoadPercentage -Average).Average
    if ($null -eq $pct) { $pct = 0 }
    $disks = @(Get-CimInstance -ClassName Win32_LogicalDisk -Filter 'DriveType=3' | ForEach-Object { [ordered]@{ mount = [string]$_.DeviceID; total = [uint64]$_.Size; avail = [uint64]$_.FreeSpace } })
    $m = [ordered]@{ cpus = [int]$cpus; load_pct = [double]$pct; mem_total_kb = [uint64]$os.TotalVisibleMemorySize; mem_free_kb = [uint64]$os.FreePhysicalMemory; disks = $disks }
    ConvertTo-Json -InputObject $m -Compress -Depth 4
} catch { BwError $_ }

'@end'
'@@bw section=procs v=1'
try {
    $now = Get-Date
    $rows = @(Get-CimInstance -ClassName Win32_Process | ForEach-Object {
        $cmd = $_.CommandLine
        if ([string]::IsNullOrEmpty($cmd)) { $cmd = [string]$_.Name }
        $cmd = $cmd -replace '[\x00-\x1f]', ' '
        if ($cmd.Length -gt 600) { $cmd = $cmd.Substring(0, 600) }
        $el = 0
        $st = ''
        if ($null -ne $_.CreationDate) {
            $el = [int64][Math]::Max(0, ($now - $_.CreationDate).TotalSeconds)
            $st = $_.CreationDate.ToUniversalTime().ToString('yyyy-MM-ddTHH:mm:ss.fffZ')
        }
        [ordered]@{ pid = [uint32]$_.ProcessId; ppid = [uint32]$_.ParentProcessId; elapsed = $el; start = $st; cmd = $cmd }
    })
    ConvertTo-Json -InputObject $rows -Compress -Depth 3
} catch { BwError $_ }

'@end'
'@@bw section=claude_files v=1'
try {
    $base = $env:CLAUDE_CONFIG_DIR
    if ([string]::IsNullOrEmpty($base)) { $base = [IO.Path]::Combine($HOME, '.claude') }
    $dir = [IO.Path]::Combine($base, 'sessions')
    if (Test-Path -LiteralPath $dir -PathType Container) {
        Get-ChildItem -LiteralPath $dir -Filter '*.json' -File | Where-Object { $_.BaseName -match '^[0-9]+$' -and -not ($_.Attributes -band [IO.FileAttributes]::ReparsePoint) } | ForEach-Object {
            $t = [IO.File]::ReadAllText($_.FullName)
            if ($t.Length -gt 16384) { $t = $t.Substring(0, 16384) }
            $_.BaseName + "`t" + ($t -replace '[\r\n]', '')
        }
    }
} catch { BwError $_ }

'@end'
exit 0
