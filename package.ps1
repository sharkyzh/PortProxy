#Requires -Version 5.1
<#
.SYNOPSIS
    TCP Forwarder 交互式一键打包脚本。

.DESCRIPTION
    本脚本为团队提供统一、可重复的 Windows 打包流程：
      1. 选择打包环境（开发 / 测试 / 生产）；
      2. 选择需要打包的产物（主程序、配置、文档、图标、日志目录）；
      3. 调整目标平台、输出目录、版本号、测试、压缩等参数；
      4. 展示配置摘要并确认；
      5. 依次执行环境检查、测试、构建、整理产物、压缩归档，并给出结果摘要。

    交互模式：直接运行脚本（或双击 package.cmd），按提示逐步操作。
    默认模式：使用 -Default，按“生产环境 + 全量产物”的推荐配置直接打包。

.PARAMETER Default
    跳过交互向导，使用生产环境推荐配置直接打包（包含测试与 ZIP）。

.PARAMETER Environment
    打包环境：dev（开发）、test（测试）、prod（生产，默认）。

.PARAMETER Artifacts
    需要打包的产物：exe、config、readme、icon、logs，可多选。
    默认：exe,config,readme,logs。主程序 exe 为必选。

.PARAMETER Target
    Rust 目标平台。默认 x86_64-pc-windows-msvc。
    传入空字符串表示使用本机默认目标（不添加 --target）。

.PARAMETER OutputRoot
    输出根目录，默认 dist。实际输出到 <OutputRoot>\<Environment>。

.PARAMETER Version
    包名与清单中使用的版本标签，默认读取 Cargo.toml，不会修改 Cargo.toml。

.PARAMETER Clean
    构建前执行 cargo clean（会显著增加构建时间）。

.PARAMETER SkipTests
    跳过 cargo test。生产发布不建议使用。

.PARAMETER NoZip
    不生成 ZIP 压缩包，只保留输出目录。

.PARAMETER Yes
    非交互模式，使用默认值或命令行参数直接打包，并跳过最终确认。

.EXAMPLE
    .\package.ps1
    启动交互式打包向导。

.EXAMPLE
    .\package.ps1 -Default
    一键使用生产环境推荐配置打包。

.EXAMPLE
    .\package.ps1 -Yes -Environment test -SkipTests -NoZip
    非交互式测试环境打包，跳过测试与压缩。

.NOTES
    直接运行 .\package.ps1 不会关闭当前终端，退出码写入 $LASTEXITCODE。
    通过 package.cmd 或 pwsh -File 调用时，进程退出码与打包结果一致。
