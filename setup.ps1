# Installs the speech engine this PC shares between apps into %LOCALAPPDATA%\Speech: the engine, ONNX Runtime
# and the Parakeet TDT 0.6B v2 model (NVIDIA, CC-BY-4.0, English). Safe to run again at any time, also to update.
# Downloads 2 GB, or 0.7 GB with -NoGpu. After this, speech works offline and nothing you say leaves the PC.
#   powershell -ExecutionPolicy Bypass -File setup.ps1
# -Models is a folder that may already hold some of the model's files, which are then copied instead of downloaded.
# -Cargo is another cargo to build with.
param([switch]$NoGpu, [string]$Models, [string]$Cargo = (Join-Path $PSScriptRoot 'tools\cargo.cmd'))
$ErrorActionPreference = 'Stop'
$root = $PSScriptRoot
$target = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { Join-Path $root 'target' }
$speech = if ($env:SPEECH_HOME) { $env:SPEECH_HOME } else { Join-Path $env:LOCALAPPDATA 'Speech' }
$name = 'parakeet-tdt-0.6b-v2'
$model = Join-Path $speech "models\$name"
$runtime = Join-Path $speech 'runtime'
$exe = Join-Path $speech 'speech.exe'
$done = Join-Path $speech 'complete'
$source = 'https://huggingface.co/istupakov/parakeet-tdt-0.6b-v2-onnx/resolve/13288b36e8b7a7e90d46f10cae60d9c5ec7b1d45'
$files = @(
    @('vocab.txt', 9384, 'ec182b70dd42113aff6c5372c75cac58c952443eb22322f57bbd7f53977d497d'),
    @('nemo128.onnx', 138778, '52a876971ab68a567d3654ae5790234601146ca2808381204e00fdc5b99a3c07'),
    @('decoder_joint-model.int8.onnx', 9716793, '097d6c656ab40d266b8030c369a4d836934cb7f3aaea7b8827a37784a1b6ee19'),
    @('encoder-model.int8.onnx', 636386400, '4aa078000b297e76b2620d1d07becfb1fd612971845fd3e27fcca35e9114d89d')
)
if (-not $NoGpu) { $files += , @('encoder-model.fp16.onnx', 1393389769, '3068105720c871cf31cf00230311fb545e0382c40f9c626d5308213ca75dd4a0') }
# Microsoft ships this build for Python only. It is a zip, and nothing of Python is needed from it.
$wheel = 'https://files.pythonhosted.org/packages/dd/f3/6294f9617e97035771593d604729a420a848150054cc1c422a47a4915412/onnxruntime_webgpu-1.27.0-cp313-cp313-win_amd64.whl'
$wheelHash = 'c45377099fcf23ae87427eb52e2b1d35415cabb4e3419dc645f9ee08f730e9aa'

function Get-Checked([string]$url, [string]$path, [long]$size, [string]$hash) {
    $part = "$path.part"
    # A finished or oversized partial file cannot be resumed.
    if ((Test-Path -LiteralPath $part) -and (Get-Item -LiteralPath $part).Length -ge $size) { Remove-Item -LiteralPath $part -Force }
    Write-Host "     downloading $(Split-Path -Leaf $path) ($([Math]::Ceiling($size / 1MB)) MB)"
    for ($try = 1; ; $try++) {
        & curl.exe --fail --location --retry 5 --connect-timeout 20 --speed-limit 1000 --speed-time 30 --continue-at - --progress-bar --output $part $url
        if ($LASTEXITCODE -eq 0) { break }
        if ($try -ge 10) { throw "Downloading $(Split-Path -Leaf $path) failed (exit code $LASTEXITCODE). Run this again to continue." }
        Start-Sleep -Seconds 3
    }
    if ((Get-FileHash -LiteralPath $part).Hash -ne $hash) {
        Remove-Item -LiteralPath $part -Force
        throw "$(Split-Path -Leaf $path) arrived damaged. Run this again."
    }
    Move-Item -LiteralPath $part -Destination $path -Force
}

