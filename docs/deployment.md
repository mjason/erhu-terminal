# 安装和部署 Erhu

## 安装发行包

Ubuntu 24.04 是首发构建基线。根据 `uname -m` 选择 `x86_64` 或 `aarch64` 包。目标机器需要 OpenSSL 3 和 zlib 的运行库。Ubuntu 24.04 对应 `libssl3t64` 和 `zlib1g`。配置服务端证书时还需要 `openssl` 命令。

使用预编译版一键安装到当前用户目录：

```sh
curl -fsSL https://github.com/mjason/erhu-terminal/releases/latest/download/get-erhu.sh | sh
export PATH="$HOME/.local/bin:$PATH"
erhu --version
```

指定版本时，在管道右侧使用 `ERHU_VERSION=v0.1.1 sh`。安装到系统目录时使用 `sudo sh -s -- --system`。需要部署 systemd 服务时，下载完整发行包以取得下文的证书脚本及服务单元。

也可以从同一个 GitHub Release 下载对应的 `.tar.gz` 和 `.tar.gz.sha256`。在下载目录中校验、解包并安装。这里以 ARM64 为例。

```sh
package=erhu-v0.1.1-linux-aarch64.tar.gz
sha256sum -c "$package.sha256"
tar -xzf "$package"
cd "${package%.tar.gz}"
./install.sh
export PATH="$HOME/.local/bin:$PATH"
erhu --version
```

默认安装到 `~/.local/bin/erhu`。需要供所有账户使用时，执行 `sudo ./install.sh --system`，安装到 `/usr/local/bin/erhu`。可通过 `command -v erhu` 检查当前命中的路径。Erhu 在会话内提供 `erhu-get`、`erhu-put` 和 `erhu-wv`。

## 从源码构建

在 Ubuntu 24.04 上安装编译依赖，再从仓库根目录执行。

```sh
sudo apt-get install build-essential cmake pkg-config libssl-dev libsqlite3-dev
cargo build --release --locked -p erhu
./install.sh
```

`cargo build` 会直接编译 Rust SPC 菜单，无需 WASM 构建目标。`./scripts/package-release.sh` 将当前平台的构建打包到 `target/dist/`，并生成 SHA-256 校验文件。

## 配置服务端授权

用拥有 Erhu 会话的普通 Unix 用户运行服务。客户端通过 TLS 验证服务身份，再用共享令牌认证。持有令牌的客户端可以访问这个用户的 Erhu 会话，因此请通过受保护的渠道交付令牌，按需给远程开发开独立 Unix 账户。

在源码或发行包目录中执行以下任一个命令。DNS 名或 IP 必须与客户端连接时输入的地址一致。

```sh
./deploy/setup-server.sh --dns dev.example.com
# 如果客户端使用 IP 地址连接
./deploy/setup-server.sh --ip 192.0.2.10
```

脚本在 `${XDG_CONFIG_HOME:-$HOME/.config}/erhu/credentials/` 下生成一年有效的自签名服务证书和一个随机 256 位令牌。目录权限为 `0700`，文件权限为 `0600`。再次运行时会保留已有凭据。

| 文件 | 用途 |
| --- | --- |
| `server-chain.pem` | 服务端读取的证书 |
| `server-key.pem` | 服务端私钥，留在服务器 |
| `ca.pem` | 客户端信任的证书 |
| `token` | 服务和获授权的客户端共用 |

已有 CA 签发的证书时，可直接在同一目录放入 `server-chain.pem`（服务证书在前，随后是中间证书）和 `server-key.pem`，并用 `openssl rand -hex 32` 生成 `token`。客户端的 `--ca` 使用签发链对应的受信任根证书。自签名证书到期换发后，要先把新的 `ca.pem` 交给客户端。生产私钥和令牌请保存在该账户可读的私有目录。

## 安装和管理 systemd 服务

从源码或发行包目录执行。服务单元通过用户的 `~/.local/bin` 或系统的 `/usr/local/bin` 找到 `erhu`。下列命令在部署账户下运行。

```sh
config="${XDG_CONFIG_HOME:-$HOME/.config}"
install -d -m 0755 "$config/systemd/user"
install -m 0644 deploy/erhu.service "$config/systemd/user/erhu.service"
systemctl --user daemon-reload
```

默认监听 `127.0.0.1:28473`。要接收远端连接，在启动前编辑 `$config/erhu/service.env`，例如加入以下一行，将示例 IP 换成服务器的 VPN 或局域网地址。网络或防火墙需要允许客户端访问 **UDP** 端口。

```ini
ERHU_LISTEN=192.0.2.10:28473
```

如设置了自定义 `XDG_CONFIG_HOME`，让登录 shell 和 systemd 用户管理器使用同一值。服务和会话应使用同一个 Unix 用户与相同的 `ZELLIJ_SOCKET_DIR`、`TMPDIR`。默认情况下保持它们未设置即可。

```sh
systemctl --user enable --now erhu.service
systemctl --user status erhu.service
journalctl --user -u erhu.service -f
```

