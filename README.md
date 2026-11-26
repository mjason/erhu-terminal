# Erhu

Erhu 将 Zellij 作为 Rust 库编译进同一个 `erhu` 命令。`erhu service` 在 Linux 上监听 QUIC，接到请求后为 `erhu attach` 分配一个 PTY。远程终端 CLI 和未来的 SwiftTerm 客户端共享 `erhu/1` 协议。

| Crate | 职责 |
| --- | --- |
| `erhu` | 单一可执行文件。运行 Zellij distribution，分发 `service` 和 `connect`。 |
| `erhu-protocol` | 无第三方依赖的帧头和消息编码。 |
| `erhu-quic` | Quinn、TLS、令牌认证、远程终端转发。 |
| `erhu-spc` | 编译进 distribution 的 Zellij WASM 插件，提供 Space 菜单。 |
| `erhu-tty` | Unix TTY、PTY、窗口大小和本地终端模式恢复。 |

## 构建

使用 Rust 2024 edition 和 Cargo resolver 3。默认构建内嵌 Zellij，并自动将 Erhu 的 Space 菜单编译成 WASM。Linux 完整构建需要 pkg-config 和 OpenSSL、SQLite 的开发库，例如 Debian/Ubuntu 的 `libssl-dev` 和 `libsqlite3-dev`。嵌入层关闭了 Zellij 的可选桌面终端和 Web 服务。

```sh
rustup target add wasm32-wasip1
cargo build --locked    # 完整 erhu
cargo check-fast        # 检查 CLI 和 QUIC 路径，跳过编译 Zellij
cargo test-fast         # 检查并测试 protocol、QUIC、TTY crates
cargo fmt --all --check
```

一个工作区共用 Cargo 的依赖缓存和默认 target 目录。开发 profile 为工作区保留行号，关闭依赖的调试信息。Cargo 仍需解析可选依赖，所以首次运行 fast 命令也需要访问 crates.io 或具备完整 registry 缓存。

## Vim 风格操作和 Space 菜单

会话启动时进入终端输入模式。**按一次 `Ctrl-d` 立即进入普通模式，400 毫秒内再按一次直接打开 Space 菜单**。两次之间的其他输入会打断手势。也可以在普通模式按 `Space` 打开菜单。Erhu 在终端输入模式会接管 `Ctrl-d`，pane 里的程序因此收不到原本的 `Ctrl-d`（例如 shell 的 EOF）。

在普通模式里用 `h`、`j`、`k`、`l` 移动 pane 焦点。按 `i` 或 `Esc` 回到终端输入。

| 按键 | 操作 |
| --- | --- |
| `SPC w s` / `SPC w v` | 向下 / 向右分屏 |
| `SPC w w` | 列出当前 tab 的终端 pane，并跳转到所选 pane |
| `SPC w f` / `SPC w x` | 切换当前 pane 的全屏状态 / 关闭当前 pane |
| `SPC t n` / `SPC t t` | 创建 tab / 从实时 tab 列表中切换 |
| `SPC s d` | 从会话分离 |

`Space` 菜单在终端右下角打开，底部显示当前选中操作的说明。可以直接按显示的快捷键、用鼠标选择，或用 `j/k` 和方向键移动后按 `Enter`。按 `Backspace` 或左方向键返回上一级，按 `Esc` 或 `Space` 关闭菜单。

菜单标签和键位提示使用英文。说明文字支持通过 Zellij 插件配置覆盖，缺省时显示英文。例如在 Erhu 的 `config.kdl` 中加入：

```kdl
plugins {
    erhu-spc location="zellij:erhu-spc" {
        description.panes "管理分屏和终端窗格。"
        description.split-right "在当前窗格右侧打开新终端。"
    }
}
```

可覆盖的说明键位于 [descriptions.rs](crates/erhu-spc/src/descriptions.rs)。说明的语言可按配置选择。

## 启动

先在服务端创建一个由当前用户持有的会话。

```sh
erhu attach --create work
```

在服务端另一终端以同一个 Unix 用户启动服务。准备 PEM 格式的服务端证书链和私钥，证书的 SAN 须包含客户端使用的主机名或 IP。以下命令生成一个新的 256 位令牌。

```sh
umask 077
mkdir -p .erhu-local
openssl rand -hex 32 > .erhu-local/token
erhu service --listen 0.0.0.0:4433 \
  --cert server-chain.pem --key server-key.pem --token-file .erhu-local/token
```

把用于信任服务端的 CA 证书和令牌文件交给客户端。令牌授予该 Unix 用户的交互式终端访问权限。服务启动时读取令牌，轮换后重启服务。

```sh
erhu connect server.example.com work --port 4433 \
  --ca ca.pem --token-file .erhu-local/token
```

默认监听地址是 `127.0.0.1:4433`。客户端断线时退出本次 attach，重跑 `erhu connect` 可以重新接入。跨 `erhu service` 重启保留会话时，让会话和服务分别由独立进程或服务单元托管。

## SwiftTerm 接入协议

QUIC 使用 ALPN `erhu/1`。握手完成后，客户端打开一条双向流并发送 `Attach`。每帧由 **1 字节类型 + 4 字节大端 payload 长度 + payload** 组成。payload 上限为 16 KiB，接收端要处理分段读取及一次读取包含多帧的情况。

| 类型 | 方向 | Payload |
| --- | --- | --- |
| 1 `Attach` | 客户端 → 服务端 | 32 字节二进制令牌，接 2 字节大端列数和 2 字节大端行数，最后是会话名 |
| 2 `Ready` | 服务端 → 客户端 | 空，表示桥接进程已启动 |
| 3 `Input` | 客户端 → 服务端 | 原始键盘或粘贴字节 |
| 4 `Output` | 服务端 → 客户端 | PTY 原始输出字节 |
| 5 `Resize` | 客户端 → 服务端 | 2 字节大端列数，接 2 字节大端行数 |
| 6 `Detach` | 客户端 → 服务端 | 空 |
| 7 `Exit` | 服务端 → 客户端 | 4 字节大端有符号退出码 |
| 8 `Error` | 服务端 → 客户端 | UTF-8 错误信息 |

列数与行数范围为 1 到 1000。会话名为 1 到 64 个 ASCII 字母、数字、连字符或下划线，首字符为字母或数字。`Attach` 中的令牌是从文件内的 64 个十六进制字符解码所得的 32 字节值。SwiftTerm 将 `Output` 的原始字节交给终端解析器，通过 delegate 发送 `Input` 和 `Resize`。Swift 客户端工程留待下一阶段。
