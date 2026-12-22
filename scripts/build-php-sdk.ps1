<#
.SYNOPSIS
    Assemble a PHP embed SDK on Windows from windows.php.net's published zips.

.DESCRIPTION
    Produces the `WindowsDevel` layout volucer-php-sdk::inspect expects:

        <dest>/include/{main,Zend,TSRM,sapi,ext}   headers
        <dest>/php8embed.lib                        the embed archive
        <dest>/dev/php8ts.lib                       import library for the engine
        <dest>/php8ts.dll                           the shared ZTS engine

    The upstream artifacts are a *runtime* zip and a separate *devel* pack, and neither is an SDK:
    the runtime has the engine and the embed archive but no headers, the devel pack has the headers
    and archives but no engine. Merging the pair for the same version is what makes one. Doing it by
    hand is where the expensive mistake lives -- a devel pack from one release dropped into another
    release's folder compiles, links, and behaves incorrectly -- so this script refuses to merge two
    different versions rather than trusting the caller.

    Downloads are verified against the publisher's releases.json. The version is pinned here rather
    than floated: the tests assert behaviour against a specific engine, and a silently newer patch
    release would change what a green run means.

.PARAMETER Dest
    Directory to write the SDK to. Created if absent; must be empty or already a matching SDK.

.PARAMETER Version
    PHP version to assemble. Defaults to the pinned $PinnedVersion.

.PARAMETER Force
    Reassemble even when <dest> already looks like a complete SDK.

.PARAMETER Nts
    Assemble a *non-thread-safe* SDK from the `nts-` artifacts instead of the thread-safe `ts-` ones.

    The two are different ABIs, not two settings of one: NTS is what every distribution ships and what
    their extensions are compiled against, so an embedded engine built this way can load them. It can
    also only serve one thread, which is why it belongs in a process of its own — see the plugin
    README. The merge is asserted in both directions, because an NTS devel pack dropped into a TS
    runtime zip compiles and then desynchronises the TSRM cache.

.EXAMPLE
    pwsh -File scripts/build-php-sdk.ps1 -Dest C:\php-sdk\8.5.14-zts

.EXAMPLE
    pwsh -File scripts/build-php-sdk.ps1 -Dest C:\php-sdk\8.5.14-nts -Nts

.NOTES
    The thread-safety marker is the *only* thing distinguishing the two runtime zips by content, and
    it is not in the file name of the tree: an NTS devel pack carries `--disable-zts` in
    include/main/config.w32.h, a thread-safe one carries no flag at all (win32 configure is ZTS by
    default). Both are checked after the merge, because getting this backwards produces a build that
    fails in TSRM rather than a build that fails here.
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)]
    [string] $Dest,

    # Written out rather than defaulted from $PinnedVersion below: parameter binding runs before the
    # body, so a reference to a script variable there would be unbound.
    [string] $Version = '8.5.14',

    [switch] $Force,

    # Assemble the NTS pair instead of the thread-safe one. Off by default, so an existing caller
    # keeps the SDK it always got.
    [switch] $Nts
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'

# The versions and the windows.php.net toolset tag each one is published under. The tag is part of
# the artifact name rather than a choice, and it differs by branch: PHP 8.5 is built with Visual
# Studio 17 (`vs17`, MSVC 14.44) while 8.3 is built with Visual Studio 16 (`vs16`, MSVC 14.29).
# It cannot be inferred from the version alone -- `8.3` is `vs16` and `8.4` is `vs17` -- so it is a
# table. A version not in the table is refused rather than guessed: downloading the wrong toolset's
# zip produces an SDK whose engine cannot load any extension built against the other.
$Supported = @{
    '8.3.38' = 'vs16'
    '8.5.14' = 'vs17'
}

$BaseUrl = 'https://downloads.php.net/~windows/releases'
$Arch = 'x64'

function Get-RemoteJson([string] $Uri) {
    (Invoke-WebRequest -Uri $Uri -UseBasicParsing -TimeoutSec 120).Content | ConvertFrom-Json
}

function Get-VerifiedZip {
    param([string] $Url, [string] $Sha256, [string] $OutFile)

    Write-Host "downloading $(Split-Path -Leaf $Url)"
    Invoke-WebRequest -Uri $Url -OutFile $OutFile -UseBasicParsing -TimeoutSec 600

    $actual = (Get-FileHash -Path $OutFile -Algorithm SHA256).Hash
    if ($actual -ne $Sha256.ToUpperInvariant()) {
        Remove-Item -Force $OutFile
        throw "checksum mismatch for $(Split-Path -Leaf $Url): expected $Sha256, got $actual"
    }
}

