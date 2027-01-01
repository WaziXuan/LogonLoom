# LogonLoom

English | [简体中文](README.zh-CN.md)

A startup manager and sign-in orchestrator for Windows. A single exe, written in Rust.

![Startup apps](docs/images/apps-en.png)

- **Startup apps.** One window for Run / RunOnce, Startup folders, scheduled tasks and automatic services, plus special places such as Winlogon, IFEO, policy Run and WMI subscriptions. Entries are grouped into my apps, other apps and Windows components. Missing files, unquoted paths and tasks whose last run failed are pointed out.
- **Safe switches.** Switches work the way Task Manager's do (StartupApproved, enabling and disabling tasks). Every change is written to a journal first and read back afterwards. Changes can be undone; if another program has touched the same switch since, the undo is refused rather than overwriting it.
- **Startup plan.** Click Add and choose from your installed apps, no path to type; or drop an app, a shortcut or a script on the page. When you add an app that Windows already starts, its original Windows entry is kept but disabled, so it can be restored exactly as it was. Apps start by priority (High, Medium, Low, Delayed), and each one can have:
  - a delay, counted from sign-in;
  - other apps it depends on;
  - conditions to wait for before starting, and conditions that mean it is ready, such as `tcp 127.0.0.1:8080` or `url … proxy=… expect=204`;
  - optional **resource limits**: one-click Background saver (Idle priority, Efficiency mode, Very low disk I/O, single efficiency core) or custom settings, covering child process trees and optional same-folder companion processes with a built-in related-process detector.

  Scripts start without a console window, apps that are already running are skipped, and every start is recorded on a timeline.
- **My scripts.** Keep an eye on your own scripts in one place, whether a scheduled task runs them or something else that leaves a log. LogonLoom notifies you once when a script, its task or its log goes missing, when it stops, fails or is disabled, or when it hasn't succeeded for longer than you allow. It doesn't change or schedule the scripts.

  ![My scripts](docs/images/scripts-en.png)
- **Small tray app.** The tray part uses plain Win32 and very little memory. It watches for new startup entries, and can turn off entries that an app has switched back on by itself. The window is a separate process that opens on demand and exits when closed.

- **Updates in the app.** LogonLoom asks GitHub once a day for a new version (you can turn this off), shows what's new, and updates and restarts itself when you say so. Downloads are checked against their SHA-256. Or turn on **Install updates automatically** in Settings (off by default) and it no longer asks; if a new version doesn't start, the one before it comes back.

The interface is available in English and Simplified Chinese.

| Startup plan | Timeline |
|---|---|
| ![Startup plan](docs/images/plan-en.png) | ![Timeline](docs/images/timeline-en.png) |

## Build and install

Requires Windows 10 or 11 and the Rust toolchain (MSVC).

```powershell
cargo build --release
powershell -NoProfile -ExecutionPolicy Bypass -File .\scripts\update.ps1
& "$env:LOCALAPPDATA\Programs\LogonLoom\logonloom.exe" --install-task
```

The program goes to `%LOCALAPPDATA%\Programs\LogonLoom\logonloom.exe`, its data to `%LOCALAPPDATA%\LogonLoom`.
The sign-in task `\LogonLoom` runs `logonloom.exe --autostart` with standard rights, no delay and priority 5.

## Command line

```
logonloom                    tray (opens the window if already running)
logonloom --ui               open the window only
logonloom --check [--json]   read-only health and resource-limit check
logonloom --apply-limits [name...] [--json]
logonloom --scan [--json] [--verify]
logonloom --launch-managed [name...]
logonloom --take <entry id> [--group High] [--delay N] [--direct] [--ready "<condition>"]... [--reclaim]
logonloom --install-task | --uninstall-task
logonloom --selftest [pure|orchestrate|system|table|waiting|limits]
```

The rules that decide how a script is doing, when you are told, how long a web check waits, and how process resource limits and guards behave are proved with [Z3](https://github.com/Z3Prover/z3), and the proofs are compared with the program itself:

```powershell
pip install z3-solver
logonloom --selftest table > table.txt
python proofs/scripts.py table.txt
logonloom --selftest waiting > waiting.txt
python proofs/waiting.py waiting.txt
logonloom --selftest limits > limits.txt
python proofs/limits.py limits.txt
```

`--selftest system` only writes an HKCU Run test value named `LogonLoomSelfTest` and removes it at the end. Run it from a regular terminal: registry writes are virtualized when it is started by an MSIX-packaged app.

## Administrator rights

Entries for all users, third-party services and some scheduled tasks need administrator rights to change. LogonLoom itself never runs elevated. To change one of these entries it starts the same exe once with `runas`, for that single change ([src/elevate.rs](src/elevate.rs)):

- The request says only which switch, its current value and its new value. It contains no program path or command. The helper checks it again and refuses Windows' own services and tasks under `\Microsoft\`.
- Nothing is written if the current value differs from what the window showed, and the result is read back. The helper answers with an exit code only and doesn't touch your user folder.
- The idea comes from Argus' one-shot UAC helper; the code is our own.

Known limits: the program is installed in `%LOCALAPPDATA%\Programs`, which your account can write to, and it isn't code-signed, so Windows shows "Unknown publisher". Malware already running as you could replace the program and wait for you to choose Yes. If you see the prompt without having changed an entry that has a shield, choose No.

## More

[Interface and wording guidelines](docs/UI.md) (Chinese) · [Acknowledgments](ACKNOWLEDGMENTS.md) · [Third-party notices](THIRD_PARTY_NOTICES.md)

License: [MIT](LICENSE)
