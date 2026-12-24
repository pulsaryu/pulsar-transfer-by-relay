# Pulsar 私有匹配构建

使用同一份私有构建输入生成 Linux 中继、Linux 客户端和 Windows 客户端。先按 [README](../README.md#构建)准备 Rust、MinGW-w64 和 OpenSSL。内置令牌会进入二进制和 Cargo 构建缓存，发布版应在清除了私有构建变量的独立输出目录中构建。私有包只交给获准接入该中继的人。

## 准备构建输入

以下使用 Bash，从仓库根目录执行。为每个部署生成一份新的 256 位随机令牌。再次构建同一部署时，使用原先保存在受限目录里的输入。Relay 的 TLS 服务私钥和 CA 签发私钥由部署方另行保管。

```bash
umask 077
pulsar_private=$(mktemp -d "$HOME/.local/share/pulsar-private.XXXXXXXX")
openssl rand -hex 32 > "$pulsar_private/default-token"
pulsar_relay='wss://203.0.113.20/v1/ws'
```

将地址换成部署的实际 IP 和端口。若使用其他 CA，在独立构建检出目录内将 `crates/transfer/certs/relay-ca.pem` 换成该 CA 的公共 PEM，再执行下面的命令。配套服务证书须包含实际 IP 的 SAN。

## 构建与校验

保持 shell 跟踪关闭。两个构建使用同一个令牌文件作为输入，令牌通过构建进程的环境传入。Cargo 会跟踪 `option_env!` 读取的环境变量，修改令牌或预置地址后重新执行以下构建即可。 [Cargo 变更检测](https://doc.rust-lang.org/cargo/reference/build-scripts.html#change-detection)

```bash
(
  set +x
  export PULSAR_DEFAULT_TOKEN
  PULSAR_DEFAULT_TOKEN=$(cat "$pulsar_private/default-token")
  export PULSAR_DEFAULT_RELAY="$pulsar_relay"
  export CARGO_TARGET_DIR="$pulsar_private/target"
  cargo build --locked --release --workspace
  CARGO_TARGET_X86_64_WIN7_WINDOWS_GNU_LINKER=x86_64-w64-mingw32-gcc-posix \
  RUSTFLAGS='-C target-feature=+crt-static' \
  cargo +nightly-2026-03-03 build --locked --release -Z build-std=std,panic_abort \
    --target x86_64-win7-windows-gnu -p pulsar-transfer --bins
)

pulsar_package="$pulsar_private/package"
pulsar_windows="$pulsar_private/target/x86_64-win7-windows-gnu/release"
install -d -m 0700 "$pulsar_package" "$pulsar_package/linux" "$pulsar_package/windows"
install -m 0700 "$pulsar_private/target/release/pulsar-relay" \
  "$pulsar_private/target/release/pulsar-transfer" "$pulsar_package/linux/"
install -m 0600 "$pulsar_windows/pulsar-transfer.exe" "$pulsar_windows/pulsar-tray.exe" \
  deploy/windows/Start-Pulsar.vbs "$pulsar_package/windows/"
(
  cd "$pulsar_package"
  sha256sum linux/pulsar-relay linux/pulsar-transfer windows/pulsar-transfer.exe \
    windows/pulsar-tray.exe windows/Start-Pulsar.vbs > SHA256SUMS
  sha256sum -c SHA256SUMS
)
```

私有交付目录为 `package`。将构建输入和 Cargo 缓存留在构建机的受限目录。接收方可运行 `sha256sum -c SHA256SUMS`，也可用 Windows PowerShell 的 `Get-FileHash -Algorithm SHA256` 核对清单。

## 使用匹配构建

- 在隔离机器用为相应 IP 签发的证书启动中继。私有匹配构建的 `serve` 可省略 `--token-file`。已有服务配置中显式指定令牌文件时，该文件优先。
- Windows 从便携包双击 `Start-Pulsar.vbs`。登记成功后在托盘复制完整配对码。
- Linux 用 `pulsar-transfer join` 粘贴完整码，或用 `pulsar-transfer send --code-file ./pair-code.txt --text '收到请查收'` 发送。为配对码文件设置仅当前用户可读的权限。
- 如需切换显式令牌，在中继和客户端提供同一值的 `--token-file`。便携脚本通过 `TokenFile` 设置路径。按 [Windows 操作说明](windows-receiver.md#刷新配对码)刷新配对码。
