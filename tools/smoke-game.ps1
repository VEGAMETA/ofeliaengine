# End-to-end smoke check of creating, building, rebuilding, running and negatively testing
# a standalone game from a fresh `ofeliaengine new` project on Windows.
#
#   powershell -NoProfile -File tools/smoke-game.ps1
#   powershell -NoProfile -File tools/smoke-game.ps1 -RunTimeoutSeconds 90
#   powershell -NoProfile -File tools/smoke-game.ps1 -FreshCargoBuild
#   powershell -NoProfile -File tools/smoke-game.ps1 -KeepTemp
#
# Keeps Cargo build artifacts, user settings/logs/pipeline caches, and temporary project
# outputs isolated from user caches and other checkouts, uses the same GPU mutex as
# `tools/check.ps1`, keeps windows hidden, writes a compact log under `target/smoke-game/`,
# and removes only its own verified temporary directory on exit.

param(
    [int]$RunTimeoutSeconds = 60,
    [switch]$FreshCargoBuild,
    [switch]$KeepTemp
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$totalWatch = [Diagnostics.Stopwatch]::StartNew()
$repoRoot = [System.IO.Path]::GetFullPath((Split-Path -Parent $PSScriptRoot))
$logDir = Join-Path $repoRoot 'target\smoke-game'
$logFile = Join-Path $logDir 'smoke-game.log'
$gpuLockName = 'Local\ofeliaengine-gpu-steps'

# Applied only to the temporary generated game's `src/main.rs` (kept inline because the
# workspace `Cargo.toml` matches `tools/*` as crate members). Preserves the quick start's
# `settings`, `start`, simulation, presentation and `engine_app::main!`, adding a verifiable
# scene-load/frame/tick marker and clean `WM_CLOSE` exit when `OFELIA_SMOKE_MARKER` is set.
$smokeMainSource = @'
#![deny(unsafe_op_in_unsafe_fn)]

use engine_app::prelude::*;
use std::path::PathBuf;
use std::time::Instant;

const WM_CLOSE: u32 = 0x0010;

#[cfg(windows)]
#[link(name = "user32")]
unsafe extern "system" {
    fn PostMessageW(hwnd: isize, msg: u32, wparam: usize, lparam: isize) -> i32;
}

struct SmokeState {
    marker_path: PathBuf,
    target_frames: u32,
    hwnd: isize,
    initial_cube_rotation: Quat,
    frames: u32,
    ticks: u32,
    close_requested: bool,
}

struct MyGame {
    cube: Entity,
    camera: Entity,
    yaw: f32,
    pitch: f32,
    last_frame: Option<Instant>,
    smoke: Option<SmokeState>,
}

fn json_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for ch in text.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

impl Game for MyGame {
    fn tick(&mut self, world: &mut World, dt: f32) {
        if let Some(cube) = world.get_mut::<Transform>(self.cube) {
            cube.rotation *= Quat::from_rotation_y(dt);
        }
        if let Some(smoke) = &mut self.smoke {
            smoke.ticks = smoke.ticks.saturating_add(1);
        }
    }

    fn present(&mut self, world: &mut World, _alpha: f32) {
        if let Some(input) = world.resource::<Input>() {
            let [look_x, look_y] = input.frame().vector("look");
            let [walk_x, walk_y] = input.frame().vector("move");
            let now = Instant::now();
            let dt = self.last_frame.map_or(0.0, |t| (now - t).as_secs_f32());
            self.last_frame = Some(now);
            self.yaw -= look_x;
            self.pitch = (self.pitch + look_y).clamp(-1.5, 1.5);
            let rotation = Quat::from_rotation_y(self.yaw) * Quat::from_rotation_x(self.pitch);
            if let Some(camera) = world.get_mut::<Transform>(self.camera) {
                camera.rotation = rotation;
                camera.translation += rotation * Vec3::new(walk_x, 0.0, -walk_y) * 3.0 * dt;
            }
        }

        let Some(smoke) = &mut self.smoke else {
            return;
        };
        smoke.frames = smoke.frames.saturating_add(1);
        if smoke.close_requested || smoke.frames < smoke.target_frames || smoke.ticks < 1 {
            return;
        }

        let cube_rotated = world.get::<Transform>(self.cube).is_some_and(|t| {
            let dot = t.rotation.dot(smoke.initial_cube_rotation).abs();
            dot < 0.999_999
        });
        let cwd = std::env::current_dir()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        let payload = format!(
            "{{\"ok\":true,\"scene\":\"scenes/main.scene\",\
             \"entities\":[\"Floor\",\"Cube\",\"Camera\",\"Sun\"],\
             \"frames\":{},\"ticks\":{},\"cube_rotated\":{},\"cwd\":{}}}\n",
            smoke.frames,
            smoke.ticks,
            cube_rotated,
            json_escape(&cwd),
        );
        if let Some(parent) = smoke.marker_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Err(err) = std::fs::write(&smoke.marker_path, payload) {
            eprintln!("smoke marker write failed: {err}");
        } else {
            println!(
                "OFELIA_SMOKE_READY frames={} ticks={} cube_rotated={}",
                smoke.frames, smoke.ticks, cube_rotated
            );
        }
        smoke.close_requested = true;
        #[cfg(windows)]
        {
            // SAFETY: `smoke.hwnd` is the live Win32 window handle returned by `Player::window`
            // for this running player, and `PostMessageW(hwnd, WM_CLOSE, 0, 0)` is thread-safe.
            unsafe {
                let _ = PostMessageW(smoke.hwnd, WM_CLOSE, 0, 0);
            }
        }
    }
}

fn settings() -> Result<PlayerSettings, Box<dyn std::error::Error>> {
    let mut controls = InputMap::new();
    let walk = controls.add_axis2d("move")?;
    controls.bind(walk, Binding::wasd())?;
    let look = controls.add_axis2d("look")?;
    controls.bind(look, Binding::mouse_motion(0.003))?;
    Ok(PlayerSettings {
        title: String::from("My game"),
        window: Window::Windowed {
            width: 1280,
            height: 720,
        },
        input: Some(controls),
        scene: Some("scenes/main.scene".into()),
        ..PlayerSettings::default()
    })
}

fn start(player: &mut Player) -> Result<MyGame, Box<dyn std::error::Error>> {
    let smoke_marker = std::env::var_os("OFELIA_SMOKE_MARKER").map(PathBuf::from);
    let target_frames = std::env::var("OFELIA_SMOKE_FRAMES")
        .ok()
        .and_then(|v| v.parse::<u32>().ok())
        .filter(|&n| n > 0)
        .unwrap_or(5);
    let hwnd = player.window().map(|w| w.hwnd);

    let world = player.world_mut();
    let cube = find_named(world, "Cube").ok_or("the scene has no `Cube`")?;
    let camera = find_named(world, "Camera").ok_or("the scene has no `Camera`")?;
    if smoke_marker.is_some() {
        let _floor = find_named(world, "Floor").ok_or("the scene has no `Floor`")?;
        let _sun = find_named(world, "Sun").ok_or("the scene has no `Sun`")?;
    }
    let initial_cube_rotation = world
        .get::<Transform>(cube)
        .map_or(Quat::IDENTITY, |t| t.rotation);
    let lens = *world
        .get::<Camera>(camera)
        .ok_or("the scene's `Camera` has no camera")?;
    let forward = world
        .get::<Transform>(camera)
        .map_or(Vec3::NEG_Z, |t| t.rotation * Vec3::NEG_Z);
    let lens = player.camera(lens.fov_y, lens.near, lens.far);
    player.world_mut().insert(camera, lens);

    let smoke = match smoke_marker {
        Some(marker_path) => {
            let hwnd = hwnd.ok_or("smoke check needs a windowed player handle")?;
            Some(SmokeState {
                marker_path,
                target_frames,
                hwnd,
                initial_cube_rotation,
                frames: 0,
                ticks: 0,
                close_requested: false,
            })
        }
        None => None,
    };

    Ok(MyGame {
        cube,
        camera,
        yaw: (-forward.x).atan2(-forward.z),
        pitch: forward.y.asin(),
        last_frame: None,
        smoke,
    })
}

engine_app::main!(settings, start);
'@

$logLines = New-Object System.Collections.Generic.List[string]
function Write-LogLine([string]$line) {
    $logLines.Add($line)
    Write-Output $line
}

function Flush-Log {
    try {
        New-Item -ItemType Directory -Force -Path $logDir | Out-Null
        $utf8NoBom = New-Object System.Text.UTF8Encoding($false)
        [System.IO.File]::WriteAllLines($logFile, $logLines, $utf8NoBom)
    } catch {
        Write-Warning "Could not write log file '$logFile': $($_.Exception.Message)"
    }
}

# Quotes one Windows command-line argument according to CreateProcess / CommandLineToArgvW rules.
function Format-WinArg([string]$arg) {
    if ($null -eq $arg -or $arg.Length -eq 0) { return '""' }
    if ($arg -notmatch '[\s"]') { return $arg }
    $sb = New-Object System.Text.StringBuilder
    [void]$sb.Append('"')
    $backslashes = 0
    for ($i = 0; $i -lt $arg.Length; $i++) {
        $ch = $arg[$i]
        if ($ch -eq '\') {
            $backslashes++
        } elseif ($ch -eq '"') {
            [void]$sb.Append('\', $backslashes * 2 + 1)
            [void]$sb.Append('"')
            $backslashes = 0
        } else {
            if ($backslashes -gt 0) {
                [void]$sb.Append('\', $backslashes)
                $backslashes = 0
            }
            [void]$sb.Append($ch)
        }
    }
    if ($backslashes -gt 0) {
        [void]$sb.Append('\', $backslashes * 2)
    }
    [void]$sb.Append('"')
    $sb.ToString()
}

function Invoke-NativeProcess {
    param(
        [Parameter(Mandatory)][string]$FilePath,
        [string[]]$Arguments = @(),
        [Parameter(Mandatory)][string]$WorkingDirectory,
        [hashtable]$EnvOverrides = @{},
        [int]$TimeoutSeconds = 0
    )
    $psi = New-Object System.Diagnostics.ProcessStartInfo
    $psi.FileName = $FilePath
    $psi.Arguments = (($Arguments | ForEach-Object { Format-WinArg $_ }) -join ' ')
    $psi.WorkingDirectory = $WorkingDirectory
    $psi.UseShellExecute = $false
    $psi.CreateNoWindow = $true
    $psi.RedirectStandardOutput = $true
    $psi.RedirectStandardError = $true

    foreach ($key in $EnvOverrides.Keys) {
        $val = $EnvOverrides[$key]
        if ($null -eq $val) {
            if ($psi.EnvironmentVariables.ContainsKey($key)) {
                $psi.EnvironmentVariables.Remove($key)
            }
        } else {
            $psi.EnvironmentVariables[$key] = [string]$val
        }
    }

    $proc = New-Object System.Diagnostics.Process
    $proc.StartInfo = $psi
    $sw = [Diagnostics.Stopwatch]::StartNew()
    if (-not $proc.Start()) {
        throw "Failed to start process: $FilePath"
    }
    $stdoutTask = $proc.StandardOutput.ReadToEndAsync()
    $stderrTask = $proc.StandardError.ReadToEndAsync()

    $timedOut = $false
    if ($TimeoutSeconds -gt 0) {
        if (-not $proc.WaitForExit($TimeoutSeconds * 1000)) {
            $timedOut = $true
            try { $proc.Kill() } catch {}
            try { $null = $proc.WaitForExit(5000) } catch {}
        }
    } else {
        $proc.WaitForExit()
    }
    $sw.Stop()

    $stdout = ''
    $stderr = ''
    try { $stdout = $stdoutTask.GetAwaiter().GetResult() } catch {}
    try { $stderr = $stderrTask.GetAwaiter().GetResult() } catch {}
    $exitCode = if ($timedOut) { -1 } else { $proc.ExitCode }
    $proc.Dispose()

    [pscustomobject]@{
        ExitCode = $exitCode
        TimedOut = $timedOut
        Stdout   = $stdout
        Stderr   = $stderr
        Seconds  = $sw.Elapsed.TotalSeconds
    }
}

function Format-OutputTail([string]$text, [int]$maxLines = 25) {
    if ([string]::IsNullOrWhiteSpace($text)) { return @() }
    $lines = @($text -split "`r?`n" | Where-Object { $_ -ne '' })
    if ($lines.Count -gt $maxLines) {
        $lines = $lines[($lines.Count - $maxLines)..($lines.Count - 1)]
    }
    $lines
}

function Parse-JsonLine([string]$stdout, [string]$label) {
    $lines = @($stdout -split "`r?`n" | ForEach-Object { $_.Trim() } | Where-Object { $_ -ne '' })
    if ($lines.Count -ne 1) {
        throw "$label`: expected 1 JSON line on stdout, got $($lines.Count)"
    }
    try {
        return ($lines[0] | ConvertFrom-Json)
    } catch {
        throw "$label`: invalid JSON on stdout: $($_.Exception.Message) | raw=$($lines[0])"
    }
}

# Same implicit Vulkan layer disable switches as tools/check.ps1.
function Get-ImplicitLayerSwitches {
    $switches = @{}
    foreach ($key in @('HKLM:\SOFTWARE\Khronos\Vulkan\ImplicitLayers',
                       'HKCU:\SOFTWARE\Khronos\Vulkan\ImplicitLayers')) {
        $item = Get-Item -LiteralPath $key -ErrorAction SilentlyContinue
        if (-not $item) { continue }
        foreach ($manifest in $item.GetValueNames()) {
            try {
                $json = Get-Content -Raw -LiteralPath $manifest -ErrorAction Stop | ConvertFrom-Json
            } catch {
                continue
            }
            $layers = @()
            if ($null -ne $json.PSObject.Properties['layer'] -and $null -ne $json.layer) {
                $layers += $json.layer
            }
            if ($null -ne $json.PSObject.Properties['layers'] -and $null -ne $json.layers) {
                $layers += @($json.layers)
            }
            foreach ($layer in $layers) {
                if (-not $layer -or $null -eq $layer.PSObject.Properties['disable_environment'] -or -not $layer.disable_environment) {
                    continue
                }
                foreach ($switch in $layer.disable_environment.PSObject.Properties) {
                    $switches[$switch.Name] = [string]$switch.Value
                }
            }
        }
    }
    $switches
}

function Assert-PathInside([string]$childPath, [string]$parentPath, [string]$label) {
    $childFull = [System.IO.Path]::GetFullPath($childPath).TrimEnd('\')
    $parentFull = [System.IO.Path]::GetFullPath($parentPath).TrimEnd('\')
    if (-not $childFull.StartsWith($parentFull + '\', [System.StringComparison]::OrdinalIgnoreCase)) {
        throw "$label`: '$childFull' is not inside '$parentFull'"
    }
}

function Assert-BuildArtifacts($json, [string]$expectedOutDir, [string]$expectedSceneFile, [string]$label) {
    if ($json.ok -ne $true) {
        throw "$label`: JSON field 'ok' is not true"
    }
    if ($json.kind -ne 'release') {
        throw "$label`: expected kind='release', got '$($json.kind)'"
    }
    if ([int]$json.files -lt 3) {
        throw "$label`: expected at least 3 data files, got $($json.files)"
    }
    if ([string]::IsNullOrWhiteSpace($json.folder) -or -not (Test-Path -LiteralPath $json.folder -PathType Container)) {
        throw "$label`: build folder missing ($($json.folder))"
    }
    Assert-PathInside $json.folder $expectedOutDir "$label folder"

    if ([string]::IsNullOrWhiteSpace($json.program) -or -not (Test-Path -LiteralPath $json.program -PathType Leaf)) {
        throw "$label`: program executable missing ($($json.program))"
    }
    Assert-PathInside $json.program $json.folder "$label program"
    $exeInfo = Get-Item -LiteralPath $json.program
    if ($exeInfo.Length -le 0) {
        throw "$label`: program executable is empty ($($json.program))"
    }

    $dataDir = Join-Path $json.folder 'data'
    if (-not (Test-Path -LiteralPath $dataDir -PathType Container)) {
        throw "$label`: data directory missing ($dataDir)"
    }
    $startScene = Join-Path $dataDir 'scenes\main.scene'
    if (-not (Test-Path -LiteralPath $startScene -PathType Leaf)) {
        throw "$label`: start scene missing ($startScene)"
    }
    $expectedSceneText = Get-Content -Raw -LiteralPath $expectedSceneFile
    $builtSceneText = Get-Content -Raw -LiteralPath $startScene
    if ($builtSceneText -ne $expectedSceneText) {
        throw "$label`: built start scene does not match project scenes/main.scene"
    }
    foreach ($rel in @('materials\floor.material', 'materials\paint.material', 'derived.pack', 'sounds.pack')) {
        $p = Join-Path $dataDir $rel
        if (-not (Test-Path -LiteralPath $p -PathType Leaf)) {
            throw "$label`: expected data artifact missing ($p)"
        }
    }
    foreach ($dirRel in @('plugins')) {
        $p = Join-Path $json.folder $dirRel
        if (-not (Test-Path -LiteralPath $p -PathType Container)) {
            throw "$label`: expected directory missing ($p)"
        }
    }
    $notices = Join-Path $json.folder 'THIRD_PARTY_NOTICES.txt'
    if (-not (Test-Path -LiteralPath $notices -PathType Leaf)) {
        throw "$label`: THIRD_PARTY_NOTICES.txt missing ($notices)"
    }
    if ([string]::IsNullOrWhiteSpace($json.report) -or -not (Test-Path -LiteralPath $json.report -PathType Leaf)) {
        throw "$label`: size report missing ($($json.report))"
    }
    if ((Get-Item -LiteralPath $json.report).Length -le 0) {
        throw "$label`: size report is empty ($($json.report))"
    }
}

function Remove-VerifiedTempDir([string]$path, [string]$expectedParent, [string]$requiredPrefix) {
    if ([string]::IsNullOrWhiteSpace($path)) { return $false }
    if (-not [System.IO.Path]::IsPathRooted($path)) {
        throw "Refusing to remove non-absolute path: '$path'"
    }
    $fullPath = [System.IO.Path]::GetFullPath($path).TrimEnd('\')
    $parentFull = [System.IO.Path]::GetFullPath($expectedParent).TrimEnd('\')
    if (-not $fullPath.StartsWith($parentFull + '\', [System.StringComparison]::OrdinalIgnoreCase)) {
        throw "Refusing to remove path outside temp root: '$fullPath'"
    }
    $leaf = Split-Path -Leaf $fullPath
    if (-not $leaf.StartsWith($requiredPrefix, [System.StringComparison]::Ordinal)) {
        throw "Refusing to remove path without expected prefix '$requiredPrefix': '$fullPath'"
    }
    if (-not (Test-Path -LiteralPath $fullPath)) { return $true }

    for ($attempt = 1; $attempt -le 5; $attempt++) {
        try {
            Remove-Item -LiteralPath $fullPath -Recurse -Force -ErrorAction Stop
            return $true
        } catch {
            if ($attempt -eq 5) { throw }
            Start-Sleep -Milliseconds (300 * $attempt)
        }
    }
    return $false
}

$tempBase = [System.IO.Path]::GetFullPath([System.IO.Path]::GetTempPath()).TrimEnd('\')
$tempPrefix = 'ofelia smoke game '
$runTag = '{0}-{1}-{2}' -f (Get-Date -Format 'yyyyMMdd-HHmmss'), $PID, ([Guid]::NewGuid().ToString('N').Substring(0, 8))
$tempRoot = [System.IO.Path]::GetFullPath((Join-Path $tempBase ($tempPrefix + $runTag)))

$failed = $false
$cleanupNote = 'not run'

try {
    (Get-Process -Id $PID).PriorityClass = 'BelowNormal'

    # Resolve workspace target directory without hardcoding machine paths.
    $targetRoot = $env:CARGO_TARGET_DIR
    if ([string]::IsNullOrWhiteSpace($targetRoot)) {
        $metaRes = Invoke-NativeProcess -FilePath 'cargo' `
            -Arguments @('metadata', '--format-version', '1', '--no-deps', '--offline') `
            -WorkingDirectory $repoRoot
        if ($metaRes.ExitCode -eq 0 -and -not [string]::IsNullOrWhiteSpace($metaRes.Stdout)) {
            $targetRoot = ($metaRes.Stdout | ConvertFrom-Json).target_directory
        }
    }
    if ([string]::IsNullOrWhiteSpace($targetRoot)) {
        $targetRoot = Join-Path $repoRoot 'target'
    } elseif (-not [System.IO.Path]::IsPathRooted($targetRoot)) {
        $targetRoot = Join-Path $repoRoot $targetRoot
    }
    $targetRoot = [System.IO.Path]::GetFullPath($targetRoot)

    # Create unique, empty temporary layout containing spaces in paths.
    if (Test-Path -LiteralPath $tempRoot) {
        throw "Unique temporary root already exists: $tempRoot"
    }
    $projectDir = Join-Path $tempRoot 'My Smoke Game'
    $outDir = Join-Path $tempRoot 'Build Output'
    $negOutDir = Join-Path $tempRoot 'Negative Output'
    $runCwd = Join-Path $tempRoot 'Run Working Dir'
    $localAppData = Join-Path $tempRoot 'Local AppData'
    $roamingAppData = Join-Path $tempRoot 'Roaming AppData'
    $markerFile = Join-Path $tempRoot 'smoke marker.json'
    New-Item -ItemType Directory -Force -Path $tempRoot, $outDir, $negOutDir, $runCwd, $localAppData, $roamingAppData | Out-Null

    # Isolate nested Cargo build artifacts from %USERPROFILE%\.cargo\ofeliaengine\build.
    $cargoBuildDir = if ($FreshCargoBuild) {
        Join-Path $tempRoot 'cargo-build'
    } else {
        Join-Path $targetRoot 'smoke-game-build'
    }
    New-Item -ItemType Directory -Force -Path $cargoBuildDir | Out-Null

    $nestedCargoEnv = @{
        CARGO_BUILD_BUILD_DIR       = $cargoBuildDir
        ENGINE_JOLTC_CACHE          = (Join-Path $cargoBuildDir 'joltc-cache')
        ENGINE_FFX_CACHE            = (Join-Path $cargoBuildDir 'ffx-cache')
        ENGINE_LUAU_ANALYSIS_CACHE  = (Join-Path $cargoBuildDir 'luau-analysis-cache')
        LOCALAPPDATA                = $localAppData
        APPDATA                     = $roamingAppData
        ENGINE_HIDDEN_WINDOWS       = '1'
    }

    Write-LogLine "smoke-game started $(Get-Date -Format 'yyyy-MM-dd HH:mm:ss zzz')"
    Write-LogLine "repo:          $repoRoot"
    Write-LogLine "target_root:   $targetRoot"
    Write-LogLine "temp_root:     $tempRoot"
    Write-LogLine "cargo_build:   $cargoBuildDir"

    # Step 1: Build engine_cli.
    $cliRes = Invoke-NativeProcess -FilePath 'cargo' `
        -Arguments @('build', '--locked', '-p', 'engine_cli') `
        -WorkingDirectory $repoRoot
    if ($cliRes.ExitCode -ne 0) {
        foreach ($l in Format-OutputTail ($cliRes.Stderr + "`n" + $cliRes.Stdout)) { Write-LogLine "  | $l" }
        throw "build-cli failed with exit code $($cliRes.ExitCode)"
    }
    $cliExe = Join-Path $targetRoot 'debug\ofeliaengine.exe'
    if (-not (Test-Path -LiteralPath $cliExe -PathType Leaf)) {
        throw "build-cli succeeded, but binary not found at $cliExe"
    }
    Write-LogLine ('ok    {0,6:N1} s  build-cli ({1})' -f $cliRes.Seconds, $cliExe)

    # Step 2: Create a fresh project via `ofeliaengine new --no-extension --engine <repoRoot>`.
    $newRes = Invoke-NativeProcess -FilePath $cliExe `
        -Arguments @('new', $projectDir, '--no-extension', '--engine', $repoRoot) `
        -WorkingDirectory $tempRoot `
        -EnvOverrides @{ LOCALAPPDATA = $localAppData }
    if ($newRes.ExitCode -ne 0) {
        foreach ($l in Format-OutputTail ($newRes.Stderr + "`n" + $newRes.Stdout)) { Write-LogLine "  | $l" }
        throw "new-project failed with exit code $($newRes.ExitCode)"
    }
    foreach ($rel in @('Cargo.toml', '.cargo\config.toml', 'Cargo.lock', 'game.build',
                       'src\main.rs', 'scenes\main.scene', 'materials\floor.material',
                       'materials\paint.material', 'sounds\README.md', '.gitignore')) {
        $p = Join-Path $projectDir $rel
        if (-not (Test-Path -LiteralPath $p -PathType Leaf)) {
            throw "new-project missing expected file: $p"
        }
    }
    $generatedMain = Get-Content -Raw -LiteralPath (Join-Path $projectDir 'src\main.rs')
    if ($generatedMain -notmatch 'engine_app::main!\(settings,\s*start\);') {
        throw 'new-project generated unexpected src/main.rs (missing engine_app::main!)'
    }
    # Apply the smoke-verification hook only to the generated project instance.
    $utf8NoBom = New-Object System.Text.UTF8Encoding($false)
    [System.IO.File]::WriteAllText((Join-Path $projectDir 'src\main.rs'), ($smokeMainSource -replace "`r`n", "`n"), $utf8NoBom)
    Write-LogLine ('ok    {0,6:N1} s  new-project ({1})' -f $newRes.Seconds, $projectDir)

    # Step 3: First build via `ofeliaengine build <project> --out <outDir> --json`.
    $b1Res = Invoke-NativeProcess -FilePath $cliExe `
        -Arguments @('build', $projectDir, '--out', $outDir, '--json') `
        -WorkingDirectory $tempRoot `
        -EnvOverrides $nestedCargoEnv
    if ($b1Res.ExitCode -ne 0) {
        foreach ($l in Format-OutputTail ($b1Res.Stderr + "`n" + $b1Res.Stdout)) { Write-LogLine "  | $l" }
        throw "build-first failed with exit code $($b1Res.ExitCode)"
    }
    $projectStartScene = Join-Path $projectDir 'scenes\main.scene'
    $b1Json = Parse-JsonLine $b1Res.Stdout 'build-first'
    Assert-BuildArtifacts $b1Json $outDir $projectStartScene 'build-first'
    Write-LogLine ('ok    {0,6:N1} s  build-first (compile={1:N1}s files={2} copied={3} removed={4} bytes={5})' -f `
        $b1Res.Seconds, [double]$b1Json.compile_seconds, $b1Json.files, $b1Json.copied, $b1Json.removed, $b1Json.bytes)

    # Step 4: Repeated build into the exact same output directory.
    $b2Res = Invoke-NativeProcess -FilePath $cliExe `
        -Arguments @('build', $projectDir, '--out', $outDir, '--json') `
        -WorkingDirectory $tempRoot `
        -EnvOverrides $nestedCargoEnv
    if ($b2Res.ExitCode -ne 0) {
        foreach ($l in Format-OutputTail ($b2Res.Stderr + "`n" + $b2Res.Stdout)) { Write-LogLine "  | $l" }
        throw "build-repeat failed with exit code $($b2Res.ExitCode)"
    }
    $b2Json = Parse-JsonLine $b2Res.Stdout 'build-repeat'
    Assert-BuildArtifacts $b2Json $outDir $projectStartScene 'build-repeat'
    if ([int]$b2Json.copied -ne 0 -or [int]$b2Json.removed -ne 0) {
        throw "build-repeat expected copied=0 and removed=0, got copied=$($b2Json.copied) removed=$($b2Json.removed)"
    }
    $prevExeMtime = (Get-Item -LiteralPath $b2Json.program).LastWriteTimeUtc
    $prevReportMtime = (Get-Item -LiteralPath $b2Json.report).LastWriteTimeUtc
    Write-LogLine ('ok    {0,6:N1} s  build-repeat (compile={1:N1}s files={2} copied={3} removed={4})' -f `
        $b2Res.Seconds, [double]$b2Json.compile_seconds, $b2Json.files, $b2Json.copied, $b2Json.removed)

    # Step 5: Launch the built game from a different working directory under the shared GPU mutex.
    $layerSwitches = Get-ImplicitLayerSwitches
    $gameEnv = @{
        ENGINE_HIDDEN_WINDOWS    = '1'
        VK_LOADER_LAYERS_DISABLE = '~implicit~'
        LOCALAPPDATA             = $localAppData
        APPDATA                  = $roamingAppData
        OFELIA_SMOKE_MARKER      = $markerFile
        OFELIA_SMOKE_FRAMES      = '5'
    }
    foreach ($k in $layerSwitches.Keys) {
        $gameEnv[$k] = $layerSwitches[$k]
    }

    $runRes = $null
    $lock = New-Object System.Threading.Mutex($false, $gpuLockName)
    $acquired = $false
    $waitWatch = [Diagnostics.Stopwatch]::StartNew()
    try {
        try {
            $acquired = $lock.WaitOne()
        } catch [System.Threading.AbandonedMutexException] {
            $acquired = $true
        }
        $waitWatch.Stop()
        if ($waitWatch.Elapsed.TotalSeconds -ge 1) {
            Write-LogLine ('note  {0,6:N1} s  waited for GPU mutex ({1})' -f $waitWatch.Elapsed.TotalSeconds, $gpuLockName)
        }
        $runRes = Invoke-NativeProcess -FilePath $b2Json.program `
            -Arguments @() `
            -WorkingDirectory $runCwd `
            -EnvOverrides $gameEnv `
            -TimeoutSeconds $RunTimeoutSeconds
    } finally {
        if ($acquired) { $lock.ReleaseMutex() }
        $lock.Dispose()
    }

    if ($runRes.TimedOut) {
        foreach ($l in Format-OutputTail ($runRes.Stderr + "`n" + $runRes.Stdout)) { Write-LogLine "  | $l" }
        throw "run-built-game timed out after $RunTimeoutSeconds s without clean exit"
    }
    if ($runRes.ExitCode -ne 0) {
        foreach ($l in Format-OutputTail ($runRes.Stderr + "`n" + $runRes.Stdout)) { Write-LogLine "  | $l" }
        throw "run-built-game exited with non-zero code $($runRes.ExitCode)"
    }
    if (-not (Test-Path -LiteralPath $markerFile -PathType Leaf)) {
        foreach ($l in Format-OutputTail ($runRes.Stderr + "`n" + $runRes.Stdout)) { Write-LogLine "  | $l" }
        throw "run-built-game exited 0, but smoke marker file was not written: $markerFile"
    }
    $marker = Get-Content -Raw -LiteralPath $markerFile | ConvertFrom-Json
    if ($marker.ok -ne $true) {
        throw 'run-built-game smoke marker did not report ok=true'
    }
    if ($marker.scene -ne 'scenes/main.scene') {
        throw "run-built-game marker scene mismatch: $($marker.scene)"
    }
    foreach ($expectedEntity in @('Floor', 'Cube', 'Camera', 'Sun')) {
        if (@($marker.entities) -notcontains $expectedEntity) {
            throw "run-built-game marker missing expected entity '$expectedEntity'"
        }
    }
    if ($runRes.Stdout -notmatch 'OFELIA_SMOKE_READY') {
        throw 'run-built-game stdout missing OFELIA_SMOKE_READY signal'
    }
    if ([int]$marker.frames -lt 5 -or [int]$marker.ticks -lt 1) {
        throw "run-built-game insufficient frames/ticks: frames=$($marker.frames) ticks=$($marker.ticks)"
    }
    if ($marker.cube_rotated -ne $true) {
        throw 'run-built-game cube did not rotate during ticks'
    }
    $expectedDataDir = [System.IO.Path]::GetFullPath((Join-Path $b2Json.folder 'data')).TrimEnd('\')
    $actualCwd = [System.IO.Path]::GetFullPath($marker.cwd).TrimEnd('\')
    if (-not $actualCwd.Equals($expectedDataDir, [System.StringComparison]::OrdinalIgnoreCase)) {
        throw "run-built-game expected cwd '$expectedDataDir', got '$actualCwd'"
    }
    $gameLogs = @(Get-ChildItem -LiteralPath (Join-Path $localAppData 'ofeliaengine\logs') -Filter '*.log' -ErrorAction SilentlyContinue)
    $errLines = @()
    $warnCount = 0
    foreach ($gl in $gameLogs) {
        $errLines += @(Select-String -LiteralPath $gl.FullName -Pattern '\bERROR\b' -ErrorAction SilentlyContinue | ForEach-Object { $_.Line })
        $warnCount += @(Select-String -LiteralPath $gl.FullName -Pattern '\bWARN\b' -ErrorAction SilentlyContinue).Count
    }
    if ($errLines.Count -gt 0) {
        foreach ($l in $errLines | Select-Object -First 15) { Write-LogLine "  | $l" }
        throw "run-built-game logged $($errLines.Count) ERROR line(s)"
    }
    Write-LogLine ('ok    {0,6:N1} s  run-built-game (exit=0 frames={1} ticks={2} rotated={3} log_warn={4} log_err=0)' -f `
        $runRes.Seconds, $marker.frames, $marker.ticks, $marker.cube_rotated, $warnCount)

    # Step 6: Negative case — remove required start scene (`scenes/main.scene`) and rebuild.
    $startSceneSource = Join-Path $projectDir 'scenes\main.scene'
    Remove-Item -LiteralPath $startSceneSource -Force

    # 6a: Into the SAME output directory containing previous build artifacts (must fail cleanly
    # and must never treat previous artifacts as a fresh success).
    $neg1Res = Invoke-NativeProcess -FilePath $cliExe `
        -Arguments @('build', $projectDir, '--out', $outDir, '--json') `
        -WorkingDirectory $tempRoot `
        -EnvOverrides $nestedCargoEnv
    if ($neg1Res.ExitCode -eq 0) {
        throw 'negative-same-out unexpectedly succeeded with exit code 0 when scenes/main.scene was missing'
    }
    $neg1Json = Parse-JsonLine $neg1Res.Stdout 'negative-same-out'
    if ($neg1Json.ok -ne $false) {
        throw "negative-same-out expected ok=false, got $($neg1Json.ok)"
    }
    if ([string]::IsNullOrWhiteSpace($neg1Json.error)) {
        throw 'negative-same-out missing error message in JSON'
    }
    $missing1 = @($neg1Json.missing | Where-Object { $_.path -eq 'scenes/main.scene' -and $_.from -eq 'game.build' })
    if ($missing1.Count -lt 1) {
        throw "negative-same-out did not report missing scenes/main.scene from game.build: $($neg1Res.Stdout.Trim())"
    }
    $afterExeMtime = (Get-Item -LiteralPath $b2Json.program).LastWriteTimeUtc
    $afterReportMtime = (Get-Item -LiteralPath $b2Json.report).LastWriteTimeUtc
    if ($afterExeMtime -ne $prevExeMtime -or $afterReportMtime -ne $prevReportMtime) {
        throw 'negative-same-out modified previous build artifacts despite failing'
    }

    # 6b: Into a fresh empty output directory (must fail and leave no artifacts behind).
    $neg2Res = Invoke-NativeProcess -FilePath $cliExe `
        -Arguments @('build', $projectDir, '--out', $negOutDir, '--json') `
        -WorkingDirectory $tempRoot `
        -EnvOverrides $nestedCargoEnv
    if ($neg2Res.ExitCode -eq 0) {
        throw 'negative-fresh-out unexpectedly succeeded with exit code 0 when scenes/main.scene was missing'
    }
    $neg2Json = Parse-JsonLine $neg2Res.Stdout 'negative-fresh-out'
    if ($neg2Json.ok -ne $false) {
        throw "negative-fresh-out expected ok=false, got $($neg2Json.ok)"
    }
    $missing2 = @($neg2Json.missing | Where-Object { $_.path -eq 'scenes/main.scene' -and $_.from -eq 'game.build' })
    if ($missing2.Count -lt 1) {
        throw "negative-fresh-out did not report missing scenes/main.scene from game.build: $($neg2Res.Stdout.Trim())"
    }
    $staleItems = @(Get-ChildItem -LiteralPath $negOutDir -Force)
    if ($staleItems.Count -ne 0) {
        throw "negative-fresh-out created unexpected output entries: $(($staleItems | ForEach-Object { $_.Name }) -join ', ')"
    }
    Write-LogLine ('ok    {0,6:N1} s  negative-missing-scene (exit={1}/{2} error="{3}")' -f `
        ($neg1Res.Seconds + $neg2Res.Seconds), $neg1Res.ExitCode, $neg2Res.ExitCode, $neg1Json.error)
} catch {
    $failed = $true
    Write-LogLine "FAILED: $($_.Exception.Message)"
} finally {
    if ($KeepTemp) {
        $cleanupNote = "kept ($tempRoot)"
    } else {
        try {
            $removed = Remove-VerifiedTempDir -path $tempRoot -expectedParent $tempBase -requiredPrefix $tempPrefix
            $cleanupNote = if ($removed) { "removed ($tempRoot)" } else { "nothing to remove ($tempRoot)" }
        } catch {
            $failed = $true
            $cleanupNote = "cleanup failed: $($_.Exception.Message)"
        }
    }
    Write-LogLine "cleanup:       $cleanupNote"
    $totalWatch.Stop()
    $status = if ($failed) { 'FAILED' } else { 'PASS' }
    Write-LogLine ('{0}  {1,6:N1} s  total (log: {2})' -f $status, $totalWatch.Elapsed.TotalSeconds, $logFile)
    Flush-Log
}

if ($failed) { exit 1 }
exit 0
