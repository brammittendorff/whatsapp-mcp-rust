# Installs, uses, updates and removes the program like a user would.
# It creates and removes a second Windows user, so only run this in CI.
param(
    [Parameter(Mandatory)] [string] $Installer,
    [Parameter(Mandatory)] [string] $Version
)
$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $false
$app = "$env:LOCALAPPDATA\Programs\whatsapp-mcp"
$exe = "$app\whatsapp-mcp.exe"
$data = "$env:LOCALAPPDATA\whatsapp-mcp"

function Check($what, $ok) {
    if ($ok) { Write-Host "ok: $what"; return }
    Get-Content "$data\service.log" -ErrorAction Ignore | Select-Object -Last 20 | Out-Host
    throw "FAILED: $what"
}
function Install {
    $p = Start-Process $Installer '/VERYSILENT', '/SUPPRESSMSGBOXES', "/LOG=$env:RUNNER_TEMP\install.log" -PassThru
    if (-not $p.WaitForExit(120000)) { $p.Kill(); throw 'The installer hangs' }
    if ($p.ExitCode) { Get-Content "$env:RUNNER_TEMP\install.log" | Select-Object -Last 30 | Out-Host }
    Check 'the installer succeeds' ($p.ExitCode -eq 0)
}
function Service { Get-CimInstance Win32_Process -Filter "Name='whatsapp-mcp.exe'" | Where-Object CommandLine -Match ' serve$' }
function Running {
    $answer = & $exe status 2>&1 | Out-String
    ($LASTEXITCODE -eq 0) -and ($answer -match "Version: +$([regex]::Escape($Version))")
}
function PathHasUs { ([Environment]::GetEnvironmentVariable('Path', 'User') -split ';') -contains $app }