try {
    Write-Host '1/3  Speech engine'
    & cmd.exe /c "`"$Cargo`" build --release --manifest-path `"$root\Cargo.toml`" --locked --features engine"
    if ($LASTEXITCODE -ne 0) { throw 'Building the engine failed.' }
    New-Item -ItemType Directory -Force $model, $runtime | Out-Null
    $env:SPEECH_HOME = $speech
    if (Test-Path -LiteralPath $exe) { Start-Process -FilePath $exe -ArgumentList '--stop' -Wait -WindowStyle Hidden }
    if (Test-Path -LiteralPath $done) { Remove-Item -LiteralPath $done -Force }
    for ($try = 1; ; $try++) {
        try { Copy-Item -LiteralPath (Join-Path $target 'release\speech.exe') -Destination $exe -Force; break }
        catch { if ($try -ge 20) { throw }; Start-Sleep -Milliseconds 250 }
    }

    Write-Host '2/3  Runtime'
    $stamp = Join-Path $runtime 'version'
    if (-not (Test-Path -LiteralPath $stamp) -or (Get-Content -LiteralPath $stamp) -ne $wheelHash) {
        $zip = Join-Path $speech 'runtime.zip'
        Get-Checked $wheel $zip 27228326 $wheelHash
        Add-Type -AssemblyName System.IO.Compression.FileSystem
        $archive = [IO.Compression.ZipFile]::OpenRead($zip)
        try {
            foreach ($entry in $archive.Entries | Where-Object { $_.FullName -match '^onnxruntime/(capi/[\w.]+\.dll|LICENSE|ThirdPartyNotices\.txt)$' }) {
                [IO.Compression.ZipFileExtensions]::ExtractToFile($entry, (Join-Path $runtime $entry.Name), $true)
            }
        } finally { $archive.Dispose() }
        Remove-Item -LiteralPath $zip -Force
        Set-Content -LiteralPath $stamp -Value $wheelHash -Encoding ascii
    }

    Write-Host '3/3  Speech model'
    foreach ($f in $files) {
        $file, $size, $hash = $f
        $path = Join-Path $model $file
        $before = if ($Models) { Join-Path $Models $file }
        if ($before -and -not (Test-Path -LiteralPath $path) -and (Test-Path -LiteralPath $before)) { Copy-Item -LiteralPath $before -Destination $path }
        if ((Test-Path -LiteralPath $path) -and (Get-FileHash -LiteralPath $path).Hash -eq $hash) { Write-Host "     $file is ready"; continue }
        Get-Checked "$source/$file" $path $size $hash
    }
    $settings = Join-Path $speech 'speech.json'
    if (-not (Test-Path -LiteralPath $settings)) { Set-Content -LiteralPath $settings -Value "{`"device`": `"auto`", `"model`": `"$name`"}" -Encoding ascii }
    Set-Content -LiteralPath $done -Value 'ok' -Encoding ascii

    # Load everything once, to see which device it runs on.
    $check = Join-Path $speech 'check.txt'
    $run = Start-Process -FilePath $exe -ArgumentList '--read' -Wait -PassThru -WindowStyle Hidden -RedirectStandardOutput $check
    $found = Get-Content -LiteralPath $check -ErrorAction SilentlyContinue | Select-Object -First 1
    Remove-Item -LiteralPath $check -Force -ErrorAction SilentlyContinue
    if ($run.ExitCode -ne 0 -or -not $found) { Remove-Item -LiteralPath $done -Force; throw 'The engine did not start.' }
    $found = $found | ConvertFrom-Json
    Write-Host "Done. It runs on the $($found.device.ToUpper()). Every app that uses it can listen now." -ForegroundColor Green
    if ($found.refused -and -not $NoGpu) { Write-Host "The graphics card was not used: $($found.refused)" -ForegroundColor Yellow }
} catch {
    Write-Host "Speech setup stopped: $($_.Exception.Message)" -ForegroundColor Red
    exit 1
}
