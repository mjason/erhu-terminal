# Erhu 远程协议 erhu/2

`erhu service` 通过 QUIC 查询会话、附加终端，并将窗格中的文件和网页命令交付给指定的远端客户端。本文供 Swift 原生客户端接入。[服务端安装和授权](deployment.md)

## 连接和分帧

使用 QUIC 可靠字节流，默认 UDP 端口为 `28473`，TLS ALPN 为区分大小写的 ASCII `erhu/2`。客户端按连接使用的 DNS 名或 IP 校验证书 SAN，并验证可信 CA。应用认证使用 32 字节令牌。CLI 的令牌文件为 64 个十六进制字符，去除首尾空白后解码为原始字节。

完成 TLS 握手后，客户端主动打开一条双向流，第一帧用 `Attach`、`AttachWithInputMethod` 或 `AttachWithCapabilities` 连接终端，用 `Resume` 恢复窗口，用 `ListSessions` 查询会话，用 `ClipboardUpload` / `ClipboardFileUpload` 上传剪贴板内容，或用 `Workspace` 请求项目文件和 Git 信息。附加终端后，服务端可在同一连接上主动打开额外的双向流，用于文件操作、网页预览或已协商的原生状态栏。客户端至少要允许一条服务端发起的双向流。Rust CLI 允许八条。服务端接受一条客户端发起的双向流。服务端空闲超时设为 30 秒，CLI 每 10 秒发送 QUIC 层保活。[Apple QUIC 保活](https://developer.apple.com/documentation/network/nwprotocolquic/metadata/keepalive)

所有流使用相同帧头，其后紧跟 payload。

| 偏移 | 长度 | 含义 |
| --- | --- | --- |
| 0 | 1 | UInt8 消息类型 |
| 1 | 4 | 大端 UInt32 payload 长度，最大 16,384 字节 |
| 5 | 由长度决定 | payload |

收到完整头部后先检查长度上限，再等待完整 payload。读取可能返回半帧、多帧或零字节结束。剩余字节留给下一轮，每条流发送端按序写入完整帧。大小超过 16 KiB 的原始数据按字节顺序拆帧。对未知类型、截断、超限或非法状态，关闭发生错误的流。

## 终端流

| ID | 消息 | 方向 | payload |
| --- | --- | --- | --- |
| 1 | `Attach` | 客户端 → 服务端 | 32 字节令牌、大端 UInt16 列数、大端 UInt16 行数、会话名。可追加 `00` 和客户端名 |
| 2 | `Ready` | 服务端 → 客户端 | 分配给此连接的客户端名，ASCII 字节 |
| 3 | `Input` | 客户端 → 服务端 | 原始终端输入 |
| 4 | `Output` | 服务端 → 客户端 | 原始 PTY 输出 |
| 5 | `Resize` | 客户端 → 服务端 | 大端 UInt16 列数，再接大端 UInt16 行数 |
| 6 | `Detach` | 客户端 → 服务端 | 空 |
| 7 | `Exit` | 服务端 → 客户端 | 大端 Int32 退出码 |
| 8 | `Error` | 服务端 → 客户端 | UTF-8 错误文字 |
| 11 | `AttachWithInputMethod` | 客户端 → 服务端 | 与 `Attach` 相同，声明接收输入法事件 |
| 12 | `InputMethod` | 服务端 → 客户端 | 1 字节操作码，接 32 字节 ASCII 十六进制作用域 ID |
| 13 | `Takeover` | 客户端 → 服务端 | 大端 UInt32 请求 ID，接大端 UInt16 列数和行数 |
| 14 | `TakeoverResult` | 服务端 → 客户端 | 大端 UInt32 请求 ID、UInt8 状态、大端 UInt16 分离数量、可选 UTF-8 错误文字 |
| 27 | `AttachWithCapabilities` | 客户端 → 服务端 | 大端 UInt32 请求能力位，后接 Attach payload |
| 28 | `ReadyWithCapabilities` | 服务端 → 客户端 | 大端 UInt32 已启用能力位，启用 0x04 时附加 16 字节恢复标识，后接 Ready payload |
| 33 | `Resume` | 客户端 → 服务端 | 大端 UInt32 请求能力位（必须包含 0x04）、16 字节恢复标识、无客户端名的 Attach payload |

`Attach` 中会话名从偏移 36 开始。会话名可为零字节，代表默认会话 `main`。空会话名后可直接追加 `00` 和客户端名。非空会话名和可选客户端名各为 1～64 个 ASCII 字母、数字、连字符或下划线，首字符为字母或数字。无客户端名时省略整个后缀。客户端名在同一服务的在线连接中唯一。服务端未收到名字时分配 `client-N`。窗口维度各为 1～1000 个字符格。

`Ready` 表示 PTY 桥接进程已启动。服务会创建 `main` 并在它意外退出后重建。显式会话名必须匹配一个运行中的会话，否则返回 `Error`。若会话在检查后退出，附加失败也可能通过 PTY 发为 `Output`，随后发送非零 `Exit`。正常连接后并行读写。键盘、粘贴、鼠标和终端查询响应都以原始字节发送，保留终端解析器的连续状态。服务端运行 `TERM=xterm-256color`，未启用[原生 SPC](native-status.md#原生-spc) 时，`Ctrl-D` 发送 `04` 打开 SPC。

分离时发送 `Detach` 和发送方向 FIN，继续接收 `Output`，直到 `Exit(0)` 或 attach 进程本身的结果。重新接入时新建连接并发 `Attach`。TLS、帧校验或网络中断可能直接关闭连接。服务端对 TLS 握手、等待第一条流和读取首帧分别设 10 秒超时，CLI 发出 `Attach` 后最多等待 15 秒。

终端测试向量中，令牌是 `00` 到 `1f`，会话名为 `work`，客户端名为 `desk`，终端为 120 × 40。

```text
Attach  01 00 00 00 2d
        00 01 02 03 04 05 06 07 08 09 0a 0b 0c 0d 0e 0f
        10 11 12 13 14 15 16 17 18 19 1a 1b 1c 1d 1e 1f
        00 78 00 28 77 6f 72 6b 00 64 65 73 6b
Ready   02 00 00 00 04 64 65 73 6b
Ctrl-D  03 00 00 00 01 04
Resize  05 00 00 00 04 00 60 00 24
Detach  06 00 00 00 00
Exit    07 00 00 00 04 00 00 00 00
```

原生状态栏的握手、专用状态流（29～31）、混合连接尺寸及 Swift 接入见[原生状态栏协议](native-status.md)。

## SPC 输入法协商

客户端发 `AttachWithInputMethod`（ID 11）或用 27 协商能力位 `0x02` 启用功能。服务端只向打开 SPC 的那条终端流发送 `InputMethod`。普通 `Attach` 继续使用原有行为。

| 操作码 | 动作 |
| --- | --- |
| `01` | SPC 打开。客户端记住当前输入源，临时选择自己的 ASCII 输入源 |
| `00` | SPC 关闭。客户端按作用域 ID 恢复打开前保存的输入源 |

每次打开菜单分配一个新 ID。进入子菜单沿用该 ID。执行命令后菜单关闭、按 Esc、再按一次 Ctrl-D 或点菜单外关闭时恢复。重复的 `01` 沿用首次保存的输入源，`00` 只完成匹配的作用域。收到 `Exit` 或连接终止时，也要在本地恢复仍然生效的输入源。

Swift 客户端在主线程处理该帧，只对当前拥有键盘焦点的终端应用输入源变更。保存和恢复都在客户端完成。对 AppKit 文本输入上下文可以使用输入源 ID 标识用户选中的输入法。终端渲染器继续只接收 `Output` 数据。 [Apple 输入源文档](https://developer.apple.com/documentation/appkit/nstextinputcontext/selectedkeyboardinputsource)

命令行客户端可用 `erhu connect … --input-method-hook /绝对路径/ime-hook` 验证流程。Erhu 调用本机脚本，传入 `ascii ID` 或 `restore ID`。脚本保存本机输入源并负责切换。嵌入的 Zellij 使用默认启用的 OSC 8 功能，将 SPC 作用域路由到正确的客户端连接。若在 Zellij 配置关闭 OSC 8，客户端可以手动切换输入法。

## 会话恢复

Erhu 0.1.13 起支持会话恢复。初次连接用 `AttachWithCapabilities` 请求 `0x04`。若服务端在 `ReadyWithCapabilities` 中确认该位，客户端按窗口保存其后 16 个随机字节。每次成功恢复返回同一标识和新的连接名。该标识不能单独授权，每次请求仍须提供有效的 32 字节访问令牌。未协商此能力的连接断线后需手动接入。

窗口切回前台时，仍可用的连接直接复用。若已断线，客户端向原服务端发送 `Resume`，指定上次所在的会话。服务端在启动 PTY 前串行检查在线客户端并登记连接。其他会话不阻止恢复。本窗口残留的旧连接会被清理，其他窗口的连接保持不变。

- 同一会话存在其他在线 Erhu 远端客户端时，返回 `Error`（8）和 ASCII 文本 `session_busy`。
- 恢复标识无效或与会话不匹配时，返回 `Error` 和 `resume_expired`。手动分离会撤销本窗口的标识，主动接管会撤销该会话中其他窗口的标识。服务进程仅在内存保留最近 256 个已断线窗口的记录，重启后失效。
- 拒绝恢复或对端不识别该帧时，客户端不得静默降级为普通附加。用户点「重新连接」后可发送普通附加请求共享终端。

## 接管并重绘

桌面端点击接管时，在当前已收到 `Ready` 的终端流上发送 `Takeover`（ID 13）。会话由服务端根据发起方当前实际附加的会话确定，包含通过 SPC 切换后的会话。payload 先放一个客户端生成的 4 字节大端请求 ID，再放与 `Resize` 同样的 4 字节窗口尺寸。客户端可用请求 ID 将回复对应到本次点击。

刚收到 Ready 就接管时，服务端最多等待 10 秒，让附加进程报告实际会话。服务端让同一会话中其他经 Erhu QUIC 附加的客户端分离，等待桥接进程退出，再向当前终端应用请求尺寸并通知 Zellij。会话和窗格中的程序继续运行。被分离客户端收到 QUIC 应用关闭码 `0x4552`，可提示“会话已被另一台设备接管”，并等待用户主动重连。

`TakeoverResult`（ID 14）状态 `00` 表示成功，附带已分离客户端数量，payload 恰好 7 字节。状态 `01` 带 UTF-8 错误文字，分离数量置零。失败也可能发生在部分客户端已经分离之后。接管期间可能收到普通 `Output`。客户端继续把 `Output` 交给终端渲染器，收到结果时保留当前缓冲区。Zellij 在标签页尺寸变化时自行重绘。重连或新附加的客户端仍可重新参与尺寸计算。

直接通过 SSH 或本机附加的 Zellij 客户端由 Zellij 管理。在 SPC 中按 `e`、`t` 可调用 Zellij 的原生操作，分离当前会话的其他客户端。命令行也可用 `erhu connect … --takeover` 验证 QUIC 接管。

请求示例为 ID `42`，窗口 153 列 × 44 行。响应示例表示分离了一个客户端。

```text
Takeover        0d 00 00 00 08  00 00 00 2a 00 99 00 2c
TakeoverResult  0e 00 00 00 07  00 00 00 2a 00 00 01
```

## 会话查询

查询使用独立 QUIC 连接。TLS 握手后，客户端打开双向流，发送 `ListSessions`（ID 9，payload 恰好为 32 字节令牌），然后结束发送方向。服务端验证令牌，返回一帧 `SessionList`（ID 10）或 `Error`（ID 8），随后结束发送方向。查询无需创建 PTY。

`SessionList` payload 是 UTF-8 JSON，例如 `{"default":"main","sessions":["main","work"]}`。`sessions` 只列出当前运行且可用 `Attach` 命名连接的会话，按名称排序。查询结果是快照，会话可能在查询和连接之间发生变化。

要进入列表中的会话，客户端新建 QUIC 连接并发送带相应名称的 `Attach`。命令行等价操作是 `erhu remote-ls HOST --ca ca.pem --token-file token`。

## 剪贴板文件上传

上传使用独立的 QUIC 连接。客户端发送 `ClipboardUpload`（ID 25，payload 为 32 字节令牌），等服务端返回空 `Accept`（ID 18）后才发送图片。认证失败返回 `Error`（ID 8）。旧服务端会关闭无法识别的请求。

客户端复用 `Data`（ID 20）帧发送一张不超过 20 MiB 的 PNG，首个数据帧须包含 PNG 签名。客户端发送空 `Done`（ID 21）后结束发送方向。服务端写入私有临时文件，成功时返回 `Done`，payload 为 UTF-8 绝对路径，然后结束发送方向。操作错误使用 ID 22。连续 25 秒未收到完整数据帧或结束帧时上传超时。服务端最多同时处理 16 个上传，成功后立即释放传输名额。传输中和已保留的文件共用 512 MiB 配额，每个文件按 128 KiB 向上取整，空文件也占一份。配额不足返回操作错误。成功文件保留一小时，服务退出时清理；异常退出的残留文件在下次启动时清理。

普通文件使用 `ClipboardFileUpload`（ID 26），payload 由 32 字节令牌和紧随其后的 UTF-8 文件名组成。文件名最多 255 字节，不含路径分隔符和控制字符，也不能是空字符串、`.` 或 `..`。沿用相同的 `Accept`、`Data` 和 `Done` 流程及大小限制。允许空文件，服务端在独立目录里按原名保存每次上传。

成功响应中的路径是原始文件系统路径。向 shell 命令行插入时，客户端须按目标 shell 的参数引用规则转义整条路径，包括空格、引号和其他特殊字符；面向附件输入框时使用该应用的路径规则。支持图片输入的 Codex CLI 会把支持的图片识别成附件，并可按普通文件的路径读取文件。提交由用户触发。

## 工作区审阅

Erhu 0.1.11 引入 `Workspace`（ID 32），该版本要求配置 `ERHU_WORKSPACE_ROOT`。0.1.12 起默认跟随聚焦窗格的目录，配置范围和保存限制见 [ErhuX 工作区](../README.md#erhux-工作区)。

每个请求打开独立的 QUIC 连接。首帧 payload 是 32 字节令牌和 UTF-8 JSON。认证失败返回 `Error`（8）。请求失败返回 `Error`（22），成功返回零个或多个 `Data`（20）和一个空 `Done`（21），响应内容上限为 16 MiB。除 `save` 外，客户端在首帧后结束发送。

请求可携带 `client`，值为终端附加成功后返回的客户端标识。重连后使用新标识。该字段用于选择连接，不能替代令牌认证。服务端依据原生状态快照中的活动标签及聚焦窗格校验目录。ErhuX 0.1.19 不传 `client`，服务端通过绝对路径匹配当前在线连接。后续文件操作必须匹配服务端解析出的项目根目录。没有可用的窗格目录时，仅可使用显式配置的根目录。

| op | 参数及返回值 |
| --- | --- |
| open | `cwd` 为终端当前绝对路径。指定 `client` 时可以留空，由服务端从该连接的活动窗格读取。返回含 `root`、`branch`、`git` 的 JSON 对象。`canManageFiles` 为 true 表示支持 create/copy/move，`canDelete` 表示支持删除，`canTransfer` 表示支持客户端主动 download/upload，`canPreview` 表示支持客户端主动静态 preview，`canPorts` 表示支持 ports 探测，`canTunnel` 表示支持 tunnel/tunnel_pool，`canWatch` 表示支持实时目录监听，`canResolvePath` 表示支持跨目录路径点击解析。后续请求以 `root` 作为 `cwd` |
| resolvePath | 解析终端中点击的路径（支持 `~/`、绝对路径、相对路径、`file://` 及 `:line` / `#L10-L20` 后缀），遵循 `ERHU_WORKSPACE_ROOT` 限制。返回 `{"root","path","dir","git","branch","line","endLine","inActiveWorkspace"}` 并将目标项目根加入本次连接已打开项目列表，便于直接跨仓库打开文件审阅 |
| list、read | `path` 是相对路径。列目录返回 JSON 对象数组，每项包含 `name`、`dir`。从 0.1.14 起，Git 忽略的条目可附带 `ignored: true`，未提供时按普通条目展示。读取文件返回原始字节 |
| save | 发送串联的原文与 UTF-8 新内容，按 `Data` 分帧并以空 `Done` 结束。`original` 为原文字节数。远端内容与原文不一致时拒绝写入 |
| create | 新建空文件或空目录。`path` 是完整项目相对路径，父目录须存在。新建、复制、移动均须携带布尔值 `dir` 指定目录或普通文件，拒绝历史版本、项目根、路径中的 .git 和符号链接。目标已存在则失败，成功返回空 Done |
| copy | 从 `path` 复制到 `destination`（含新名称的项目相对路径）。仅在服务端复制，先在目标目录暂存，完成后再安装。包含隐藏和忽略的文件，内部符号链接按链接复制，特殊文件会导致复制失败。复制或移动目录时拒绝嵌套 Git 仓库、跨设备遍历和放入自身或子目录 |
| move | 同 copy 的路径参数。同文件系统内原子改名或移动。客户端剪切只记录源路径，在粘贴时发送 move |
| delete | `path` 为项目内非空相对路径，`dir` 必须为布尔值，false 删除普通文件，true 递归删除目录。类型不匹配、历史版本、目标或上级为符号链接、路径或子树包含 .git 均拒绝。目录内的链接只删除链接本身。成功返回空 Done。删除不进废纸篓，遇到并发修改或权限错误可能部分完成，客户端应刷新目录 |
| download | 客户端主动流式下载文件或整个目录。`path` 为项目内非空相对路径。服务端按文件传输协议依次发送 `Entry`、`Data` 帧，最后以空 `Done` 结束（不受 16 MiB 响应上限限制） |
| upload | 客户端主动流式上传文件或目录到工作区。`path` 为目标目录相对路径（空字符串表示项目根），`destination` 为单个目标文件/目录名，`overwrite` 为布尔值。服务端校验后返回空 `Accept`（18），随后客户端按 `Entry`/`Data`/`Done` 流式上传，服务端原子落盘并返回空 `Done` |
| preview | 客户端主动打开工作区静态站点预览（替代命令行 `erhu-wv`）。`path` 为 HTML 文件或含 `index.html` 的目录相对路径。服务端校验后返回 `Accept`（18）及 JSON `{"entry":"<base64 文件名>"}`，随后在同一条流上按 `Fetch`/`Resource`/`Data` 循环提供资源，关闭流即结束 |
| ports | 扫描当前 Unix 用户在服务端本机监听的回环/通配 TCP 端口（过滤其他登录用户），合并 `ERHU_PREVIEW_PORTS`。返回 JSON 数组，每项含 `port`、`pid`、`process`、`cwd`、`inWorkspace`、`allowed` |
| tunnel / tunnel_pool | 通用本机 TCP 端口隧道（支持 HTTP POST、Cookie、WebSocket、HMR）。仅放行 `ERHU_PREVIEW_PORTS` 或当前用户监听的端口（可通过 `ERHU_AUTO_PREVIEW_PORTS=0` 关闭自动放行）。`tunnel` 校验后返回空 `Accept`（18），随后该流切换为原始双向字节流直连 `127.0.0.1:<port>`（自动回退 `::1`）。`tunnel_pool` 在首条控制流返回空 `Accept`（18）后保持打开，客户端可在**同一 QUIC 连接**上并发打开最多 30 条额外双向流，每条流直接透明桥接到目标端口，无需重复握手 |
| watch | 实时监听工作区文件树及 `.git` 浅层状态变更（Linux 优先 `inotify`，实例不足时自动回退轮询）。服务端返回空 `Accept`（18）后，防抖推送 `Data` 帧 JSON `{"files":true,"git":false,"overflow":false,"paths":["..."]}`，客户端关闭流结束监听 |
| changes、diff、lastFile | `base` 为 `HEAD`、`last` 或快照树 ID。变更列表用 NUL 分隔状态和路径，未跟踪文件标为 `U`。差异按 `path` 查询，重命名可附 `previous`。lastFile 读取 HEAD 版本 |
| snapshot | 返回当前工作树快照的 Git 树 ID，不改变暂存区 |
| dev | `port` 须满足端口放行策略（当前用户监听端口或 `ERHU_PREVIEW_PORTS`），`path` 以斜杠开头。返回本机 HTTP GET 响应正文 |

## 服务端发起的操作流

每条文件操作流的第一帧都是 `Offer`。客户端只收到操作和基础文件名。上传、下载和预览共用以下规则，服务端按客户端当前所在会话校验目标：

- 显式 `--to` 优先。否则，命令从当前会话的窗格领取一次有效期为 2 秒的回车来源记录，优先投递到提交命令的远端连接。显式指定目标也会消耗记录。
- 若已知来源断开或切换到其他会话，不改投其他客户端。多个来源同时提交导致记录冲突时，需指定 `--to`。
- 没有记录、记录过期或从本地终端提交时，仅在会话中只有一个远端连接时自动投递。

| ID | 消息 | payload |
| --- | --- | --- |
| 17 | `Offer` | UTF-8 JSON `{"action":"get","name":"..."}`。action 为 `get`、`put`、`preview` 或 `web`，name 是单个文件名或子命令名的 Base64 |
| 18 | `Accept` | 下载、预览为空；上传为 JSON `{"name":"..."}`，填写用户选中的本地上传项的基础文件名 |
| 19 | `Entry` | UTF-8 JSON，见下文 |
| 20 | `Data` | 原始文件字节，非空，最长 16 KiB |
| 21 | `Done` | 空 |
| 22 | `Error` | UTF-8 错误文字 |
| 23 | `Fetch` | UTF-8 JSON `{"path":"...","head":false}` |
| 24 | `Resource` | UTF-8 JSON `{"status":200,"mime":"text/html","size":42}` |

JSON 的 name、path 和 target 字段使用标准 Base64，包含必要的等号填充。路径无需能转换成 UTF-8。客户端可以在显示时做有损解码，处理路径时保留原始字节。size 字段为无符号 64 位字节数。拒绝操作时返回 `Error` 后关闭该流。客户端在 120 秒内确认，服务端才会继续。

### 上传和下载

1. 服务端发 `Offer`。下载时客户端选择保存位置，上传时客户端选择本地文件或目录。客户端发送 `Accept`。
2. 数据发送方依次发 `Entry`，目录先于子项。第一个条目的 `path` 为空字符串，代表选中的文件或目录本身，子项路径用字节 `2f`（`/`）分隔。不允许绝对路径、空组件、`.`、`..`、NUL 或重复条目。
3. 条目的 JSON 形态如下。对于文件，紧接着读若干个 `Data`，直到累计达到 `size`。目录、符号链接及零字节文件无需数据帧。

   ```json
   {"path":"","kind":"directory"}
   {"path":"YQ==","kind":"file","size":3}
   {"path":"Yg==","kind":"symlink","target":"YQ=="}
   ```

4. 发送方用空 `Done` 结束条目序列。接收方验证并落盘，再返回空 `Done`。收到完成确认后结束操作流。收到错误或流被取消时，接收方清理暂存内容。

接收方在私有暂存目录解包，只允许在本次创建的真实目录下写文件，符号链接仅作为链接落盘。完成前目标位置没有半个文件或目录。默认拒绝覆盖；服务端命令的 `--overwrite` 仅允许替换非目录上传目标。服务端与客户端使用本机文件权限创建接收项。

### 网页预览

`Offer.name` 是入口文件的基础名，浏览器站点根目录是远端入口文件所在的目录。客户端收到预览请求并接受后，可在独立的本地回环 HTTP 入口加载页面。按路径转发浏览器的 GET/HEAD。HTTP 路径解码后，移除路径开头的斜杠，再把字节编码到 `Fetch.path`，确保普通相对链接和根路径链接都能工作。预览服务端拒绝符号链接和越出目录的路径。

同一预览流一次只处理一个资源请求。客户端发送 `Fetch`，读取一个 `Resource`，对于非 HEAD 的 200 响应再读取累计正好 `size` 字节的 `Data`。HEAD 和 404 后面没有数据。响应为 404 时 `size` 为零。浏览器请求取消时应读完当前资源再发下一请求，或者关闭该预览流。

本地预览入口应绑定回环地址，使用独立端口和带随机授权码的预览地址限制访问。Rust CLI 使用临时 URL 建立仅本机使用的预览 cookie。关闭客户端连接时关闭预览。

## Swift 原生接入

- 使用 Network.framework 配置 `NWProtocolQUIC.Options` 的 ALPN。由 `NWConnectionGroup` 管理 QUIC 连接，创建终端双向流，同时接受服务端发起的流。每条流有自己的接收缓冲区和写入顺序。[Apple 自定义 QUIC 示例](https://developer.apple.com/videos/play/wwdc2021/10094/?time=771)
- 把终端流 `Output` 的原始字节按序交给 SwiftTerm `TerminalView.feed(byteArray:)`。`TerminalViewDelegate.send` 对应 `Input`，`sizeChanged` 对应 `Resize`。网络读写和文件 I/O 放在后台，视图相关逻辑放回主线程。[SwiftTerm delegate](https://github.com/migueldeicaza/SwiftTerm/blob/main/Sources/SwiftTerm/Apple/TerminalViewDelegate.swift)
- 收到 `Offer` 后，在当前连接所属的设备展示保存位置、上传选择器或页面预览。选择文件后发送 `Accept`，取消时发送 `Error`。文件进度按 `Entry.size` 和已传输字节计算。

### 持续输出时的交互延迟

服务端和 Rust CLI 给终端流设置较高的发送优先级，文件和网页预览使用独立的流。小终端帧的帧头和载荷一次提交给 QUIC。服务端连续读取大量 PTY 输出时也会让出调度，让输入处理有机会运行。这些优化沿用 `erhu/2` 的帧格式。

桌面端按以下顺序处理：

1. **立即发送输入。** 键盘回调产生字节后，立即交给终端流的串行发送队列。避免固定批处理计时器，也避免等待上一批绘制或文件操作完成。键盘、粘贴、鼠标和终端查询回复遵守同一终端流的发送顺序。
2. **按序解析输出。** 后台接收并拆帧，视图相关的 `feed` 调用按顺序送到主线程。同一终端保留一个解析器。UTF-8 字符或 ANSI 控制序列可能跨帧，所以直接传递字节，每个 `Output` 均按序解析。
3. **只合并绘制。** 空闲时收到首批输出，尽快安排一次绘制。Codex 连续输出时，每次展示最新已解析状态，可以合并多个重绘请求。主线程上的解析和绘制按有限批次执行，批次之间让键盘和窗口事件获得调度。接收队列有积压时通过 QUIC 流控背压，保持字节顺序和滚动历史。
4. **保持远端应用掌管回显。** 中文输入法的候选和预编辑由本地输入上下文处理，提交后按终端输入发送。Vim、Codex 等应用可以自行决定怎样回显或改变光标，桌面端以收到的 `Output` 更新终端画面。

验收时分别测空闲打字、Codex 持续输出、持续输出加大文件上传或下载三种场景。用客户端的同一单调时钟记录按键入队、对应回显字节完整收到、包含该回显的画面呈现三个时间点。持续输出时，用可识别的回显标记关联按键和画面。按场景比较 p50、p95 和 p99，并检查 `Ctrl-C`、滚动历史和中文输入。

Linux 上模拟 40 ms RTT、4 Mbps 链路，每组 100 次按键。持续输出加下载场景的 CLI 收包 p95 从约 143 ms 降到 123 ms，p99 从约 213 ms 降到 126 ms。单独持续输出的 p95 约为 72–73 ms。桌面端需要单独测到画面呈现。

## 联调

`cargo build --locked` 后执行 `python3 contrib/check-file-transfer.py`。测试需要 Python 3、tmux 和 OpenSSL，会创建临时会话、TLS 证书及双客户端，验证目录上传下载、客户端选择、HTML、CSS、HEAD 和预览目录约束。