修改监听地址或凭据后执行 `systemctl --user restart erhu.service`。临时停用用 `systemctl --user stop erhu.service`，关闭自启并停止用 `systemctl --user disable --now erhu.service`。需要开机启动并在退出登录后运行时，管理员可执行 `sudo loginctl enable-linger "$(id -un)"`。

升级已有部署时，`service.env` 中的 `ERHU_LISTEN` 会覆盖新默认值。迁移端口时同步更新防火墙规则和客户端的 `--port`。新版客户端省略 `--port` 时使用 `28473`。

## 远程剪贴板

服务创建的会话默认使用 `ERHU_REMOTE_CLIPBOARD=1`。若窗格没有预设 `SSH_TTY`，Erhu 会将它设为该窗格的伪终端路径，供依赖此变量的程序识别远程终端。连接仍使用 QUIC。已有的 `SSH_TTY`、`SSH_CONNECTION`、`DISPLAY` 和 `WAYLAND_DISPLAY` 保持原值。

如果其他工具因此改变了行为，可以在 `service.env` 中加入 `ERHU_REMOTE_CLIPBOARD=0`。这只关闭自动设置 `SSH_TTY` 的行为，程序主动发送的 OSC 52 仍会转发。

设置在服务创建会话时生效。重新连接不会改变已运行的 shell 或 Codex 进程。使用随附的 systemd 单元时，重启会结束服务创建的会话，请先保存工作。

## 创建会话并连接

服务会创建并维护 `main`。客户端带着可信的 `ca.pem` 和权限为 `0600` 的 `token` 直接连接。

```sh
erhu connect dev.example.com --port 28473 --ca ./ca.pem --token-file ./token
```

在 `main` 里按 `Ctrl-D`、`e`、`n` 创建并切换到新会话。要指定新会话名，可以在服务器窗格里运行 `erhu attach --create-background work`，再从 SPC 切换。按 `Ctrl-D`、`e`、`d` 分离并保留当前会话。

客户端可单独查询运行中的会话，并显式连接相应名字。

```sh
erhu remote-ls dev.example.com --port 28473 --ca ./ca.pem --token-file ./token
erhu connect dev.example.com work --port 28473 --ca ./ca.pem --token-file ./token
```

`main` 不能通过 Erhu 的会话管理菜单停止或删除。若底层进程崩溃或最后一个 shell 退出，服务会重建 `main`，原先附加的客户端可重连。

## 轮换令牌、升级及回滚

如果要撤销旧令牌，在服务端运行下面的命令。它会替换令牌并重启服务。随后将新令牌交付给仍需访问的客户端。

```sh
credentials="${XDG_CONFIG_HOME:-$HOME/.config}/erhu/credentials"
(
    umask 077
    next=$(mktemp "$credentials/.token.XXXXXX") || exit 1
    trap 'rm -f -- "$next"' EXIT
    openssl rand -hex 32 > "$next" && mv -fT -- "$next" "$credentials/token"
) && systemctl --user restart erhu.service
```

升级时先在服务端和客户端准备同一版本，执行新版包中的 `./install.sh`，再重启服务。安装器使用同目录原子替换，保留 `erhu.previous`。回滚时运行 `./install.sh "$HOME/.local/bin/erhu.previous"` 再重启。系统安装使用 `sudo ./install.sh --system /usr/local/bin/erhu.previous`。

Erhu 的 systemd 用户单元使用 `KillMode=process`。停止或重启 `erhu.service` 只会重启 QUIC 网关进程，**已运行的 Zellij 会话、标签页及窗格内的程序（如 Claude Code / Codex）都会保留**。网关在优雅退出时会将活跃与休眠窗口的会话恢复标识持久化到运行目录（`0600`），新服务启动后自动恢复，ErhuX 可直接重连回原有会话和标签页。升级旧部署时，先用新版 `deploy/erhu.service` 更新用户单元，执行 `systemctl --user daemon-reload`，再重启服务。

## 下载 main 的预编译包

每次推送到 `main` 都会为 Linux x86_64 和 aarch64 构建预编译包，也可以在 GitHub Actions 中手动运行 Release Erhu。打开对应提交的工作流运行，在 Artifacts 中选择 `erhu-linux-x86_64` 或 `erhu-linux-aarch64`。解开下载的 ZIP 后，按本文开头的步骤校验并安装其中的发行包。稳定版从 GitHub Releases 匿名下载。

## 发布到 GitHub

在本项目的 GitHub 仓库配置远端后，将工作区版本与计划发布的 Git 标签对齐。例如 `Cargo.toml` 中版本为 `0.1.1` 时，使用 `v0.1.1`。提交版本变更，再推送提交和标签。

```sh
git push origin main
git tag -a v0.1.1 -m 'Erhu v0.1.1'
git push origin v0.1.1
```

标签触发 [发布工作流](../.github/workflows/release.yml)。两个架构分别构建和跑集成测试，全部通过后创建 GitHub Release，上传压缩包、各自的校验文件和 `SHA256SUMS`。
