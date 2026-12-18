---
name: windows-admin
description: >-
  Look after this Windows PC: slow, disk full, startup programs, installing and removing software, services,
  network, ports, printers, error messages. "máy chậm", "dọn ổ C", "cài phần mềm", "gỡ", "mất mạng".
---

# Looking after a Windows PC

Look first, say what you found and what you would do, change only what was asked for. Measure before and after.

## Rights
- `([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)` says whether you have administrator rights. Usually not.
- A step that needs them: `Start-Process powershell -Verb RunAs -ArgumentList '-NoProfile','-Command','…'`. Windows asks the user, so tell them before that a question comes and what for. Write the output to a file, or you will not see it.
- Never weaken protection to get something done: no switching off Defender, the firewall, UAC or updates, no running scripts straight from the web.

## Looking
```powershell
Get-CimInstance Win32_LogicalDisk -Filter 'DriveType=3' | Select-Object DeviceID, @{n='FreeGB';e={[math]::Round($_.FreeSpace/1GB,1)}}
Get-Process | Sort-Object WorkingSet64 -Descending | Select-Object -First 10 Name, Id, @{n='MB';e={[math]::Round($_.WorkingSet64/1MB)}}
Get-CimInstance Win32_StartupCommand | Select-Object Name, Command, Location
Get-WinEvent -FilterHashtable @{ LogName='System','Application'; Level=1,2; StartTime=(Get-Date).AddDays(-2) } -MaxEvents 30 | Select-Object TimeCreated, ProviderName, Message
Get-NetTCPConnection -State Listen | Select-Object LocalPort, OwningProcess
```
- What fills a disk: add up the folders under the user's home, `AppData\Local` and `C:\` one level at a time, the largest first. It takes minutes, so let it run in the background.
- Programs that are installed: `winget list`, or the `Uninstall` keys of the registry. Not `Win32_Product`: it repairs every program while it looks.

## Changing
- Software: `winget search name`, then `winget install --exact --id Publisher.App --accept-source-agreements --accept-package-agreements`. Take the id from the search, look at the publisher, and say what will be installed. `winget upgrade`, `winget uninstall --exact --id …`.
- Startup: switch entries off in the Task Manager or under `ms-settings:startupapps` instead of deleting them.
- Disk: the recycle bin, `%TEMP%` (files in use stay, that is fine), downloads and old installers after the user has seen the list, `cleanmgr`, `Dism /Online /Cleanup-Image /StartComponentCleanup` as administrator. Never by hand in `Windows`, `WinSxS`, `Program Files`, `ProgramData` or a browser profile.
- Deleting: show what and how much first, then ask. Into the recycle bin where that works.
- Registry: `reg export` the key to a file before you touch it, and tell the user where it lies.
- Services and scheduled tasks: note how they are set now (`Get-Service`, `Get-ScheduledTask`) before you change them.

## Often the answer
- Slow: a full disk, too little memory with many browser tabs, a virus scan or an update running, startup programs, a restart long overdue.
- No network: `Test-NetConnection 1.1.1.1`, then a name. An address but no name: DNS. Neither: the router, the cable, flight mode.
- "Not recognized": the program is not installed or the window is older than the installation: open a new one.
- Desktop and Documents may lie in OneDrive: ask with `[Environment]::GetFolderPath('Desktop')`. Files with a cloud mark are fetched when they are read.
- Open a settings page for the user with `Start-Process ms-settings:network-status` (also `windowsupdate`, `sound`, `printers`, `apps-volume`).

In the end: what was the cause, what was changed, what it brought in figures, and how to take it back.