#>
[CmdletBinding()]
param(
    [switch]$Default,

    [ValidateSet('dev', 'test', 'prod')]
    [string]$Environment,

    [ValidateSet('exe', 'config', 'readme', 'icon', 'logs')]
    [string[]]$Artifacts,

    [string]$Target,

    [string]$OutputRoot,

    [string]$Version,

    [switch]$Clean,

    [switch]$SkipTests,

    [switch]$NoZip,

    [switch]$Yes
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$global:LASTEXITCODE = 0

# ===========================================================================
# 自定义异常：携带退出码和处理建议
# ===========================================================================
class PackageError : System.Exception {
    [string[]]$Suggestions
    [int]$Code

    PackageError([string]$message, [string[]]$suggestions, [int]$code) : base($message) {
        $this.Suggestions = $suggestions
        $this.Code = $code
    }
}

# ===========================================================================
# 全局状态与常量
# ===========================================================================
$script:ProjectRoot = $PSScriptRoot
if ([string]::IsNullOrWhiteSpace($script:ProjectRoot)) {
    $script:ProjectRoot = (Get-Location).Path
}

$script:ProductName = 'tcp-forwarder'
$script:DefaultArtifacts = @('exe', 'config', 'readme', 'logs')
$script:Warnings = New-Object System.Collections.Generic.List[string]
$script:LogPath = $null
$script:NativeLogPath = $null
$script:TranscriptStarted = $false
$script:Utf8NoBom = New-Object System.Text.UTF8Encoding -ArgumentList $false
$script:RunTestsOverride = $null
$script:ZipOverride = $null
$script:IsFileInvocation = $false

$commandLineArgs = [Environment]::GetCommandLineArgs()
for ($index = 0; $index -lt $commandLineArgs.Count - 1; $index++) {
    if ($commandLineArgs[$index] -ne '-File') {
        continue
    }
    try {
        $fileArgument = [IO.Path]::GetFullPath($commandLineArgs[$index + 1])
        $selfPath = [IO.Path]::GetFullPath($MyInvocation.MyCommand.Path)
        if ($fileArgument -eq $selfPath) {
            $script:IsFileInvocation = $true
        }
    } catch {
        # 无法解析命令行路径时按交互调用处理。
    }
    break
}

try {
    [Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false)
} catch {
    # 某些宿主不允许修改控制台编码，忽略即可。
}

$script:EnvironmentPresets = [ordered]@{
    dev  = @{
        Label       = '开发'
        BuildProfile = 'dev'
        RunTests    = $false
        Zip         = $false
        Locked      = $false
        Description = 'Debug 构建，编译最快，附带 PDB 调试符号，适合本地联调。'
    }
    test = @{
        Label       = '测试'
        BuildProfile = 'release'
        RunTests    = $true
        Zip         = $true
        Locked      = $true
        Description = 'Release 构建 + 全量测试 + ZIP，适合提测与内部验收。'
    }
    prod = @{
        Label       = '生产'
        BuildProfile = 'release'
        RunTests    = $true
        Zip         = $true
        Locked      = $true
        Description = 'Release 构建 + 全量测试 + ZIP + SHA256，适合对外发布。'
    }
}

$script:ArtifactCatalog = [ordered]@{
    exe    = @{ Label = '主程序 tcp-forwarder.exe'; Required = $true;  Description = '编译生成的 Windows 可执行文件（必选）。' }
    config = @{ Label = '默认配置文件 config.json';  Required = $false; Description = '首次运行时使用的空规则配置。' }
    readme = @{ Label = '使用说明 README.md';       Required = $false; Description = '复制项目根目录的 README.md。' }
    icon   = @{ Label = '应用图标 assets/tcp-forwarder.ico'; Required = $false; Description = '附带图标文件，便于创建快捷方式。' }
    logs   = @{ Label = '日志目录 logs/';           Required = $false; Description = '预留运行日志目录。' }
}

# ===========================================================================
# 命令行参数 -> 初始配置
# ===========================================================================
$config = @{
    Environment = 'prod'
    Artifacts   = @($script:DefaultArtifacts)
    Target      = 'x86_64-pc-windows-msvc'
    OutputRoot  = 'dist'
    Version     = ''
    Clean       = $false
    RunTests    = $true
    Zip         = $true
    OpenOutput  = $true
}

if ($PSBoundParameters.ContainsKey('Environment')) {
    $config.Environment = $Environment
}

$initialPreset = $script:EnvironmentPresets[$config.Environment]
$config.RunTests = $initialPreset['RunTests']
$config.Zip = $initialPreset['Zip']

if ($PSBoundParameters.ContainsKey('Artifacts')) {
    $config.Artifacts = @($Artifacts)
}
if ($PSBoundParameters.ContainsKey('Target')) {
    $config.Target = $Target
}
if ($PSBoundParameters.ContainsKey('OutputRoot')) {
    $config.OutputRoot = $OutputRoot
}
if ($PSBoundParameters.ContainsKey('Version')) {
    $config.Version = $Version
}
if ($Clean) {
    $config.Clean = $true
}
if ($SkipTests) {
    $config.RunTests = $false
    $script:RunTestsOverride = $false
}
if ($NoZip) {
    $config.Zip = $false
    $script:ZipOverride = $false
}

$config.Artifacts = @($script:ArtifactCatalog.Keys | Where-Object { $config.Artifacts -contains $_ })
if (-not ($config.Artifacts -contains 'exe')) {
    $config.Artifacts = @('exe') + $config.Artifacts
}

$useWizard = -not ($Default -or $Yes)

# ===========================================================================
# 输出辅助
# ===========================================================================
function Write-Banner {
    Write-Host ''
    Write-Host '  ============================================================' -ForegroundColor DarkCyan
    Write-Host '    TCP Forwarder  ·  交互式一键打包' -ForegroundColor Cyan
    Write-Host '  ============================================================' -ForegroundColor DarkCyan
    Write-Host ("    项目目录：{0}" -f $script:ProjectRoot) -ForegroundColor DarkGray
    Write-Host ''
}

function Write-StepHeader {
    param([int]$Index, [int]$Total, [string]$Title)
    Write-Host ''
    Write-Host ("  [{0}/{1}] {2}" -f $Index, $Total, $Title) -ForegroundColor Cyan
    Write-Host ('  ' + ('-' * 68)) -ForegroundColor DarkGray
}

function Write-Phase {
    param([int]$Index, [int]$Total, [string]$Title, [int]$Percent)
    Write-StepHeader -Index $Index -Total $Total -Title $Title
    Set-Progress -Percent $Percent -Status $Title
}

function Write-Info {
    param([string]$Text)
    Write-Host ("  i  " + $Text) -ForegroundColor Gray
}

function Write-Detail {
    param([string]$Text)
    Write-Host ("     " + $Text) -ForegroundColor DarkGray
}

function Write-Ok {
    param([string]$Text)
    Write-Host ("  OK " + $Text) -ForegroundColor Green
}

function Write-Warn {
    param([string]$Text)
    Write-Host ("  !  " + $Text) -ForegroundColor Yellow
}

function Write-Err {
    param([string]$Text)
    Write-Host ("  x  " + $Text) -ForegroundColor Red
}

function Set-Progress {
    param([int]$Percent, [string]$Status)
    try {
        Write-Progress -Id 1 -Activity 'TCP Forwarder 打包' -Status $Status -PercentComplete $Percent
    } catch {
        # 无界面宿主可能不支持进度条，忽略。
    }
}

# ===========================================================================
# 交互输入辅助
# ===========================================================================
function Assert-InteractiveHost {
    if ([Console]::IsInputRedirected) {
        throw [PackageError]::new(
            '当前会话不支持交互输入（标准输入被重定向）。',
            @(
                '使用一键默认模式：.\package.cmd -Default',
                '或在自动化环境中使用：.\package.ps1 -Yes -Environment prod'
            ),
            2
        )
    }
}

function Read-TextInput {
    param(
        [Parameter(Mandatory)][string]$Prompt,
        [string]$Default = '',
        [scriptblock]$Validate
    )

    while ($true) {
        $suffix = if ([string]::IsNullOrEmpty($Default)) { '' } else { " [默认: $Default]" }
        $raw = Read-Host ("  " + $Prompt + $suffix)
        if ([string]::IsNullOrWhiteSpace($raw)) {
            $raw = $Default
        }
        $raw = $raw.Trim()

        if ($Validate) {
            $validationError = & $Validate $raw
            if ($validationError) {
                Write-Warn $validationError
                continue
            }
        }
        return $raw
    }
}

function Read-YesNo {
    param(
        [Parameter(Mandatory)][string]$Prompt,
        [bool]$Default = $false
    )

    $hint = if ($Default) { '[Y/n]' } else { '[y/N]' }
    while ($true) {
        $raw = Read-Host ("  " + $Prompt + " " + $hint)
        if ([string]::IsNullOrWhiteSpace($raw)) {
            return $Default
        }
        switch ($raw.Trim().ToLowerInvariant()) {
            'y' { return $true }
            'yes' { return $true }
            '是' { return $true }
            'n' { return $false }
            'no' { return $false }
            '否' { return $false }
            default { Write-Warn '请输入 y 或 n。' }
        }
    }
}

# ===========================================================================
# 向导：环境选择
# ===========================================================================
function Write-MenuLine {
    param(
        [Parameter(Mandatory)][int]$Row,
        [Parameter(Mandatory)][string]$Text,
        [Parameter(Mandatory)][int]$ClearLength
    )

    [Console]::SetCursorPosition(0, $Row)
    $line = $Text
    if ($line.Length -lt $ClearLength) {
        $line = $line.PadRight($ClearLength)
    }
    [Console]::Write($line)
}

# ===========================================================================
# 向导：环境选择
# ===========================================================================
function Get-EnvironmentMenuLine {
    param(
        [Parameter(Mandatory)][string]$Key,
        [Parameter(Mandatory)][int]$Index,
        [Parameter(Mandatory)][string]$Current
    )

    $preset = $script:EnvironmentPresets[$Key]
    $marker = if ($key -eq $Current) { '>' } else { ' ' }
    $recommended = if ($key -eq 'prod') { '  [推荐]' } else { '' }
    return ("   {0} {1}) {2} ({3}){4}" -f $marker, $Index, $preset['Label'], $Key, $recommended)
}

function Show-EnvironmentMenu {
    param([string]$Current)

    $index = 0
    foreach ($key in $script:EnvironmentPresets.Keys) {
        $index++
        $preset = $script:EnvironmentPresets[$key]
        Write-Host (Get-EnvironmentMenuLine -Key $key -Index $index -Current $Current) -ForegroundColor White
        Write-Host ("        " + $preset['Description']) -ForegroundColor DarkGray
    }
}

function Read-EnvironmentChoice {
    param([string]$Current)

    Assert-InteractiveHost
    $keys = @($script:EnvironmentPresets.Keys)
    $activeIndex = [array]::IndexOf($keys, $Current)
    if ($activeIndex -lt 0) {
        $activeIndex = 0
    }

    Write-Info '使用 ↑/↓ 移动，Enter 确认；也可使用数字键定位。'
    $startRow = [Console]::CursorTop
    Show-EnvironmentMenu -Current $keys[$activeIndex]
    $menuEndRow = [Console]::CursorTop

    $lineClearLength = 0
    for ($index = 0; $index -lt $keys.Count; $index++) {
        $lineLength = (Get-EnvironmentMenuLine -Key $keys[$index] -Index ($index + 1) -Current $keys[$activeIndex]).Length
        if ($lineLength -gt $lineClearLength) {
            $lineClearLength = $lineLength
        }
    }

    while ($true) {
        $keyInfo = [Console]::ReadKey($true)

        if ($keyInfo.Key -eq [ConsoleKey]::UpArrow -or $keyInfo.Key -eq [ConsoleKey]::DownArrow) {
            $oldIndex = $activeIndex
            if ($keyInfo.Key -eq [ConsoleKey]::UpArrow) {
                $activeIndex = ($activeIndex - 1 + $keys.Count) % $keys.Count
            } else {
                $activeIndex = ($activeIndex + 1) % $keys.Count
            }

            if ($activeIndex -ne $oldIndex) {
                $currentKey = $keys[$activeIndex]
                for ($index = 0; $index -lt $keys.Count; $index++) {
                    if ($index -eq $oldIndex -or $index -eq $activeIndex) {
                        $line = Get-EnvironmentMenuLine -Key $keys[$index] -Index ($index + 1) -Current $currentKey
                        Write-MenuLine -Row ($startRow + ($index * 2)) -Text $line -ClearLength $lineClearLength
                    }
                }
                [Console]::SetCursorPosition(0, $menuEndRow)
            }
            continue
        }

        if ($keyInfo.Key -eq [ConsoleKey]::Enter) {
            [Console]::SetCursorPosition(0, $menuEndRow)
            return $keys[$activeIndex]
        }

        if ([char]::IsDigit($keyInfo.KeyChar)) {
            $number = [int]::Parse([string]$keyInfo.KeyChar)
            if ($number -ge 1 -and $number -le $keys.Count) {
                $oldIndex = $activeIndex
                $activeIndex = $number - 1
                if ($activeIndex -ne $oldIndex) {
                    $currentKey = $keys[$activeIndex]
                    foreach ($index in @($oldIndex, $activeIndex) | Select-Object -Unique) {
                        $line = Get-EnvironmentMenuLine -Key $keys[$index] -Index ($index + 1) -Current $currentKey
                        Write-MenuLine -Row ($startRow + ($index * 2)) -Text $line -ClearLength $lineClearLength
                    }
                    [Console]::SetCursorPosition(0, $menuEndRow)
                }
            }
        }
    }
}

# ===========================================================================
# 向导：产物选择
# ===========================================================================
function Get-ArtifactMenuLine {
    param(
        [Parameter(Mandatory)][string]$Key,
        [Parameter(Mandatory)][int]$Index,
        [Parameter(Mandatory)]$Selected,
        [int]$ActiveIndex = -1
    )

    $item = $script:ArtifactCatalog[$Key]
    $checked = ($Selected -contains $Key) -or $item['Required']
    $mark = if ($checked) { '[x]' } else { '[ ]' }
    $cursor = if ($ActiveIndex -eq ($Index - 1)) { '>' } else { ' ' }
    $required = if ($item['Required']) { '（必选）' } else { '' }
    return ("   {0} {1} {2}. {3}{4}" -f $cursor, $mark, $Index, $item['Label'], $required)
}

function Show-ArtifactMenu {
    param(
        $Selected,
        [int]$ActiveIndex = -1
    )

    $keys = @($script:ArtifactCatalog.Keys)
    for ($index = 0; $index -lt $keys.Count; $index++) {
        $key = $keys[$index]
        $item = $script:ArtifactCatalog[$key]
        Write-Host (Get-ArtifactMenuLine -Key $key -Index ($index + 1) -Selected $Selected -ActiveIndex $ActiveIndex) -ForegroundColor White
        Write-Host ("        " + $item['Description']) -ForegroundColor DarkGray
    }
}

function Read-ArtifactSelection {
    param($Selected)

    Assert-InteractiveHost
    $keys = @($script:ArtifactCatalog.Keys)
    $current = @($Selected)
    $activeIndex = 0

    Write-Host ''
    Write-Info '勾选需要放入发布包的产物。使用 ↑/↓ 移动，空格勾选/取消，Enter 确认。'
    $startRow = [Console]::CursorTop
    Show-ArtifactMenu -Selected $current -ActiveIndex $activeIndex
    $menuEndRow = [Console]::CursorTop

    $lineClearLength = 0
    for ($index = 0; $index -lt $keys.Count; $index++) {
        $lineLength = (Get-ArtifactMenuLine -Key $keys[$index] -Index ($index + 1) -Selected $current -ActiveIndex $activeIndex).Length
        if ($lineLength -gt $lineClearLength) {
            $lineClearLength = $lineLength
        }
    }

    while ($true) {
        $keyInfo = [Console]::ReadKey($true)

        if ($keyInfo.Key -eq [ConsoleKey]::UpArrow -or $keyInfo.Key -eq [ConsoleKey]::DownArrow) {
            $oldIndex = $activeIndex
            if ($keyInfo.Key -eq [ConsoleKey]::UpArrow) {
                $activeIndex = ($activeIndex - 1 + $keys.Count) % $keys.Count
            } else {
                $activeIndex = ($activeIndex + 1) % $keys.Count
            }

            foreach ($index in @($oldIndex, $activeIndex) | Select-Object -Unique) {
                $line = Get-ArtifactMenuLine -Key $keys[$index] -Index ($index + 1) -Selected $current -ActiveIndex $activeIndex
                Write-MenuLine -Row ($startRow + ($index * 2)) -Text $line -ClearLength $lineClearLength
            }
            [Console]::SetCursorPosition(0, $menuEndRow)
            continue
        }

        if ($keyInfo.Key -eq [ConsoleKey]::Spacebar) {
            $key = $keys[$activeIndex]
            if ($key -eq 'exe') {
                Write-Warn '主程序为必选产物，不能取消。'
            } elseif ($current -contains $key) {
                $current = @($current | Where-Object { $_ -ne $key })
            } else {
                $current = @($current + $key)
            }

            $line = Get-ArtifactMenuLine -Key $key -Index ($activeIndex + 1) -Selected $current -ActiveIndex $activeIndex
            Write-MenuLine -Row ($startRow + ($activeIndex * 2)) -Text $line -ClearLength $lineClearLength
            [Console]::SetCursorPosition(0, $menuEndRow)
            continue
        }

        if ($keyInfo.Key -eq [ConsoleKey]::Enter) {
            [Console]::SetCursorPosition(0, $menuEndRow)
            break
        }

        $command = $keyInfo.KeyChar.ToString().ToLowerInvariant()
        if ($command -eq 'r') {
            $current = @($script:DefaultArtifacts)
            Write-Ok '已恢复推荐产物组合。'
            for ($index = 0; $index -lt $keys.Count; $index++) {
                $line = Get-ArtifactMenuLine -Key $keys[$index] -Index ($index + 1) -Selected $current -ActiveIndex $activeIndex
                Write-MenuLine -Row ($startRow + ($index * 2)) -Text $line -ClearLength $lineClearLength
            }
            [Console]::SetCursorPosition(0, $menuEndRow)
            continue
        }

        if ($command -eq 'a') {
            $current = @($keys)
            for ($index = 0; $index -lt $keys.Count; $index++) {
                $line = Get-ArtifactMenuLine -Key $keys[$index] -Index ($index + 1) -Selected $current -ActiveIndex $activeIndex
                Write-MenuLine -Row ($startRow + ($index * 2)) -Text $line -ClearLength $lineClearLength
            }
            [Console]::SetCursorPosition(0, $menuEndRow)
            continue
        }

        if ([char]::IsDigit($keyInfo.KeyChar)) {
            $number = [int]::Parse([string]$keyInfo.KeyChar)
            if ($number -ge 1 -and $number -le $keys.Count) {
                $oldIndex = $activeIndex
                $activeIndex = $number - 1
                foreach ($index in @($oldIndex, $activeIndex) | Select-Object -Unique) {
                    $line = Get-ArtifactMenuLine -Key $keys[$index] -Index ($index + 1) -Selected $current -ActiveIndex $activeIndex
                    Write-MenuLine -Row ($startRow + ($index * 2)) -Text $line -ClearLength $lineClearLength
                }
                [Console]::SetCursorPosition(0, $menuEndRow)
            }
        }
    }

    if (-not ($current -contains 'exe')) {
        $current = @('exe') + $current
    }
    return @($keys | Where-Object { $current -contains $_ })
}

# ===========================================================================
# 向导：高级参数
# ===========================================================================
function Read-AdvancedSettings {
    param($Config)

    if (-not (Read-YesNo -Prompt '是否调整高级参数（目标平台、输出目录、版本号、清理、测试、压缩）?' -Default $false)) {
        return
    }

    $Config.Target = Read-TextInput `
        -Prompt '目标平台（留空表示本机默认目标，例如 x86_64-pc-windows-msvc）' `
        -Default $Config.Target `
        -Validate {
            param($value)
            if ($value -and $value -notmatch '^[A-Za-z0-9_.-]+$') {
                return '目标平台只能包含字母、数字、点、下划线和连字符。'
            }
            return $null
        }

    $Config.OutputRoot = Read-TextInput `
        -Prompt '输出根目录（实际输出到 <目录>\<环境>）' `
        -Default $Config.OutputRoot `
        -Validate {
            param($value)
            if ([string]::IsNullOrWhiteSpace($value)) {
                return '输出目录不能为空。'
            }
            try {
                $full = if ([IO.Path]::IsPathRooted($value)) {
                    [IO.Path]::GetFullPath($value)
                } else {
                    [IO.Path]::GetFullPath([IO.Path]::Combine($script:ProjectRoot, $value))
                }
            } catch {
                return '输出目录格式无效。'
            }
            $trimmed = $full.TrimEnd([char[]]@('\', '/'))
            $rootPath = [IO.Path]::GetPathRoot($full).TrimEnd([char[]]@('\', '/'))
            if ($trimmed -eq $rootPath) {
                return '输出目录不能是磁盘根目录。'
            }
            if ($trimmed -eq $script:ProjectRoot.TrimEnd([char[]]@('\', '/'))) {
                return '输出目录不能是项目根目录。'
            }
            return $null
        }

    $Config.Version = Read-TextInput `
        -Prompt '版本标签（留空则读取 Cargo.toml，仅影响包名与清单）' `
        -Default $Config.Version `
        -Validate {
            param($value)
            if ($value -and $value -notmatch '^[0-9A-Za-z][0-9A-Za-z._-]*$') {
                return '版本标签需以字母或数字开头，只能包含字母、数字、点、下划线和连字符。'
            }
            return $null
        }

    $Config.Clean = Read-YesNo -Prompt '构建前清理 Cargo 缓存（cargo clean，耗时更长）?' -Default $Config.Clean
    $Config.RunTests = Read-YesNo -Prompt '运行测试（cargo test）?' -Default $Config.RunTests
    $Config.Zip = Read-YesNo -Prompt '生成 ZIP 压缩包与 SHA256?' -Default $Config.Zip
    $Config.OpenOutput = Read-YesNo -Prompt '完成后打开输出目录?' -Default $Config.OpenOutput
}

# ===========================================================================
# 配置展示与确认
# ===========================================================================
function Get-CrateVersion {
    $tomlPath = [IO.Path]::Combine($script:ProjectRoot, 'Cargo.toml')
    if (-not (Test-Path -LiteralPath $tomlPath)) {
        return '0.0.0'
    }
    $text = Get-Content -LiteralPath $tomlPath -Raw
    $match = [regex]::Match($text, '(?ms)^\s*\[package\].*?^\s*version\s*=\s*"([^"]+)"')
    if ($match.Success) {
        return $match.Groups[1].Value
    }
    return '0.0.0'
}

function Get-PackageVersion {
    param($Config)
    if (-not [string]::IsNullOrWhiteSpace($Config.Version)) {
        return $Config.Version
    }
    return Get-CrateVersion
}

function Resolve-OutputRoot {
    param([string]$Root)

    if ([string]::IsNullOrWhiteSpace($Root)) {
        throw [PackageError]::new(
            '输出目录不能为空。',
            @('在高级设置中填写相对或绝对路径，例如 dist。'),
            2
        )
    }

    $full = if ([IO.Path]::IsPathRooted($Root)) {
        [IO.Path]::GetFullPath($Root)
    } else {
        [IO.Path]::GetFullPath([IO.Path]::Combine($script:ProjectRoot, $Root))
    }

    $trimmed = $full.TrimEnd([char[]]@('\', '/'))
    $rootPath = [IO.Path]::GetPathRoot($full).TrimEnd([char[]]@('\', '/'))
    $projectRoot = $script:ProjectRoot.TrimEnd([char[]]@('\', '/'))

    if ([string]::IsNullOrEmpty($trimmed) -or $trimmed -eq $rootPath) {
        throw [PackageError]::new(
            "输出目录不能是磁盘根目录：$full",
            @('请使用 dist 或 dist/prod 之类的子目录。'),
            2
        )
    }
    if ($trimmed -eq $projectRoot) {
        throw [PackageError]::new(
            '输出目录不能是项目根目录，以免覆盖源码。',
            @('请使用 dist 或自定义子目录。'),
            2
        )
    }
    return $full
}

function Get-ArtifactLabels {
    param($Keys)
    $labels = @()
    foreach ($key in $Keys) {
        if ($script:ArtifactCatalog.Contains($key)) {
            $labels += $script:ArtifactCatalog[$key]['Label']
        }
    }
    return $labels
}

function Assert-Configuration {
    param($Config)

    # 允许用 host/default 表示“使用本机默认目标”。
    if ($Config.Target -eq 'host' -or $Config.Target -eq 'default' -or $Config.Target -eq '本机') {
        $Config.Target = ''
    }
    if (-not [string]::IsNullOrWhiteSpace($Config.Target) -and $Config.Target -notmatch '^[A-Za-z0-9_.-]+$') {
        throw [PackageError]::new(
            ("目标平台格式无效：{0}" -f $Config.Target),
            @('示例：x86_64-pc-windows-msvc', '留空或填写 host 表示使用本机默认目标。'),
            2
        )
    }
    if (-not [string]::IsNullOrWhiteSpace($Config.Version) -and $Config.Version -notmatch '^[0-9A-Za-z][0-9A-Za-z._-]*$') {
        throw [PackageError]::new(
            ("版本标签格式无效：{0}" -f $Config.Version),
            @('版本标签需以字母或数字开头，只能包含字母、数字、点、下划线和连字符。'),
            2
        )
    }
    if (-not ($Config.Artifacts -contains 'exe')) {
        throw [PackageError]::new(
            '打包产物必须包含主程序 tcp-forwarder.exe。',
            @('在产物选择中重新勾选主程序。'),
            2
        )
    }
    [void](Resolve-OutputRoot $Config.OutputRoot)
}

function Show-Configuration {
    param($Config)

    Assert-Configuration -Config $Config

    $preset = $script:EnvironmentPresets[$Config.Environment]
    $version = Get-PackageVersion $Config
    $outputRoot = Resolve-OutputRoot $Config.OutputRoot
    $environmentDirectory = [IO.Path]::Combine($outputRoot, $Config.Environment)
    $targetText = if ([string]::IsNullOrWhiteSpace($Config.Target)) { '本机默认目标' } else { $Config.Target }
    $lockedText = if ($preset['Locked']) { '，--locked' } else { '' }
    $yesNo = { param($value) if ($value) { '是' } else { '否' } }

    Write-Host ''
    Write-Host '  配置摘要' -ForegroundColor White
    Write-Host ('  ' + ('-' * 68)) -ForegroundColor DarkGray
    Write-Host ("    环境        : {0} ({1})" -f $preset['Label'], $Config.Environment)
    Write-Host ("    构建配置    : {0}{1}" -f $preset['BuildProfile'], $lockedText)
    Write-Host ("    目标平台    : {0}" -f $targetText)
    Write-Host ("    运行测试    : {0}" -f (& $yesNo $Config.RunTests))
    Write-Host ("    清理缓存    : {0}" -f (& $yesNo $Config.Clean))
    Write-Host ("    压缩归档    : {0}" -f (& $yesNo $Config.Zip))
    Write-Host ("    版本标签    : {0}" -f $version)
    Write-Host ("    输出目录    : {0}" -f $environmentDirectory)
    Write-Host ("    产物        : {0}" -f ((Get-ArtifactLabels $Config.Artifacts) -join '、'))
}

# ===========================================================================
# 预检查
# ===========================================================================
function Test-Prerequisites {
    Write-Info '检查构建工具链...'

    $missing = @()
    foreach ($tool in @('cargo', 'rustc')) {
        if (-not (Get-Command $tool -ErrorAction SilentlyContinue)) {
            $missing += $tool
        }
    }
    if ($missing.Count -gt 0) {
        throw [PackageError]::new(
            ("未找到必要工具：{0}" -f ($missing -join '、')),
            @(
                '安装 Rust 工具链：https://rustup.rs',
                '安装后重新打开终端，确认 cargo --version 与 rustc --version 可用。'
            ),
            2
        )
    }

    $cargoVersion = (& cargo --version 2>&1 | Select-Object -First 1)
    $rustcVersion = (& rustc --version 2>&1 | Select-Object -First 1)
    Write-Ok ([string]$cargoVersion)
    Write-Ok ([string]$rustcVersion)

    $requiredFiles = @(
        @{ Path = 'Cargo.toml'; Hint = '确认脚本位于项目根目录。' },
        @{ Path = 'build.rs'; Hint = '缺少 build.rs，Slint UI 与 Windows 资源无法编译。' },
        @{ Path = 'ui\main.slint'; Hint = '缺少 Slint UI 文件，请恢复 ui 目录。' },
        @{ Path = 'ui\rule-dialog.slint'; Hint = '缺少 Slint 对话框文件，请恢复 ui 目录。' },
        @{ Path = 'assets\tcp-forwarder.ico'; Hint = '构建脚本需要内嵌图标 assets/tcp-forwarder.ico。' }
    )

    foreach ($item in $requiredFiles) {
        $fullPath = [IO.Path]::Combine($script:ProjectRoot, $item['Path'])
        if (-not (Test-Path -LiteralPath $fullPath)) {
            throw [PackageError]::new(
                ("缺少项目文件：{0}" -f $item['Path']),
                @($item['Hint']),
                2
            )
        }
    }
    Write-Ok '项目文件检查通过'
}

function Get-RustHostTriple {
    $hostLine = & rustc -vV 2>$null | Select-String -Pattern '^host:\s*(.+)$' | Select-Object -First 1
    if ($hostLine) {
        return $hostLine.Matches[0].Groups[1].Value.Trim()
    }
    return ''
}

function Test-TargetInstalled {
    param([string]$Triple)

    if ([string]::IsNullOrWhiteSpace($Triple)) {
        Write-Info '未指定目标平台，使用本机默认目标。'
        return
    }

    $hostTriple = Get-RustHostTriple

    if ($Triple -eq $hostTriple) {
        Write-Ok ("目标平台与主机一致：{0}" -f $Triple)
        return
    }

    if (-not (Get-Command rustup -ErrorAction SilentlyContinue)) {
        Write-Warn ("目标平台 {0} 与主机不同，且未找到 rustup，无法自动确认是否已安装。" -f $Triple)
        return
    }

    $installed = @(& rustup target list --installed 2>$null)
    if ($installed -contains $Triple) {
        Write-Ok ("目标平台已安装：{0}" -f $Triple)
    } else {
        throw [PackageError]::new(
            ("未安装 Rust 目标平台：{0}" -f $Triple),
            @(
                ("执行：rustup target add {0}" -f $Triple),
                '安装完成后重新运行本脚本。'
            ),
            2
        )
    }
}

function Find-VisualStudioInstallation {
    $vswhereCandidates = New-Object System.Collections.Generic.List[string]
    $vswhereCommand = Get-Command vswhere.exe -ErrorAction SilentlyContinue
    if ($vswhereCommand) {
        [void]$vswhereCandidates.Add($vswhereCommand.Source)
    }
    foreach ($path in @(
            'C:\Program Files (x86)\Microsoft Visual Studio\Installer\vswhere.exe',
            'C:\Program Files\Microsoft Visual Studio\Installer\vswhere.exe'
        )) {
        if ((Test-Path -LiteralPath $path) -and -not ($vswhereCandidates -contains $path)) {
            [void]$vswhereCandidates.Add($path)
        }
    }

    foreach ($candidate in $vswhereCandidates) {
        $installPath = @(& $candidate -latest -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath 2>$null) |
            Select-Object -First 1
        if ($installPath) {
            return ([string]$installPath).Trim()
        }
    }
    return $null
}

function Get-VisualStudioDeveloperCommand {
    param([Parameter(Mandatory)][string]$InstallationPath)

    foreach ($path in @(
            [IO.Path]::Combine($InstallationPath, 'Common7\Tools\VsDevCmd.bat'),
            [IO.Path]::Combine($InstallationPath, 'VC\Auxiliary\Build\vcvars64.bat')
        )) {
        if (Test-Path -LiteralPath $path) {
            return $path
        }
    }
    return $null
}

function Import-MsvcEnvironment {
    param([Parameter(Mandatory)][string]$DeveloperCommand)

    $commandName = [IO.Path]::GetFileName($DeveloperCommand)
    $commandLine = if ($commandName -ieq 'VsDevCmd.bat') {
        ('call "{0}" -arch=x64 -host_arch=x64 >nul && set' -f $DeveloperCommand)
    } else {
        ('call "{0}" >nul && set' -f $DeveloperCommand)
    }

    $environmentLines = @(& cmd.exe /d /s /c $commandLine 2>$null)
    if ($LASTEXITCODE -ne 0) {
        return $false
    }

    $variablesToImport = @('PATH', 'INCLUDE', 'LIB', 'LIBPATH')
    foreach ($line in $environmentLines) {
        if ($line -notmatch '^([^=]+)=(.*)$') {
            continue
        }
        $name = $Matches[1]
        if ($variablesToImport -notcontains $name) {
            continue
        }
        [Environment]::SetEnvironmentVariable($name, $Matches[2], 'Process')
        switch ($name) {
            'PATH'    { $env:PATH = $Matches[2] }
            'INCLUDE' { $env:INCLUDE = $Matches[2] }
            'LIB'     { $env:LIB = $Matches[2] }
            'LIBPATH' { $env:LIBPATH = $Matches[2] }
        }
    }

    return $null -ne (Get-Command link.exe -ErrorAction SilentlyContinue)
}

function Test-MsvcToolchain {
    param([string]$Triple)

    if ([string]::IsNullOrWhiteSpace($Triple)) {
        $Triple = Get-RustHostTriple
    }
    if ($Triple -notmatch '-msvc$') {
        return
    }

    # 已显式配置自定义链接器时，不阻塞打包流程。
    if ($env:RUSTFLAGS -match 'linker' -or $env:CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_LINKER) {
        Write-Warn '检测到自定义链接器配置，跳过 MSVC 工具链检查。'
        return
    }
    foreach ($cargoConfig in @(
            [IO.Path]::Combine($script:ProjectRoot, '.cargo\config.toml'),
            [IO.Path]::Combine($HOME, '.cargo\config.toml')
        )) {
        if ((Test-Path -LiteralPath $cargoConfig) -and ((Get-Content -LiteralPath $cargoConfig -Raw) -match 'linker\s*=')) {
            Write-Warn '检测到 .cargo/config.toml 中的自定义链接器，跳过 MSVC 工具链检查。'
            return
        }
    }

    if (Get-Command link.exe -ErrorAction SilentlyContinue) {
        Write-Ok '检测到 MSVC 链接器 link.exe'
        return
    }

    $installPath = Find-VisualStudioInstallation
    if ($installPath) {
        $developerCommand = Get-VisualStudioDeveloperCommand -InstallationPath $installPath
        if ($developerCommand -and (Import-MsvcEnvironment -DeveloperCommand $developerCommand)) {
            Write-Ok ("已加载 MSVC C++ 工具链：{0}" -f $installPath)
            return
        }
    }

    throw [PackageError]::new(
        '当前终端未检测到可用的 MSVC C++ 工具链（缺少 link.exe）。',
        @(
            '如果已安装 Visual Studio，请从“Developer PowerShell for VS 2022”或“x64 Native Tools Command Prompt for VS 2022”重新打开终端后重试。',
            '也可打开 Visual Studio Installer，选择“修改”，勾选“使用 C++ 的桌面开发”（至少包含 MSVC x64/x86 生成工具与 Windows SDK）后安装。',
            '安装完成后先执行 cargo build 验证链接正常，再重新运行本脚本。',
            '如果已使用 rust-lld 等自定义链接器，请通过 RUSTFLAGS 或 .cargo/config.toml 配置后重试。'
        ),
        2
    )
}

function Test-RunningInstance {
    $processes = Get-Process -Name $script:ProductName -ErrorAction SilentlyContinue
    if ($processes) {
        Write-Warn '检测到 tcp-forwarder.exe 正在运行，复制或覆盖文件可能失败。'
        $script:Warnings.Add('构建期间 tcp-forwarder.exe 正在运行；若复制失败，请先退出程序。')
    }
}

# ===========================================================================
# 执行原生命令
# ===========================================================================
function Invoke-Native {
    param(
        [Parameter(Mandatory)][string]$FilePath,
        [string[]]$ArgumentList = @(),
        [Parameter(Mandatory)][string]$Purpose,
        [string[]]$Suggestions = @(),
        [int]$Code = 3
    )

    Write-Info ("执行：" + $FilePath + ' ' + ($ArgumentList -join ' '))
    $stopwatch = [System.Diagnostics.Stopwatch]::StartNew()

    $writer = $null
    if ($script:NativeLogPath) {
        try {
            $writer = New-Object System.IO.StreamWriter($script:NativeLogPath, $true, $script:Utf8NoBom)
            $writer.AutoFlush = $true
        } catch {
            Write-Warn ("无法写入编译日志：{0}" -f $_.Exception.Message)
            $writer = $null
        }
    }

    $detectedLinkerMissing = $false
    $detectedLockOutdated = $false
    $previousErrorActionPreference = $ErrorActionPreference
    try {
        # Cargo 将编译进度和部分诊断写入 stderr；不能在全局 Stop 下把正常输出当异常终止。
        $ErrorActionPreference = 'Continue'
        & $FilePath @ArgumentList 2>&1 | ForEach-Object {
            $line = if ($_ -is [System.Management.Automation.ErrorRecord]) {
                $_.Exception.Message
            } else {
                [string]$_
            }
            $line = $line.TrimEnd([char[]]@("`r", "`n"))

            if ($writer) {
                $writer.WriteLine($line)
            }
            Write-Host $line

            if ($line -match 'link\.exe.*not found|LNK1104.*link\.exe') {
                $detectedLinkerMissing = $true
            }
            if ($line -match '--locked.*needs to be updated|needs to be updated.*--locked') {
                $detectedLockOutdated = $true
            }
        }
        $exit = $LASTEXITCODE
    } finally {
        $ErrorActionPreference = $previousErrorActionPreference
        if ($writer) {
            $writer.Dispose()
        }
    }
    $stopwatch.Stop()

    if ($exit -ne 0) {
        $effectiveSuggestions = New-Object System.Collections.Generic.List[string]
        foreach ($suggestion in $Suggestions) {
            $effectiveSuggestions.Add($suggestion)
        }

        if ($detectedLinkerMissing) {
            $hasLinkerHint = $false
            foreach ($suggestion in $effectiveSuggestions) {
                if ($suggestion -match 'link\.exe|使用 C\+\+ 的桌面开发') {
                    $hasLinkerHint = $true
                    break
                }
            }
            if (-not $hasLinkerHint) {
                $effectiveSuggestions.Insert(0, '未找到 MSVC 链接器 link.exe：请安装 Visual Studio 的“使用 C++ 的桌面开发”工作负载（含 MSVC x64/x86 生成工具和 Windows SDK）。')
            }
        }

        if ($detectedLockOutdated) {
            $hasLockHint = $false
            foreach ($suggestion in $effectiveSuggestions) {
                if ($suggestion -match 'Cargo\.lock') {
                    $hasLockHint = $true
                    break
                }
            }
            if (-not $hasLockHint) {
                $effectiveSuggestions.Insert(0, 'Cargo.lock 与 Cargo.toml 不一致：请运行 cargo update 更新并提交 Cargo.lock。')
            }
        }

        if ($script:NativeLogPath) {
            $effectiveSuggestions.Add(("完整编译输出：{0}" -f $script:NativeLogPath))
        }

        throw [PackageError]::new(
            ("{0} 失败（{1} 退出码 {2}）。" -f $Purpose, $FilePath, $exit),
            $effectiveSuggestions.ToArray(),
            $Code
        )
    }

    Write-Ok ("{0} 完成（{1:N1} 秒）" -f $Purpose, $stopwatch.Elapsed.TotalSeconds)
}

# ===========================================================================
# 路径与构建信息
# ===========================================================================
function Get-BuildOutputDirectory {
    param($Config)

    $preset = $script:EnvironmentPresets[$Config.Environment]
    $profileDirectory = if ($preset['BuildProfile'] -eq 'dev') { 'debug' } else { 'release' }

    $segments = New-Object System.Collections.Generic.List[string]
    $segments.Add($script:ProjectRoot)
    $segments.Add('target')
    if (-not [string]::IsNullOrWhiteSpace($Config.Target)) {
        $segments.Add($Config.Target)
    }
    $segments.Add($profileDirectory)

    return [IO.Path]::Combine($segments.ToArray())
}

function Get-GitInfo {
    $info = @{ Commit = 'unknown'; Dirty = $false }
    if (-not (Get-Command git -ErrorAction SilentlyContinue)) {
        return $info
    }

    try {
        $commit = & git -C $script:ProjectRoot rev-parse --short HEAD 2>$null
        if ($LASTEXITCODE -eq 0 -and $commit) {
            $info['Commit'] = ([string]($commit | Select-Object -First 1)).Trim()
        }
        $status = & git -C $script:ProjectRoot status --porcelain 2>$null
        if ($status) {
            $info['Dirty'] = $true
        }
    } catch {
        # Git 信息仅用于清单，失败不影响打包。
    }
    return $info
}

function Format-FileSize {
    param([long]$Length)

    if ($Length -ge 1GB) { return ('{0:N2} GB' -f ($Length / 1GB)) }
    if ($Length -ge 1MB) { return ('{0:N2} MB' -f ($Length / 1MB)) }
    if ($Length -ge 1KB) { return ('{0:N1} KB' -f ($Length / 1KB)) }
    return ("$Length B")
}

# ===========================================================================
# 整理产物
# ===========================================================================
function New-StagePackage {
    param(
        $Config,
        [string]$BuildDirectory,
        [string]$StageDirectory,
        [string]$PackageVersion,
        [string]$PackageFileName
    )

    if (Test-Path -LiteralPath $StageDirectory) {
        Write-Info ("输出目录已存在，将覆盖：{0}" -f $StageDirectory)
        Remove-Item -LiteralPath $StageDirectory -Recurse -Force
    }
    New-Item -ItemType Directory -Path $StageDirectory -Force | Out-Null
    Write-Ok ("已创建输出目录：{0}" -f $StageDirectory)

    if ($Config.Artifacts -contains 'exe') {
        $exeSource = [IO.Path]::Combine($BuildDirectory, 'tcp-forwarder.exe')
        if (-not (Test-Path -LiteralPath $exeSource)) {
            throw [PackageError]::new(
                ("构建完成但未找到可执行文件：{0}" -f $exeSource),
                @(
                    '确认 Cargo.toml 中 [package] name 与脚本中的产物名一致。',
                    '单独执行 cargo build 查看完整输出以定位问题。'
                ),
                4
            )
        }

        try {
            Copy-Item -LiteralPath $exeSource -Destination ([IO.Path]::Combine($StageDirectory, 'tcp-forwarder.exe')) -Force
        } catch {
            throw [PackageError]::new(
                ("复制主程序失败：{0}" -f $_.Exception.Message),
                @(
                    '关闭正在运行的 tcp-forwarder.exe 后重试。',
                    '检查输出目录写权限，以及杀毒软件是否锁定文件。'
                ),
                4
            )
        }
        Write-Ok '已复制主程序 tcp-forwarder.exe'

        $pdbSource = [IO.Path]::Combine($BuildDirectory, 'tcp_forwarder.pdb')
        if ($Config.Environment -ne 'prod' -and (Test-Path -LiteralPath $pdbSource)) {
            Copy-Item -LiteralPath $pdbSource -Destination ([IO.Path]::Combine($StageDirectory, 'tcp_forwarder.pdb')) -Force
            Write-Detail '已附带调试符号 tcp_forwarder.pdb'
        }
    }

    if ($Config.Artifacts -contains 'config') {
        $defaultConfig = [ordered]@{
            version = 1
            rules   = @()
        }
        $json = $defaultConfig | ConvertTo-Json -Depth 5
        [IO.File]::WriteAllText(
            [IO.Path]::Combine($StageDirectory, 'config.json'),
            $json + [Environment]::NewLine,
            $script:Utf8NoBom
        )
        Write-Ok '已生成默认配置文件 config.json'
    }

    if ($Config.Artifacts -contains 'readme') {
        $readmeSource = [IO.Path]::Combine($script:ProjectRoot, 'README.md')
        if (Test-Path -LiteralPath $readmeSource) {
            Copy-Item -LiteralPath $readmeSource -Destination ([IO.Path]::Combine($StageDirectory, 'README.md')) -Force
            Write-Ok '已复制使用说明 README.md'
        } else {
            Write-Warn '项目根目录缺少 README.md，已跳过。'
            $script:Warnings.Add('未找到 README.md，发布包中不包含使用说明。')
        }
    }

    if ($Config.Artifacts -contains 'icon') {
        $iconSource = [IO.Path]::Combine($script:ProjectRoot, 'assets\tcp-forwarder.ico')
        if (Test-Path -LiteralPath $iconSource) {
            $iconDirectory = [IO.Path]::Combine($StageDirectory, 'assets')
            New-Item -ItemType Directory -Path $iconDirectory -Force | Out-Null
            Copy-Item -LiteralPath $iconSource -Destination ([IO.Path]::Combine($iconDirectory, 'tcp-forwarder.ico')) -Force
            Write-Ok '已复制应用图标 assets/tcp-forwarder.ico'
        } else {
            Write-Warn '缺少 assets\tcp-forwarder.ico，已跳过。'
            $script:Warnings.Add('未找到 assets/tcp-forwarder.ico，发布包中不包含图标文件。')
        }
    }

    if ($Config.Artifacts -contains 'logs') {
        $logsDirectory = [IO.Path]::Combine($StageDirectory, 'logs')
        New-Item -ItemType Directory -Path $logsDirectory -Force | Out-Null
        [IO.File]::WriteAllText(
            [IO.Path]::Combine($logsDirectory, 'README.txt'),
            "程序运行日志会写入此目录（tcp-forwarder.log）。" + [Environment]::NewLine,
            $script:Utf8NoBom
        )
        Write-Ok '已创建日志目录 logs/'
    }

    $git = Get-GitInfo
    $buildInfo = [ordered]@{
        product      = $script:ProductName
        version      = $PackageVersion
        environment  = $Config.Environment
        buildProfile = $script:EnvironmentPresets[$Config.Environment]['BuildProfile']
        target       = if ([string]::IsNullOrWhiteSpace($Config.Target)) { 'host-default' } else { $Config.Target }
        builtAt      = (Get-Date).ToUniversalTime().ToString('yyyy-MM-ddTHH:mm:ssZ')
        gitCommit    = $git['Commit']
        gitDirty     = $git['Dirty']
        artifacts    = @($Config.Artifacts)
        packageFile  = if ($PackageFileName) { $PackageFileName } else { $null }
    }
    $buildInfoJson = $buildInfo | ConvertTo-Json -Depth 5
    [IO.File]::WriteAllText(
        [IO.Path]::Combine($StageDirectory, 'build-info.json'),
        $buildInfoJson + [Environment]::NewLine,
        $script:Utf8NoBom
    )
    Write-Ok '已写入构建清单 build-info.json'
}

function New-ZipArchive {
    param(
        [Parameter(Mandatory)][string]$StageDirectory,
        [Parameter(Mandatory)][string]$ZipPath
    )

    if (Test-Path -LiteralPath $ZipPath) {
        Remove-Item -LiteralPath $ZipPath -Force
    }

    try {
        Compress-Archive -Path ([IO.Path]::Combine($StageDirectory, '*')) -DestinationPath $ZipPath -CompressionLevel Optimal -Force
    } catch {
        throw [PackageError]::new(
            ("生成 ZIP 失败：{0}" -f $_.Exception.Message),
            @(
                '检查输出目录写权限和剩余磁盘空间。',
                '关闭可能占用输出文件的程序后重试。'
            ),
            4
        )
    }

    $hash = (Get-FileHash -LiteralPath $ZipPath -Algorithm SHA256).Hash
    $shaLine = ("{0}  {1}" -f $hash, [IO.Path]::GetFileName($ZipPath)) + [Environment]::NewLine
    [IO.File]::WriteAllText($ZipPath + '.sha256', $shaLine, $script:Utf8NoBom)
    return $hash
}

# ===========================================================================
# 结果摘要
# ===========================================================================
function Show-Result {
    param(
        $Config,
        [string]$EnvironmentDirectory,
        [string]$StageDirectory,
        [string]$LogPath,
        [string]$CargoLogPath,
        [string]$PackageVersion,
        [double]$ElapsedSeconds,
        [string]$ZipPath,
        [string]$Hash
    )

    $preset = $script:EnvironmentPresets[$Config.Environment]

    Write-Host ''
    Write-Host ('  ' + ('=' * 68)) -ForegroundColor Green
    Write-Host '   打包成功' -ForegroundColor Green
    Write-Host ('  ' + ('=' * 68)) -ForegroundColor Green
    Write-Host ("    环境        : {0} ({1})" -f $preset['Label'], $Config.Environment)
    Write-Host ("    版本        : {0}" -f $PackageVersion)
    Write-Host ("    目标平台    : {0}" -f $(if ([string]::IsNullOrWhiteSpace($Config.Target)) { '本机默认目标' } else { $Config.Target }))
    Write-Host ("    总用时      : {0:N1} 秒" -f $ElapsedSeconds)
    Write-Host ("    输出目录    : {0}" -f $EnvironmentDirectory)

    $exePath = [IO.Path]::Combine($StageDirectory, 'tcp-forwarder.exe')
    if (Test-Path -LiteralPath $exePath) {
        $exeItem = Get-Item -LiteralPath $exePath
        Write-Host ("    主程序      : {0} ({1})" -f $exePath, (Format-FileSize $exeItem.Length))
    }

    if (-not [string]::IsNullOrWhiteSpace($ZipPath) -and (Test-Path -LiteralPath $ZipPath)) {
        $zipItem = Get-Item -LiteralPath $ZipPath
        Write-Host ("    压缩包      : {0} ({1})" -f $ZipPath, (Format-FileSize $zipItem.Length))
    }
    if (-not [string]::IsNullOrWhiteSpace($Hash)) {
        Write-Host ("    SHA256      : {0}" -f $Hash)
    }

    Write-Host ("    构建日志    : {0}" -f $LogPath)
    if (-not [string]::IsNullOrWhiteSpace($CargoLogPath) -and (Test-Path -LiteralPath $CargoLogPath)) {
        Write-Host ("    编译输出    : {0}" -f $CargoLogPath)
    }

    if ($script:Warnings.Count -gt 0) {
        Write-Host ''
        Write-Warn '注意事项'
        foreach ($warning in $script:Warnings) {
            Write-Host ("    - " + $warning) -ForegroundColor Yellow
        }
    }
    Write-Host ''
}

# ===========================================================================
# 错误建议
# ===========================================================================
function Get-GenericSuggestions {
    param([string]$Message)

    $suggestions = @()
    if ($Message -match 'running scripts is disabled|ExecutionPolicy') {
        $suggestions += '当前系统禁止运行脚本，请使用 package.cmd，或临时执行：Set-ExecutionPolicy -Scope Process Bypass'
    }
    if ($Message -match 'link\.exe|LINK : fatal|MSVC|Visual Studio') {
        $suggestions += '缺少 MSVC 链接器，请安装 Visual Studio Build Tools 的“使用 C++ 的桌面开发”工作负载。'
    }
    if ($Message -match 'could not compile|error\[') {
        $suggestions += '先查看上方 cargo 错误输出定位具体代码问题；必要时单独执行 cargo build 复现。'
    }
    if ($Message -match 'Access.*denied|being used by another process|拒绝访问|另一个进程') {
        $suggestions += '关闭正在运行的 tcp-forwarder.exe，并检查输出目录权限、杀毒软件拦截。'
    }
    if ($Message -match 'test result: FAILED|test failed|测试失败') {
        $suggestions += '先运行 cargo test 查看失败用例；不要用 -SkipTests 掩盖生产问题。'
    }
    if ($Message -match 'failed to download|network|timed out|连接超时') {
        $suggestions += '检查网络与 Cargo 镜像配置，然后重试；离线环境可使用 cargo build --offline。'
    }
    if ($suggestions.Count -eq 0) {
        $suggestions += '查看上方完整输出与构建日志，确认具体失败步骤。'
        $suggestions += '如需跳过部分步骤，可使用 -SkipTests 或 -NoZip 缩小问题范围。'
    }
    return $suggestions
}

# ===========================================================================
# 交互式向导
# ===========================================================================
function Invoke-Wizard {
    param($Config)

    Assert-InteractiveHost

    Write-StepHeader -Index 1 -Total 4 -Title '选择打包环境'
    $environmentChoice = Read-EnvironmentChoice -Current $Config.Environment
    if ($environmentChoice -ne $Config.Environment) {
        $Config.Environment = $environmentChoice
        $preset = $script:EnvironmentPresets[$Config.Environment]
        if ($null -eq $script:RunTestsOverride) {
            $Config.RunTests = $preset['RunTests']
        }
        if ($null -eq $script:ZipOverride) {
            $Config.Zip = $preset['Zip']
        }
        Write-Ok ("已选择环境：{0} ({1})" -f $preset['Label'], $Config.Environment)
    }

    Write-StepHeader -Index 2 -Total 4 -Title '选择打包产物'
    $Config.Artifacts = Read-ArtifactSelection -Selected $Config.Artifacts
    Write-Ok ("已选择产物：{0}" -f ((Get-ArtifactLabels $Config.Artifacts) -join '、'))

    Write-StepHeader -Index 3 -Total 4 -Title '调整关键参数'
    Read-AdvancedSettings -Config $Config

    Write-StepHeader -Index 4 -Total 4 -Title '确认并开始'
    Show-Configuration -Config $Config
    if (-not (Read-YesNo -Prompt '以上配置是否正确？开始打包' -Default $true)) {
        throw [PackageError]::new('已取消打包。', @(), 0)
    }
}

# ===========================================================================
# 打包主流程
# ===========================================================================
function Invoke-PackageBuild {
    param($Config)

    $preset = $script:EnvironmentPresets[$Config.Environment]
    $outputRoot = Resolve-OutputRoot $Config.OutputRoot
    $environmentDirectory = [IO.Path]::Combine($outputRoot, $Config.Environment)
    $stageDirectory = [IO.Path]::Combine($environmentDirectory, 'tcp-forwarder-windows-x64')
    $packageVersion = Get-PackageVersion $Config
    $stamp = Get-Date -Format 'yyyyMMdd-HHmmss'
    $zipBaseName = '{0}-{1}-{2}' -f 'tcp-forwarder-windows-x64', $packageVersion, $stamp
    $zipPath = [IO.Path]::Combine($environmentDirectory, $zipBaseName + '.zip')

    if (-not (Test-Path -LiteralPath $environmentDirectory)) {
        New-Item -ItemType Directory -Path $environmentDirectory -Force | Out-Null
    }

    $script:LogPath = [IO.Path]::Combine($environmentDirectory, "package-$stamp.log")
    $script:NativeLogPath = [IO.Path]::Combine($environmentDirectory, "cargo-$stamp.log")
    try {
        Start-Transcript -Path $script:LogPath -Force | Out-Null
        $script:TranscriptStarted = $true
    } catch {
        $script:TranscriptStarted = $false
        Write-Warn ("无法写入构建日志：{0}" -f $_.Exception.Message)
    }

    $stopwatch = [System.Diagnostics.Stopwatch]::StartNew()

    Write-Phase -Index 1 -Total 6 -Title '检查构建环境' -Percent 5
    Test-TargetInstalled -Triple $Config.Target
    Test-MsvcToolchain -Triple $Config.Target
    Test-RunningInstance

    $manifestPath = [IO.Path]::Combine($script:ProjectRoot, 'Cargo.toml')

    Write-Phase -Index 2 -Total 6 -Title '运行测试' -Percent 22
    if ($Config.RunTests) {
        $testArguments = @('test', '--manifest-path', $manifestPath)
        if ($preset['BuildProfile'] -eq 'release') {
            $testArguments += '--release'
        }
        if (-not [string]::IsNullOrWhiteSpace($Config.Target)) {
            $testArguments += @('--target', $Config.Target)
        }
        if ($preset['Locked']) {
            $testArguments += '--locked'
        }
        Invoke-Native `
            -FilePath 'cargo' `
            -ArgumentList $testArguments `
            -Purpose '测试' `
            -Suggestions @(
                '先单独运行 cargo test 查看第一条 error；若为编译或链接错误，按构建问题处理。',
                '如果错误包含 link.exe not found，请安装 Visual Studio 的“使用 C++ 的桌面开发”工作负载。',
                '确认测试不依赖本机特定端口或已运行的服务。',
                '如提示 Cargo.lock 需要更新，先运行 cargo update 并提交 Cargo.lock。',
                '生产发布不建议使用 -SkipTests。'
            ) `
            -Code 3
    } else {
        Write-Info '已跳过测试（可在高级设置中开启）。'
    }

    Write-Phase -Index 3 -Total 6 -Title '编译构建' -Percent 42
    if ($Config.Clean) {
        Invoke-Native `
            -FilePath 'cargo' `
            -ArgumentList @('clean', '--manifest-path', $manifestPath) `
            -Purpose '清理构建缓存' `
            -Suggestions @('如果清理失败，请检查 target 目录是否被正在运行的进程占用。') `
            -Code 3
    }

    $buildArguments = @('build', '--manifest-path', $manifestPath)
    if ($preset['BuildProfile'] -eq 'release') {
        $buildArguments += '--release'
    }
    if (-not [string]::IsNullOrWhiteSpace($Config.Target)) {
        $buildArguments += @('--target', $Config.Target)
    }
    if ($preset['Locked']) {
        $buildArguments += '--locked'
    }

    Invoke-Native `
        -FilePath 'cargo' `
        -ArgumentList $buildArguments `
        -Purpose '编译构建' `
        -Suggestions @(
            '查看上方 cargo 输出中的第一条 error，通常是根因。',
            '如提示 link.exe 缺失，请安装 Visual Studio Build Tools 的 C++ 工作负载。',
            '如提示 Cargo.lock 需要更新，先运行 cargo update 并提交 Cargo.lock。',
            '如依赖下载失败，检查网络或 Cargo 镜像后重试。'
        ) `
        -Code 3

    $buildDirectory = Get-BuildOutputDirectory -Config $Config
    Write-Ok ("构建输出：{0}" -f $buildDirectory)

    Write-Phase -Index 4 -Total 6 -Title '整理发布产物' -Percent 68
    New-StagePackage `
        -Config $Config `
        -BuildDirectory $buildDirectory `
        -StageDirectory $stageDirectory `
        -PackageVersion $packageVersion `
        -PackageFileName $(if ($Config.Zip) { $zipBaseName + '.zip' } else { $null })

    Write-Phase -Index 5 -Total 6 -Title '生成压缩包' -Percent 86
    $hash = $null
    if ($Config.Zip) {
        $hash = New-ZipArchive -StageDirectory $stageDirectory -ZipPath $zipPath
        Write-Ok ("压缩包：{0}" -f $zipPath)
        Write-Detail ("SHA256：{0}" -f $hash)
    } else {
        Write-Info '已跳过 ZIP 压缩，输出目录即为发布目录。'
    }

    $stopwatch.Stop()
    Set-Progress -Percent 100 -Status '完成'
    Write-Phase -Index 6 -Total 6 -Title '打包完成' -Percent 100

    Show-Result `
        -Config $Config `
        -EnvironmentDirectory $environmentDirectory `
        -StageDirectory $stageDirectory `
        -LogPath $script:LogPath `
        -CargoLogPath $script:NativeLogPath `
        -PackageVersion $packageVersion `
        -ElapsedSeconds $stopwatch.Elapsed.TotalSeconds `
        -ZipPath $(if ($Config.Zip) { $zipPath } else { '' }) `
        -Hash $hash

    if ($Config.OpenOutput) {
        try {
            Start-Process -FilePath $environmentDirectory | Out-Null
            Write-Info '已打开输出目录。'
        } catch {
            Write-Warn ("无法自动打开输出目录：{0}" -f $_.Exception.Message)
        }
    }
}

# ===========================================================================
# 主入口
# ===========================================================================
function Invoke-Main {
    Write-Banner
    Test-Prerequisites

    if ($useWizard) {
        Invoke-Wizard -Config $config
    } else {
        Write-Info '非交互模式：使用推荐配置或命令行参数直接打包。'
        Show-Configuration -Config $config
    }

    Invoke-PackageBuild -Config $config
}

$exitCode = 0
try {
    Invoke-Main
} catch {
    $exception = $_.Exception
    if ($exception -isnot [PackageError] -and $exception.InnerException -is [PackageError]) {
        $exception = $exception.InnerException
    }

    $suggestions = @()
    if ($exception -is [PackageError]) {
        $exitCode = $exception.Code
        $suggestions = @($exception.Suggestions)
    } else {
        $exitCode = 1
        $suggestions = @(Get-GenericSuggestions $exception.Message)
    }

    if ($exitCode -eq 0) {
        Write-Warn $exception.Message
    } else {
        Write-Host ''
        Write-Host ('  ' + ('=' * 68)) -ForegroundColor Red
        Write-Host '   打包失败' -ForegroundColor Red
        Write-Host ('  ' + ('=' * 68)) -ForegroundColor Red
        Write-Err $exception.Message

        if ($suggestions.Count -gt 0) {
            Write-Host ''
            Write-Host '  处理建议：' -ForegroundColor Yellow
            foreach ($suggestion in $suggestions) {
                Write-Host ("    - " + $suggestion) -ForegroundColor Yellow
            }
        }
        if ($script:LogPath -and (Test-Path -LiteralPath $script:LogPath)) {
            Write-Info ("构建日志：{0}" -f $script:LogPath)
        }
    }
} finally {
    if ($script:TranscriptStarted) {
        try { Stop-Transcript | Out-Null } catch { }
    }
    try { Write-Progress -Id 1 -Activity 'TCP Forwarder 打包' -Completed } catch { }
}

# 通过 package.cmd 或 pwsh -File 调用时返回真实退出码；
# 在现有终端中直接运行时不关闭会话，仅设置 $LASTEXITCODE。
if ($env:PORT_PROXY_PACKAGE_CHILD -eq '1' -or $script:IsFileInvocation) {
    exit $exitCode
}
$global:LASTEXITCODE = $exitCode