# The engine's file name carries the threading model, and it is the only thing that does:
# `php8ts.dll` is thread safe, `php8.dll` is not. Both spellings have to be named, because looking
# only for `ts` reported an NTS tree as "not a thread-safe build" — a correct answer to the wrong
# question.
$EngineDllName = if ($Nts) { 'php8.dll' } else { 'php8ts.dll' }
$EngineLibName = if ($Nts) { 'php8.lib' } else { 'php8ts.lib' }

# Whether an include tree is thread safe, as `--disable-zts` in its configure line says. The win32
# configure defaults to thread safe and passes no flag, so absence is ZTS rather than unknown.
function Test-ZtsHeaders {
    param([string] $IncludeDir)

    $config = Join-Path $IncludeDir 'main\config.w32.h'
    if (-not (Test-Path $config)) {
        throw "not an SDK header tree: $config is missing"
    }
    $line = Select-String -Path $config -Pattern 'CONFIGURE_COMMAND' | Select-Object -First 1
    if (-not $line) {
        throw "$config has no CONFIGURE_COMMAND, so thread safety cannot be established"
    }
    if ($line.Line -match '--disable-zts') { return $false }
    return $true
}

if (-not $Supported.ContainsKey($Version)) {
    throw ("this script assembles one of the pinned PHP versions ($($Supported.Keys -join ', ')), " +
        "not $Version. A different version needs its own pin and toolset tag, because the tests " +
        "assert behaviour against a specific engine.")
}
$Toolset = $Supported[$Version]

$manifest = Get-RemoteJson "$BaseUrl/releases.json"
$minor = ($Version -split '\.')[0..1] -join '.'
# `$manifest.8.5` is not valid property syntax, so the key is indexed rather than dotted.
if (-not $manifest.PSObject.Properties[$minor]) {
    throw "releases.json has no entry for $minor (asked for $Version)"
}
$release = $manifest.$minor

# releases.json describes only the *newest* release of each branch, so anything older has no
# publisher checksum to verify a download against. Refusing is the point: an unverified 36MB zip
# that gets compiled and linked into every later test run is not a risk worth taking for the
# convenience of an older patch release. Assemble such a tree by hand if it is really needed.
if ($release.version -ne $Version) {
    throw ("releases.json lists $minor as $($release.version), not $Version. Only the newest release " +
        "of a branch is published there, and this script does not download a build it cannot verify " +
        "against a publisher checksum.")
}

# The two artifact families differ by this prefix and nothing else, which is also why the merged
# tree has to be re-checked rather than trusted.
$variantPrefix = if ($Nts) { 'nts' } else { 'ts' }
$variant = $release.PSObject.Properties["$variantPrefix-$Toolset-$Arch"]
if (-not $variant) {
    throw "releases.json has no $variantPrefix $Toolset $Arch build for $Version"
}
$variant = $variant.Value

foreach ($key in @('zip', 'devel_pack')) {
    if (-not $variant.PSObject.Properties[$key]) {
        throw "releases.json is missing the '$key' entry for $Version $Toolset $Arch"
    }
}
$runtime = $variant.zip
$devel = $variant.devel_pack

if ((Test-Path $Dest) -and -not $Force) {
    $already = (Test-Path (Join-Path $Dest 'php8embed.lib')) -and
               (Test-Path (Join-Path $Dest 'include\main\php.h')) -and
               (Test-Path (Join-Path $Dest $EngineDllName))
    if ($already) {
        $marker = Join-Path $Dest '.volucer-php-sdk'
        if (Test-Path $marker) {
            Write-Host "using the SDK already at $Dest ($((Get-Content $marker -Raw).Trim()))"
            return
        }
        Write-Host "using the SDK already at $Dest (no version marker)"
        return
    }
}

