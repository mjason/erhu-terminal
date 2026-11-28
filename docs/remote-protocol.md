# Erhu 远程协议 erhu/2

`erhu service` 通过 QUIC 查询会话、附加终端，并将窗格中的文件和网页命令交付给指定的远端客户端。本文供 Swift 原生客户端接入。[服务端安装和授权](deployment.md)

## 连接和分帧

使用 QUIC 可靠字节流，默认 UDP 端口为 `28473`，TLS ALPN 为区分大小写的 ASCII `erhu/2`。客户端按连接使用的 DNS 名或 IP 校验证书 SAN，并验证可信 CA。应用认证使用 32 字节令牌。CLI 的令牌文件为 64 个十六进制字符，去除首尾空白后解码为原始字节。

完成 TLS 握手后，客户端主动打开一条双向流，第一帧用 `Attach` 或 `AttachWithInputMethod` 连接终端，用 `ListSessions` 查询会话，或用 `CodexOpen` 连接 Codex。附加终端后，服务端可在同一连接上主动打开额外的双向流，每条处理一个文件操作或一次网页预览。客户端至少要允许一条服务端发起的双向流。Rust CLI 允许八条。服务端接受一条客户端发起的双向流。服务端空闲超时设为 30 秒，CLI 每 10 秒发送 QUIC 层保活。[Apple QUIC 保活](https://developer.apple.com/documentation/network/nwprotocolquic/metadata/keepalive)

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
| 15 | `CodexOpen` | 客户端 → 服务端 | 32 字节令牌 |
| 16 | `CodexData` | 双向 | Codex JSONL 字节片段 |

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

## Codex

主机上的原生 Codex TUI 通过 Unix socket 连接 App Server，Erhu 保留 Codex 原生消息。以下分帧、大小限制和历史分页规则适用于客户端的 Erhu QUIC 连接。

Codex 使用独立的 `erhu/2` 连接。TLS 验证使用相同的主机名或 IP、CA 和 UDP 端口。客户端在一条双向流发送 `CodexOpen`（15），payload 是原始 32 字节令牌。服务端认证后按需启动主机的 Codex App Server，返回空 payload 的 `Ready`（2），启动或认证失败返回 UTF-8 `Error`（8）并关闭流。Swift 首次等待建议至少 15 秒。

双方发送 `CodexData`（16）。载荷是同一方向的 UTF-8 字节流，每个 JSON 对象以 LF 结束。一个对象可以跨多帧，一帧也可以包含多个对象。单帧最多 16 KiB，单个 JSON 对象最多 8 MiB。先按字节分行，再解码 UTF-8 和 JSON。客户端发送带非负整数 `id` 的请求，同一连接上的未完成请求使用不同 ID。服务端用同 ID 返回 `result` 或 `error`（含 `code` 和 `message`），期间会穿插 Codex 通知和从服务器发起的请求。

| 请求 `method` | `params` 与行为 |
| --- | --- |
| `thread/list` | 使用 Codex 的筛选和分页参数，例如 `cwd`。返回原生 Codex 列表结果，暂无控制权也可查询。 |
| `erhu/create` | 提供主机上已存在的绝对路径 `cwd`，创建对话并取得控制权。 |
| `erhu/attach` | 提供 `threadId` 和可选的 `after` 游标，恢复或连接同一段对话，并取得控制权。 |
| `thread/read`、`thread/turns/list`、`thread/items/list` | 读取当前附加对话，分页参数沿用 Codex。 |
| `turn/start` | 传入 Codex 的 `input` 数组，例如 `[{"type":"text","text":"继续","text_elements":[]}]`。 |
| `turn/interrupt` | 传入活动回合的 `turnId`。 |
| `erhu/reply` | 传入 Codex 服务器请求的 `requestId` 和原生响应对象 `result`。 |

`erhu/create` 和 `erhu/attach` 的结果包含 `session`（原生 Codex 的 start/resume 结果）、`pending`（当前会话尚未解决的服务器请求）、`events`、`cursor` 和 `historyRequired`。用 `session.thread.id` 保存 ID。过大的历史回复以 `session.historyTruncated: true` 返回线程元数据，客户端可再分页读取。超限的历史页返回 `response_too_large`，客户端可缩小页大小。服务端为其他请求填入当前控制的 `threadId`。回合使用主机和对话已有的工作目录与审批策略。

`cursor` 是 `{"epoch":"进程代号","seq":123}`。同一 epoch 的事件按 `seq` 递增，由于过滤了其他对话，可以有跳号。应用重放的 `events` 后记录返回的游标，随后按收到的实时事件更新它。重连时在 `erhu/attach` 的 `params.after` 传最后应用的游标。首次附加、游标过期或 App Server 重启时，`historyRequired` 为 `true`，使用 `session.thread.turns` 或主机 Codex 支持的历史读取请求补全视图，并处理事件中的进行中回合。按 Codex 的回合和条目 ID 合并历史和实时内容，按服务器请求 ID 合并 `pending` 和实时审批。Erhu 最多保留 256 条事件或 1 MiB 原始数据，进程之间无需沿用旧 epoch。

使用 `method` 区分事件和响应。带 `method` 和 `id` 的消息是 Codex 向客户端发起的请求，例如命令审批，和客户端请求 ID 属于不同的命名空间。用 `erhu/reply` 回答，收到 `serverRequest/resolved` 后清理对应提示。客户端应显示审批的命令、路径和说明，并按 Codex 请求允许的选项发送用户决定。使用 `item/agentMessage/delta` 追加输出，按 `item/completed` 更新最终内容。

同一时刻一个 thread 有一个控制端。遇到 `thread_busy` 错误，关闭主机的 `erhu-codex` TUI 或让另一 QUIC 客户端发送空 `Detach`（6）或断开，再发 `erhu/attach`。Erhu 持有 App Server 的订阅，因此客户端离开后回合仍可继续执行。客户端重连后重新 attach，再读取 Codex 历史和待处理请求。收到 `erhu/resyncRequired` 时应重新连接并使用同一 ID 读取状态，收到 `erhu/serverClosed` 时可重新连接，恢复已保存的会话。服务启停由主机上的 `erhu-codex server` 管理。

事件和 Codex 原生字段见 [Codex App Server 文档](https://developers.openai.com/codex/app-server/)。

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
