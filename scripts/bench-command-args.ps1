# Start-Process joins arrays with spaces. Preserve each original Windows argv element.
function Join-WindowsCommandArguments {
    param([string[]]$Values)
    $quoted = foreach ($value in $Values) {
        $escaped = $value -replace '(\\*)"', '$1$1\"' -replace '(\\+)$', '$1$1'
        '"' + $escaped + '"'
    }
    return ($quoted -join ' ')
}
