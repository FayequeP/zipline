# There is no skip mode: this either captures audio through Howl's microphone or fails.
# probe.ps1 reports whether a machine can do that.
param(
    [string]$ReportPath = "$PSScriptRoot/../../target/voice-harness.json",
    [string]$SpeedPath = "$PSScriptRoot/../../target/voice-speed.csv"
)

$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
. "$PSScriptRoot/assets.ps1"
$repo = (Resolve-Path -LiteralPath "$PSScriptRoot/../..").Path
$cache = [IO.Directory]::CreateDirectory("$repo/target/voice-assets").FullName
$report = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($ReportPath)
$speed = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($SpeedPath)
foreach ($old in $report, $speed) {
    if (Test-Path -LiteralPath $old) { Remove-Item -LiteralPath $old }
}

function Write-StatusReport([string]$Status, [string]$Reason) {
    @{ schema_version = 1; status = $Status; reason = $Reason } |
        ConvertTo-Json | Set-Content -LiteralPath $report -Encoding Ascii
}

function Invoke-FFmpeg([string[]]$Arguments) {
    & ffmpeg -nostdin -hide_banner -loglevel error @Arguments
    if ($LASTEXITCODE -ne 0) { throw "FFmpeg exited with code $LASTEXITCODE" }
}

function Get-Recording($Recording) {
    $path = Join-Path $cache "$($Recording.id).flac"
    $uri = ''
    if (!(Test-Path -LiteralPath $path)) {
        $dataset = [Uri]::EscapeDataString($Recording.dataset)
        $nonce = [DateTimeOffset]::UtcNow.ToUnixTimeSeconds()
        $response = Invoke-RestMethod -TimeoutSec 60 -Uri (
            "https://datasets-server.huggingface.co/rows?dataset=$dataset&config=$($Recording.config)" +
            "&split=$($Recording.split)&offset=$($Recording.row)&length=1&fresh=$nonce"
        )
        $row = $response.rows[0].row
        $fileId = if ($row.PSObject.Properties['common_voice_path']) { $row.common_voice_path } else { $row.id }
        $uri = $row.audio[0].src
        $prefix = "https://datasets-server.huggingface.co/cached-assets/$($Recording.dataset)" +
            "/--/$($Recording.revision)/--/$($Recording.config)/$($Recording.split)/$($Recording.row)/"
        if ($fileId -ne $Recording.file_id -or !$uri.StartsWith($prefix, [StringComparison]::Ordinal)) {
            throw "Dataset row changed: $($Recording.id)"
        }
    }
    Get-PinnedFile $uri $path $Recording.sha256
    $path
}

function Get-WaveMeanVolume([string]$Path) {
    $ErrorActionPreference = 'Continue'
    $stats = & ffmpeg -nostdin -hide_banner -i $Path -af volumedetect -f null NUL 2>&1
    $mean = [regex]::Match(($stats -join ' '), 'mean_volume: (-?\d+(?:\.\d+)?) dB')
    if ($LASTEXITCODE -ne 0 -or !$mean.Success) {
        throw "Could not read FFmpeg RMS volume: $Path"
    }
    [double]::Parse($mean.Groups[1].Value, [Globalization.CultureInfo]::InvariantCulture)
}

function New-NoisyWave([string]$Clean, [string]$Output) {
    $duration = & ffprobe -v error -show_entries format=duration -of csv=p=0 $Clean
    if ($LASTEXITCODE -ne 0 -or $duration -notmatch '^\d+(\.\d+)?$') { throw "Could not read duration: $Clean" }
    $noise = Join-Path $cache 'pink-reference.wav'
    Invoke-FFmpeg @('-y', '-f', 'lavfi', '-i', "anoisesrc=color=pink:seed=6489:r=16000:d=$duration", '-c:a', 'pcm_s16le', $noise)
    $gain = ((Get-WaveMeanVolume $Clean) - (Get-WaveMeanVolume $noise) - 10).ToString(
        [Globalization.CultureInfo]::InvariantCulture
    )
    Invoke-FFmpeg @('-y', '-i', $Clean, '-i', $noise, '-filter_complex',
        "[1:a]volume=${gain}dB[n];[0:a][n]amix=duration=first:normalize=0,volume=0.65",
        '-c:a', 'pcm_s16le', $Output)
}

