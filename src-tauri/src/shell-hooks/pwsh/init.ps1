# VibeTerm PowerShell shell integration (zero-intrusion)
#
# Loaded transiently via `-NoExit -ExecutionPolicy Bypass -Command "& { try { . '<path>' } catch {} }"`
# after the user's own $PROFILE has already executed. Never modifies user dotfiles or $PROFILE.
# Compatible with both Windows PowerShell 5.1 and PowerShell 7+ (pwsh).

if ($global:__VibeTermHooked) {
    return
}
$global:__VibeTermHooked = $true

# Ensure UTF-8 console I/O without BOM so CJK, Unicode spinners, and agent TUIs render cleanly.
try {
    $utf8NoBom = [System.Text.UTF8Encoding]::new($false)
    [Console]::InputEncoding = $utf8NoBom
    [Console]::OutputEncoding = $utf8NoBom
    $global:OutputEncoding = $utf8NoBom
} catch {}

# Ensure VibeTerm built-in bridge CLI directory stays at the front of PATH even if $PROFILE overwrote $env:PATH.
try {
    if ($env:VIBETERM_BIN_DIR -and (Test-Path -LiteralPath $env:VIBETERM_BIN_DIR)) {
        $parts = ($env:PATH -split ';') | Where-Object { $_ -and ($_.TrimEnd('\') -ne $env:VIBETERM_BIN_DIR.TrimEnd('\')) }
        $env:PATH = (@($env:VIBETERM_BIN_DIR) + $parts) -join ';'
    }
} catch {}

# Wrap existing prompt (preserving user $PROFILE / oh-my-posh / Starship customizations)
# to emit OSC 133 (prompt/command boundaries), OSC 9;9, and OSC 7 (live FileSystem CWD).
$global:__VibeTermOrigPrompt = $function:prompt
$global:__VibeTermHasPrompted = $false

function global:prompt {
    $origDollarQuestion = $?
    $origLastExitCode = $global:LASTEXITCODE
    $esc = [char]0x1b
    $bel = [char]0x07
    $pre = ''

    if ($global:__VibeTermHasPrompted) {
        if ($origDollarQuestion) {
            $pre += "$esc]133;D;0$bel"
        } elseif ($origLastExitCode -is [int] -and $origLastExitCode -ne 0) {
            $pre += "$esc]133;D;$origLastExitCode$bel"
        } else {
            $pre += "$esc]133;D;1$bel"
        }
    } else {
        $global:__VibeTermHasPrompted = $true
    }

    try {
        $loc = $executionContext.SessionState.Path.CurrentLocation
        if ($loc.Provider.Name -eq 'FileSystem') {
            $fsPath = $loc.ProviderPath
            if ($fsPath.StartsWith('\\?\') -and $fsPath.Length -ge 6 -and $fsPath[5] -eq ':') {
                $fsPath = $fsPath.Substring(4)
            }
            if (-not $fsPath.StartsWith('\\')) {
                $pre += "$esc]9;9;$fsPath$bel"
                $parts = ($fsPath -replace '\\', '/').Split('/')
                $encoded = for ($i = 0; $i -lt $parts.Length; $i++) {
                    $seg = $parts[$i]
                    if ($i -eq 0 -and $seg.Length -eq 2 -and $seg[1] -eq ':') {
                        $seg
                    } else {
                        [System.Uri]::EscapeDataString($seg)
                    }
                }
                $uriPath = $encoded -join '/'
                $pre += "$esc]7;file://localhost/$uriPath$bel"
            }
        }
    } catch {}

    $pre += "$esc]133;A$bel"
    try {
        [Console]::Write($pre)
    } catch {}

    if ($null -ne $origLastExitCode) {
        $global:LASTEXITCODE = $origLastExitCode
    }
    $origOut = if ($null -ne $global:__VibeTermOrigPrompt) {
        & $global:__VibeTermOrigPrompt
    } else {
        "PS $($executionContext.SessionState.Path.CurrentLocation)$('>' * ($nestedPromptLevel + 1)) "
    }
    if ($null -ne $origLastExitCode) {
        $global:LASTEXITCODE = $origLastExitCode
    }
    return "$origOut$esc]133;B$bel"
}

# If PSReadLine is loaded and Enter uses default AcceptLine, emit OSC 133;C right before execution.
try {
    if (Get-Module -Name PSReadLine) {
        $enterHandler = Get-PSReadLineKeyHandler -ErrorAction SilentlyContinue |
            Where-Object { $_.Key -eq 'Enter' } |
            Select-Object -First 1
        if ($null -eq $enterHandler -or $enterHandler.Function -eq 'AcceptLine') {
            Set-PSReadLineKeyHandler -Key Enter -ScriptBlock {
                try {
                    [Console]::Write("$([char]0x1b)]133;C$([char]0x07)")
                } catch {}
                [Microsoft.PowerShell.PSConsoleReadLine]::AcceptLine()
            }
        }
    }
} catch {}
