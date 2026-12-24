# Pulsar 文件与文本中继

两端通过出站 WSS 连接同一台 Linux 中继。中继默认监听 TCP 443，提供 `GET /healthz` 和 `/v1/ws`，每个 WebSocket 都使用访问令牌鉴权。匹配的私有构建共用同一内置令牌，也可以在两端同时指定令牌文件。Linux 和 Windows 客户端默认使用内置的 Pulsar 中继 CA 公共根证书。连接使用其他 CA 的中继时，可用 `--ca-file` 指定一份 PEM 文件作为信任根。两种方式都校验服务端证书链、有效期和连接 IP。最低 TLS 版本为 1.2。

## 构建

Linux 使用稳定版 Rust 1.94.0。仓库的 `rust-toolchain.toml` 和 `Cargo.lock` 固定构建工具链与依赖。在 Ubuntu 24.04 x86-64 上运行以下命令。

```sh
sudo apt-get install build-essential cmake perl pkg-config openssl python3
rustup toolchain install 1.94.0 --profile minimal --component clippy --component rustfmt
cargo build --locked --release --workspace
python3 tests/e2e.py target/release
```

产物为 `target/release/pulsar-relay` 和 `target/release/pulsar-transfer`。验收脚本需要 Python 3.11 或更新版本，并为 1 GiB 测试预留约 2 GiB 临时磁盘空间。

在同一台 Linux 构建机上交叉构建 Windows Server 2012 R2 x64 客户端。

```sh
sudo apt-get install gcc-mingw-w64-x86-64-posix binutils-mingw-w64-x86-64
rustup toolchain install nightly-2026-03-03 --profile minimal --component rust-src

CARGO_TARGET_X86_64_WIN7_WINDOWS_GNU_LINKER=x86_64-w64-mingw32-gcc-posix \
RUSTFLAGS='-C target-feature=+crt-static' \
cargo +nightly-2026-03-03 build --locked --release -Z build-std=std,panic_abort \
  --target x86_64-win7-windows-gnu -p pulsar-transfer --bins

file target/x86_64-win7-windows-gnu/release/pulsar-{transfer,tray}.exe
x86_64-w64-mingw32-objdump -p target/x86_64-win7-windows-gnu/release/pulsar-transfer.exe
x86_64-w64-mingw32-objdump -p target/x86_64-win7-windows-gnu/release/pulsar-tray.exe
```

