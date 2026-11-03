#Requires -Version 5.1
<#
.SYNOPSIS
    TCP Forwarder 交互式开发启动脚本。

.DESCRIPTION
    为日常开发提供统一的启动入口，支持四种模式：
      watch  热重载运行：cargo watch -x run，保存文件后自动重编译并重启程序（默认/推荐）；
      check  编译检查监听：cargo watch -x check，只做类型检查，不启动界面，反馈最快；
      test   测试监听：cargo watch -x test，保存文件后自动重跑测试；
      once   单次运行：cargo run，编译并启动一次。

    交互模式（直接运行脚本或 dev.cmd）：选择模式、调整参数、确认后启动。
    非交互模式（-Yes）：使用命令行参数或默认值直接启动。

    启动前会检测并结束残留的 tcp-forwarder 进程，避免可执行文件被占用导致链接失败；
    退出时（包括 Ctrl+C）会清理本次运行残留的程序进程。

.PARAMETER Mode
    启动模式：watch（默认）、check、test、once。

.PARAMETER Clear
    watch 模式下每次运行前清屏（-c），适合只看最新一次编译结果。

.PARAMETER Why
    watch 模式下额外打印触发变更的文件（--why）。

.PARAMETER Target
    目标平台，默认使用本机默认目标（不传 --target，复用 target\debug 增量缓存）；
    如需显式指定（例如 x86_64-pc-windows-msvc），会使用独立的 target\<triple>\debug 目录。

.PARAMETER Clean
    启动前执行 cargo clean（会显著增加首次编译时间）。

.PARAMETER KeepExisting
    不自动结束已在运行的 tcp-forwarder；此时若实例仍占用可执行文件，脚本报错退出。

.PARAMETER Yes
    非交互模式，使用参数或默认值直接启动。

.EXAMPLE
    .\dev.ps1
    交互式选择启动模式并运行。

.EXAMPLE
    .\dev.ps1 -Mode once -Yes
    直接编译并启动一次（不进入监听）。

.EXAMPLE
    .\dev.ps1 -Mode watch -Clear -Why
    热重载模式：每次运行前清屏，并打印触发变更的文件。

.NOTES
    按 Ctrl+C 结束监听并退出；脚本会顺带结束本次拉起的程序进程。
    直接运行 .\dev.ps1 不会关闭当前终端，退出码写入 $LASTEXITCODE。