$pathBefore = [Environment]::GetEnvironmentVariable('Path', 'User')
Install
Check 'the program has the right version' ((& $exe --version) -eq "whatsapp-mcp $Version")
Check 'the service runs' (Running)
Check 'it starts at login' ((Get-ItemProperty 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Run').'whatsapp-mcp' -eq "`"$app\whatsapp-mcp-background.exe`"")
Check 'it is on the path' (PathHasUs)

$requests = '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}', '{"jsonrpc":"2.0","id":2,"method":"tools/list"}'
$answers = @($requests | & $exe mcp)
Check 'an MCP client gets its answers and the connection ends' ($answers.Count -eq 2 -and $answers[1] -match '"send"')

# The desktop apps, as they look before anything was set up in them.
$claude = "$env:LOCALAPPDATA\Packages\Claude_test\LocalCache\Roaming\Claude"
$chatgpt = "$env:LOCALAPPDATA\Packages\OpenAI.Test"
$codex = "$env:RUNNER_TEMP\codex"
New-Item -ItemType Directory -Force $claude, $chatgpt | Out-Null
$pathNow = $env:PATH
$env:CODEX_HOME = $codex
$env:PATH = "$env:SystemRoot\System32"
# It waits for a phone at the end, which nobody has here.
$p = Start-Process $exe 'setup', '--yes' -RedirectStandardOutput "$env:RUNNER_TEMP\setup.txt" -PassThru
$env:PATH = $pathNow
for ($i = 0; $i -lt 30 -and -not (Test-Path "$codex\config.toml"); $i++) { Start-Sleep 1 }
Start-Sleep 1
if (-not $p.HasExited) { $p.Kill() }
Get-Content "$env:RUNNER_TEMP\setup.txt" -TotalCount 12 | Out-Host
$server = (Get-Content "$claude\claude_desktop_config.json" -Raw | ConvertFrom-Json).mcpServers.whatsapp
Check 'Claude Desktop is connected' ($server.command -like '*\cmd.exe' -and ($server.args -join '|') -eq "/c|$exe|mcp")
$toml = Get-Content "$codex\config.toml" -Raw
Check 'ChatGPT desktop is connected' ($toml.Contains('[mcp_servers.whatsapp]') -and $toml.Contains($exe) -and $toml.Contains('cmd.exe'))
$answers = @($requests | & "$env:SystemRoot\System32\cmd.exe" /c $exe mcp)
Check 'the desktop apps get their answers through cmd' ($answers.Count -eq 2 -and $answers[1] -match '"send"')
Remove-Item -Recurse -Force "$env:LOCALAPPDATA\Packages\Claude_test", $chatgpt, $codex
Remove-Item Env:CODEX_HOME

& $exe config keep 2 weeks | Out-Null
$old = (Service).ProcessId
Stop-Process -Id $old -Force
Start-Sleep 18
Check 'it restarts after a crash' ((Running) -and (Service).ProcessId -ne $old)
Check 'settings are kept' ((& $exe config | Out-String) -match '2 weeks')

# Another user on the same computer.
$password = "Aa1!$([guid]::NewGuid())"
$secure = ConvertTo-SecureString $password -AsPlainText -Force
New-LocalUser wmr-other -Password $secure | Out-Null
try {
    $credential = [pscredential]::new("$env:COMPUTERNAME\wmr-other", $secure)
    $shared = "$env:PUBLIC\wmr"
    New-Item -ItemType Directory -Force $shared | Out-Null
    icacls $shared /grant 'wmr-other:(OI)(CI)F' | Out-Null
    $pipe = (Get-Content "$data\mcp.pipe" -Raw).Replace('\\.\pipe\', '')
    @"
try { Get-Content '$data\mcp.pipe' -ErrorAction Stop; 'folder open' } catch { 'folder denied' }
`$p = [IO.Pipes.NamedPipeClientStream]::new('.', '$pipe', 'InOut')
try { `$p.Connect(3000); 'pipe open' } catch [UnauthorizedAccessException] { 'pipe denied' } catch { "pipe: `$_" }
"@ | Set-Content "$shared\try.ps1"
    $p = Start-Process powershell.exe '-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', "$shared\try.ps1" -Credential $credential -WorkingDirectory $shared -RedirectStandardOutput "$env:RUNNER_TEMP\other.txt" -PassThru
    $p.WaitForExit(60000) | Out-Null
    $result = (Get-Content "$env:RUNNER_TEMP\other.txt") -join ', '
    Check "another user gets no access ($result)" ($result -eq 'folder denied, pipe denied')
} finally {
    Remove-LocalUser wmr-other
}

# Update while an MCP client is connected.
$client = [Diagnostics.Process]::Start([Diagnostics.ProcessStartInfo]@{ FileName = $exe; Arguments = 'mcp'; RedirectStandardInput = $true; UseShellExecute = $false })
Start-Sleep 2
Check 'a client is connected' (-not $client.HasExited)
$old = (Service).ProcessId
Install
Check 'the service runs again after an update' ((Running) -and (Service).ProcessId -ne $old)
Check 'the update keeps the settings' ((& $exe config | Out-String) -match '2 weeks')
Check 'the path has it once' (@([Environment]::GetEnvironmentVariable('Path', 'User') -split ';' -eq $app).Count -eq 1)

& $exe stop
Check 'it stops' (-not (Get-Process whatsapp-mcp -ErrorAction Ignore))
& $exe start
Check 'it starts' (Running)
& $exe stop
$answers = @($requests | & $exe mcp)
Check 'an MCP client starts the service when needed' ($answers.Count -eq 2 -and (Running))

$p = Start-Process "$app\unins000.exe" '/VERYSILENT', '/SUPPRESSMSGBOXES' -PassThru
$p.WaitForExit(60000) | Out-Null
Start-Sleep 3
Check 'the program is removed' (-not (Test-Path $exe))
Check 'nothing keeps running' (-not (Get-Process whatsapp-mcp -ErrorAction Ignore))
Check 'it no longer starts at login' (-not (Get-ItemProperty 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Run').'whatsapp-mcp')
Check 'the path is as it was' ([string][Environment]::GetEnvironmentVariable('Path', 'User') -eq ([string]$pathBefore).Trim(';'))
Check 'messages are kept' (Test-Path "$data\messages.db")
