# Pulsar Windows 后台接收与托盘

适用系统为带桌面和 Explorer 的 Windows Server 2012 R2 x64。将便携包中的两个 EXE 解压到 `C:\ProgramData\Pulsar\bin`。接收程序可在开机后无人登录时运行，托盘在用户登录后显示。托盘通过 `Shell_NotifyIconW` 和原生 Win32 菜单显示状态。 [Microsoft 通知区域 API](https://learn.microsoft.com/en-us/windows/win32/api/shellapi/nf-shellapi-shell_notifyiconw) · [Windows 任务栏](https://learn.microsoft.com/en-us/windows/win32/shell/taskbar)

## 双击手动启动

将 `Start-Pulsar.vbs`、`pulsar-transfer.exe` 和 `pulsar-tray.exe` 解压到同一目录，双击脚本。内置中继地址、CA 和匹配访问令牌的构建可直接连接。脚本以隐藏窗口启动接收程序和托盘。接收程序在连接中继前保存一个待登记的配对，首次成功登记后托盘菜单启用 **Show pairing code** 和 **Copy pairing code**。将完整码通过私密渠道交给另一端。

- 便携模式默认将状态保存在 `%LOCALAPPDATA%\Pulsar\state`，收件放入 `%LOCALAPPDATA%\Pulsar\received`。使用同一 Windows 账号启动即可复用。状态目录含 `pairing.json` 和收件日志，应限制给接收账号及经授权的管理员。
- 需要覆盖时，在记事本修改脚本开头的常量。用 `RelayUrl` 指定与证书 SAN 匹配的中继地址。用 `CaFile`、`TokenFile` 指定所需文件。文件路径可相对于脚本所在目录。显式令牌文件必须含有效令牌，修改时也在中继同步设置。用 `ReceiveDir` 和 `StateDir` 调整本机目录。切换到另一个中继时使用单独的状态目录。
- 双击两次仍由一个接收进程使用同一状态目录。托盘每个桌面登录会话运行一份，已退出时可双击脚本重新打开。修改脚本设置后，在任务管理器结束以 `receive` 运行的对应接收进程再启动。更换状态目录时也退出旧托盘。托盘的 **Exit tray** 仅关闭界面。
- 保留旧配对时，可在脚本中设置 `PairId` 和 `CodeFile`。未指定 `CodeFile` 时，旧配对模式读取脚本旁的 `pair-code.txt`。普通构建还要设置 `TokenFile`。先前配置的计划任务和凭据文件也可继续使用。

## 刷新配对码

1. 从托盘的 **Show pairing code** 查看管理用 Pair ID。用中继的本机管理账号运行 `pulsar-relay rotate-code PAIR_ID --share-code`，替换命令中的 ID。命令会关闭该配对的在线连接并显示新的完整配对码。
2. 在接收用户的受限目录将新码保存为一行 ASCII 文本。保持 `PairId` 为空，将脚本的 `CodeFile` 临时指向该文件，再双击。接收程序会用新码加入原配对，成功后更新本地持久记录。
3. 等托盘重新显示在线，并用 **Copy pairing code** 取得新码。将 `CodeFile` 清空并移走临时文件。发送端需要使用新码。旧格式的显式接收任务可以继续使用管理命令的原输出，并更新任务引用的凭据文件。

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
receive PAIR_ID --relay wss://203.0.113.20/v1/ws --token-file "C:\ProgramData\Pulsar\private\access-token" --code-file "C:\ProgramData\Pulsar\private\pair-code.txt" --receive-dir "C:\ProgramData\Pulsar\inbox" --state-dir "C:\ProgramData\Pulsar\state"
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