Windows 客户端和托盘分别是 `target/x86_64-win7-windows-gnu/release/pulsar-transfer.exe` 和 `pulsar-tray.exe`。该目标由 nightly 从标准库源码构建。Windows 通过系统 Schannel 建立 TLS，WebPKI 在发送 WebSocket 升级请求前校验 `iPAddress` SAN。使用 ECDSA P-256 服务证书可匹配 Server 2012 R2 的 TLS 1.2 ECDSA GCM 套件。构建时使用了 MinGW-w64 11.0.1、GCC 13.2.0 和 GNU binutils 2.41.90。 [Rust 目标说明](https://doc.rust-lang.org/rustc/platform-support/win7-windows-gnu.html) · [Cargo build-std](https://doc.rust-lang.org/cargo/reference/unstable.html#build-std) · [Microsoft Schannel 套件](https://learn.microsoft.com/en-us/windows/win32/secauthn/tls-cipher-suites-in-windows-8-1)

需要预置地址和令牌时，按[私有构建与校验](docs/private-build.md)同时构建中继和客户端。

## 为实际 IP 签发证书

在受限的签发目录执行以下命令。将 `203.0.113.20` 换成客户端实际连接的 IP。客户端连接 IPv6 时，URL 中的 IPv6 地址加方括号，证书 SAN 中使用原始地址。

```sh
umask 077
relay_ip=203.0.113.20

openssl genpkey -algorithm EC -pkeyopt ec_paramgen_curve:P-256 \
  -aes-256-cbc -out ca-key.pem
openssl req -new -x509 -sha256 -days 3650 -key ca-key.pem -out ca.pem \
  -subj '/CN=Pulsar Relay Private CA' \
  -addext 'basicConstraints=critical,CA:TRUE,pathlen:0' \
  -addext 'keyUsage=critical,keyCertSign,cRLSign' \
  -addext 'subjectKeyIdentifier=hash'

openssl genpkey -algorithm EC -pkeyopt ec_paramgen_curve:P-256 -out server-key.pem
openssl req -new -key server-key.pem -out server.csr -subj '/CN=Pulsar Relay'
printf '%s\n' 'basicConstraints=critical,CA:FALSE' \
  'keyUsage=critical,digitalSignature' 'extendedKeyUsage=serverAuth' \
  'subjectKeyIdentifier=hash' 'authorityKeyIdentifier=keyid' \
  "subjectAltName=IP:$relay_ip" > server-ext.cnf
openssl x509 -req -sha256 -days 90 -in server.csr -CA ca.pem -CAkey ca-key.pem \
  -CAcreateserial -extfile server-ext.cnf -out server.pem
openssl verify -purpose sslserver -CAfile ca.pem -verify_ip "$relay_ip" server.pem

openssl rand -hex 32 > access-token
```

服务器使用 `server.pem`、`server-key.pem` 和 `access-token`。两端客户端通过受信渠道取得同一访问令牌。自行签发时还需分发公共的 `ca.pem`，并在客户端用 `--ca-file` 指定其路径。根证书在客户端进程启动时加载。离线保管 CA 私钥。 [OpenSSL SAN 配置](https://docs.openssl.org/3.0/man5/x509v3_config/#subject-alternative-name)

## Linux 部署与换证

从仓库根目录准备服务账号并安装产物。示例假设当前目录下有上一步生成的服务证书、密钥和令牌。

```sh
getent passwd pulsar-relay >/dev/null || \
  sudo useradd --system --user-group --no-create-home --shell /usr/sbin/nologin pulsar-relay
sudo install -m 0755 target/release/pulsar-relay /usr/local/bin/pulsar-relay
sudo install -d -o root -g pulsar-relay -m 0750 /etc/pulsar-relay/tls-001
sudo install -o root -g pulsar-relay -m 0640 server.pem server-key.pem /etc/pulsar-relay/tls-001/
sudo install -o root -g pulsar-relay -m 0640 access-token /etc/pulsar-relay/access-token
sudo ln -s tls-001 /etc/pulsar-relay/current
sudo install -m 0644 deploy/pulsar-relay.service /etc/systemd/system/pulsar-relay.service
sudo systemctl daemon-reload
sudo systemctl enable --now pulsar-relay

curl --cacert ca.pem "https://$relay_ip/healthz"
sudo journalctl -u pulsar-relay -n 50 --no-pager
```

systemd 创建权限为 0700 的 `/var/lib/pulsar-relay` 和 `/run/pulsar-relay`。配对记录保存在前者，管理套接字位于后者。上线时开放中继的入站 TCP 443。两端客户端只需要到中继的出站权限。需要 IPv6 监听时，在 unit 的 `serve` 命令中显式加上 `--listen '[::]:443'`。 [systemd 服务目录与权限](https://www.freedesktop.org/software/systemd/man/latest/systemd.exec.html)

同一 CA 下续签时，从生成服务私钥开始重复签发步骤，核对实际 IP 后安装到新目录，例如 `tls-002`。更新配置路径再重启。

```sh
sudo install -d -o root -g pulsar-relay -m 0750 /etc/pulsar-relay/tls-002
sudo install -o root -g pulsar-relay -m 0640 server.pem server-key.pem /etc/pulsar-relay/tls-002/
sudo ln -s tls-002 /etc/pulsar-relay/.current-next
sudo mv -Tf /etc/pulsar-relay/.current-next /etc/pulsar-relay/current
sudo systemctl restart pulsar-relay
curl --cacert ca.pem "https://$relay_ip/healthz"
```

更换 CA 时，先向客户端分发同时包含新旧根证书的 PEM 文件，以 `--ca-file` 指定该文件并重启客户端，然后切换服务证书。确认两端可以重连后，可用只包含新根证书的 PEM，或改用内置新根证书的新版客户端。每次中继重启都会中断在线会话，客户端用原配对信息重新加入。

## 配对与传输

Windows 便携包首次启动时自行登记配对。连接成功后，打开托盘菜单的 **Copy pairing code** 或 **Show pairing code**，通过私密渠道将完整配对码交给另一端。客户端可在无回显提示中粘贴，也可从受限的 ASCII 文本文件中读取完整码。

也可从 Linux 或 Windows 命令行创建配对。以下命令适用于已内置中继地址、CA 和令牌的匹配构建。

```sh
pulsar-transfer create
pulsar-transfer join
pulsar-transfer join --code-file ./pair-code.txt
```

`create` 显示新的完整码、供旧客户端使用的配对 ID 和旧格式码，同时占用一个在线名额。用 `create --code-file ./pair-code.txt` 将完整码写入一个新文件。已有旧客户端和旧中继数据时，继续使用 `join PAIR_ID --code-file ./legacy-code.txt`，也可省略文件路径，按提示输入旧格式码。

未内置地址时追加 `--relay wss://203.0.113.20/v1/ws`，IP 换成实际地址。四个客户端命令都接受 `--ca-file` 和 `--token-file`。文件路径用于覆盖对应内置值。中继和客户端若需更换令牌，在两端同时指定含同一令牌的文件。空白、不可读或格式无效的显式文件会报错。普通构建的 `create`、`join` 仍可按提示输入访问令牌，`send`、`receive` 和中继 `serve` 则要求 `--token-file`。

- 输入一行 UTF-8 文本并回车。文本上限为 8 KiB。
- 输入 `/send C:\Data\中文 文件.zip` 或 `/send "/home/me/中文 文件.zip"`。路径可以包含空格。
- 入站文件默认放在 `./received`，可用 `--receive-dir` 指定。目标文件完成校验后发布，重名时依次尝试 `文件 (1).zip`、`文件 (2).zip`。
- 退出用 `/quit`。掉线后用原完整码执行 `join`。等待双方在线后手动重发未确认的文件。

配对码可长期复用，同一配对最多两个在线连接。Linux 中继管理员可在本机刷新配对码。

```sh
sudo /usr/local/bin/pulsar-relay rotate-code PAIR_ID --share-code
```

命令通过受限的 Unix 套接字更新配对记录、关闭在线连接并在管理终端显示新码。省略 `--share-code` 时显示旧客户端使用的格式。旧码立即失效，新码在中继重启后继续有效。非默认运行目录在启动和刷新时使用同一个 `--runtime-dir`。便携接收端按 [Windows 刷新步骤](docs/windows-receiver.md#刷新配对码)导入新码。

### 脚本一次性发送

`send` 加入已有配对，等待另一端在线，发送一次后关闭连接。每次选择 `--text` 或 `--file`。内置地址和令牌的 Linux 构建只需提供完整配对码文件。

```sh
./pulsar-transfer send --code-file ./pair-code.txt --text '备份已完成'
./pulsar-transfer send --code-file ./pair-code.txt --file './备份 文件.zip'
```

Windows Server 2012 R2 PowerShell 用法相同。

```powershell
.\pulsar-transfer.exe send --code-file .\pair-code.txt --text '备份已完成'
.\pulsar-transfer.exe send --code-file .\pair-code.txt --file '.\备份 文件.zip'
```

省略 `--code-file` 和配对 ID 会提示输入完整码。脚本应以文件路径提供凭据。使用旧格式时保留 `send PAIR_ID --code-file ./legacy-code.txt`，也可继续提供旧的中继地址、CA 和令牌文件参数。

- 文件退出码为 `0` 时，接收端已核对文件大小和 SHA-256，落盘发布文件并返回回执。收到回执后，客户端尝试完成 WebSocket 关闭握手。
- 文本沿用 Relay 0.1.0 的转发语义。退出码为 `0` 时，整条文本已写给中继且 WebSocket 关闭握手已完成。对端实收可在交互输出或后台接收日志中核对。正文上限为 8 KiB UTF-8。
- `--connect-timeout` 限制 TCP、TLS、WebSocket 升级和配对的总时间。`--peer-timeout` 限制加入后等待对端的时间。`--idle-timeout` 限制传输中等待下一次进展的时间，持续传输的文件可以超过该时长。三项均为正整数秒，默认各 30 秒。
- 失败原因写入标准错误，退出码为非零。每次调用只尝试连接一次。脚本可用 Linux 的 `$?` 或 PowerShell 的 `$LASTEXITCODE` 读取退出码并决定是否重试。

### 后台接收

`receive` 可自动登记并保存配对，也可无交互地从文件加载配对。一次性发送端退出后，接收端继续在线等候下一次发送。Linux 示例适用于预置地址、CA 和令牌的构建。

```sh
./pulsar-transfer receive --auto-pair \
  --receive-dir /var/lib/pulsar/inbox --state-dir /var/lib/pulsar/state

./pulsar-transfer receive --code-file /etc/pulsar/private/pair-code.txt \
  --receive-dir /var/lib/pulsar/inbox --state-dir /var/lib/pulsar/state
```

将接收状态目录和指定的凭据文件限制为接收账号可访问。自动模式把完整码单独保存在状态目录的 `pairing.json`，启动与断线重连时复用。旧的 `receive PAIR_ID --code-file ./legacy-code.txt --token-file ./access-token --relay ...` 可继续使用。

接收进程使用原配对码按 1、2、4、8、16、30 秒的退避节奏重连，最长等待 30 秒后再次尝试。证书校验或 TLS 协商失败时保留故障状态和错误详情，继续退避。配置、身份验证或配对码有误时记录故障并以非零状态退出。修正配置或更新凭据后重新启动接收进程。已中断的文件需要发送端重发。

- `--receive-dir` 默认是 `./received`。完整文件通过大小和 SHA-256 校验并落盘后发布，再返回回执。接收中的文件位于接收目录下的 `.pulsar-incoming`，断线或取消时清理。进程被强制结束时，下次启动会清理中断留下的临时文件。
- `--state-dir` 在 Linux 默认是 `./pulsar-state`，Windows 自动配对默认使用 `%LOCALAPPDATA%\Pulsar\state`，其他接收模式默认使用 `%ProgramData%\Pulsar\state`。使用专用本机目录，同一个状态目录只运行一个接收进程。
- `receive.log` 以 UTF-8 JSON Lines 保存收件、错误、连接事件以及实收文本。字段 `at` 是 Unix 秒。Linux 可用 `tail -f /var/lib/pulsar/state/receive.log` 查看。状态快照 `status.json` 记录心跳、当前进度与最近八笔收件，空闲时约每 5 秒更新，接收文件时至多每秒刷新一次。限制日志目录的读取权限，文本正文保存在其中。
- 在 Linux 用 Ctrl+C 或 SIGTERM 正常停止。Windows 在任务计划程序中独立启动和停止接收任务。托盘可在登录后随时打开和退出。 [Windows 便携版安装与操作](docs/windows-receiver.md)

## 验收

本次验收结果见[首启配对验收](docs/pairing-validation.md)。

`tests/e2e.py` 用独立的临时证书和回环中继验证登录、证书错误、复用、刷新、重启、并发传输、写入失败和断线清理，并核对 1 GiB 文件的 SHA-256。测试会确认内置 CA 拒绝由临时 CA 签发的证书，并以显式 `--ca-file` 信任临时 CA。它也用关闭的标准输入运行 `send`，核对交互接收端收到的正文、文件 SHA-256、回执后退出和失败退出码。用 `--compat-binaries` 指向存放旧版 Linux 中继和客户端的目录可复验互通。

`python3 tests/receive_e2e.py target/release` 验证无人值守接收、连续发送、断线重连、临时文件清理和故障状态。可用 `--relay` 指定旧中继所在目录，用 `--sender` 指定旧版一次性发送客户端的可执行文件。

`tests/pairing_e2e.py` 使用带合成默认令牌的 Linux 构建验证首启、幂等登记、并发、双端覆盖、刷新、重连和单码收发。用 `--reconfigured`、`--explicit-binaries` 和 `--legacy-binaries` 分别加入更换默认值、未内置默认值和旧库的验证。

在 Windows Server 2012 R2 x64 上复验时，将 EXE、启动脚本和测试凭据放在本机工作目录。用为目标 IP 签发的证书启动测试中继。使用独立测试 CA 时，将测试根证书传给 `--ca-file`。要在隔离环境复验默认信任路径，使用为该测试 CA 构建的客户端，省略 `--ca-file`，并从包目录移走测试根证书。

1. 运行 `.\pulsar-transfer.exe --version`，确认返回版本信息。
2. 在 Linux 上运行 `create`，使用配对 ID 和码在 Windows 上运行 `join`。在两个终端分别发送一行中文。
3. 双向发送空文件和带中文及空格的文件名。发送一个 1 GiB 文件，并用 PowerShell `Get-FileHash -Algorithm SHA256` 与 Linux `sha256sum` 对照。重发同名文件并核对两个文件。
4. 以普通用户将 `--receive-dir` 指向已有普通文件，验证接收失败会反馈给发送端。传输中结束发送端，检查接收端清除了 `.pulsar-*.part`。
5. 分别使用错误 CA、为其他 IP 签发的服务证书、已过期的服务证书连接。三个连接都应在 WSS 升级前失败。可以用 `openssl s_client -tls1_2 -cipher ECDHE-ECDSA-AES128-GCM-SHA256 -verify_ip "$relay_ip" -verify_return_error -CAfile ca.pem -connect "$relay_ip:443"` 核对 TLS 1.2 套件。
6. 结束其中一端再用原码加入。用第三端尝试加入，然后刷新配对码并重启中继，验证连接退出、旧码失效和新码复用。
7. 保持 Linux 交互接收端在线，在 Windows 上执行 `send --text` 和 `send --file` 示例。核对 Linux 收到的正文和文件哈希、Windows 文件回执后的退出码。关闭 Linux 接收端并带 `--peer-timeout 2` 再次运行，核对错误和非零退出码。
8. 用内置测试地址、CA 和合成令牌的客户端复验双击启动。用干净的本机测试账号解压便携包，双击脚本。确认日志出现 `relay_connected`，从托盘查看并复制完整码，用 Linux 单码发送文本和文件，然后重启接收端及中继确认原码有效。

## 传输协议

WebSocket 文本帧为 JSON，对象的 `type` 标识消息。文件经过提议、接收端就绪、数据块、完整性检查和接收回执。二进制帧以 8 字节大端传输 ID 开头，每块携带最多 64 KiB 文件数据。每个方向允许一份文件，未确认数据窗口为 1 MiB。接收端写入同目录临时文件，校验大小和 SHA-256，落盘并发布后才发送回执。中继日志记录会话、故障和文件字节数。
