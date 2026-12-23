$ErrorActionPreference = 'Stop'
# Only the system's own modules: the user's module folder is writable without permission.
$env:PSModulePath = "$PSHOME\Modules"
$archive = @ARCHIVE@
$targets = @(@TARGETS@)
$root = [Environment]::GetFolderPath('CommonProgramFiles')
$work = [IO.Path]::Combine($root, 'plugin-update-' + [Guid]::NewGuid().ToString('N'))
$ready = New-Object Collections.ArrayList
$done = New-Object Collections.ArrayList
$code = 1
try {
    [void][IO.Directory]::CreateDirectory($work)
    $zip = [IO.Path]::Combine($work, 'a.zip')
    [IO.File]::Copy($archive, $zip)
    $bytes = [IO.File]::OpenRead($zip)
    $hash = [BitConverter]::ToString([Security.Cryptography.SHA256]::Create().ComputeHash($bytes))
    $bytes.Dispose()
    if ($hash.Replace('-', '').ToLowerInvariant() -ne '@HASH@') { throw 'hash' }
    Add-Type -AssemblyName System.IO.Compression.FileSystem
    $new = [IO.Path]::Combine($work, 'x')
    [IO.Compression.ZipFile]::ExtractToDirectory($zip, $new)
    $first = $true
    foreach ($live in $targets) {
        $from = [IO.Path]::Combine($new, [IO.Path]::GetFileName($live))
        if ([IO.File]::Exists($from)) {
            $files = @($from)
        } elseif ([IO.Directory]::Exists($from)) {
            $files = [IO.Directory]::GetFiles($from, '*', 'AllDirectories')
        } elseif ($first) {
            throw 'missing'
        } else {
            $files = @()
        }
        $first = $false
        foreach ($file in $files) {
            $target = $live + $file.Substring($from.Length)
            $folder = [IO.Path]::GetDirectoryName($target)
            [void][IO.Directory]::CreateDirectory($folder)
            foreach ($stale in [IO.Directory]::GetFiles($folder, [IO.Path]::GetFileName($target) + '.old-*')) {
                try { [IO.File]::Delete($stale) } catch { }
            }
            # A copy, not a move: it takes the plugin folder's permissions.
            $next = $target + '.new-' + [Guid]::NewGuid().ToString('N')
            [void]$ready.Add(@($target, $next))
            [IO.File]::Copy($file, $next)
        }
    }
    # Everything is on the same disk now, so what is left are quick renames.
    foreach ($item in $ready) {
        $target = $item[0]
        $old = $null
        if ([IO.File]::Exists($target)) {
            $old = $target + '.old-' + [Guid]::NewGuid().ToString('N')
            [IO.File]::Move($target, $old)
        }
        [void]$done.Add(@($target, $old))
        [IO.File]::Move($item[1], $target)
    }
    foreach ($item in $done) {
        if ($item[1]) { try { [IO.File]::Delete($item[1]) } catch { } }
    }
    $code = 0
} catch {
    for ($i = $done.Count - 1; $i -ge 0; $i--) {
        try {
            [IO.File]::Delete($done[$i][0])
            if ($done[$i][1]) { [IO.File]::Move($done[$i][1], $done[$i][0]) }
        } catch { }
    }
    foreach ($item in $ready) { try { [IO.File]::Delete($item[1]) } catch { } }
} finally {
    try { [IO.Directory]::Delete($work, $true) } catch { }
}
exit $code
