# Erhu 远程终端协议 erhu/1

本文描述当前 `erhu service` 的协议，供 Swift 原生客户端和其他实现接入。客户端负责连接、分帧和终端渲染。服务端通过 PTY 附加到指定的 Erhu 会话，Zellij 管理窗格、标签和 SPC 菜单。[运行服务端](../README.md#启动)

## 传输和认证

- 使用 QUIC 可靠字节流，默认端口为 UDP `4433`。TLS ALPN 为区分大小写的 ASCII `erhu/1`。
- 完成 TLS 握手并校验证书后，由客户端打开一条双向流。每次附加使用一个 QUIC 连接和该连接内的一条流。连接内无其他业务流或数据报。
- 按服务端主机名或 IP 校验证书 SAN，并使用对应的可信 CA。服务端使用令牌进行应用层认证，无客户端证书交换。
- CLI 的令牌文件包含 64 个十六进制字符，可去掉首尾空白。解码后恰好为 32 字节，放进 `Attach` 的 payload。令牌在服务启动时读取，更换后重启服务。
- 服务端的 QUIC 空闲超时配置为 30 秒，Rust CLI 每 10 秒发送 QUIC 层保活。Swift 实现可在 QUIC 连接就绪后通过协议 metadata 设置保活。[Apple QUIC keepAlive](https://developer.apple.com/documentation/network/nwprotocolquic/metadata/keepalive)

## 帧格式

一帧包含固定 5 字节头部和紧随其后的 payload。整数均为大端序。

| 字节偏移 | 长度 | 类型 | 含义 |
| --- | --- | --- | --- |
| 0 | 1 | UInt8 | 消息类型 |
| 1 | 4 | UInt32 | payload 字节数，范围 0～16,384 |
| 5 | 由长度字段指定 | bytes | payload |

收到一段数据时先追加到缓冲区。有至少 5 字节后读取类型和长度，验证长度上限，再等到完整帧。消费该帧后继续处理剩余字节。一次读取可能只包含部分头部、部分 payload 或多帧。发送端应串行写入完整帧，包含超过 16 KiB 的键盘或粘贴数据时，按原始字节顺序拆成多个 `Input` 帧。流在半帧处结束时，按传输失败处理。

| ID | 消息 | 方向 | payload |
| --- | --- | --- | --- |
| 1 | `Attach` | 客户端 → 服务端 | 32 字节令牌、UInt16 列数、UInt16 行数，再接会话名的 ASCII 字节 |
| 2 | `Ready` | 服务端 → 客户端 | 空 |
| 3 | `Input` | 客户端 → 服务端 | 原始终端输入字节，包括键盘、鼠标、粘贴和终端查询的响应 |
| 4 | `Output` | 服务端 → 客户端 | 原始 PTY 输出字节 |
| 5 | `Resize` | 客户端 → 服务端 | UInt16 列数、UInt16 行数，共 4 字节 |
| 6 | `Detach` | 客户端 → 服务端 | 空 |
| 7 | `Exit` | 服务端 → 客户端 | Int32 有符号退出码，共 4 字节 |
| 8 | `Error` | 服务端 → 客户端 | UTF-8 文本 |

在 `Attach` 中，令牌位于 payload 偏移 0，列数和行数分别位于偏移 32 和 34。会话名占据偏移 36 到 payload 末尾，长度为 1～64 字节，无独立长度字段或终止符。会话名首字符为 ASCII 字母或数字，其余可为 ASCII 字母、数字、连字符或下划线。初始尺寸和后续尺寸都使用字符格，列数和行数各为 1～1000。

## 会话时序和错误

1. 完成 TLS 握手，客户端开流并发送 `Attach`。等待服务端返回 `Ready` 或 `Error`。当前服务端对 TLS 握手、等待双向流和读取首帧分别使用 10 秒超时，Rust CLI 发出 `Attach` 后最多等待 15 秒。
2. `Ready` 表示服务端已启动 `erhu attach <会话名>` 的 PTY 桥接进程。会话应提前创建。若实际附加失败，例如会话不存在，错误可能由子进程作为 `Output` 输出，随后发送非零 `Exit`。
3. 收到 `Ready` 后，客户端可以并行读写。客户端发送 `Input` 和 `Resize`，服务端发送零个或多个 `Output`。把输出持续交给同一个终端解析器。ANSI 序列和 UTF-8 字符都可能跨帧。
4. 用户主动分离时，客户端发送空的 `Detach` 并结束流的发送方向（FIN）。继续读取剩余 `Output`，直到收到 `Exit`。服务端成功完成分离时发送 `Exit(0)`，远端会话和窗格进程继续运行。若远端 attach 进程已先退出，可能先收到其退出结果。
5. 远端 attach 进程自行结束时，服务端发送最后的 `Output`，然后发送 `Exit` 并结束发送方向。被 Unix 信号终止的进程以 `128 + 信号编号` 表示。收到 `Error`、`Exit` 或传输失败后，停止当前连接。重连时新建 QUIC 连接，重新发送同一会话的 `Attach`。

当首帧能被解码，但帧类型、`Attach` 字段或令牌无效时，当前服务端发送 `Error("attach rejected")`。桥接进程无法启动时发送 `Error("could not start attach")`。TLS 错误、未知类型、长度超限、半帧结束以及进入转发后的非法消息可能直接终止传输。客户端应能处理未收到 `Error` 或 `Exit` 的断开。错误文本用于显示，客户端按帧类型和连接状态判断结果。

`erhu/1` 支持按名称附加。连接界面可保存用户输入的会话名。服务端的会话创建和列表查询使用 [CLI 命令](../README.md#启动)。

## Swift 原生接入

- **QUIC 传输**使用 Apple Network.framework。设置 `NWProtocolQUIC.Options` 的 ALPN 为 `erhu/1`。可用 `NWMultiplexGroup` 配合 `NWConnectionGroup` 管理 QUIC 连接，并用该 group 创建双向 `NWConnection` 流。在连接的发送方向发送帧，在接收方向循环读取字节。若使用私有 CA，使用 Security 框架按服务端 DNS 名或 IP 与指定 CA 执行证书信任评估。[Apple 自定义 QUIC 协议示例](https://developer.apple.com/videos/play/wwdc2021/10094/?time=771)
- **帧编解码**使用 Swift `Data` 或字节数组。用移位合并 4 个长度字节，校验后再分配 payload。解析器持有尚未消费的字节，直到下一次读取。写队列统一排序 `Attach`、`Resize`、`Input` 和 `Detach`。连接状态、分帧和写入可以由一个 Swift actor 或串行队列管理。
- **终端视图**使用 SwiftTerm 的 `TerminalView`。把 `Output` 中的原始字节按序传给 `feed(byteArray:)`。通过 `TerminalViewDelegate.send` 回传输入与终端响应，通过 `sizeChanged` 发送实际的字符列数和行数。网络 I/O 在后台运行，终端视图交互交给主线程。服务端当前使用 `TERM=xterm-256color`；`Ctrl-D` 发送原字节 `04`，由服务端处理 SPC 菜单。[SwiftTerm delegate](https://github.com/migueldeicaza/SwiftTerm/blob/main/Sources/SwiftTerm/Apple/TerminalViewDelegate.swift)

## 十六进制测试向量

空格和换行只用于展示。示例令牌为从 `00` 到 `1f` 的 32 个连续字节，会话名为 `work`，初始尺寸为 120 列 × 40 行。

```text
Attach
01 00 00 00 28
00 01 02 03 04 05 06 07 08 09 0a 0b 0c 0d 0e 0f
10 11 12 13 14 15 16 17 18 19 1a 1b 1c 1d 1e 1f
00 78 00 28 77 6f 72 6b

Ready
02 00 00 00 00

Input (Ctrl-D)
03 00 00 00 01 04

Output (同一个 UTF-8 字符“中”跨两帧)
04 00 00 00 02 e4 b8
04 00 00 00 01 ad

Resize (96 列 × 36 行)
05 00 00 00 04 00 60 00 24

Detach
06 00 00 00 00

Exit (0)
07 00 00 00 04 00 00 00 00

Error (attach rejected)
08 00 00 00 0f 61 74 74 61 63 68 20 72 65 6a 65 63 74 65 64
```

## 联调验收

1. 用同一套服务端、CA、令牌和会话，先运行 `erhu connect` 作对照，再用 Swift 客户端连接。确认输入输出、`Ctrl-D`、中文字符和窗口尺寸同步。
2. 测试拆帧和粘帧。将 `Attach` 逐字节交给解析器，再把多个完整帧一起交给解析器。确认两种方式得到相同帧序列。校验超过 16 KiB 的长度、未知类型和截断数据都能触发错误。
3. 用错误令牌连接，预期得到 `Error("attach rejected")`。用主机名与证书 SAN 不匹配的地址连接，预期在 TLS 阶段失败。连不存在的会话，确认能显示 PTY 错误和退出结果。
4. 发送 `Detach` 并收到 `Exit(0)`，再接回同名会话。重复一次直接关闭连接，确认前端报告断开，并可重新连接。
