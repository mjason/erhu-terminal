# Erhu 远程协议 erhu/2

`erhu service` 通过 QUIC 查询会话、附加终端，并将窗格中的文件和网页命令交付给指定的远端客户端。本文供 Swift 原生客户端接入。[服务端安装和授权](deployment.md)

## 连接和分帧

使用 QUIC 可靠字节流，默认 UDP 端口为 `28473`，TLS ALPN 为区分大小写的 ASCII `erhu/2`。客户端按连接使用的 DNS 名或 IP 校验证书 SAN，并验证可信 CA。应用认证使用 32 字节令牌。CLI 的令牌文件为 64 个十六进制字符，去除首尾空白后解码为原始字节。

完成 TLS 握手后，客户端主动打开一条双向流，第一帧用 `Attach` 或 `AttachWithInputMethod` 连接终端，或用 `ListSessions` 查询会话。附加终端后，服务端可在同一连接上主动打开额外的双向流，每条处理一个文件操作或一次网页预览。客户端至少要允许一条服务端发起的双向流。Rust CLI 允许八条。服务端接受一条客户端发起的双向流。服务端空闲超时设为 30 秒，CLI 每 10 秒发送 QUIC 层保活。[Apple QUIC 保活](https://developer.apple.com/documentation/network/nwprotocolquic/metadata/keepalive)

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

`Attach` 中会话名从偏移 36 开始。会话名可为零字节，代表默认会话 `main`。空会话名后可直接追加 `00` 和客户端名。非空会话名和可选客户端名各为 1～64 个 ASCII 字母、数字、连字符或下划线，首字符为字母或数字。无客户端名时省略整个后缀。客户端名在同一服务的在线连接中唯一。服务端未收到名字时分配 `client-N`。窗口维度各为 1～1000 个字符格。

`Ready` 表示 PTY 桥接进程已启动。服务会创建 `main` 并在它意外退出后重建。显式会话名必须匹配一个运行中的会话，否则返回 `Error`。若会话在检查后退出，附加失败也可能通过 PTY 发为 `Output`，随后发送非零 `Exit`。正常连接后并行读写。键盘、粘贴、鼠标和终端查询响应都以原始字节发送，保留终端解析器的连续状态。服务端运行 `TERM=xterm-256color`，`Ctrl-D` 发送 `04` 打开 SPC。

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

## SPC 输入法协商

客户端发 `AttachWithInputMethod`（ID 11）启用功能。服务端只向打开 SPC 的那条终端流发送 `InputMethod`。普通 `Attach` 继续使用原有行为。

| 操作码 | 动作 |
| --- | --- |
| `01` | SPC 打开。客户端记住当前输入源，临时选择自己的 ASCII 输入源 |
| `00` | SPC 关闭。客户端按作用域 ID 恢复打开前保存的输入源 |

每次打开菜单分配一个新 ID。进入子菜单沿用该 ID。执行命令后菜单关闭、按 Esc、再按一次 Ctrl-D 或点菜单外关闭时恢复。重复的 `01` 沿用首次保存的输入源，`00` 只完成匹配的作用域。收到 `Exit` 或连接终止时，也要在本地恢复仍然生效的输入源。

Swift 客户端在主线程处理该帧，只对当前拥有键盘焦点的终端应用输入源变更。保存和恢复都在客户端完成。对 AppKit 文本输入上下文可以使用输入源 ID 标识用户选中的输入法。终端渲染器继续只接收 `Output` 数据。 [Apple 输入源文档](https://developer.apple.com/documentation/appkit/nstextinputcontext/selectedkeyboardinputsource)

命令行客户端可用 `erhu connect … --input-method-hook /绝对路径/ime-hook` 验证流程。Erhu 调用本机脚本，传入 `ascii ID` 或 `restore ID`。脚本保存本机输入源并负责切换。嵌入的 Zellij 使用默认启用的 OSC 8 功能，将 SPC 作用域路由到正确的客户端连接。若在 Zellij 配置关闭 OSC 8，客户端可以手动切换输入法。

## 接管并重绘

桌面端点击接管时，在当前已收到 `Ready` 的终端流上发送 `Takeover`（ID 13）。会话由服务端根据发起方当前实际附加的会话确定，包含通过 SPC 切换后的会话。payload 先放一个客户端生成的 4 字节大端请求 ID，再放与 `Resize` 同样的 4 字节窗口尺寸。客户端可用请求 ID 将回复对应到本次点击。

服务端让同一会话中其他经 Erhu QUIC 附加的客户端分离，等待桥接进程退出，再向当前终端应用请求尺寸并通知 Zellij。会话和窗格中的程序继续运行。被分离客户端收到 QUIC 应用关闭码 `0x4552`，可提示“会话已被另一台设备接管”，并等待用户主动重连。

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

## 服务端发起的操作流

每条操作流的第一帧都是 `Offer`。服务端通过窗格命令所在的会话和 `--to` 解析交付目标。客户端在同一条终端流中切换会话时，后续文件命令按切换后的会话投递。一个会话只有一个远端连接时可以省略目标。多个远端连接时，命令会要求显式指定客户端。提供给客户端的仅是操作和基础文件名。

| ID | 消息 | payload |
| --- | --- | --- |
| 17 | `Offer` | UTF-8 JSON `{"action":"get","name":"..."}`。action 为 `get`、`put` 或 `preview`，name 是单个文件名的 Base64 |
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

## 联调

`cargo build --locked` 后执行 `python3 contrib/check-file-transfer.py`。测试需要 Python 3、tmux 和 OpenSSL，会创建临时会话、TLS 证书及双客户端，验证目录上传下载、客户端选择、HTML、CSS、HEAD 和预览目录约束。
