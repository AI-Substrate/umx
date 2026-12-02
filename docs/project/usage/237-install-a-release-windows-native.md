---
id: 237
title: To install umx, run the release install line from docs/install.md (on Windows, the native PowerShell line), then run what it prints
route: start
status: current
source: D76, D76a Q10 and Q13, the 2 Dec 2026 ruling for a native Windows build (replaces D76b), workstream 012 s11
reqs: [req-70, req-85, req-86]
supersedes: 210
---
## Do

When umx is not installed, there is no umx checkout to build, and the person you work for asked for umx, read
`https://github.com/AI-Substrate/umx/blob/main/docs/install.md` and follow it. On macOS and Linux, install the latest
release with one line:

    curl -fsSL https://github.com/AI-Substrate/umx/releases/latest/download/install.sh | sh

It puts `umx` in `~/.local/bin` and gets the daemon running the new build, then ends with `Run these next`. Run each
line it prints, as printed: `umx daemon install` and the pinned /umx skill line (usage 207), then
`umx agents-start-here`. If it says `~/.local/bin` is not on `PATH`, tell the person the line it names for their
shell's startup file. To upgrade, run the install line again; when it prints a note that the daemon runs another umx,
run the commands under it.

On Windows (x64 or Arm64), in PowerShell, not as administrator:

    irm https://github.com/AI-Substrate/umx/releases/latest/download/install.ps1 | iex

It installs the native `umx.exe` into `%LOCALAPPDATA%\Programs\umx`, adds that folder to the user `PATH`, gets the
daemon running and runs `umx doctor --human`: run each command doctor names, as on macOS and Linux. In PowerShell, set
JSON output with `$env:UMX_OUTPUT = 'json'`. Only when the person wants umx inside WSL 2 instead, run
`& ([scriptblock]::Create((irm https://github.com/AI-Substrate/umx/releases/latest/download/install.ps1))) -Wsl` and
use umx in a WSL terminal.

After a Windows install, umx's home is `%USERPROFILE%\.umx`; PowerShell and Git Bash both run `umx` (give paths as
`C:\...` or `C:/...`). Check the daemon with `umx daemon status` (it names the named pipe the daemon listens on) and
the service with `umx daemon service` and `umx doctor` (the HKCU Run key, which starts the daemon at sign-in but not
after a crash: then run `umx daemon install`).

## Don't

Don't run the install line without asking when `umx version` already works: it restarts the running daemon, which
other agents may be using. Don't use sudo or an administrator PowerShell, and don't edit a shell startup file
yourself. Don't retry on a machine it refuses (macOS on Intel, Alpine, glibc older than 2.35, WSL 1 with -Wsl): build
from source (README, Install). Don't take the `SHA256SUMS` check as proof of who built umx: for that, verify and
install by hand (docs/install.md), which checks the archive's attestation and installs that same file.

## Example

    irm https://github.com/AI-Substrate/umx/releases/latest/download/install.ps1 | iex
    umx daemon install
    npx skills@1.7.6 add AI-Substrate/umx#<commit> --skill umx -g --agent '*' -y
    $env:UMX_OUTPUT = 'json'
    umx agents-start-here

## Why

The installation flow is how most people and agents meet umx (D76), so the README's first lines send agents to one
page, docs/install.md (D76a Q13). The install scripts install and start the daemon but only print the service and
skill steps, for agents to run (D76a Q10). umx now ships a native Windows build (2 Dec 2026), so install.ps1 installs
it directly; WSL 2 stays available behind -Wsl. Releases ship the binary only, so the graph view is a source build
(usage 207).
