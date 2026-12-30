<#
.SYNOPSIS
    Configures least-privilege Windows Firewall inbound rules for Farscreen.

.DESCRIPTION
    Removes broad Public/Any inbound rules for Farscreen.exe and atv_test.exe,
    optionally switches the active wired Ethernet connection profile from Public
    to Private (leaving Wi-Fi/Public networks locked down), and adds two tightly
    scoped inbound Allow rules restricted to Profile=Private and RemoteAddress=LocalSubnet:
      1. TCP <Port> for Farscreen's HTTP media server, subtitles, and phone remote.
      2. UDP (local ephemeral/5353) for mDNS discovery and AirPlay 2 timing/sync.

.PARAMETER ExePath
    Full path to Farscreen.exe. When omitted, auto-detects from the script folder (portable zip),
    the default per-user install (%LOCALAPPDATA%\Programs\farscreen\Farscreen.exe), or the local
    release build (..\rust\target\release\Farscreen.exe).

.PARAMETER Port
    TCP port Farscreen serves media/remote on. Defaults to 4747.

.PARAMETER SwitchEthernetPrivate
    If true (default), switches an active wired Ethernet profile from Public to Private.
#>
[CmdletBinding()]
param(
    [string]$ExePath = '',
    [ValidateRange(1024, 65535)]
    [int]$Port = 4747,
    [switch]$SwitchEthernetPrivate = $true
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$identity = [Security.Principal.WindowsIdentity]::GetCurrent()
$principal = New-Object Security.Principal.WindowsPrincipal($identity)
if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    Write-Host 'This script requires Administrator privileges to modify Windows Firewall rules.'
    Write-Host "Run in an elevated PowerShell prompt:`n  powershell -NoProfile -ExecutionPolicy Bypass -File `"$PSCommandPath`""
    exit 1
}

if (-not $ExePath) {
    $candidates = @(
        (Join-Path $PSScriptRoot 'Farscreen.exe'),
        (Join-Path $env:LOCALAPPDATA 'Programs\farscreen\Farscreen.exe'),
        (Join-Path $PSScriptRoot '..\rust\target\release\Farscreen.exe')
    )
    $ExePath = $candidates | Where-Object { Test-Path -LiteralPath $_ -PathType Leaf } | Select-Object -First 1
    if (-not $ExePath) {
        Write-Error "Could not find Farscreen.exe automatically. Checked: $($candidates -join ', '). Pass -ExePath <path-to-Farscreen.exe>."
        exit 1
    }
}

$resolvedExe = (Resolve-Path -LiteralPath $ExePath).Path
Write-Host "Target executable: $resolvedExe"

# Remove existing broad inbound rules for Farscreen.exe and atv_test.exe.
foreach ($filter in @(Get-NetFirewallApplicationFilter -ErrorAction SilentlyContinue)) {
    $prog = $filter.Program
    if (-not $prog) { continue }
    $isMatch = ($prog -ieq $resolvedExe) -or ($prog -like '*\Programs\farscreen\Farscreen.exe') -or ($prog -like '*\farscreen\rust\target\debug\examples\atv_test.exe') -or ($prog -like '*\farscreen\rust\target\release\farscreen.exe')
    if (-not $isMatch) { continue }
    $rule = Get-NetFirewallRule -AssociatedNetFirewallApplicationFilter $filter -ErrorAction SilentlyContinue
    if ($rule -and $rule.Direction -eq 'Inbound') {
        Write-Host "Removing old inbound rule: $($rule.DisplayName) ($($rule.Profile)) [$prog]"
        Remove-NetFirewallRule -Name $rule.Name -ErrorAction SilentlyContinue
    }
}

# Remove any previous copies of our scoped rule names.
$tcpRuleName = 'Farscreen (HTTP Media & Remote - LAN)'
$udpRuleName = 'Farscreen (AirPlay Discovery & Timing - LAN)'
foreach ($name in @($tcpRuleName, $udpRuleName)) {
    Get-NetFirewallRule -DisplayName $name -ErrorAction SilentlyContinue | Remove-NetFirewallRule -ErrorAction SilentlyContinue
}

# Optionally switch active wired Ethernet from Public -> Private so home LAN rules apply
# without exposing Farscreen on untrusted Public Wi-Fi networks.
if ($SwitchEthernetPrivate) {
    $ethProfiles = @(Get-NetConnectionProfile | Where-Object {
        $_.NetworkCategory -eq 'Public' -and $_.InterfaceAlias -match '^Ethernet'
    })
    foreach ($prof in $ethProfiles) {
        Write-Host "Switching wired profile '$($prof.Name)' ($($prof.InterfaceAlias)) from Public to Private..."
        Set-NetConnectionProfile -InterfaceIndex $prof.InterfaceIndex -NetworkCategory Private
    }
}

# Strictly scoped LAN-only inbound rules (Profile=Private, RemoteAddress=LocalSubnet).
New-NetFirewallRule `
    -DisplayName $tcpRuleName `
    -Direction Inbound `
    -Action Allow `
    -Enabled True `
    -Profile Private `
    -Protocol TCP `
    -LocalPort $Port `
    -RemoteAddress LocalSubnet `
    -Program $resolvedExe | Out-Null

New-NetFirewallRule `
    -DisplayName $udpRuleName `
    -Direction Inbound `
    -Action Allow `
    -Enabled True `
    -Profile Private `
    -Protocol UDP `
    -RemoteAddress LocalSubnet `
    -Program $resolvedExe | Out-Null

Write-Host "`nResulting Farscreen inbound rules:"
@(foreach ($filter in @(Get-NetFirewallApplicationFilter | Where-Object { $_.Program -ieq $resolvedExe })) {
    $rule = Get-NetFirewallRule -AssociatedNetFirewallApplicationFilter $filter
    if ($rule.Direction -ne 'Inbound') { continue }
    $portFilter = Get-NetFirewallPortFilter -AssociatedNetFirewallRule $rule
    $addrFilter = Get-NetFirewallAddressFilter -AssociatedNetFirewallRule $rule
    [PSCustomObject]@{
        DisplayName = $rule.DisplayName
        Action      = $rule.Action
        Profile     = $rule.Profile
        Protocol    = $portFilter.Protocol
        LocalPort   = $portFilter.LocalPort
        Remote      = $addrFilter.RemoteAddress
    }
}) | Format-Table -AutoSize
