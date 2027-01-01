# list.ps1 (#3473, throwaway): every event of the Service Control Manager's provider, from this computer's own manifest. Reads only.
# The manifest gives no level (0 each), the two highest bits of the number do: 3 is an error, 2 a warning, 1 a message.
$p = Get-WinEvent -ListProvider 'Service Control Manager'; "system: $([Environment]::OSVersion.Version), provider {$($p.Id)}, events $($p.Events.Count)"
foreach ($e in $p.Events | Sort-Object { $_.Id -band 0xffff }) {
  $s = @(); if ($e.Template) { $s = @(([xml]$e.Template).template.data | Where-Object inType -eq 'win:UnicodeString') }; $d = ("$($e.Description)" -replace '\s+', ' ').Trim()
  '{0} {1} strings {2} | {3}' -f ($e.Id -band 0xffff), $(switch (($e.Id -shr 30) -band 3) { 3 { 'ERROR' } 2 { 'warning' } 1 { 'message' } default { '?' } }), $s.Count, $d.Substring(0, [Math]::Min(200, $d.Length)) }
