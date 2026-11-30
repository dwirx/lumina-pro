$ErrorActionPreference = 'Stop'
Import-Module (Join-Path $PSHOME 'Modules\DeliveryOptimization\DeliveryOptimization.psd1')
$cache = @(Get-DeliveryOptimizationStatus | Where-Object {
    $_.FileId -and $_.IsPinned -eq $false -and $_.FileSizeInCache -gt 0 -and
    $_.Status -in @('Complete', 'Caching')
})
[uint64] $bytes = 0
[uint64] $files = 0
[uint64] $skipped = 0
$seen = @{}
foreach ($entry in $cache) {
    $id = [string] $entry.FileId
    if ($seen.ContainsKey($id)) { continue }
    $seen[$id] = [uint64] $entry.FileSizeInCache
    if ($clean) {
        try {
            Delete-DeliveryOptimizationCache -FileId $id -Force | Out-Null
        } catch {
            $skipped++
            $seen[$id] = $false
            continue
        }
    }
    $bytes += [uint64] $entry.FileSizeInCache
    $files++
}
if ($clean -and $files -gt 0) {
    try {
        $remaining = @(Get-DeliveryOptimizationStatus | Where-Object { $_.FileSizeInCache -gt 0 })
    } catch {
        '{0}|{1}|{2}' -f 0, 0, ($files + $skipped)
        return
    }
    foreach ($entry in $remaining) {
        $id = [string] $entry.FileId
        if (!$seen.ContainsKey($id) -or !$seen[$id]) { continue }
        $bytes -= [uint64] [Math]::Min([uint64] $entry.FileSizeInCache, [uint64] $seen[$id])
        $files--
        $skipped++
        $seen[$id] = $false
    }
}
'{0}|{1}|{2}' -f $bytes, $files, $skipped
