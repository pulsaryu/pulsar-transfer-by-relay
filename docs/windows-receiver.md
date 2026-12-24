# Pulsar Windows 后台接收与托盘

适用系统为带桌面和 Explorer 的 Windows Server 2012 R2 x64。将便携包中的两个 EXE 解压到 `C:\ProgramData\Pulsar\bin`。接收程序可在开机后无人登录时运行，托盘在用户登录后显示。托盘通过 `Shell_NotifyIconW` 和原生 Win32 菜单显示状态。 [Microsoft 通知区域 API](https://learn.microsoft.com/en-us/windows/win32/api/shellapi/nf-shellapi-shell_notifyiconw) · [Windows 任务栏](https://learn.microsoft.com/en-us/windows/win32/shell/taskbar)

## 双击手动启动

把 `Start-Pulsar.vbs`、`pulsar-transfer.exe`、`pulsar-tray.exe`、`access-token` 和 `pair-code.txt` 放在同一目录。默认使用内置的 Pulsar 中继 CA，无需放置 `ca.pem`。双击脚本即可启动接收和托盘。缺少必需文件时会弹窗列出文件名。请使用有权读取凭据并写入收件和状态目录的桌面账号。

- 默认配对 ID 为 `ec08bf36d346865a4a0fcd9a528a8689`，中继为 `wss://120.24.151.19/v1/ws`，收件目录为 `D:\transfer\Received`。需要更改时，在记事本编辑脚本开头的常量。使用其他 CA 时，将 `CaFile` 设为 PEM 的绝对路径或相对于脚本目录的路径，例如 `Const CaFile = "ca.pem"`。脚本会检查指定文件并传递 `--ca-file`。修改 CA 设置后，重新启动接收进程以使其生效。
- Windows Script Host 用 `Shell.Application.ShellExecute` 的隐藏窗口方式启动两个独立进程，工作目录取自脚本所在目录，凭据通过文件路径传给接收程序。脚本随后退出。两个进程都使用 `%ProgramData%\Pulsar\state`，日志为该目录下的 `receive.log`。 [Windows Script Host](https://learn.microsoft.com/en-us/windows/win32/com/using-com-objects-in-windows-script-host) · [ShellExecute](https://learn.microsoft.com/en-us/windows/win32/shell/shell-shellexecute)
- 再次双击会复用配置匹配的后台接收进程，托盘已退出时重新打开托盘。脚本通过 WMI 检查现有进程并提示配置冲突。遇到权限受限的进程时，托盘可显示共享目录内的已有快照。用托盘的 `Exit tray` 关闭界面。需要同时停止接收时，在任务管理器的「详细信息」页选中以 `receive` 子命令运行的 `pulsar-transfer.exe`，结束该进程。 [Win32_Process](https://learn.microsoft.com/windows/win32/cimwin32prov/win32-process)

## 准备目录和账号

1. 准备一个有「作为批处理作业登录」权限的接收账号，例如本机普通账号 `PulsarReceiver`。在目录属性的「安全」页给该账号授予 `bin` 读取及执行权限，以及 `state` 和 `inbox` 的修改权限。
2. 在 `C:\ProgramData\Pulsar\private` 放入 `access-token` 和 `pair-code.txt`。每份凭据文件各含一行 ASCII。用目录「属性 → 安全 → 高级」限制继承，仅允许管理员、SYSTEM 和接收账号访问，接收账号只需读取权限。将公开的配对 ID 填入任务参数。
3. 给需要看托盘的登录用户授予 `state` 的读取权限。需要从托盘打开收件目录的用户还需要 `inbox` 的权限。`receive.log` 包含实收文本，只向有权阅读同一收件的用户开放。

## 创建开机接收任务

打开「任务计划程序 → 创建任务」，将任务命名为 `Pulsar Receiver`。

| 页面 | 设置 |
| --- | --- |
| 常规 | 选择准备好的接收账号，选中「不管用户是否登录都要运行」，清除「不存储密码」。使用账号密码注册任务。 |
| 触发器 | 新建「启动时」。在高级设置中选「重复任务间隔」5 分钟，持续时间选「无限期」。 |
| 操作 | 「启动程序」。程序填 `C:\ProgramData\Pulsar\bin\pulsar-transfer.exe`，「起始于」填 `C:\ProgramData\Pulsar\bin`。「添加参数」使用下方整行。 |
| 条件 | 按运行环境关掉会阻止开机接收的空闲或电源约束。 |
| 设置 | 允许按需运行。失败时每隔 1 分钟重新启动，尝试 3 次。取消「如果任务运行时间超过以下时间，停止任务」。任务已运行时选「不启动新实例」。 |

将示例的配对 ID 和 IP 换成实际值。IP 应与服务证书的 IP SAN 匹配。任务参数通过路径引用凭据文件。使用其他 CA 时，将公共根证书放在接收账号可读的路径，并追加 `--ca-file "C:\ProgramData\Pulsar\ca\relay-ca.pem"`。

```text
receive 0123456789abcdef0123456789abcdef --relay wss://203.0.113.20/v1/ws --token-file "C:\ProgramData\Pulsar\private\access-token" --code-file "C:\ProgramData\Pulsar\private\pair-code.txt" --receive-dir "C:\ProgramData\Pulsar\inbox" --state-dir "C:\ProgramData\Pulsar\state"
```

保存后在任务列表右键选「运行」。检查任务状态为「正在运行」，并在 `state\receive.log` 查找 `relay_connected`。每次重复触发会启动已退出的接收程序，任务计划程序会跳过仍在运行的实例。停机时先「禁用」任务，再选「结束」停止当前进程。恢复时选「启用」，再选「运行」。任务计划程序强制结束进程时，托盘会在心跳超过约 20 秒后显示离线，下一次启动会清理未完成的临时文件。在前台手动运行时，可按 Ctrl+C 正常停止并写入停止状态。 [Task Scheduler 登录类型](https://learn.microsoft.com/en-us/windows/win32/api/taskschd/ne-taskschd-task_logon_type) · [开机触发器的重复设置](https://learn.microsoft.com/en-us/windows/win32/taskschd/boottrigger) · [失败重启设置](https://learn.microsoft.com/en-us/windows/win32/taskschd/tasksettings-restartinterval)

## 打开或自动启动托盘

登录后双击 `pulsar-tray.exe`。默认读取 `%ProgramData%\Pulsar\state`。如果接收任务使用其他状态目录，在托盘快捷方式的「目标」末尾加上 `--state-dir "实际状态目录"`。启动后在通知区域或通知区域的溢出菜单中找到 Pulsar 图标。

要在登录后自动打开，在「任务计划程序 → 创建任务」中创建 `Pulsar Tray`，选择桌面用户和「只在用户登录时运行」。添加该用户的「登录时」触发器。操作指向 `C:\ProgramData\Pulsar\bin\pulsar-tray.exe`。默认状态路径无需参数，另外设置的路径须与接收任务一致。取消运行时间限制，并选择已运行时「不启动新实例」。

将鼠标停在图标上可看连接状态和文件进度。右键可打开收件目录、查看状态与最近八笔收件、用记事本查看接收日志，或退出托盘。退出后接收任务照常运行。重新打开托盘会读取当前快照。Explorer 重启后，托盘会重新注册图标。 [Microsoft 通知区域菜单](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-trackpopupmenu)

## 查看错误和复验

`receive.log` 是 UTF-8 文本。搜索 `text_received` 查看实收正文，搜索 `file_received` 查看完成的文件。中继断开时查找 `relay_reconnecting`，TLS 校验失败时查找 `relay_tls_failed`。错误的令牌、配对码或配置可在 `receiver_fault` 和托盘的状态详情里查阅。若状态目录无法写入，先查看任务计划程序的「上次运行结果」并核对目录权限。更新 CA 或凭据后重新运行接收任务。

1. 启动接收任务，确认托盘显示在线待收。关闭或退出托盘，从 Linux 连续使用 `send --text` 和 `send --file`。核对日志正文、文件 SHA-256 和发送端退出码 `0`。再打开托盘，确认最近收件可见。
2. 在隔离环境内重启中继，观察重连状态和重新上线，继续使用原配对发送。传输中断开发送端，确认接收目录的 `.pulsar-incoming` 中的临时文件随之清理。
3. 在任务计划程序中禁用并结束接收任务，确认托盘显示心跳过期。重新启用并运行任务，确认用同一配对继续收件。