$work = Join-Path ([System.IO.Path]::GetTempPath()) ("volucer-php-sdk-" + [guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Force -Path $work | Out-Null
try {
    $runtimeZip = Join-Path $work 'runtime.zip'
    $develZip = Join-Path $work 'devel.zip'
    Get-VerifiedZip -Url "$BaseUrl/$($runtime.path)" -Sha256 $runtime.sha256 -OutFile $runtimeZip
    Get-VerifiedZip -Url "$BaseUrl/$($devel.path)" -Sha256 $devel.sha256 -OutFile $develZip

    $runtimeDir = Join-Path $work 'runtime'
    $develDir = Join-Path $work 'devel'
    Expand-Archive -Path $runtimeZip -DestinationPath $runtimeDir -Force
    Expand-Archive -Path $develZip -DestinationPath $develDir -Force

    # The runtime zip unpacks to the directory root; the devel pack unpacks to a single versioned
    # directory. Find that directory rather than assuming its name.
    $develRoot = Get-ChildItem $develDir -Directory | Select-Object -First 1
    if (-not $develRoot) { throw "the devel pack did not contain a directory" }
    $develRoot = $develRoot.FullName

    foreach ($required in @('include', 'lib')) {
        if (-not (Test-Path (Join-Path $develRoot $required))) {
            throw "the devel pack has no $required directory; it is not a devel pack"
        }
    }
    if (-not (Test-Path (Join-Path $runtimeDir 'php8embed.lib'))) {
        throw "the runtime zip has no php8embed.lib; it is not an embed-capable build"
    }
    if (-not (Test-Path (Join-Path $runtimeDir $EngineDllName))) {
        throw "the runtime zip has no $EngineDllName; it is not a $variantPrefix build"
    }

    # Refuse to merge a mismatched pair before writing anything.
    $headerVersion = Select-String -Path (Join-Path $develRoot 'include\main\php_version.h') `
        -Pattern '#define PHP_VERSION\s+"([^"]+)"' | Select-Object -First 1
    if (-not $headerVersion -or $headerVersion.Matches[0].Groups[1].Value -ne $Version) {
        $found = if ($headerVersion) { $headerVersion.Matches[0].Groups[1].Value } else { 'unknown' }
        throw "the devel pack's headers say $found, not $Version"
    }
    $develIsZts = Test-ZtsHeaders -IncludeDir (Join-Path $develRoot 'include')
    # The pair must agree in both directions. A mismatch compiles and links, then either
    # desynchronises the TSRM cache (NTS headers over a TS engine) or calls TSRM functions an NTS
    # engine does not export (TS headers over an NTS engine) — neither is a clean link error.
    if ($Nts -and $develIsZts) {
        throw "the devel pack is thread safe but -Nts asked for the --disable-zts pack"
    }
    if ((-not $Nts) -and (-not $develIsZts)) {
        throw "the devel pack is an NTS build (--disable-zts); this SDK must be thread safe"
    }

    New-Item -ItemType Directory -Force -Path $Dest | Out-Null
    Copy-Item -Path (Join-Path $runtimeDir '*') -Destination $Dest -Recurse -Force
    Copy-Item -Path (Join-Path $develRoot 'include') -Destination $Dest -Recurse -Force
    New-Item -ItemType Directory -Force -Path (Join-Path $Dest 'lib') | Out-Null
    Copy-Item -Path (Join-Path $develRoot 'lib\*') -Destination (Join-Path $Dest 'lib') -Recurse -Force

    # The facts the rest of the build depends on, asserted rather than assumed. The engine name and
    # the header tree's thread model have to agree with what was asked for, or a later compile picks
    # up the wrong half of the pair.
    if (-not (Test-Path (Join-Path $Dest 'php8embed.lib'))) { throw "merge produced no php8embed.lib" }
    if (-not (Test-Path (Join-Path $Dest $EngineDllName))) { throw "merge produced no $EngineDllName" }
    $mergedIsZts = Test-ZtsHeaders -IncludeDir (Join-Path $Dest 'include')
    if ($Nts -and $mergedIsZts) { throw "merge produced a thread-safe header tree in an -Nts build" }
    if ((-not $Nts) -and (-not $mergedIsZts)) { throw "merge produced an NTS header tree in a thread-safe build" }

    Set-Content -Path (Join-Path $Dest '.volucer-php-sdk') -Encoding ASCII -NoNewline `
        -Value "php $Version $Toolset $Arch $variantPrefix (runtime $($runtime.path) + devel $($devel.path))"

    Write-Host "SDK at $Dest"
}
finally {
    Remove-Item -Recurse -Force $work -ErrorAction SilentlyContinue
}
