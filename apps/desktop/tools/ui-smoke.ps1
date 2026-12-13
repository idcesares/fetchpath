# Fetchpath desktop smoke walkthrough (FP-012, FP-031; repaired for FP-055).
#
# Drives the optimized desktop executable through Windows UI Automation with
# localhost fixtures, against its own engine in a scratch data folder under
# work\desktop-e2e, so a person's queue is never touched. It checks:
#
#   1. a two-link batch preview;
#      an address with embedded credentials stays in the form with an error;
#   2. a real 1 MiB download, published, with the displayed SHA-256 equal to
#      the file on disk;
#   3. progress on a throttled download, then cancellation publishing nothing;
#   4. a wrong pasted checksum saving nothing and offering Edit checksum, and a
#      matching one (pasted as `SHA256:` in capitals) completing;
#   5. a damaged inbox file (FP-126), seeded before launch, shown as a notice.
#   6. a damaged SQLite queue is read-only from startup and stays that way.
#   7. a password-authenticated FTP download and credential cleanup after a rejected enqueue.
#
# Fields are set through UI Automation, which works whichever window is in
# front. Posted keys are dropped while the window is inactive, so the one step
# that needs them (the sign-in selector) repeats until the form reacts.

[CmdletBinding()]
param(
    [string] $ApplicationPath
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
$repositoryRoot = [System.IO.Path]::GetFullPath((Join-Path $PSScriptRoot '..\..\..'))
. (Join-Path $repositoryRoot 'tests\compatibility\windows\uia-common.ps1')

if (-not $ApplicationPath) {
    $ApplicationPath = Join-Path $repositoryRoot 'target\release\fetchpath-desktop.exe'
}
$ApplicationPath = [System.IO.Path]::GetFullPath($ApplicationPath)
if (-not (Test-Path -LiteralPath $ApplicationPath -PathType Leaf)) {
    throw "Desktop executable not found: $ApplicationPath"
}
# The desktop starts the engine from beside itself.
$engine = Join-Path (Split-Path $ApplicationPath) 'fetchpath.exe'
if (-not (Test-Path -LiteralPath $engine -PathType Leaf)) {
    throw "The engine is not beside the desktop app: $engine (cargo build --release -p fetchpath)"
}

$outputDirectory = [System.IO.Path]::GetFullPath((Join-Path $repositoryRoot 'work\desktop-e2e'))
if (-not $outputDirectory.StartsWith($repositoryRoot, [System.StringComparison]::OrdinalIgnoreCase)) {
    throw 'Refusing to use an output directory outside the repository.'
}
$dataDirectory = Join-Path $outputDirectory 'data'
# WebView2 processes from a previous run hold their files for some seconds.
Wait-ForCondition {
    if (Test-Path -LiteralPath $outputDirectory) {
        Remove-Item -LiteralPath $outputDirectory -Recurse -Force -ErrorAction SilentlyContinue
    }
    -not (Test-Path -LiteralPath $outputDirectory)
} 60 "the previous run to release $outputDirectory" | Out-Null
[System.IO.Directory]::CreateDirectory($outputDirectory) | Out-Null
# An unreadable inbox file, for the notice the engine reports about it.
[System.IO.Directory]::CreateDirectory($dataDirectory) | Out-Null
[System.IO.File]::WriteAllBytes((Join-Path $dataDirectory 'inbox-v1.json'), [byte[]] (0xff, 0xfe, 0x00))
$env:FETCHPATH_APP_DATA_DIR = $dataDirectory
$env:WEBVIEW2_USER_DATA_FOLDER = Join-Path $outputDirectory 'webview'

# Reuse the benchmark fixture and keep its process handle so cleanup can
# stop an idle listener without waiting for an HTTP request.
$fixtureScript = Join-Path $outputDirectory 'serve-fixture.mjs'
@'
import { createFixtureServer } from '../../tools/bench/fixture-server.mjs';
const fixture = await createFixtureServer({ size: Number(process.argv[2]) });
console.log(JSON.stringify({ baseUrl: fixture.baseUrl, sha256: fixture.hashes.stable }));
'@ | Set-Content -LiteralPath $fixtureScript -Encoding ascii

function Start-SmokeFixture([int] $Size) {
    $info = Join-Path $outputDirectory "fixture-$Size.json"
    $fixture = Start-Process -FilePath 'node.exe' -ArgumentList @("`"$fixtureScript`"", "$Size") `
        -RedirectStandardOutput $info -WindowStyle Hidden -PassThru
    try {
        $ready = Wait-ForCondition {
            if ($fixture.HasExited) { throw "The $Size-byte fixture server exited before becoming ready." }
            if (Test-Path -LiteralPath $info) {
                $raw = Get-Content -LiteralPath $info -Raw
                if ($raw -and $raw.Trim().EndsWith('}')) { $raw | ConvertFrom-Json }
            }
        } 10 'the HTTP fixture'
        [pscustomobject]@{ Process = $fixture; BaseUrl = $ready.baseUrl; Sha256 = $ready.sha256 }
    } catch {
        if (-not $fixture.HasExited) { Stop-Process -InputObject $fixture }
        throw
    }
}

function Start-FtpSmokeFixture {
    $fixture = Join-Path $repositoryRoot 'tests\compatibility\fixture_servers.py'
    $python = Join-Path $repositoryRoot 'work\fp016-venv\Scripts\python.exe'
    if (-not (Test-Path -LiteralPath $python -PathType Leaf)) {
        $python = (Get-Command python.exe -ErrorAction Stop).Source
    }
    & $python -c 'import asyncssh, cryptography'
    if ($LASTEXITCODE -ne 0) {
        throw 'The FTP smoke needs the existing compatibility fixture Python environment with asyncssh and cryptography.'
    }
    $state = Join-Path $outputDirectory 'ftp\state.json'
    $server = Start-Process -FilePath $python -ArgumentList @(('"{0}"' -f $fixture), '--state', ('"{0}"' -f $state)) `
        -WindowStyle Hidden -PassThru
    try {
        $ready = Wait-ForCondition {
            if ($server.HasExited) { throw "The FTP fixture server exited with code $($server.ExitCode)." }
            if (Test-Path -LiteralPath $state) { Get-Content -LiteralPath $state -Raw | ConvertFrom-Json }
        } 20 'the FTP fixture'
        [pscustomobject]@{ Process = $server; State = $ready }
    } catch {
        if (-not $server.HasExited) { Stop-Process -InputObject $server }
        throw
    }
}

function Fill-FtpDownload($Root, $Process, $Fixture, [string] $Destination) {
    $widget = Get-RenderWidgetHandle $Process
    Set-Field $Root 'url' $Fixture.ftp_url
    Wait-ForCondition { Find-ById $Root 'compat-auth' } 5 'the FTP sign-in selector' | Out-Null
    # The closed list exposes no options to UI Automation, so it takes keys.
    # Each try waits for its own result: a late Home would clear the password.
    Wait-ForCondition {
        Set-ControlFocus $Root 'compat-auth' $Process | Out-Null
        [FetchpathUia]::PostKey($widget, [byte] 0x24) # Home: Anonymous.
        [FetchpathUia]::PostKey($widget, [byte] 0x28) # Down: Password.
        $deadline = [DateTime]::UtcNow.AddSeconds(2)
        do {
            if (Find-ById $Root 'compat-password') { return $true }
            Start-Sleep -Milliseconds 100
        } while ([DateTime]::UtcNow -lt $deadline)
    } 20 'the FTP password field' | Out-Null
    Set-Field $Root 'compat-user' $Fixture.username
    Set-Field $Root 'compat-password' $Fixture.password
    Set-Field $Root 'destination' $Destination
    # The field reads back masked, so only its length can be checked.
    Wait-ForCondition {
        (Get-FieldValue $Root 'compat-password').Length -eq $Fixture.password.Length
    } 5 'the whole FTP password to reach the form' | Out-Null
}

function Find-VisibleText($Root, [string] $Pattern) {
    $items = Get-DescendantElements $Root
    for ($index = 0; $index -lt $items.Count; $index++) {
        $name = $items.Item($index).Current.Name
        if ($name -and $name -match $Pattern) { return $name }
    }
    return $null
}

function Open-AdvancedOptions($Root) {
    if (Find-ById $Root 'checksum') { return }
    if (-not (Find-ById $Root 'advanced-summary')) { Open-Popup $Root 'add-open' }
    # The dialog keeps Advanced options open from the last time.
    if (Find-ById $Root 'checksum') { return }
    $summary = Find-ById $Root 'advanced-summary'
    if (-not $summary) { throw 'Advanced options are not exposed.' }
    $pattern = $null
    if ($summary.TryGetCurrentPattern([System.Windows.Automation.ExpandCollapsePattern]::Pattern, [ref] $pattern)) {
        $pattern.Expand()
    } else {
        $summary.GetCurrentPattern([System.Windows.Automation.InvokePattern]::Pattern).Invoke()
    }
    Wait-ForCondition { Find-ById $Root 'checksum' } 5 'the checksum field under Advanced options' | Out-Null
}

# Adds one download through the Add download dialog.
function Add-Download($Root, $Process, [string] $Url, [string] $Destination, [string] $Checksum = $null) {
    if ($Checksum) { Open-AdvancedOptions $Root }
    Set-Field $Root 'url' $Url
    Set-Field $Root 'destination' $Destination
    if ($Checksum) { Set-Field $Root 'checksum' $Checksum }
    Invoke-Control $Root 'start-download' $Process
    Wait-ForCondition { -not (Find-ById $Root 'start-download') } 10 'the Add download dialog to close' | Out-Null
    $line = '^Details: ' + [regex]::Escape([System.IO.Path]::GetFileName($Destination)) + '$'
    Wait-ForCondition { Find-VisibleText $Root $line } 15 "the card for $Destination" | Out-Null
}

$process = $null
$fixtures = [System.Collections.Generic.List[object]]::new()
$completedPath = Join-Path $outputDirectory 'completed.bin'
$cancelledPath = Join-Path $outputDirectory 'cancelled.bin'
$checksumMismatchPath = Join-Path $outputDirectory 'checksum-mismatch.bin'
$checksumMatchPath = Join-Path $outputDirectory 'checksum-match.bin'

try {
    $process = Start-Process -FilePath $ApplicationPath -PassThru
    $renderer = Get-RendererRoot $process

    # 5. The recovery notice reaches the window without anyone asking for it.
    $inboxNotice = Wait-ForCondition { Find-VisibleText $renderer 'inbox-v1\.json\.corrupt-' } 15 'the damaged inbox notice'

    # 1. A batch preview.
    Set-Field $renderer 'url' "https://example.test/one.bin`nhttps://example.test/two.bin"
    Set-Field $renderer 'destination' (Join-Path $outputDirectory 'batch-one.bin')
    $batchButtonLabel = $null
    $previewDeadline = [DateTime]::UtcNow.AddSeconds(5)
    do {
        $batchButtonLabel = Get-ControlText $renderer 'start-download'
        if ($batchButtonLabel -eq 'Add 2 to queue') { break }
        Start-Sleep -Milliseconds 100
    } while ([DateTime]::UtcNow -lt $previewDeadline)
    if ($batchButtonLabel -ne 'Add 2 to queue') { throw "Batch preview did not expose two items. Submit label: $batchButtonLabel" }
    Invoke-Control $renderer 'add-cancel' $process
    Wait-ForCondition { -not (Find-ById $renderer 'start-download') } 10 'the Add download dialog to close' | Out-Null

    Set-Field $renderer 'url' 'sftp://fixture-user:fixture-only-password@example.test/file.bin'
    Set-Field $renderer 'destination' (Join-Path $outputDirectory 'rejected.bin')
    Invoke-Control $renderer 'start-download' $process
    $userinfoError = Wait-ForCondition {
        Find-VisibleText $renderer 'Remove the user name and password from the address'
    } 10 'embedded sign-in details to be rejected in the composer'
    Invoke-Control $renderer 'add-cancel' $process
    Wait-ForCondition { -not (Find-ById $renderer 'start-download') } 10 'the Add download dialog to close' | Out-Null

    # 2. A real download.
    $completeFixture = Start-SmokeFixture -Size (1024 * 1024)
    $fixtures.Add($completeFixture)
    Add-Download $renderer $process "$($completeFixture.BaseUrl)/files/stable" $completedPath
    $completeStatus = Wait-ForStatus $renderer @('Complete', 'Needs attention')
    if ($completeStatus -ne 'Complete') { throw 'Real download failed in the desktop UI.' }
    if (-not (Test-Path -LiteralPath $completedPath -PathType Leaf)) { throw 'Completed download was not published to its destination.' }
    $completedBytes = (Get-Item -LiteralPath $completedPath).Length
    if ($completedBytes -ne 1024 * 1024) { throw "Unexpected completed byte count: $completedBytes" }
    $diskHash = (Get-FileHash -LiteralPath $completedPath -Algorithm SHA256).Hash.ToLowerInvariant()
    $displayedHash = Wait-ForCondition { Find-VisibleText $renderer '^[a-f0-9]{64}$' } 10 'the observed SHA-256'
    if ($diskHash -ne $displayedHash.ToLowerInvariant()) { throw 'Displayed observed hash does not match the downloaded file.' }

    # 3. Progress, then cancellation. Two minutes of download, because UI
    #    Automation calls can take seconds each on a busy computer.
    $cancelFixture = Start-SmokeFixture -Size (32 * 1024 * 1024)
    $fixtures.Add($cancelFixture)
    Add-Download $renderer $process "$($cancelFixture.BaseUrl)/p/per-client-limit?rate=262144" $cancelledPath
    $startedStatus = Wait-ForStatus $renderer @('Queued', 'Downloading', 'Needs attention') 15
    if ($startedStatus -eq 'Needs attention') { throw 'Slow download failed before progress.' }
    $received = $null
    $deadline = [DateTime]::UtcNow.AddSeconds(15)
    do {
        $received = Get-ControlText $renderer 'job-bytes'
        if ($received -and $received -ne '0 B received') { break }
        Start-Sleep -Milliseconds 100
    } while ([DateTime]::UtcNow -lt $deadline)
    if (-not $received -or $received -eq '0 B received') { throw "Slow download never exposed progress. Status: $(Get-ControlText $renderer 'job-status')" }
    Invoke-Control $renderer 'cancel-download' $process
    $cancelStatus = Wait-ForStatus $renderer @('Cancelled', 'Complete', 'Needs attention')
    if ($cancelStatus -ne 'Cancelled') { throw "Expected cancellation, reached: $cancelStatus" }
    if (Test-Path -LiteralPath $cancelledPath) { throw 'Cancelled download published a destination file.' }

    # 4. A pasted checksum: a mismatch saves nothing and says so; a match completes.
    $checksumSize = 256 * 1024
    $checksumFixture = Start-SmokeFixture -Size $checksumSize
    $expectedHash = $checksumFixture.Sha256
    $fixtures.Add($checksumFixture)

    Add-Download $renderer $process "$($checksumFixture.BaseUrl)/files/stable" $checksumMismatchPath ('0' * 64)
    $mismatchStatus = Wait-ForStatus $renderer @('Complete', 'Needs attention')
    if ($mismatchStatus -ne 'Needs attention') { throw "A wrong checksum reached: $mismatchStatus" }
    if (Test-Path -LiteralPath $checksumMismatchPath) { throw 'A checksum mismatch published a file.' }
    # A paragraph reaches UI Automation as text without its id, so the
    # message is found by what it says.
    $mismatchMessage = Find-VisibleText $renderer "doesn't match the checksum"
    if (-not $mismatchMessage) { throw 'The mismatch row does not say the file did not match the checksum.' }
    if (-not (Find-VisibleText $renderer '^Edit checksum: ')) { throw 'The mismatch row does not offer Edit checksum.' }
    if (-not (Find-VisibleText $renderer "^$expectedHash$")) { throw 'The mismatch row does not show the received SHA-256.' }

    # Pasted the way checksum listings often print it.
    Add-Download $renderer $process "$($checksumFixture.BaseUrl)/files/stable" $checksumMatchPath ('SHA256:' + $expectedHash.ToUpperInvariant())
    $matchStatus = Wait-ForStatus $renderer @('Complete', 'Needs attention')
    if ($matchStatus -ne 'Complete') { throw "A matching checksum reached: $matchStatus" }
    $matchedHash = (Get-FileHash -LiteralPath $checksumMatchPath -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($matchedHash -ne $expectedHash) { throw 'The published file does not match the checksum it was accepted against.' }
    $matchLabel = Wait-ForCondition { Find-VisibleText $renderer 'matches the checksum you entered' } 10 'the checksum match label'

    # 7. Run both cases in one engine, so restart cleanup cannot conceal a leaked reference.
    $ftpFixture = Start-FtpSmokeFixture
    $fixtures.Add($ftpFixture)
    $ftpPath = Join-Path $outputDirectory 'ftp-completed.bin'
    Fill-FtpDownload $renderer $process $ftpFixture.State $ftpPath
    Invoke-Control $renderer 'start-download' $process
    Wait-ForCondition { Test-Path -LiteralPath $ftpPath -PathType Leaf } 30 'the published FTP download' | Out-Null
    if ((Get-FileHash -LiteralPath $ftpPath).Hash -ne (Get-FileHash -LiteralPath $ftpFixture.State.payload_path).Hash) {
        throw 'The password-authenticated FTP download did not match the fixture.'
    }
    $secrets = Join-Path $dataDirectory 'compat-secrets'
    if (-not (Test-Path -LiteralPath $secrets -PathType Container)) { throw 'The compatibility credential store was not opened.' }
    $before = @(Get-ChildItem -LiteralPath $secrets -Filter '*.bin' -File | Sort-Object Name | ForEach-Object Name) -join ','
    Fill-FtpDownload $renderer $process $ftpFixture.State 'relative-destination.bin'
    Invoke-Control $renderer 'start-download' $process
    $ftpRejection = Wait-ForCondition {
        Find-VisibleText $renderer 'Choose a full destination path'
    } 10 'the engine to reject the FTP enqueue'
    $after = @(Get-ChildItem -LiteralPath $secrets -Filter '*.bin' -File | Sort-Object Name | ForEach-Object Name) -join ','
    if ($after -ne $before) { throw 'Credential files changed after the FTP enqueue was rejected.' }
    Invoke-Control $renderer 'add-cancel' $process

    # 6. Use a fresh, isolated data folder. A damaged database must not turn
    #    into a new empty queue that accepts submissions.
    Stop-Process -Id $process.Id -Force
    if (-not $process.WaitForExit(5000)) { throw 'The smoke test desktop did not exit.' }
    & $engine engine stop | Out-Null
    $corruptData = Join-Path $outputDirectory 'corrupt-data'
    [System.IO.Directory]::CreateDirectory($corruptData) | Out-Null
    $database = Join-Path $corruptData 'queue-v1.sqlite3'
    [System.IO.File]::WriteAllText($database, 'invalid SQLite')
    $env:FETCHPATH_APP_DATA_DIR = $corruptData
    $process = Start-Process -FilePath $ApplicationPath -PassThru
    $renderer = Get-RendererRoot $process
    $recoveryText = Wait-ForCondition {
        Find-VisibleText $renderer 'read-only.*queue-v1\.sqlite3-wal.*known-good backup'
    } 15 'the queue read-only recovery notice'
    $add = Find-ById $renderer 'add-open'
    if (-not $add -or $add.Current.IsEnabled) { throw 'Add download is enabled for a damaged queue.' }
    Start-Sleep -Milliseconds 1200  # allow a successful queue poll
    if (-not (Find-VisibleText $renderer 'damaged and read-only')) { throw 'Queue refresh cleared the recovery notice.' }
    if ([System.IO.File]::ReadAllText($database) -ne 'invalid SQLite') { throw 'The damaged queue database was modified.' }
    Open-Popup $renderer 'open-settings'
    $settingsDialog = Wait-ForCondition {
        $element = Find-ById $renderer 'settings-close'
        while ($element) {
            if ($element.Current.AutomationId -eq 'settings-dialog' -or $element.Current.Name -eq 'Settings') {
                return $element
            }
            $element = [System.Windows.Automation.TreeWalker]::RawViewWalker.GetParent($element)
        }
    } 10 'the Settings dialog'
    $settingsReadOnly = Wait-ForCondition {
        Find-VisibleText $settingsDialog '^The download queue is damaged and read-only\.'
    } 10 'the settings recovery notice'
    if ($settingsReadOnly -ne $recoveryText) { throw 'Settings do not show the queue recovery instructions.' }
    $downloadsTab = $settingsDialog.FindFirst(
        [System.Windows.Automation.TreeScope]::Subtree,
        [System.Windows.Automation.AndCondition]::new(
            [System.Windows.Automation.PropertyCondition]::new(
                [System.Windows.Automation.AutomationElement]::NameProperty, 'Downloads'
            ),
            [System.Windows.Automation.PropertyCondition]::new(
                [System.Windows.Automation.AutomationElement]::ControlTypeProperty,
                [System.Windows.Automation.ControlType]::Button
            )
        )
    )
    if (-not $downloadsTab) { throw 'The Downloads settings category is missing.' }
    $downloadsTab.GetCurrentPattern([System.Windows.Automation.TogglePattern]::Pattern).Toggle()
    Wait-ForCondition { Find-ById $renderer 'setting-concurrency' } 5 'the Downloads settings category' | Out-Null
    foreach ($id in @('setting-concurrency', 'setting-bandwidth', 'setting-per-host', 'setting-auto-retry', 'setting-choose-destination')) {
        $control = Find-ById $renderer $id
        if (-not $control -or $control.Current.IsEnabled) { throw "Settings control is missing or writable: $id" }
    }

    [pscustomobject]@{
        application = $ApplicationPath
        inboxNotice = $inboxNotice
        batchPreviewLabel = $batchButtonLabel
        embeddedCredentialsError = $userinfoError
        completedStatus = $completeStatus
        completedBytes = $completedBytes
        observedSha256 = $diskHash
        progressObserved = $received
        cancelledStatus = $cancelStatus
        cancelledDestinationPublished = $false
        checksumMismatchStatus = $mismatchStatus
        checksumMismatchPublished = $false
        checksumMismatchMessage = $mismatchMessage
        checksumMatchStatus = $matchStatus
        checksumMatchLabel = $matchLabel
        checksumExpected = $expectedHash
        ftpCredentialDownload = 'Published with the fixture checksum'
        ftpEnqueueRejected = $ftpRejection
        ftpRejectedCredentialForgotten = $true
        queueReadOnly = $recoveryText
        settingsReadOnly = $settingsReadOnly
    } | ConvertTo-Json -Depth 3
} finally {
    if ($process -and -not $process.HasExited) { Stop-Process -Id $process.Id -Force }
    # The engine outlives the window by design; this run's one is stopped.
    & $engine engine stop | Out-Null
    foreach ($fixture in $fixtures) {
        if (-not $fixture.Process.HasExited) { Stop-Process -InputObject $fixture.Process }
    }
}
