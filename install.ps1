# Installs umx on Windows: the native umx.exe by default, or with -Wsl inside WSL 2, as Linux.
#
#   irm https://github.com/AI-Substrate/umx/releases/latest/download/install.ps1 | iex
#   $env:UMX_VERSION = '0.1.0'; irm https://github.com/AI-Substrate/umx/releases/latest/download/install.ps1 | iex
#   & ([scriptblock]::Create((irm https://github.com/AI-Substrate/umx/releases/latest/download/install.ps1))) -Version 0.1.0
#   & ([scriptblock]::Create((irm https://github.com/AI-Substrate/umx/releases/latest/download/install.ps1))) -Wsl
#   .\install.ps1 -Version 0.1.0
#
# The version is the latest release unless -Version or UMX_VERSION names one (-Version wins; a leading `v` is
# optional), checked as install.sh checks it before anything runs.
#
# Native (the default; x64 or Arm64 Windows, picked from the machine's own architecture): with Windows' curl.exe, https
# only, it downloads the release's umx-<target>.zip and SHA256SUMS into a temporary folder, checks the zip's sha256
# against its line in SHA256SUMS before opening it, refuses a zip holding anything but umx-<target>/umx.exe, LICENSE
# and THIRD_PARTY_NOTICES, and checks the new umx.exe runs. Only then does it touch the install folder,
# %LOCALAPPDATA%\Programs\umx: a daemon running the old umx.exe is stopped with that umx (Windows cannot replace a
# running program), the old file is moved aside and the new one put in its place. It adds the folder to the user PATH
# (HKCU, once), then gets the daemon running the new build: a daemon service installed for this umx.exe
# (`umx daemon install`, the HKCU Run key) is reinstalled, which starts it; otherwise the daemon starts in the
# background with no window, its output appended to daemon-start.log in UMX_HOME (%USERPROFILE%\.umx; daemon.log is
# the service's, which a later `umx daemon install` opens). It asks the daemon
# which build it runs, then runs `umx doctor --human`. It never installs the daemon service or the /umx skill itself:
# doctor prints those lines.
#
# -Wsl: it finds the default WSL distro with
# `wsl.exe -l -v` and refuses, with nothing changed, when there is no WSL, no distro, or the default distro is WSL 1.
# Then, in that distro, it has WSL's own curl, https only, find the release (the version named, or the one
# /releases/latest leads to, as its tag), download that release's install.sh and SHA256SUMS into a temporary folder,
# and run install.sh with `--version <version>` only when it matches its line in SHA256SUMS: install.sh downloads the
# same release's archive, checks it against SHA256SUMS and installs umx into the distro's ~/.local/bin
# (docs/install.md). Windows itself downloads and runs nothing; the version reaches WSL as an argument, never as shell
# text. install.sh's output is shown as it runs, and its exit code is install.ps1's.
#
# Either way it needs no administrator rights and changes no execution policy. Run as a file, it exits with its code.
# Run with `irm ... | iex`, it leaves the PowerShell window open: it sets $LASTEXITCODE and, when the install failed,
# ends with an error.
#
# Everything runs in a child scope, so `irm ... | iex` sets nothing in the caller's session but $LASTEXITCODE (and,
# for the native install, the window's PATH, so umx runs there at once).
& {
    param([string]$Version, [switch]$Wsl)
    # Set only when this block was read from install.ps1 run as a file; empty under iex or [scriptblock]::Create, even
    # inside a script, whose own exit must not be taken.
    $umxFile = $MyInvocation.MyCommand.ScriptBlock.File

    $umxInstall = & {
        param([string]$Version, [bool]$UseWsl)
        Set-StrictMode -Version Latest
        $ErrorActionPreference = 'Stop'

        $releases = 'https://github.com/AI-Substrate/umx/releases'
        $setup = 'install WSL 2 and Ubuntu with `wsl --install` in PowerShell run as administrator, restart Windows if it asks, open Ubuntu once to make your Linux user, then run this again; see https://learn.microsoft.com/windows/wsl/install'

        function Fail([string]$what, [string]$hint) {
            [Console]::Error.WriteLine("install.ps1: $what ($hint)")
            1
        }

        # wsl.exe's output: UTF-8 when it honours WSL_UTF8, else UTF-16LE, which reads as UTF-8 with a NUL after each
        # character. Either way, only printable ASCII is kept: distro names and the -l -v columns are ASCII.
        function Invoke-Wsl([string]$wsl, [string[]]$wslArgs) {
            $ErrorActionPreference = 'Continue'
            $utf8 = $env:WSL_UTF8
            $encoding = $null
            try {
                $env:WSL_UTF8 = '1'
                try { $encoding = [Console]::OutputEncoding; [Console]::OutputEncoding = [Text.Encoding]::UTF8 } catch { $encoding = $null }
                $lines = @(& $wsl @wslArgs 2>&1 | ForEach-Object { ("$_" -replace '[^\x20-\x7E]', '') })
                @{ Code = $LASTEXITCODE; Lines = $lines }
            } finally {
                $env:WSL_UTF8 = $utf8
                if ($null -ne $encoding) { try { [Console]::OutputEncoding = $encoding } catch { Write-Verbose "install.ps1: the console encoding was not restored: $_" } }
            }
        }

        # A native program's exit code and stdout; its stderr is dropped (with Show, shown). Under 'Stop', Windows
        # PowerShell 5.1 turns a redirected stderr line into an error, so these run under 'Continue'.
        function Invoke-Native([string]$exe, [string[]]$exeArgs) {
            $ErrorActionPreference = 'Continue'
            $text = & $exe @exeArgs 2>$null | Out-String
            @{ Code = $LASTEXITCODE; Text = $text }
        }
        function Show-Native([string]$exe, [string[]]$exeArgs) {
            $ErrorActionPreference = 'Continue'
            & $exe @exeArgs | Out-Host
            $LASTEXITCODE
        }

        # The native install: umx.exe from this release's zip, into %LOCALAPPDATA%\Programs\umx, on the user's PATH.
        function Install-Native([string]$want) {
            if ([Environment]::OSVersion.Platform -ne [PlatformID]::Win32NT) {
                return Fail 'install.ps1 installs umx on Windows' 'on macOS and Linux, use install.sh: see https://github.com/AI-Substrate/umx#install; nothing changed'
            }
            # The machine's own architecture: a PowerShell under x64 emulation on an Arm PC still gets the Arm64 build.
            $machine = (Get-ItemProperty 'HKLM:\SYSTEM\CurrentControlSet\Control\Session Manager\Environment').PROCESSOR_ARCHITECTURE
            $target = switch ($machine) {
                'AMD64' { 'x86_64-pc-windows-msvc' }
                'ARM64' { 'aarch64-pc-windows-msvc' }
                default { $null }
            }
            if ($null -eq $target) {
                return Fail "no umx release for Windows on $machine" 'releases are for x64 and Arm64 PCs; build umx from source: see https://github.com/AI-Substrate/umx#install; nothing changed'
            }
            if (-not $env:LOCALAPPDATA) {
                return Fail 'LOCALAPPDATA is not set' 'run this from a normal Windows sign-in; nothing changed'
            }
            $curl = Get-Command curl.exe -CommandType Application -ErrorAction SilentlyContinue | Select-Object -First 1
            if ($null -eq $curl) {
                return Fail 'curl.exe is not on this Windows' 'Windows 10 1803 and later include it in System32; nothing changed'
            }
            $curl = $curl.Source

            # Testing only: UMX_INSTALL_TEST_RELEASES=file:///<folder> reads the release from a local folder laid out like
            # the release URLs; scripts/install-ps1-native-test uses it. It takes a file:/// URL and nothing else, so every
            # real download stays https.
            $base = $releases
            $proto = '=https'
            if ($env:UMX_INSTALL_TEST_RELEASES) {
                if (-not $env:UMX_INSTALL_TEST_RELEASES.StartsWith('file:///', [StringComparison]::Ordinal)) {
                    return Fail 'UMX_INSTALL_TEST_RELEASES takes only a file:/// URL' 'it is for scripts/install-ps1-native-test; unset it'
                }
                $base = $env:UMX_INSTALL_TEST_RELEASES
                $proto = '=file'
                [Console]::Error.WriteLine("install.ps1: reading the release from $base (UMX_INSTALL_TEST_RELEASES)")
            }
            if ($want -ne '') { $url = "$base/download/v$want"; $what = "umx $want" } else { $url = "$base/latest/download"; $what = 'the latest umx' }
            $archive = "umx-$target.zip"
            $folder = "umx-$target"

            $tmp = Join-Path ([IO.Path]::GetTempPath()) ("umx-install-" + [Guid]::NewGuid().ToString('N'))
            [void](New-Item -ItemType Directory -Path $tmp)
            try {
                Write-Host "install.ps1: downloading $what for $target..."
                foreach ($file in @('SHA256SUMS', $archive)) {
                    if ((Show-Native $curl @('--proto', $proto, '--proto-redir', $proto, '--tlsv1.2', '-fsSL', '-o', (Join-Path $tmp $file), "$url/$file")) -ne 0) {
                        return Fail "could not download $url/$file" 'check the version and your connection; nothing changed'
                    }
                }
                $lines = @(Get-Content -LiteralPath (Join-Path $tmp 'SHA256SUMS') | Where-Object { $_ -match "^[0-9A-Za-z]+  $([regex]::Escape($archive))\z" })
                if ($lines.Count -ne 1 -or $lines[0] -cnotmatch '^([0-9a-f]{64})  ') {
                    return Fail "SHA256SUMS has no single valid line for $archive" 'the release is incomplete; nothing changed'
                }
                $sum = $Matches[1]
                $got = (Get-FileHash -Algorithm SHA256 -LiteralPath (Join-Path $tmp $archive)).Hash.ToLowerInvariant()
                if ($got -ne $sum) {
                    return Fail "$archive does not match its sha256 in SHA256SUMS" 'the download is not the published file; nothing changed'
                }
                Write-Host "install.ps1: checked $archive against SHA256SUMS."

                # Before anything is unpacked: exactly the folder and its three files, by name, and nothing else.
                Add-Type -AssemblyName System.IO.Compression.FileSystem
                $files = @('umx.exe', 'LICENSE', 'THIRD_PARTY_NOTICES')
                $x = Join-Path $tmp 'x'
                [void](New-Item -ItemType Directory -Path $x)
                $zip = $null
                try {
                    try { $zip = [IO.Compression.ZipFile]::OpenRead((Join-Path $tmp $archive)) } catch { return Fail "cannot read $archive" 'the release is broken; nothing changed' }
                    $names = @($zip.Entries | ForEach-Object { $_.FullName } | Where-Object { $_ -ne "$folder/" } | Sort-Object)
                    $expected = @($files | ForEach-Object { "$folder/$_" } | Sort-Object)
                    if (($names -join '|') -cne ($expected -join '|')) {
                        return Fail "$archive holds something other than $folder/umx.exe, LICENSE and THIRD_PARTY_NOTICES" 'the release is broken; nothing changed'
                    }
                    foreach ($entry in $zip.Entries) {
                        if ($entry.FullName -eq "$folder/") { continue }
                        $out = [IO.File]::Create((Join-Path $x $entry.Name))
                        $in = $entry.Open()
                        try { $in.CopyTo($out) } finally { $in.Dispose(); $out.Dispose() }
                    }
                } finally {
                    if ($null -ne $zip) { $zip.Dispose() }
                }

                $staged = Join-Path $x 'umx.exe'
                $built = Invoke-Native $staged @('version', '--json')
                if ($built.Code -ne 0) {
                    return Fail 'the downloaded umx.exe does not run on this Windows' 'nothing changed; build umx from source: see https://github.com/AI-Substrate/umx#install'
                }
                $newver = try { ($built.Text | ConvertFrom-Json).data.cli.version } catch { $null }
                if (-not $newver) { $newver = if ($want -ne '') { $want } else { 'unknown' } }

                $bin = Join-Path $env:LOCALAPPDATA 'Programs\umx'
                $umx = Join-Path $bin 'umx.exe'
                [void](New-Item -ItemType Directory -Path $bin -Force)

                # A daemon running the old umx.exe holds the file open: stop it with that umx, which speaks its protocol.
                $wasRunning = $false
                if (Test-Path -LiteralPath $umx -PathType Leaf) {
                    $status = Invoke-Native $umx @('daemon', 'status', '--json')
                    if ($status.Text -match '"running":\s*true') {
                        $wasRunning = $true
                        if ((Show-Native $umx @('daemon', 'stop', '--human')) -ne 0) {
                            return Fail "the running umx daemon did not stop, so $umx was not replaced" "run ``$umx daemon stop``, then run this again; nothing changed"
                        }
                    }
                    # Windows lets a file in use be renamed, never replaced: move the old one aside, delete it when it can be.
                    Get-ChildItem -LiteralPath $bin -Filter 'umx.exe.old-*' -ErrorAction SilentlyContinue | Remove-Item -Force -ErrorAction SilentlyContinue
                    Move-Item -LiteralPath $umx -Destination (Join-Path $bin ("umx.exe.old-" + [Guid]::NewGuid().ToString('N'))) -Force
                }
                foreach ($file in $files) { Copy-Item -LiteralPath (Join-Path $x $file) -Destination (Join-Path $bin $file) -Force }
                Get-ChildItem -LiteralPath $bin -Filter 'umx.exe.old-*' -ErrorAction SilentlyContinue | Remove-Item -Force -ErrorAction SilentlyContinue
                Write-Host "install.ps1: installed $umx ($newver)."
            } finally {
                Remove-Item -LiteralPath $tmp -Recurse -Force -ErrorAction SilentlyContinue
            }

            # The user's PATH, as stored (REG_EXPAND_SZ, %VARS% unexpanded), gets the folder once; this window gets it too.
            $key = Get-Item -LiteralPath 'HKCU:\Environment'
            $userPath = [string]$key.GetValue('Path', '', 'DoNotExpandEnvironmentNames')
            $parts = @($userPath -split ';' | Where-Object { $_ -ne '' })
            $onPath = @($parts | Where-Object { [Environment]::ExpandEnvironmentVariables($_).TrimEnd('\') -ieq $bin }).Count -gt 0
            if (-not $onPath) {
                Set-ItemProperty -LiteralPath 'HKCU:\Environment' -Name Path -Value (($parts + $bin) -join ';') -Type ExpandString
                # Setting any user variable through .NET tells Explorer the environment changed, so new windows see PATH.
                [Environment]::SetEnvironmentVariable('UMX_INSTALL_PATH_CHANGED', '1', 'User')
                [Environment]::SetEnvironmentVariable('UMX_INSTALL_PATH_CHANGED', $null, 'User')
                Write-Host "install.ps1: added $bin to your user PATH; new terminals find umx."
            }
            if (@($env:Path -split ';' | Where-Object { $_.TrimEnd('\') -ieq $bin }).Count -eq 0) { $env:Path = "$bin;$env:Path" }
            $first = Get-Command umx.exe -CommandType Application -ErrorAction SilentlyContinue | Select-Object -First 1
            if ($null -ne $first -and $first.Source -ine $umx) {
                Write-Host "install.ps1: note: $($first.Source) comes before $umx on PATH, so ``umx`` runs that one: remove it, or put $bin first."
            }

            # The daemon, as install.sh does: a daemon service (`umx daemon install`, the HKCU Run key) for this umx.exe is
            # rewritten and started on the new build; otherwise the daemon starts in the background with no window, its
            # output appended to daemon-start.log in UMX_HOME: daemon.log is the service's, and cmd's append holds a file
            # with no write sharing, so a later `umx daemon install` could not open it. Then it is asked which build it runs.
            $umxHome = if ($env:UMX_HOME) { $env:UMX_HOME } else { Join-Path $env:USERPROFILE '.umx' }
            [void](New-Item -ItemType Directory -Path $umxHome -Force)
            $log = Join-Path $umxHome 'daemon.log'
            $serviceRunsThis = try {
                $service = ((Invoke-Native $umx @('daemon', 'service', '--json')).Text | ConvertFrom-Json).data
                [bool]$service.installed -and ([string]$service.program -ieq $umx)
            } catch { $false }
            $how = 'in the background'
            if ($serviceRunsThis) {
                if ((Show-Native $umx @('daemon', 'install', '--human')) -ne 0) {
                    return Fail "umx $newver is installed at $umx, but umx daemon install, to start the daemon service, failed" "run ``umx daemon install`` again to see why; its log is $log"
                }
                $how = 'as the daemon service'
            } else {
                # cmd appends the daemon's output to the log; /s takes the outer quotes off, so both paths stay quoted.
                $log = Join-Path $umxHome 'daemon-start.log'
                Start-Process -FilePath $env:ComSpec -ArgumentList ('/d /s /c ""' + $umx + '" daemon start >>"' + $log + '" 2>&1"') -WindowStyle Hidden
            }
            $verb = if ($wasRunning) { 'Restarted' } else { 'Started' }
            $answer = $null
            foreach ($i in 1..40) {
                Start-Sleep -Milliseconds 250
                $answer = (Invoke-Native $umx @('version', '--json')).Text
                if ($answer -match '"daemon":\s*\{') { break }
                $answer = $null
            }
            if ($null -eq $answer) {
                return Fail "umx $newver is installed at $umx, but the umx daemon did not answer within 10 seconds" "run ``umx daemon start`` to see why; the daemon's log is $log"
            }
            $v = $answer | ConvertFrom-Json
            if ($v.data.daemon.commit -ne $v.data.cli.commit) {
                return Fail "umx $newver is installed at $umx, but the umx daemon runs another build (commit $($v.data.daemon.commit))" "run ``umx daemon stop``, then ``umx daemon start``"
            }
            Write-Host "install.ps1: $verb the umx daemon $how; it runs the umx just installed ($newver). Its log: $log"
            Write-Host ''
            [void](Show-Native $umx @('doctor', '--human'))
            Write-Host ''
            Write-Host 'install.ps1: done. Run each command umx doctor names above (umx daemon install starts the daemon at every sign-in), then `umx agents-start-here`.'
            0
        }

        $want = if ($Version) { $Version } else { $env:UMX_VERSION }
        if ($null -eq $want) { $want = '' }
        if ($want.StartsWith('v', [StringComparison]::Ordinal)) { $want = $want.Substring(1) }
        if ($want -ne '' -and $want -cnotmatch '^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?\z') {
            return Fail 'the -Version or UMX_VERSION given is not a version' 'use one like 0.1.0 or v0.1.0; nothing changed'
        }
        if (-not $UseWsl) { return Install-Native $want }

        $wsl = Get-Command wsl.exe -CommandType Application -ErrorAction SilentlyContinue | Select-Object -First 1
        if ($null -eq $wsl) {
            return Fail 'WSL is not installed on this Windows, so -Wsl cannot install umx inside WSL 2' "$setup, or run this without -Wsl for the native umx.exe; nothing changed"
        }
        $wsl = $wsl.Source

        $list = Invoke-Wsl $wsl @('-l', '-v')
        $default = $null
        if ($list.Code -eq 0) {
            foreach ($line in $list.Lines) {
                # `* <name> <state> <version>`; the state is in Windows' language and may be more than one word.
                if ($line -match '^\s*\*\s*(\S+)\s.*\s([0-9]+)\s*$') {
                    $default = @{ Name = $Matches[1]; Wsl = $Matches[2] }
                    break
                }
            }
        }
        if ($null -eq $default) {
            return Fail 'WSL has no default Linux distro, or `wsl.exe -l -v` did not list one' "$setup; nothing changed"
        }
        $distro = $default.Name
        if ($default.Wsl -ne '2') {
            return Fail "the default WSL distro $distro runs WSL $($default.Wsl), and umx needs WSL 2" "convert it with ``wsl --set-version $distro 2`` in PowerShell, or make a WSL 2 distro the default with ``wsl --set-default <distro>``, then run this again; nothing changed"
        }

        # Runs in the distro, as sh: no double quotes or backslashes, so Windows PowerShell 5.1 and PowerShell 7 pass it to
        # wsl.exe the same. $1 is the releases URL; $2, when given, is the version. With no version it first resolves
        # /releases/latest to that release's tag, so install.sh, SHA256SUMS and the archive install.sh fetches all come
        # from one release, even if another is published meanwhile. It downloads that release's install.sh and SHA256SUMS
        # into a private temporary folder and runs install.sh only when it matches its line in SHA256SUMS.
        $script = 'set -euf; r=$1; v=${2-}; d=; ' +
            'no() { rm -rf $d; echo install.ps1: $@ >&2; exit 1; }; ' +
            'command -v curl >/dev/null 2>&1 || no curl is not installed in this WSL distro, so install.sh cannot be downloaded: install curl, for example sudo apt install curl, then run install.ps1 again; ' +
            'command -v sha256sum >/dev/null 2>&1 || command -v shasum >/dev/null 2>&1 || no neither sha256sum nor shasum is installed in this WSL distro, so install.sh cannot be checked: install coreutils, then run install.ps1 again; ' +
            'g() { curl --proto =https --proto-redir =https --tlsv1.2 -fsSL $@; }; ' +
            'if [ ${#v} -eq 0 ]; then ' +
            'u=$(g -I -o /dev/null -w %{url_effective} $r/latest) || no could not find the latest umx release at $r/latest inside WSL: check the connection, nothing changed; ' +
            'v=${u#$r/tag/v}; case $u in $r/tag/v[0-9]*) ;; *) v=/ ;; esac; ' +
            'case $v in *[!0-9A-Za-z.-]*) no $r/latest led to $u, not to a umx release: nothing changed ;; esac; ' +
            'fi; ' +
            'd=$(mktemp -d /tmp/umx-install-sh.XXXXXX); u=$r/download/v$v; ' +
            'for a in install.sh SHA256SUMS; do g -o $d/$a $u/$a || no could not download $u/$a inside WSL: check the version and the connection, nothing changed; done; ' +
            'w=$(awk -v f=install.sh ''NF == 2 && $2 == f { print $1; n++ } END { exit n == 1 ? 0 : 1 }'' $d/SHA256SUMS) || w=; ' +
            'case $w in *[!0-9a-f]*) w= ;; esac; ' +
            '[ ${#w} -eq 64 ] || no SHA256SUMS of umx $v has no single valid line for install.sh, so install.sh was not run: nothing changed; ' +
            'if command -v sha256sum >/dev/null 2>&1; then s=$(sha256sum $d/install.sh); else s=$(shasum -a 256 $d/install.sh); fi; ' +
            '[ x${s%% *} = x$w ] || no install.sh of umx $v does not match its sha256 in SHA256SUMS, so it was not run: the download is not the published file, nothing changed; ' +
            'echo install.ps1: checked install.sh of umx $v against its SHA256SUMS.; ' +
            'rc=0; sh $d/install.sh --version $v || rc=$?; rm -rf $d; exit $rc'
        $shArgs = @($releases)
        if ($want -ne '') { $shArgs += $want }

        $release = if ($want -ne '') { "umx $want" } else { 'the latest umx' }
        Write-Host "install.ps1: installing $release inside WSL 2, in the default distro $distro, with that release's install.sh..."
        $encoding = $null
        try {
            try { $encoding = [Console]::OutputEncoding; [Console]::OutputEncoding = [Text.Encoding]::UTF8 } catch { $encoding = $null }
            & $wsl -d $distro -e sh -c $script sh @shArgs | Out-Host
            $code = $LASTEXITCODE
        } finally {
            if ($null -ne $encoding) { try { [Console]::OutputEncoding = $encoding } catch { Write-Verbose "install.ps1: the console encoding was not restored: $_" } }
        }
        Write-Host ''
        if ($code -eq 0) {
            Write-Host "install.ps1: umx is installed inside WSL ($distro), not on Windows. Open WSL with ``wsl`` and run umx there, including each line under ""Run these next"" above."
        } else {
            [Console]::Error.WriteLine("install.ps1: install.sh failed inside WSL ($distro) with exit code $code (its message is above)")
        }
        $code
    } $Version $Wsl.IsPresent

    if ($umxFile) { exit $umxInstall }
    $global:LASTEXITCODE = $umxInstall
    if ($umxInstall -ne 0) { throw "install.ps1: umx was not installed (exit code $umxInstall; the reason is above)" }
} @args
