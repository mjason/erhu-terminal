# Erhu

Erhu 将 Zellij 作为 Rust 库编译进同一个 `erhu` 命令。`erhu service` 在 Linux 上监听 QUIC，为远程终端附加、文件传输和网页预览提供 `erhu/2` 协议。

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

## Erhu 主题和 SPC 菜单

新会话默认使用 Erhu 深色主题。底栏左侧显示标签编号、前台进程图标和名称，中间显示资源摘要，右侧显示 SPC 快捷键及会话名。窄窗口优先保留快捷键提示。默认标签名随前台进程更新，手动设置的名称会保留。图标使用 Nerd Font，可在 [layout.kdl](crates/erhu/assets/layout.kdl) 将 `tab_process_icons` 改为 `"ascii"`。配色可在 [config.kdl](crates/erhu/assets/config.kdl) 调整。

内嵌 WASM 基于 [zjstatus v0.25.0](https://github.com/dj95/zjstatus/releases/tag/v0.25.0)，应用 [Erhu 补丁](crates/erhu/assets/vendor/zjstatus-erhu.patch) 后执行 `cargo +stable build --locked --release --target wasm32-wasip1 --bin zjstatus` 即可重建。日常构建直接使用随源码提供的 WASM。上游 [MIT 许可证](crates/erhu/assets/vendor/zjstatus.LICENSE) 随源码提供。

**按一次 `Ctrl-D` 打开右下角的 SPC 菜单**。默认的 Erhu 快捷键都从此进入。菜单关闭后，按键继续传给终端程序。默认绑定占用 `Ctrl-D`，包括 shell 原本用来输入 EOF 的场景。下表中的 `SPC` 指这次 `Ctrl-D`。

| 按键 | 操作 |
| --- | --- |
| `SPC s` / `SPC v` | 向下 / 向右分屏 |
| `SPC p` / `SPC t` | 从列表切换窗格 / 标签页 |
| `SPC n` | 创建标签页 |
| `SPC /` | 搜索当前窗格的历史输出 |
| `SPC m` | 打开资源监控 |
| `SPC c` | 查看 Codex App Server 和最近对话 |
| `SPC w m h/j/k/l` | 将焦点移到左 / 下 / 上 / 右侧 pane |
| `SPC w r g` / `SPC w r s` | 放大 / 缩小当前 pane |
| `SPC w f` / `SPC w x` | 切换当前 pane 的全屏状态 / 关闭当前 pane |
| `SPC w a` | 显示或隐藏浮动 pane |
| `SPC e n` | 创建并切换到一个自动命名的新会话 |
| `SPC e s` | 从运行中的会话列表切换当前客户端 |
| `SPC e m` | 打开会话管理界面 |
| `SPC e t` | 接管当前会话，分离其他附加客户端 |
| `SPC e d` | 从会话分离 |

用 `Ctrl-D`、`/` 搜索当前窗格的滚动缓冲区。输入关键词后按 `Enter`，用 `n`、`p` 跳到下一处或上一处，按 `/` 输入新关键词，按 `Esc` 回到实时输出。

分离后可用同名重新连接，运行中的程序和窗格都保留。退出最后一个终端会结束该会话，服务运行时会自动重建 `main`。Erhu 默认关闭布局自动保存，同名新会话按默认布局启动。旧版本已有的快照仍可能在 `erhu list-sessions` 中显示为 `EXITED`，可以用 `erhu delete-session <会话名>` 清理对应的旧快照。

## 资源监控

底栏右侧显示 CPU、系统内存和可用的 NVIDIA GPU 利用率。空间不足时先隐藏资源摘要。按 `Ctrl-D`、`m` 打开浮动监控面板，查看每个逻辑 CPU 的利用率、内存和逐卡 GPU 指标。上下键或 `j`、`k` 滚动，`Esc` 或 `q` 关闭。也可以直接运行 `erhu stats`，或者用 `erhu stats --once` 打印一份快照。

运行中的会话在同一用户的临时目录共用每秒更新的快照。Linux 通过 `/proc` 采集 CPU 和内存，有 NVIDIA 驱动时动态加载 NVML。没有独立显存指标的 NVIDIA GB10 显示共享系统内存。macOS 使用 Mach 接口提供每核 CPU 和内存，Apple Silicon 标记为统一内存。macOS 目前没有 GPU 利用率采集。通过 SSH 或 QUIC 打开远端会话时，监控显示远端机器的指标。

## Erhu Codex

运行 `erhu service` 后，在项目目录执行 `erhu-codex`，打开原生 Codex TUI。工作目录取自调用命令的地方，也可以用 `erhu-codex -C /path/to/project` 显式指定。安装器提供 `erhu-codex` 命令，Erhu 窗格里也会注入同名命令。从源码试用可以运行 `target/debug/erhu codex`。

- `erhu-codex resume THREAD_ID` 恢复已有的 Codex 对话。
- `erhu-codex server start` 启动共享的 App Server，`server status` 查看状态，`server stop` 停止它。第一次打开对话也会自动启动。
- Codex 的安装、登录与更新沿用原生 Codex CLI。已验证 Codex CLI 0.172.0。Erhu 使用主机上的 Codex，服务账号可通过环境变量 `ERHU_CODEX_BIN` 指定可执行文件。如果 Codex 依赖 NVM 的 Node.js，远端首次启动前应把相应的 bin 目录加入服务的 PATH，或者先在本机运行 `erhu-codex server start`。

按 `Ctrl-D`、`c` 查看 App Server 状态、版本、控制端数量和最近 20 段对话。选择对话可看目录和 thread ID，按 `r` 刷新。用 `s` 启动 App Server，或按 `x`、`y` 确认停止。

退出本机 TUI 会交出对话控制权。远端客户端可以用同一个 thread ID 连接。若要交接正在跑的回合，关闭本机终端即可。Codex 自带的中断操作会结束当前回合。停止整个 App Server 或重启 `erhu service` 会中断在跑的回合，仍可恢复已保存的对话。Swift 对接见 [Codex QUIC 协议](docs/remote-protocol.md#codex)。

## 会话管理

`erhu ls` 列出执行命令的机器上的运行会话和已退出的会话。脚本可以用 `erhu ls --no-formatting` 获得无颜色的列表。在 Erhu 会话内外均可运行 `erhu sessions` 打开管理界面，会话内也可按 `Ctrl-D`、`e`、`m`。

用上下键选择，`Enter` 连接或恢复会话，`r` 刷新列表。按 `x` 或 `Delete` 打开确认界面，再按 `y` 确认。选中 **Running** 会结束会话及其进程，选中 **Exited** 会删除该会话的快照。`main` 标为 **Managed**，停止和删除操作会被拒绝。按 `n` 或 `Esc` 取消确认，按 `Esc` 关闭管理界面。

菜单底部显示当前选中操作的说明。可以按显示的快捷键、用鼠标选择，或用上下方向键移动后按 `Enter`。在方向焦点子菜单里，`h/j/k/l` 直接执行操作。按 `Backspace` 或左方向键返回上一级，按 `Esc`、`Space` 或再按一次 `Ctrl-D` 关闭菜单。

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

## 安装和部署

从源码运行 `cargo build --release --locked -p erhu` 后执行 `./install.sh`。发行包包含预编译 Erhu，也可直接运行包内的安装器。服务端的证书、令牌、systemd 安装、升级和回滚见 [安装和部署指南](docs/deployment.md)。

## 前台启动

用普通 Unix 用户启动服务。准备 PEM 格式的服务端证书链和私钥，证书的 SAN 须包含客户端使用的主机名或 IP。以下命令生成一个新的 256 位令牌。

```sh
umask 077
mkdir -p .erhu-local
openssl rand -hex 32 > .erhu-local/token
erhu service --listen 0.0.0.0:28473 \
  --cert server-chain.pem --key server-key.pem --token-file .erhu-local/token
```

把用于信任服务端的 CA 证书和令牌文件交给客户端。令牌授予该 Unix 用户的交互式终端访问权限。服务启动时读取令牌，轮换后重启服务。

```sh
erhu connect server.example.com --port 28473 \
  --ca ca.pem --token-file .erhu-local/token
```

服务在启动时自动准备 `main`。连接时省略会话名即可进入 `main`，服务会在它意外退出后重新创建。用 `Ctrl-D`、`e`、`n` 创建一个新会话，用 `Ctrl-D`、`e`、`s` 在已有会话间切换。`main` 在管理界面标记为 **Managed**，普通会话可继续停止和删除。

```sh
erhu remote-ls server.example.com --ca ca.pem --token-file .erhu-local/token
erhu connect server.example.com work --ca ca.pem --token-file .erhu-local/token
```

同一标签页中的多个可写客户端会共同约束其尺寸。使用 `erhu connect … --takeover` 可以分离同一会话中的其他 Erhu 远端客户端，再以当前终端尺寸重绘。桌面客户端接入见 [接管协议](docs/remote-protocol.md#接管并重绘)。

默认监听地址是 `127.0.0.1:28473`。客户端断线时退出本次 attach，重跑 `erhu connect` 可以重新接入。用 systemd 重启服务时，服务创建的会话及其窗格进程会一起退出，服务启动后会创建新的 `main`。

## 文件传输与网页预览

新开的 Erhu 窗格会把私有命令目录加入自己进程的 `PATH`。在原来的 shell 中输入命令，用 `Tab` 补全路径。相对路径从当前窗格的工作目录解析。

```sh
erhu-get ./dist
erhu-put ./assets
erhu-wv ./dist/index.html &
```

`erhu-get` 把远端文件或目录交给客户端。`erhu-put` 接收客户端选中的文件或目录。已有目录作为接收容器，其他路径作为精确目标。`erhu-wv` 以入口文件的父目录为站点根，命令在运行期间提供预览。停止后台任务会结束远端预览。

单个远端客户端时直接交付。多端同时连接时，例如 `erhu-wv --to macbook ./dist/index.html &`。客户端在连接时使用 `--name macbook` 指定名称。普通文件操作用远端 shell 用户的权限。需要提权时加 `--sudo`，由该终端里的 sudo 授权这个命令。上传默认拒绝同名目标，可以用 `--overwrite` 替换现有非目录目标。

同一用户和 `ZELLIJ_SOCKET_DIR` 下由一个 `erhu service` 接收窗格发来的文件命令。服务端和窗格使用相同的会话运行目录。

命令行客户端显式开启本机操作。文件路径都是本机路径，`--upload` 仅供下一次上传请求使用。`--open-preview` 在本机浏览器打开预览。

```sh
erhu connect server.example.com work --name macbook --ca ca.pem \
  --token-file .erhu-local/token --receive-dir ./downloads \
  --upload ./photos --open-preview
```

## Swift 原生客户端接入

Swift 客户端使用 Network.framework 和 SwiftTerm，通过同一连接接收终端和文件操作。接入见 [远程协议 erhu/2](docs/remote-protocol.md)。持续输出时的输入发送、ANSI 解析、绘制调度和验收见 [客户端低延迟接入](docs/remote-protocol.md#持续输出时的交互延迟)。

## 版本更新

Erhu 把 Zellij、默认布局和插件一起编进单个二进制。每次更新从选定的 Git 版本构建，或安装该版本的发行包。在仓库根目录执行：

```sh
cargo build --release --locked -p erhu
./install.sh
erhu --version
```

先在服务端和客户端构建同一个版本，再按部署指南更新 systemd 单元并重启服务。重启会断开远端连接并结束服务创建的会话。重新连接即可进入新版服务创建的 `main`。

制作正式发行版时更新 workspace 版本并打 Git 标签，为每个平台发布对应二进制和校验和。保留上一版二进制，回滚时切回它并重启服务。应用版本号和 QUIC ALPN 分别管理。改变线上帧格式时同步更新协议文档和客户端。
