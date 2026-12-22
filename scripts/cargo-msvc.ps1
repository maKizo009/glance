param(
    [Parameter(ValueFromRemainingArguments = $true)]
    [string[]]$CargoArgs
)

$ErrorActionPreference = "Stop"
$cargoBin = Join-Path $env:USERPROFILE ".cargo\bin"
if (Test-Path $cargoBin) {
    $env:Path = "$cargoBin;$env:Path"
}

# Auto-locate MSVC tools & Windows SDK if link.exe is not already on PATH
if (-not (Get-Command link.exe -ErrorAction SilentlyContinue)) {
    $vcRoots = @(
        "C:\Program Files (x86)\Microsoft Visual Studio\18\BuildTools\VC\Tools\MSVC",
        "C:\Program Files\Microsoft Visual Studio\18\BuildTools\VC\Tools\MSVC",
        "C:\Program Files (x86)\Microsoft Visual Studio\2022\BuildTools\VC\Tools\MSVC",
        "C:\Program Files\Microsoft Visual Studio\2022\Community\VC\Tools\MSVC",
        "C:\Program Files\Microsoft Visual Studio\2022\Professional\VC\Tools\MSVC",
        "C:\Program Files\Microsoft Visual Studio\2022\Enterprise\VC\Tools\MSVC"
    )
    $msvcDir = $null
    foreach ($r in $vcRoots) {
        if (Test-Path $r) {
            $msvcDir = Get-ChildItem $r -Directory | Sort-Object Name -Descending | Select-Object -First 1 -ExpandProperty FullName
            if ($msvcDir) { break }
        }
    }
    if (-not $msvcDir) {
        throw "MSVC toolchain not found under standard Visual Studio paths."
    }

    $sdkBase = "C:\Program Files (x86)\Windows Kits\10"
    $sdkVer = Get-ChildItem "$sdkBase\Lib" -Directory | Sort-Object Name -Descending | Select-Object -First 1 -ExpandProperty Name

    $vcBin = Join-Path $msvcDir "bin\Hostx64\x64"
    $sdkBin = Join-Path $sdkBase "bin\$sdkVer\x64"
    $env:Path = "$vcBin;$sdkBin;$env:Path"

    $vcLib = Join-Path $msvcDir "lib\x64"
    $ucrtLib = Join-Path $sdkBase "Lib\$sdkVer\ucrt\x64"
    $umLib = Join-Path $sdkBase "Lib\$sdkVer\um\x64"
    $env:LIB = "$vcLib;$ucrtLib;$umLib;$env:LIB"

    $vcInc = Join-Path $msvcDir "include"
    $ucrtInc = Join-Path $sdkBase "Include\$sdkVer\ucrt"
    $umInc = Join-Path $sdkBase "Include\$sdkVer\um"
    $sharedInc = Join-Path $sdkBase "Include\$sdkVer\shared"
    $env:INCLUDE = "$vcInc;$ucrtInc;$umInc;$sharedInc;$env:INCLUDE"
}

$root = Split-Path -Parent $PSScriptRoot
Push-Location $root
try {
    & cargo @CargoArgs
    exit $LASTEXITCODE
} finally {
    Pop-Location
}
