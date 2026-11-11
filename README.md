# TCP Forwarder

一个面向 Windows 10/11 x64 的轻量局域网 TCP 端口转发工具，使用 Rust、Slint 和 Tokio 构建。

## 功能

- 支持多条 TCP 转发规则；
- 支持批量选择当前筛选结果并一次删除，删除前会先停止运行中的规则并一次性保存配置；
- 监听地址可选择 `0.0.0.0`（所有 IPv4 网卡）或本机网卡地址；
- 支持客户端 IP 白名单、连接超时和最大连接数；
- 默认关闭窗口即退出并停止所有转发规则；可在主界面勾选“关闭窗口后继续后台运行”启用系统托盘；
- 配置文件放在 exe 同目录，适合便携使用；
- 使用内嵌多分辨率 ICO，不依赖 .NET Runtime、Electron 或 WebView。

## 使用说明

创建规则时选择监听地址/端口，手动填写服务地址（主机名或 IP）和端口。监听地址列表包含 `0.0.0.0`（所有 IPv4 网卡）和当前检测到的本机网卡地址；编辑已有规则时，即使地址暂时不在本机网卡列表中也会保留。请确认 Windows 防火墙规则和局域网访问范围符合预期。客户端白名单为空表示不限制来源。

首次监听局域网端口时，Windows 防火墙可能弹出入站访问提示。本程序不会静默修改防火墙。

主界面的“关闭窗口后继续后台运行”设置会保存到 `config.json` 并立即生效：勾选后立即出现托盘图标，取消勾选后立即移除。保存设置不会停止或重启当前规则。启用后关闭窗口会隐藏到系统托盘，双击托盘图标可恢复主窗口。

配置文件和日志位于程序目录：

```text
config.json
logs/tcp-forwarder.log
```

便携版不要直接放在需要管理员权限写入的 `C:\Program Files` 目录；如果程序目录不可写，软件会明确报告配置保存错误。

## 构建

构建需要 Rust stable（`x86_64-pc-windows-msvc`）以及 Visual Studio 的“使用 C++ 的桌面开发”工作负载（提供 `link.exe` 和 Windows SDK）。

```text
cargo run
cargo test
cargo build --release --target x86_64-pc-windows-msvc
```

发布目标为 `x86_64-pc-windows-msvc`。第一版不包含 UDP、反向隧道、TLS/认证、透明代理、UPnP 或 Windows Service。

### 版本与作者信息

软件信息统一在 `Cargo.toml` 中配置，修改后重新构建或打包即可生效：

- `[package].version`：EXE 文件版本、产品版本、ZIP 文件名及构建清单版本；
- `[package].authors`：作者列表，写入 EXE 的 `Authors` 资源字段及构建清单；
- `[package].description`：EXE 文件描述及构建清单描述；
- `[package.metadata.winresource]`：`ProductName` 为产品名称，`CompanyName` 为公司或组织，`LegalCopyright` 为版权，`OriginalFilename` 为原始文件名。

Windows 文件属性的“详细信息”可查看版本、描述、产品名称、公司和版权；自定义 `Authors` 字段不一定在该界面显示。作者与公司可分别配置。

打包脚本通过 `cargo metadata --no-deps --offline` 读取当前项目的信息，不再支持 `-Version` 参数或向导中的版本覆盖。请直接修改 `[package].version`，避免包名、清单与 EXE 版本不一致。

## 开发启动

根目录的 `dev.cmd` / `dev.ps1` 提供交互式开发启动入口：

```text
dev.cmd                          双击或运行，进入交互式启动向导
dev.cmd -Mode watch              热重载：保存文件后自动重编译并重启（默认）
dev.cmd -Mode check -Clear       只做编译检查，每次运行前清屏
dev.cmd -Mode test               监听测试，保存文件后自动重跑测试
dev.cmd -Mode once               单次运行，退出后不自动重启
```

启动前会结束残留的 `tcp-forwarder` 进程，避免占用 exe 导致链接失败；按 `Ctrl+C` 结束监听，脚本会顺带清理本次拉起的程序进程。默认不传 `--target`，与 `cargo run` 共用 `target\debug` 增量缓存。监听模式依赖 `cargo-watch`（`cargo install cargo-watch`）。

## 打包

团队统一使用根目录的打包脚本：

```text
package.cmd                              双击或运行，进入交互式打包向导
package.cmd -Default                     一键按生产环境推荐配置打包
package.cmd -Environment test -SkipTests 非交互式测试环境打包，跳过测试
```

也可以直接在 PowerShell 中运行：

```powershell
.\package.ps1
.\package.ps1 -Default
```

脚本会依次完成环境检查、测试、构建、产物整理和 ZIP 压缩，输出到 `dist\<环境>\`，并在失败时给出错误说明与处理建议。直接运行 `.\package.ps1` 不会关闭当前终端，结果写入 `$LASTEXITCODE`。

`dist\<环境>\` 下的内容分两层：`tcp-forwarder-windows-x64\` 是纯发布目录（其内容即 ZIP 内容），而 `build-info.json`、`*.sha256` 与打包/编译日志放在上一层，不会打进发布包。
