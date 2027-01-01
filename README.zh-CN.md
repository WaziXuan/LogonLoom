# LogonLoom

[English](README.md) | 简体中文

Windows 自启管理 + 登录启动编排，单个 exe，Rust 编写。

![启动应用](docs/images/apps-zh.png)

- **启动应用**：在一个窗口里看 Run / RunOnce、启动文件夹、计划任务、自动服务，还有 Winlogon、IFEO、策略 Run、WMI 订阅这类特殊入口。按“我的应用 / 其他应用 / Windows 组件”分组，会标出缺失文件、未加引号的路径、上次运行失败的任务。
- **安全开关**：开关的做法和任务管理器一样（StartupApproved、任务启停）。每次修改先记日志，写入后读回确认；可以撤销，撤销时如果发现别的程序改过这个开关，会拒绝覆盖。
- **启动计划**：点“添加”，从已安装的应用里选一个就行，不用填路径；也可以把应用、快捷方式或脚本拖进来。把 Windows 已在启动的应用添加到启动计划后，原来的 Windows 启动项会保留，只是被禁用，以后能原样还原。应用按“高 / 中 / 低 / 延迟”优先级启动，可以设置：
  - 延迟，从登录时刻起算；
  - 依赖；
  - 启动前的等待条件和启动后的就绪条件，比如 `tcp 127.0.0.1:2048`、`url … proxy=… expect=204`；
  - 可选的**资源限制**：一键“后台节能”（空闲优先级、效率模式、极低磁盘 I/O、单能效核）或自定义四项设置，自动覆盖子进程树，可选包含同安装目录伴生进程并内置“探测关联进程…”。
  
  脚本启动时不弹窗口，已在运行的程序会被跳过，每次启动都记录在时间线里。
- **我的脚本**：在一处查看自己的脚本，不管它由计划任务运行，还是由其他会留下日志的方式运行。脚本、任务或日志丢失，脚本停止、失败、被禁用，或超过设定时间没有成功运行时，LogonLoom 会通知一次。它不修改脚本，也不代为安排运行时间。

  ![我的脚本](docs/images/scripts-zh.png)
- **托盘常驻**：只用 Win32 和极少的内存，会监控新出现的自启项，还能自动禁用应用自己重新打开的启动项。管理窗口是单独的进程，按需打开，关掉就退出。
- **应用内更新**：每天向 GitHub 查询一次新版本（可关闭），显示新增内容；你点了才下载，核对 SHA-256 后替换并自动重启。也可以在设置里打开“自动安装更新”（默认关闭），以后不再询问；新版本无法启动时自动换回旧版本。

| 启动计划 | 启动时间线 |
|---|---|
| ![启动计划](docs/images/plan-zh.png) | ![启动时间线](docs/images/timeline-zh.png) |

## 构建 / 安装

```powershell
cargo build --release
powershell -NoProfile -ExecutionPolicy Bypass -File .\scripts\update.ps1
& "$env:LOCALAPPDATA\Programs\LogonLoom\logonloom.exe" --install-task
```

安装位置：`%LOCALAPPDATA%\Programs\LogonLoom\logonloom.exe`；数据：`%LOCALAPPDATA%\LogonLoom`。
登录任务 `\LogonLoom`：普通权限、无延迟、优先级 5，运行 `logonloom.exe --autostart`。

## 命令行

```
logonloom                    托盘（已在运行则打开窗口）
logonloom --ui               只开管理窗口
logonloom --check [--json]   只读健康与资源限制检查
logonloom --apply-limits [名字...] [--json]
logonloom --scan [--json] [--verify]
logonloom --launch-managed [名字...]
logonloom --take <entry id> [--group High] [--delay N] [--direct] [--ready "<条件>"]... [--reclaim]
logonloom --install-task | --uninstall-task
logonloom --selftest [pure|orchestrate|system|table|waiting|limits]
```

脚本状态的判断规则、通知时机、网页检查的等待时间以及进程资源限制与安全守卫规则用 [Z3](https://github.com/Z3Prover/z3) 做了证明，并与程序本身逐项核对：

```powershell
pip install z3-solver
logonloom --selftest table > table.txt
python proofs/scripts.py table.txt
logonloom --selftest waiting > waiting.txt
python proofs/waiting.py waiting.txt
logonloom --selftest limits > limits.txt
python proofs/limits.py limits.txt
```

`--selftest system` 只会写名为 `LogonLoomSelfTest` 的 HKCU Run 测试值，结束后会清理掉。请在普通终端里运行；由 MSIX 打包的应用启动时，注册表写入会被虚拟化。

界面与用词规则见 [docs/UI.md](docs/UI.md)，致谢见 [ACKNOWLEDGMENTS.md](ACKNOWLEDGMENTS.md)。许可证：MIT。

## 管理员权限

所有用户的启动项、第三方服务和一部分计划任务，更改时需要管理员权限。LogonLoom 平时不提权；更改这些项目时，用 `runas` 把同一个程序启动一次，只做这一项更改（`src/elevate.rs`）：

- 请求里只有“哪个开关、现在的值、要改成的值”，没有程序路径或命令；辅助进程自己再核对一遍，Windows 自带的服务和 `\Microsoft\` 下的任务一律拒绝。
- 当前值与窗口看到的不一致就不写；写完读回。结果只通过退出码返回，辅助进程不读写用户文件夹。
- 思路参考 Argus 的一次性 UAC 助手，代码为自行编写。

已知限制：程序装在用户可写的 `%LOCALAPPDATA%\Programs`，而且没有代码签名，所以 Windows 会显示“未知发布者”。已经能以你的身份运行的恶意软件，可以先替换这个程序，再等你点“是”。没有主动更改带盾牌的项目时看到提示，请选“否”。
