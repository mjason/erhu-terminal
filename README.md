# Erhu

Erhu 将 Zellij 作为 Rust 库编译进同一个 `erhu` 命令。`erhu service` 在 Linux 上监听 QUIC，为远程终端附加、文件传输和网页预览提供 `erhu/2` 协议。

## Linux 一键安装

在 x86_64 或 ARM64 Linux 上运行以下命令，安装器会选择最新稳定版、校验 SHA-256，再安装到 `~/.local/bin/erhu`。

```sh
curl -fsSL https://github.com/mjason/erhu-terminal/releases/latest/download/get-erhu.sh | sh
```

构建基线为 Ubuntu 24.04。需要配置远程服务和证书时，参见 [安装和部署](docs/deployment.md)。也可以从 [GitHub Releases](https://github.com/mjason/erhu-terminal/releases/latest) 手动下载。

| Crate | 职责 |
| --- | --- |
| `erhu` | 单一可执行文件。运行 Zellij distribution，分发 `service` 和 `connect`。 |
| `erhu-protocol` | 无第三方依赖的帧头和消息编码。 |
| `erhu-quic` | Quinn、TLS、令牌认证、远程终端转发。 |
| `erhu-spc` | Rust 菜单、终端标签栏和会话管理界面。 |
| `erhu-tty` | Unix TTY、PTY、窗口大小和本地终端模式恢复。 |

## 构建

使用 Rust 2024 edition 和 Cargo resolver 3。默认构建内嵌 Zellij 和 Rust 编写的 SPC 菜单。Linux 完整构建需要 pkg-config 和 OpenSSL、SQLite 的开发库，例如 Debian/Ubuntu 的 `libssl-dev` 和 `libsqlite3-dev`。嵌入层关闭了 Zellij 的可选桌面终端和 Web 服务。

```sh
cargo build --locked    # 完整 erhu
cargo check-fast        # 检查 CLI 和 QUIC 路径，跳过编译 Zellij
cargo test-fast         # 检查并测试 protocol、QUIC、TTY crates
cargo fmt --all --check
```

一个工作区共用 Cargo 的依赖缓存和默认 target 目录。开发 profile 为工作区保留行号，关闭依赖的调试信息。Cargo 仍需解析可选依赖，所以首次运行 fast 命令也需要访问 crates.io 或具备完整 registry 缓存。

## Erhu 主题和 SPC 菜单

新会话默认使用 Erhu 深色主题。支持原生 UI 的客户端通过[状态协议](docs/native-status.md)获取标签、前台进程和资源指标。普通终端由 Rust 直接绘制可点击的标签、快捷键提示和会话名。两类客户端可以连接同一会话。

默认布局只创建终端窗格，配置中的 `load_plugins {}` 清空了 Zellij 的后台插件列表。构建无需 WASM 工具链。升级时检查自定义配置和布局，删除旧的插件加载项与 Ctrl-D 管道绑定。已运行的会话需要重建才能切换到新布局，请先保存工作。

**按一次 `Ctrl-D` 打开右下角的 SPC 菜单**。默认的 Erhu 快捷键都从此进入。菜单关闭后，按键继续传给终端程序。默认绑定占用 `Ctrl-D`，包括 shell 原本用来输入 EOF 的场景。下表中的 `SPC` 指这次 `Ctrl-D`。

| 按键 | 操作 |
| --- | --- |
| `SPC s` / `SPC v` | 向下 / 向右分屏 |
| `SPC p` / `SPC t` | 从列表切换窗格 / 标签页 |
| `SPC n` | 创建标签页 |
| `SPC /` | 搜索当前窗格的历史输出 |
| `SPC m` | 打开资源监控 |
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

原生客户端可订阅 CPU、系统内存和可用的 NVIDIA GPU 利用率。按 `Ctrl-D`、`m` 打开浮动监控面板，查看每个逻辑 CPU 的利用率、内存和逐卡 GPU 指标。上下键或 `j`、`k` 滚动，`Esc` 或 `q` 关闭。也可以直接运行 `erhu stats`，或者用 `erhu stats --once` 打印一份快照。

运行中的会话在同一用户的临时目录共用每秒更新的快照。Linux 通过 `/proc` 采集 CPU 和内存，有 NVIDIA 驱动时动态加载 NVML。没有独立显存指标的 NVIDIA GB10 显示共享系统内存。macOS 使用 Mach 接口提供每核 CPU 和内存，Apple Silicon 标记为统一内存。macOS 目前没有 GPU 利用率采集。通过 SSH 或 QUIC 打开远端会话时，监控显示远端机器的指标。

## 会话管理

`erhu ls` 列出执行命令的机器上的运行会话和已退出的会话。脚本可以用 `erhu ls --no-formatting` 获得无颜色的列表。在 Erhu 会话内外均可运行 `erhu sessions` 打开管理界面，会话内也可按 `Ctrl-D`、`e`、`m`。

用上下键选择，`Enter` 连接或恢复会话，`r` 刷新列表。按 `x` 或 `Delete` 打开确认界面，再按 `y` 确认。选中 **Running** 会结束会话及其进程，选中 **Exited** 会删除该会话的快照。`main` 标为 **Managed**，停止和删除操作会被拒绝。按 `n` 或 `Esc` 取消确认，按 `Esc` 关闭管理界面。

菜单底部显示当前选中操作的说明。可以按显示的快捷键、用鼠标选择，或用上下方向键移动后按 `Enter`。在方向焦点子菜单里，`h/j/k/l` 直接执行操作。按 `Backspace` 或左方向键返回上一级，按 `Esc`、`Space` 或再按一次 `Ctrl-D` 关闭菜单。

终端菜单默认使用英文，Rust 接口 `SpaceMenu::set_descriptions` 支持按 [说明键](crates/erhu-spc/src/descriptions.rs) 覆盖说明。原生客户端可按快捷键路径本地化。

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

默认监听地址是 `127.0.0.1:28473`。客户端断线时退出本次 attach，重跑 `erhu connect` 可以重新接入。新版 `deploy/erhu.service` 使用 `KillMode=process`，重启服务只重启 QUIC 网关并持久化会话恢复标识，已运行的 Zellij 会话、标签页及窗格进程都会保留。

## 文件传输与网页预览

新开的 Erhu 窗格会把私有命令目录加入自己进程的 `PATH`。在原来的 shell 中输入命令，用 `Tab` 补全路径。相对路径从当前窗格的工作目录解析。

```sh
erhu-get ./dist
erhu-put ./assets
erhu-wv ./dist/index.html &
```

`erhu-get` 把远端文件或目录交给客户端。`erhu-put` 接收客户端选中的文件或目录。已有目录作为接收容器，其他路径作为精确目标。`erhu-wv` 以入口文件的父目录为站点根，命令在运行期间提供预览。停止后台任务会结束远端预览。

在远端终端直接运行 `erhu-put`、`erhu-get` 或 `erhu-wv` 时，由按下回车的客户端选择上传文件、接收下载或打开预览，即使多个客户端共享同一窗格。服务端按窗格记录回车来源，记录仅供紧接着的一次操作使用。延迟启动的脚本或来源不明确的请求在多端连接时需要指定接收端，例如 `erhu-wv --to macbook ./dist/index.html &`。显式 `--to` 优先。客户端在连接时使用 `--name macbook` 指定名称。

单个远端客户端时，文件传输可以直接交付。普通文件操作用远端 shell 用户的权限。需要提权时加 `--sudo`，由该终端里的 sudo 授权这个命令。上传默认拒绝同名目标，可以用 `--overwrite` 替换现有非目录目标。

同一用户和 `ZELLIJ_SOCKET_DIR` 下由一个 `erhu service` 接收窗格发来的文件命令。服务端和窗格使用相同的会话运行目录。

命令行客户端显式开启本机操作。文件路径都是本机路径，`--upload` 仅供下一次上传请求使用。`--open-preview` 在本机浏览器打开预览。

```sh
erhu connect server.example.com work --name macbook --ca ca.pem \
  --token-file .erhu-local/token --receive-dir ./downloads \
  --upload ./photos --open-preview
```

## Swift 原生客户端接入

Swift 客户端使用 Network.framework 和 SwiftTerm，通过同一连接接收终端和文件操作。支持原生底栏的客户端可独立协商标签快照和点击切换，混连布局及测试向量见[原生状态栏协议](docs/native-status.md)。接入见 [远程协议 erhu/2](docs/remote-protocol.md)。持续输出时的输入发送、ANSI 解析、绘制调度和验收见 [客户端低延迟接入](docs/remote-protocol.md#持续输出时的交互延迟)。

### SwiftUI 独立状态栏

新版客户端可将 SwiftTerm 和原生标签栏上下排列。先扣除 SwiftUI 工具栏、标签栏、安全区和内边距，再按实际终端视图计算整列和整行。**终端能放 40 行就上报 40 行，最后一行也能显示命令和接收鼠标。**

1. 在 `AttachWithCapabilities`（27）和每次 `Resume`（33）的 UInt32 大端掩码里，保留已有能力并加上 `0x01 | 0x20`。只请求独立状态栏是 `0x21`，原来请求全部五项的 `0x1F` 变为 `0x3F`。恢复连接仍须带 `0x04` 和恢复 ID。
2. 读取 `ReadyWithCapabilities`（28）的前四字节，按服务端确认的位决定布局。首份完整快照到达后显示原生栏。握手和首帧之间可先为 SwiftUI 预留视图高度，避免重复调整终端。
3. `Resize`（5）和接管 `Takeover`（13）沿用同一尺寸规则。切换布局后按实际视图重新计算，仅在行列变化时发送。点击原生标签发 `SelectTab`（30），终端鼠标坐标无需偏移。

| 服务端确认的位 | SwiftUI 和 SwiftTerm 的处理 |
| --- | --- |
| 同时有 `0x01` 和 `0x20` | 状态栏独立布局。`barRow` 为 `null` 属于正常状态，保留原生栏。SwiftTerm 网格和上报尺寸均为实际内容行数。 |
| 只有 `0x01`，没有 `0x20` | 沿用旧版保留行逻辑。内容可见 40 行时网格和上报尺寸为 41 行。收到确认后按需补发一次 Resize，按 `barRow` 定位，行号为空时撤下覆盖层。 |
| 没有 `0x01` | 隐藏 SwiftUI 状态栏，按扩展后的终端视图上报尺寸，由服务端绘制终端底栏。 |

```swift
// enabled 是从 ReadyWithCapabilities 读出并转为主机字节序的 UInt32
let nativeStatus = (enabled & 0x01) != 0
let externalStatus = (enabled & 0x21) == 0x21
let gridRows = visibleTerminalRows + (nativeStatus && !externalStatus ? 1 : 0)
```

同一标签混连时，服务端先按连接扣除需要的底栏行，再取最小内容尺寸。例如 40 行的独立原生客户端与 30 行的普通终端共享 29 行内容。普通终端断开后恢复 40 行。客户端始终上报自己的可用尺寸，避免把共享尺寸回传后锁死窗口大小。

## 版本更新

Erhu 把 Zellij、默认布局和菜单一起编进单个二进制。每次更新从选定的 Git 版本构建，或安装该版本的发行包。在仓库根目录执行：

```sh
cargo build --release --locked -p erhu
./install.sh
erhu --version
```

先在服务端和客户端构建同一个版本，再按部署指南更新 systemd 单元并重启服务。重启会断开远端连接并结束服务创建的会话。重新连接即可进入新版服务创建的 `main`。

制作正式发行版时更新 workspace 版本并打 Git 标签，为每个平台发布对应二进制和校验和。保留上一版二进制，回滚时切回它并重启服务。应用版本号和 QUIC ALPN 分别管理。改变线上帧格式时同步更新协议文档和客户端。

## 许可证

Erhu 自有代码使用 [MIT 许可证](LICENSE)。发行包中的第三方许可证位于 `licenses/`。

## 远程复制

`erhu service` 创建的会话默认启用远程剪贴板兼容。在这些会话里，Erhu 将窗格的终端设备路径写入 `SSH_TTY`，让 Codex 等程序在写入服务器桌面剪贴板时也通过 OSC 52 把文本发给终端客户端。路径、选中文本和其他复制内容使用同一条通道。客户端需要支持 OSC 52 写入。

单独在本机创建的会话保留原有环境。部分工具也使用 `SSH_TTY` 判断是否处于远程环境。如需关闭兼容处理，请参见[服务配置](docs/deployment.md#远程剪贴板)。

## ErhuX 会话恢复

iPhone 和 iPad 恢复已中断的连接时，服务端只在同一会话没有其他 Erhu 远端客户端时自动接入。其他窗口正在使用时，客户端显示「重新连接」，点按可共享终端。主动接管会撤销其他窗口在该会话的恢复标识，包括已掉线的窗口。直接通过本机或 SSH 附加的 Zellij 客户端不参与占用判断。详见[会话恢复协议](docs/remote-protocol.md#会话恢复)。

## ErhuX 工作区

默认跟随当前标签页中聚焦终端窗格的目录。进入 Git 仓库的子目录后打开审阅，文件树从仓库根目录开始。普通目录使用当前目录。切换标签或执行 `cd` 后，重新进入审阅即可。兼容 ErhuX 0.1.19。

从 Erhu 0.1.14 起，服务端会在列出目录时调用 `git check-ignore` 批量查询忽略状态。ErhuX 0.1.24 起会将被 Git 忽略的文件和目录置灰，仍可展开和打开。旧版客户端会忽略这个可选字段。

从 Erhu 0.1.15 起，配合 ErhuX 0.1.29 可以在同一工作区中新建、重命名、复制、剪切粘贴和删除文件或文件夹。复制和移动不会覆盖已有目标，剪切到粘贴时才移动。ErhuX 0.1.28 也支持删除。**删除会直接移除远端内容，包含目录里的隐藏和 Git 忽略文件，不经过废纸篓。** 升级服务端后请重新进入代码审阅。

如需限制工作区范围，可在启动 service 前将 `ERHU_WORKSPACE_ROOT` 设为可信目录的绝对路径。当前目录必须位于该范围内。如果仓库根目录在范围外，只浏览当前目录，不提供仓库差异。无法获取原生窗格目录时，仅允许使用显式配置的根目录。该选项不限制终端本身的权限。

请使用受限的服务用户，并且只审阅可信项目。持有终端令牌的客户端可在工作区列出和读取文件、替换已有文本、新建、复制、移动、改名和永久删除文件和目录、运行 Git 查询并创建快照。使用系统 Git，项目配置和过滤器需可信。快照以临时索引和 Git 的 write-tree 实现，未忽略文件会进入对象库，正常的 Git 清理可能移除无引用的快照。保存采用原文校验和临时文件替换，无法锁住其他进程，文件所有者、扩展属性或硬链接关系可能变化。

可选设置 `ERHU_PREVIEW_PORTS=3000,5173` 放行指定的本机 HTTP 开发端口。需要 curl，仅用于可信页面，勿放行内部管理端口。每个资源经独立的已认证 QUIC 连接请求，使用 GET，不跟随跳转。

工作区请求使用首帧 32，正文为 32 字节令牌和 UTF-8 JSON。op 为 open、list、read、save、create、copy、move、delete、download、upload、preview、ports、tunnel、tunnel_pool、watch、changes、diff、lastFile、snapshot 或 dev。详见 [远程协议 erhu/2](docs/remote-protocol.md#工作区审阅)。窗格内同时提供 `erhu-web`（`screenshot`、`console`、`dom`、`eval`、`open`、`annotations`）供远端程序向客户端活跃网页预览发起感知查询。