$previousEnvironment = @{
    HOWLPC_VOICE_CASES = $env:HOWLPC_VOICE_CASES
    HOWLPC_VOICE_REPORT = $env:HOWLPC_VOICE_REPORT
    HOWLPC_VOICE_SPEED = $env:HOWLPC_VOICE_SPEED
    VOSK_DLL = $env:VOSK_DLL
    VOSK_MODEL = $env:VOSK_MODEL
}
Push-Location -LiteralPath $repo
try {
    Import-VoiceAudioDevices $cache
    $cable = Get-VoiceCable
    if (!$cable) { throw 'The unique active VB-CABLE playback and recording endpoints are not available.' }
    $null = Get-Command ffmpeg, ffprobe
    Get-PinnedFile 'https://github.com/alphacep/vosk-api/releases/download/v0.3.45/vosk-win64-0.3.45.zip' "$cache/vosk.zip" 'f1dcc9cca460630f81ea8f71794f69c80bed6556d2a4e6237b5785e1d2dff34b'
    Get-PinnedFile 'https://alphacephei.com/vosk/models/vosk-model-small-en-us-0.15.zip' "$cache/model.zip" '30f26242c4eb449f948e42cb302dd7a686cb29a3423a8367f99ff41780942498'
    Expand-Archive -LiteralPath "$cache/vosk.zip" -DestinationPath "$cache/vosk" -Force
    Expand-Archive -LiteralPath "$cache/model.zip" -DestinationPath "$cache/model" -Force

    Add-Type -AssemblyName System.Speech
    $tts = New-Object System.Speech.Synthesis.SpeechSynthesizer
    $cases = @()
    try {
        $tts.SelectVoice('Microsoft David Desktop')
        $audioFormat = New-Object System.Speech.AudioFormat.SpeechAudioFormatInfo(
            16000, [System.Speech.AudioFormat.AudioBitsPerSample]::Sixteen,
            [System.Speech.AudioFormat.AudioChannel]::Mono
        )
        foreach ($spoken in @(
            @{ verb = 'Click'; target = 'Save' },
            @{ verb = 'Click'; target = 'Cancel' },
            @{ verb = 'Open'; target = 'Notepad' }
        )) {
            $target = $spoken.target
            $id = "tts-$($target.ToLowerInvariant())"
            $wav = "$id.wav"
            $reference = "$($spoken.verb) $target"
            $tts.SetOutputToWaveFile((Join-Path $cache $wav), $audioFormat)
            $tts.Speak($reference)
            $tts.SetOutputToNull()
            $cases += @{
                id = $id; wav = $wav; reference = $reference; target = $target
                source = "Windows SAPI: $($tts.Voice.Name)"
                accent = $tts.Voice.Culture.Name; smoke = ($target -eq 'Save')
            }
        }
    } finally {
        $tts.Dispose()
    }
    foreach ($recording in (Get-Content -LiteralPath "$PSScriptRoot/recordings.json" -Raw | ConvertFrom-Json)) {
        $source = Get-Recording $recording
        $wave = "$($recording.id).wav"
        $trim = if ($recording.PSObject.Properties['trim_end_seconds']) { @('-t', $recording.trim_end_seconds) }
        Invoke-FFmpeg (@('-y', '-i', $source) + @($trim | Where-Object { $_ }) +
            @('-ar', '16000', '-ac', '1', '-c:a', 'pcm_s16le', (Join-Path $cache $wave)))
        $cases += @{
            id = $recording.id; wav = $wave; reference = $recording.reference; target = $recording.target
            source = "$($recording.dataset) / $($recording.file_id) ($($recording.license))"
            accent = $recording.accent; smoke = $false
        }
    }
    $noisyCases = foreach ($case in $cases) {
        $variant = $case.Clone()
        $variant.id = "$($case.id)-pink"
        $variant.wav = "$($variant.id).wav"
        $variant.noise_db_snr = 10
        $variant.smoke = $false
        New-NoisyWave (Join-Path $cache $case.wav) (Join-Path $cache $variant.wav)
        $variant
    }
    $env:HOWLPC_VOICE_CASES = "$cache/cases.json"
    @($cases + $noisyCases) | ConvertTo-Json -Depth 4 | Set-Content -LiteralPath $env:HOWLPC_VOICE_CASES -Encoding Ascii
    $env:HOWLPC_VOICE_REPORT = $report
    $env:HOWLPC_VOICE_SPEED = $speed
    $env:VOSK_DLL = "$cache/vosk/vosk-win64-0.3.45/libvosk.dll"
    $env:VOSK_MODEL = "$cache/model/vosk-model-small-en-us-0.15"
    $test = @('test', '--locked', '-j', '2', '--release', '--test', 'voice_harness')
    & cargo @test --no-run
    if ($LASTEXITCODE -ne 0) { throw "Could not build the live harness: exit $LASTEXITCODE" }

    $previousMic = Get-AudioDevice -Recording
    $previousSpeaker = Get-AudioDevice -Playback
    try {
        Set-AudioDevice -ID $cable.Mic.ID -DefaultOnly | Out-Null
        Set-AudioDevice -ID $cable.Speaker.ID -DefaultOnly | Out-Null
        if ((Get-AudioDevice -Recording).ID -ne $cable.Mic.ID -or (Get-AudioDevice -Playback).ID -ne $cable.Speaker.ID) {
            throw 'Windows did not select VB-CABLE as the default capture and playback endpoints.'
        }
        Write-Host "Default mic: $($cable.Mic.Name); default playback: $($cable.Speaker.Name)"
        & cargo @test default_microphone_voice_tasks -- --ignored --nocapture
        if ($LASTEXITCODE -ne 0) { throw "Live voice harness exited with code $LASTEXITCODE" }
    } finally {
        try {
            Set-AudioDevice -ID $previousMic.ID -DefaultOnly | Out-Null
        } finally {
            Set-AudioDevice -ID $previousSpeaker.ID -DefaultOnly | Out-Null
        }
    }
} catch {
    if (!(Test-Path -LiteralPath $report)) { Write-StatusReport 'error' "$_" }
    throw
} finally {
    foreach ($name in $previousEnvironment.Keys) {
        [Environment]::SetEnvironmentVariable($name, $previousEnvironment[$name], 'Process')
    }
    Pop-Location
}