#>
[CmdletBinding()]
param(
    [ValidateSet('watch', 'check', 'test', 'once')]
    [string]$Mode,

    [switch]$Clear,

    [switch]$Why,

    [string]$Target,

    [switch]$Clean,

    [switch]$KeepExisting,

    [switch]$Yes
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$global:LASTEXITCODE = 0

# ===========================================================================
# 异常：携带处理建议与退出码
# ===========================================================================
class DevError : System.Exception {
    [string[]]$Suggestions
    [int]$Code

    DevError([string]$message, [string[]]$suggestions, [int]$code) : base($message) {
        $this.Suggestions = $suggestions
        $this.Code = $code
    }
}

# ===========================================================================
# 全局状态
# ===========================================================================
$script:ProjectRoot = $PSScriptRoot
if ([string]::IsNullOrWhiteSpace($script:ProjectRoot)) {
    $script:ProjectRoot = (Get-Location).Path
}

$script:ProductName = 'tcp-forwarder'
$script:ManifestPath = [IO.Path]::Combine($script:ProjectRoot, 'Cargo.toml')
$script:RunExit = $null

# 判断是否通过 -File 调用（dev.cmd / pwsh -File），此时需要显式 exit 才能传出退出码。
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

$script:Modes = [ordered]@{
    watch = [ordered]@{
        Label        = '热重载运行'
        Description  = 'cargo watch -x run：保存文件后自动重编译并重启程序，适合日常开发。'
        Exec         = 'run'
        NeedsWatcher = $true
    }
    check = [ordered]@{
        Label        = '编译检查监听'
        Description  = 'cargo watch -x check：只做类型检查，不启动界面，反馈最快。'
        Exec         = 'check'
        NeedsWatcher = $true
    }
    test = [ordered]@{
        Label        = '测试监听'
        Description  = 'cargo watch -x test：保存文件后自动重跑全部测试。'
        Exec         = 'test'
        NeedsWatcher = $true
    }
    once = [ordered]@{
        Label        = '单次运行'
        Description  = 'cargo run：编译并启动一次，退出后不自动重启。'
        Exec         = 'run'
        NeedsWatcher = $false
    }
}

$config = @{
    Mode         = if ($PSBoundParameters.ContainsKey('Mode')) { $Mode } else { 'watch' }
    Clear        = [bool]$Clear
    Why          = [bool]$Why
    # 开发默认不传 --target：与直接 cargo run 共用 target\debug 增量缓存，编译最快。
    Target       = if ($PSBoundParameters.ContainsKey('Target')) { $Target } else { '' }
    Clean        = [bool]$Clean
    KeepExisting = [bool]$KeepExisting
}

$useWizard = -not $Yes

try {
    [Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false)
} catch {
    # 某些宿主不允许修改控制台编码，忽略即可。
}

# ===========================================================================
# 输出辅助
# ===========================================================================
function Write-Banner {
    Write-Host ''
    Write-Host '  ============================================================' -ForegroundColor DarkCyan
    Write-Host '    TCP Forwarder  ·  开发启动' -ForegroundColor Cyan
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

# ===========================================================================
# 交互输入
# ===========================================================================
function Assert-InteractiveHost {
    if ([Console]::IsInputRedirected) {
        throw [DevError]::new(
            '当前会话不支持交互输入（标准输入被重定向）。',
            @(
                '使用非交互模式：.\dev.ps1 -Yes',
                '或指定模式：.\dev.ps1 -Mode once -Yes'
            ),
            2
        )
    }
}

function Clear-InteractiveMenu {
    try {
        [Console]::Clear()
    } catch {
        Clear-Host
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

function Read-TextInput {
    param(
        [Parameter(Mandatory)][string]$Prompt,
        [string]$Default = ''
    )

    $suffix = if ([string]::IsNullOrEmpty($Default)) { '' } else { " [默认: $Default]" }
    $raw = Read-Host ("  " + $Prompt + $suffix)
    if ([string]::IsNullOrWhiteSpace($raw)) {
        return $Default
    }
    return $raw.Trim()
}

function Read-ModeChoice {
    param([string]$Current)

    Assert-InteractiveHost
    $keys = @($script:Modes.Keys)
    $activeIndex = [array]::IndexOf($keys, $Current)
    if ($activeIndex -lt 0) {
        $activeIndex = 0
    }

    while ($true) {
        Clear-InteractiveMenu
        Write-StepHeader -Index 1 -Total 4 -Title '选择启动模式'
        Write-Info '使用 ↑/↓ 移动，Enter 确认；也可按数字键直接选择，按 Q 取消。'

        for ($index = 0; $index -lt $keys.Count; $index++) {
            $key = $keys[$index]
            $item = $script:Modes[$key]
            $marker = if ($index -eq $activeIndex) { '>' } else { ' ' }
            $recommended = if ($key -eq 'watch') { '  [推荐]' } else { '' }
            Write-Host ("   {0} {1}) {2}{3}" -f $marker, ($index + 1), $item['Label'], $recommended) -ForegroundColor White
            Write-Host ("        " + $item['Description']) -ForegroundColor DarkGray
        }

        $keyInfo = [Console]::ReadKey($true)
        if ($keyInfo.Key -eq [ConsoleKey]::UpArrow) {
            $activeIndex = ($activeIndex - 1 + $keys.Count) % $keys.Count
            continue
        }
        if ($keyInfo.Key -eq [ConsoleKey]::DownArrow) {
            $activeIndex = ($activeIndex + 1) % $keys.Count
            continue
        }
        if ($keyInfo.Key -eq [ConsoleKey]::Enter) {
            return $keys[$activeIndex]
        }
        if ($keyInfo.KeyChar -eq 'q' -or $keyInfo.KeyChar -eq 'Q') {
            throw [DevError]::new('已取消启动。', @(), 0)
        }
        if ([char]::IsDigit($keyInfo.KeyChar)) {
            $number = [int]::Parse([string]$keyInfo.KeyChar)
            if ($number -ge 1 -and $number -le $keys.Count) {
                $activeIndex = $number - 1
            }
        }
    }
}

# ===========================================================================
# 参数与命令拼装
# ===========================================================================
function Assert-Configuration {
    # 允许用 host/default/本机 表示“使用本机默认目标”。
    if ($config.Target -eq 'host' -or $config.Target -eq 'default' -or $config.Target -eq '本机') {
        $config.Target = ''
    }
    if (-not [string]::IsNullOrWhiteSpace($config.Target) -and $config.Target -notmatch '^[A-Za-z0-9_.-]+$') {
        throw [DevError]::new(
            ("目标平台格式无效：{0}" -f $config.Target),
            @('示例：x86_64-pc-windows-msvc', '留空或填写 host 表示使用本机默认目标。'),
            2
        )
    }
    if (-not $script:Modes.Contains($config.Mode)) {
        throw [DevError]::new(
            ("未知启动模式：{0}" -f $config.Mode),
            @('可用模式：watch、check、test、once。'),
            2
        )
    }
}

function New-CargoArguments {
    $mode = $script:Modes[$config.Mode]

    if ($config.Mode -eq 'once') {
        $argumentList = @('run')
        if (-not [string]::IsNullOrWhiteSpace($config.Target)) {
            $argumentList += @('--target', $config.Target)
        }
        return , $argumentList
    }

    $argumentList = @('watch')
    if ($config.Clear) { $argumentList += '-c' }
    if ($config.Why) { $argumentList += '--why' }

    $execExpression = [string]$mode['Exec']
    if (-not [string]::IsNullOrWhiteSpace($config.Target)) {
        $execExpression = '{0} --target {1}' -f $execExpression, $config.Target
    }
    $argumentList += @('-x', $execExpression)
    return , $argumentList
}

function Get-CommandText {
    param([string[]]$ArgumentList)
    return ('cargo ' + ($ArgumentList -join ' '))
}

function Show-Configuration {
    Assert-Configuration
    $mode = $script:Modes[$config.Mode]
    $targetText = if ([string]::IsNullOrWhiteSpace($config.Target)) { '本机默认目标' } else { $config.Target }
    $yesNo = { param($value) if ($value) { '是' } else { '否' } }

    Write-Host ''
    Write-Host '  启动摘要' -ForegroundColor White
    Write-Host ('  ' + ('-' * 68)) -ForegroundColor DarkGray
    Write-Host ("    模式        : {0} ({1})" -f $mode['Label'], $config.Mode)
    Write-Host ("    命令        : {0}" -f (Get-CommandText (New-CargoArguments)))
    Write-Host ("    目标平台    : {0}" -f $targetText)
    if ($config.Mode -ne 'once') {
        Write-Host ("    运行前清屏  : {0}" -f (& $yesNo $config.Clear))
        Write-Host ("    显示触发文件: {0}" -f (& $yesNo $config.Why))
    }
    Write-Host ("    先清理缓存  : {0}" -f (& $yesNo $config.Clean))
    Write-Host ''
}

function Read-AdvancedSettings {
    if (-not (Read-YesNo -Prompt '是否调整参数（目标平台、清屏、触发文件、清理缓存）?' -Default $false)) {
        return
    }

    $config.Target = Read-TextInput `
        -Prompt '目标平台（留空或 host 表示本机默认，例如 x86_64-pc-windows-msvc）' `
        -Default $config.Target

    if ($config.Mode -ne 'once') {
        $config.Clear = Read-YesNo -Prompt '每次运行前清屏（-c）?' -Default $config.Clear
        $config.Why = Read-YesNo -Prompt '显示触发变更的文件（--why）?' -Default $config.Why
    }
    $config.Clean = Read-YesNo -Prompt '启动前执行 cargo clean（耗时显著增加）?' -Default $config.Clean
}

# ===========================================================================
# 环境检查
# ===========================================================================
function Test-Prerequisites {
    Write-Info '检查工具链...'

    $missing = @()
    foreach ($tool in @('cargo', 'rustc')) {
        if (-not (Get-Command $tool -ErrorAction SilentlyContinue)) {
            $missing += $tool
        }
    }
    if ($missing.Count -gt 0) {
        throw [DevError]::new(
            ("未找到必要工具：{0}" -f ($missing -join '、')),
            @(
                '安装 Rust 工具链：https://rustup.rs',
                '安装后重新打开终端，确认 cargo --version 与 rustc --version 可用。'
            ),
            2
        )
    }

    Write-Ok ([string](& cargo --version 2>&1 | Select-Object -First 1))
    Write-Ok ([string](& rustc --version 2>&1 | Select-Object -First 1))

    $requiredFiles = @(
        @{ Path = 'Cargo.toml'; Hint = '确认脚本位于项目根目录。' },
        @{ Path = 'build.rs'; Hint = '缺少 build.rs，Slint UI 与 Windows 资源无法编译。' },
        @{ Path = 'ui\main.slint'; Hint = '缺少 Slint UI 文件，请恢复 ui 目录。' },
        @{ Path = 'assets\tcp-forwarder.ico'; Hint = '构建脚本需要内嵌图标 assets/tcp-forwarder.ico。' }
    )

    foreach ($item in $requiredFiles) {
        $fullPath = [IO.Path]::Combine($script:ProjectRoot, $item['Path'])
        if (-not (Test-Path -LiteralPath $fullPath)) {
            throw [DevError]::new(
                ("缺少项目文件：{0}" -f $item['Path']),
                @($item['Hint']),
                2
            )
        }
    }
    Write-Ok '项目文件检查通过'
}

function Test-CargoWatch {
    $probe = & cargo watch --version 2>&1
    if ($LASTEXITCODE -ne 0) {
        throw [DevError]::new(
            '未安装 cargo-watch，无法使用监听模式。',
            @(
                '执行：cargo install cargo-watch',
                '或改用单次运行：.\dev.ps1 -Mode once -Yes'
            ),
            2
        )
    }
    $versionLine = ([string]($probe | Select-Object -First 1)).Trim()
    Write-Ok $versionLine
}

# ===========================================================================
# 运行中实例处理
# ===========================================================================
function Get-InstanceIds {
    @(Get-Process -Name $script:ProductName -ErrorAction SilentlyContinue | ForEach-Object { $_.Id })
}

function Resolve-ExistingInstances {
    # 函数返回空数组时 PowerShell 会折叠成 $null，这里必须用 @() 包住再判断。
    $ids = @(Get-InstanceIds)
    if ($ids.Count -eq 0) {
        return
    }

    Write-Warn ("检测到 {0} 个正在运行的 {1} 进程（PID: {2}）。" -f $ids.Count, $script:ProductName, ($ids -join ', '))
    Write-Detail '运行中的程序会锁住 target 下的 exe，导致重编译链接失败。'

    if ($config.KeepExisting) {
        throw [DevError]::new(
            '已指定 -KeepExisting，但仍有实例占用可执行文件。',
            @('先手动退出程序，或去掉 -KeepExisting 让脚本自动结束它们。'),
            2
        )
    }

    if ($useWizard -and -not (Read-YesNo -Prompt '结束这些进程后继续？' -Default $true)) {
        throw [DevError]::new('已取消启动。', @(), 0)
    }

    foreach ($processId in $ids) {
        Stop-Process -Id $processId -Force -ErrorAction SilentlyContinue
    }
    Start-Sleep -Milliseconds 600
    Write-Ok '已结束旧实例'
}

function Stop-SpawnedInstances {
    param([int[]]$KnownIds)

    $spawned = @(Get-InstanceIds | Where-Object { $KnownIds -notcontains $_ })
    if ($spawned.Count -eq 0) {
        return
    }
    foreach ($processId in $spawned) {
        Stop-Process -Id $processId -Force -ErrorAction SilentlyContinue
    }
    Write-Warn ("已清理本次运行残留的程序进程（PID: {0}）。" -f ($spawned -join ', '))
}

# ===========================================================================
# 执行
# ===========================================================================
function Invoke-Run {
    Assert-Configuration
    Resolve-ExistingInstances

    if ($config.Clean) {
        Write-Info '执行 cargo clean...'
        & cargo clean --manifest-path $script:ManifestPath
        if ($LASTEXITCODE -ne 0) {
            throw [DevError]::new(
                'cargo clean 失败。',
                @('检查 target 目录是否被其他进程占用后重试。'),
                3
            )
        }
        Write-Ok '清理完成'
    }

    $argumentList = New-CargoArguments
    $knownIds = @(Get-InstanceIds)

    Write-Host ''
    Write-Host ('  > ' + (Get-CommandText $argumentList)) -ForegroundColor Cyan
    $hint = switch ($config.Mode) {
        'once' { '关闭程序窗口即退出。' }
        'check' { '保存文件后自动重新检查；按 Ctrl+C 结束监听并退出。' }
        'test' { '保存文件后自动重跑测试；按 Ctrl+C 结束监听并退出。' }
        default { '保存文件后自动重编译并重启；按 Ctrl+C 结束监听并退出。' }
    }
    Write-Detail $hint
    Write-Host ''

    $script:RunExit = $null
    try {
        & cargo @argumentList
        $script:RunExit = $LASTEXITCODE
    } finally {
        Stop-SpawnedInstances -KnownIds $knownIds
    }

    if ($null -ne $script:RunExit) {
        $value = [int]$script:RunExit
        # Ctrl+C 中断时 cargo 会以 0xC000013A（3221225786）退出，属于正常结束。
        if ($value -eq 3221225786 -or $value -eq -1073741510 -or $value -eq 130) {
            $script:RunExit = 0
            Write-Ok '监听已结束'
        } elseif ($value -ne 0) {
            Write-Host ''
            Write-Warn ("cargo 退出码 {0}。" -f $value)
        }
    }
}

# ===========================================================================
# 交互向导
# ===========================================================================
function Invoke-Wizard {
    $config.Mode = Read-ModeChoice -Current $config.Mode
    Write-Host ''
    Write-Ok ("已选择模式：{0}" -f $script:Modes[$config.Mode]['Label'])

    Write-StepHeader -Index 2 -Total 4 -Title '调整参数'
    Read-AdvancedSettings

    Write-StepHeader -Index 3 -Total 4 -Title '确认并启动'
    Show-Configuration
    if (-not (Read-YesNo -Prompt '以上配置是否正确？开始启动' -Default $true)) {
        throw [DevError]::new('已取消启动。', @(), 0)
    }
}

# ===========================================================================
# 主入口
# ===========================================================================
$exitCode = 0
try {
    Write-Banner
    Test-Prerequisites

    if ($script:Modes[$config.Mode]['NeedsWatcher']) {
        Test-CargoWatch
    }

    if ($useWizard) {
        Invoke-Wizard
    } else {
        Write-Info '非交互模式：使用命令行参数或默认值直接启动。'
        Show-Configuration
    }

    Invoke-Run
} catch {
    $exception = $_.Exception
    if ($exception -isnot [DevError] -and $exception.InnerException -is [DevError]) {
        $exception = $exception.InnerException
    }

    $suggestions = @()
    if ($exception -is [DevError]) {
        $exitCode = $exception.Code
        $suggestions = @($exception.Suggestions)
    } else {
        $exitCode = 1
        $suggestions = @(
            '查看上方 cargo 输出中的第一条 error，通常是根因。',
            '如提示 link.exe 缺失，请安装 Visual Studio 的“使用 C++ 的桌面开发”工作负载。',
            '如提示进程占用文件，请先退出正在运行的 tcp-forwarder 后重试。'
        )
    }

    if ($exitCode -eq 0) {
        Write-Warn $exception.Message
    } else {
        Write-Host ''
        Write-Host ('  ' + ('=' * 68)) -ForegroundColor Red
        Write-Host '   启动失败' -ForegroundColor Red
        Write-Host ('  ' + ('=' * 68)) -ForegroundColor Red
        Write-Err $exception.Message
        if ($suggestions.Count -gt 0) {
            Write-Host ''
            Write-Host '  处理建议：' -ForegroundColor Yellow
            foreach ($suggestion in $suggestions) {
                Write-Host ("    - " + $suggestion) -ForegroundColor Yellow
            }
        }
    }
}

if ($null -ne $script:RunExit) {
    $exitCode = [int]$script:RunExit
}

# 通过 dev.cmd 或 pwsh -File 调用时返回真实退出码；
# 在现有终端中直接运行时不关闭会话，仅设置 $LASTEXITCODE。
if ($script:IsFileInvocation) {
    exit $exitCode
}
$global:LASTEXITCODE = $exitCode
