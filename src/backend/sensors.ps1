function Query($ns,$class) {
    Get-CimInstance -Namespace $ns -ClassName $class -OperationTimeoutSec 3 -ErrorAction SilentlyContinue
}
$zone = @(Query root/wmi MSAcpi_ThermalZoneTemperature | ForEach-Object { $_.CurrentTemperature / 10.0 - 273.15 } | Where-Object { $_ -gt 0 -and $_ -lt 150 } | Sort-Object -Descending)
$gpu = @()
foreach ($ns in 'root/LibreHardwareMonitor','root/OpenHardwareMonitor') {
    $gpu = @(Query $ns Sensor | Where-Object { $_.SensorType -eq 'Temperature' -and $_.Identifier -match '/gpu' -and $_.Name -match 'Core|GPU Temperature' -and $_.Value -gt 0 -and $_.Value -lt 150 } | Sort-Object Value -Descending)
    if ($gpu.Count) {break}
}
$design = @(Query root/wmi BatteryStaticData)
$full = @(Query root/wmi BatteryFullChargedCapacity)
$d = 0L
$f = 0L
foreach ($pack in $full) {
    $spec = $design | Where-Object InstanceName -eq $pack.InstanceName | Select-Object -First 1
    if ($spec.DesignedCapacity -gt 0 -and $spec.DesignedCapacity -lt 4294967295 -and $pack.FullChargedCapacity -gt 0 -and $pack.FullChargedCapacity -lt 4294967295) {
        $d += $spec.DesignedCapacity
        $f += $pack.FullChargedCapacity
    }
}

$result = [ordered]@{system_c=$null; gpu_c=$null; design_mwh=$null; full_mwh=$null; battery_state=$null}
if (!$zone.Count) {
    $zone = @(Query root/cimv2 Win32_PerfFormattedData_Counters_ThermalZoneInformation | ForEach-Object { $_.Temperature - 273.15 } | Where-Object { $_ -gt 0 -and $_ -lt 150 } | Sort-Object -Descending)
}
if ($zone.Count) { $result.system_c = [double]$zone[0] }
if ($gpu.Count) { $result.gpu_c = [double]$gpu[0].Value } else {
    $nvidia = Join-Path ([Environment]::SystemDirectory) 'nvidia-smi.exe'
    if ([IO.File]::Exists($nvidia)) {
        try {
        $temperatures = @(& $nvidia '--query-gpu=temperature.gpu' '--format=csv,noheader,nounits' 2>$null | Where-Object { $_ -match '^\s*\d{1,3}\s*$' } | ForEach-Object { [int]$_ } | Where-Object { $_ -gt 0 -and $_ -lt 150 } | Sort-Object -Descending)
        if ($temperatures.Count) { $result.gpu_c = $temperatures[0] }
        } catch { $result.gpu_c = $null }
    }
}
try {
    $report = [Windows.Devices.Power.Battery,Windows.Devices.Power,ContentType=WindowsRuntime]::AggregateBattery.GetReport()
    if ($report.DesignCapacityInMilliwattHours -gt 0 -and $report.FullChargeCapacityInMilliwattHours -gt 0) {
        $d=$report.DesignCapacityInMilliwattHours
        $f=$report.FullChargeCapacityInMilliwattHours
    }
    $result.battery_state = $report.Status.ToString()
} catch {}
if ($d -gt 0 -and $f -gt 0) {$result.design_mwh = $d; $result.full_mwh = $f}
[pscustomobject]$result | ConvertTo-Json -Compress
