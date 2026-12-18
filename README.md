# LogonLoom

Windows 自启管理 + 登录启动编排，单个 exe，Rust 编写。

- **启动应用**：在一个窗口里看 Run / RunOnce、启动文件夹、计划任务、自动服务，还有 Winlogon、IFEO、策略 Run、WMI 订阅这类特殊入口。按“我的应用 / 其他应用 / Windows 组件”分组，会标出缺失文件、未加引号的路径、上次运行失败的任务。
- **安全开关**：开关的做法和任务管理器一样（StartupApproved、任务启停）。每次修改先记日志，写入后读回确认；可以撤销，撤销时如果发现别的程序改过这个开关，会拒绝覆盖。
- **启动计划**：把应用添加到启动计划后，原来的 Windows 启动项会保留，只是被禁用，以后能原样还原。应用按“高 / 中 / 低 / 延迟”优先级启动，可以设置：
  - 延迟，从登录时刻起算；
  - 依赖；
  - 启动前的等待条件和启动后的就绪条件，比如 `tcp 127.0.0.1:2048`、`url … proxy=… expect=204`。
  
  脚本启动时不弹窗口，已在运行的程序会被跳过，每次启动都记录在时间线里。
- **托盘常驻**：只用 Win32 和极少的内存，会监控新出现的自启项，还能自动禁用应用自己重新打开的启动项。管理窗口是单独的进程，按需打开，关掉就退出。

## 构建 / 安装

```powershell
cargo build --release
powershell -NoProfile -ExecutionPolicy Bypass -File .\scripts\install-oop.ps1
```

安装位置：`%LOCALAPPDATA%\Programs\LogonLoom\logonloom.exe`；数据：`%LOCALAPPDATA%\LogonLoom`。
登录任务 `\LogonLoom`：普通权限、无延迟、优先级 5，运行 `logonloom.exe --autostart`。

## 命令行

```
logonloom                    托盘（已在运行则打开窗口）
logonloom --ui               只开管理窗口
logonloom --scan [--json] [--verify]
logonloom --launch-managed [名字...]
logonloom --take <entry id> [--group High] [--delay N] [--direct] [--ready "<条件>"]... [--reclaim]
logonloom --install-task | --uninstall-task
logonloom --selftest [pure|orchestrate|system]
```

`--selftest system` 只会写名为 `LogonLoomSelfTest` 的 HKCU Run 测试值，结束后会清理掉。在 Claude 桌面版里要通过真实终端运行，否则注册表写入会被虚拟化。

设计见 [docs/DESIGN.md](docs/DESIGN.md)，界面与用词规则见 [docs/UI.md](docs/UI.md)，致谢见 [ACKNOWLEDGMENTS.md](ACKNOWLEDGMENTS.md)。许可证：MIT。
