# AGENTS.md — cutefish-rdp-server

本文件是本项目的最高约束。所有提交、代码、文档和构建脚本都必须遵守它。
新增模块时，先在本文件中更新「架构」与「模块边界」，再写代码。

## 1. 目标与非目标

**目标**：在 Cutefish OS 的现有 Wayland 会话上提供一个 RDP server，
让 Windows `mstsc` / macOS Windows App / FreeRDP 客户端连接到**当前物理桌面**，
共享同一套屏幕、键鼠与剪贴板；不替换合成器，不引入 X11 会话。

**非目标**：

- 不创建独立的虚拟桌面/多用户会话（那是 VDI，不是 desktop sharing）。
- 不实现 RDP 协议栈本身；只使用有明确宽松许可证的成熟库。
- 不修改或 vendoring 任何 GPL / AGPL / BUSL 代码进入本仓库。
- 构建依赖只存在于 Docker 镜像内，不安装到构建主机上。

## 2. 工程原则（强制）

1. **DRY**：协议 XML 只有一份来源；键鼠映射、像素格式转换、错误上下文只在一处实现。
   Wayland 协议绑定统一用 `wayland-scanner` 生成，不手写重复定义。
2. **KISS**：一条连接、一个事件循环、一个 frame buffer。每个模块只有一个职责。
   当前只做 SHM 捕获 + 位图更新；DMA-BUF、H.264、多显示器拼接在验证通过后再加。
3. **显式错误，清楚的日志**：
   - 所有 `Result` 的 `Err` 必须带上下文：哪个组件、操作什么、为什么失败、可以做什么。
   - 用户可见错误用完整句子，禁止只打印错误码或 `None`。
   - 日志分级：`error` 表示连接/会话失败；`warn` 表示降级但仍可用；
     `info` 表示状态变化；`debug` 表示逐帧/逐事件。禁止在 `info` 打每帧日志。
   - 启动失败时必须说明缺失的环境变量、权限或可执行文件，并直接退出，不继续“猜”。
4. **不使用静默 fallback**：
   - 配置缺失、权限不足、协议 global 不存在、编码协商失败 → 明确报错并退出/断开该连接。
   - 禁止 `unwrap_or_default()` 掩盖必需配置；禁止 `catch_unwind`；
     禁止把错误降级成“空操作”或默认画面。
   - 唯一允许的降级是**协议协商失败时明确告知客户端并断开**，且必须写 `warn` 日志说明原因。
5. **安全边界**：
   - RDP 监听默认只绑定 `127.0.0.1`，显式配置后才监听 LAN。
   - 永远要求密码或系统用户认证；禁止无认证监听。
   - 输入注入只通过 `cutefish_computer_control_v1`，由合成器授权；绝不直接写 `/dev/uinput`。
   - 免弹窗必须走合成器自己的 RememberedApps 机制：用 `src/bin/launcher.rs`（Cargo 构建的 Rust launcher）作为稳定父进程，
     并把它的路径/文件签名预写进 `compositor.conf`。这是用户显式配置的可信会话，
     不是绕过授权；任何未登记进程仍会弹窗或被拒绝。
   - TLS 私钥权限 0600；日志绝不打印密码、hash 或密钥内容。

## 3. 架构

```
RDP client (mstsc / Microsoft RD / FreeRDP)
        │  TLS + RDP
        ▼
┌──────────────────────────────────────────────┐
│ rdp/            IronRDP acceptor + session   │  ← RDP 协议、认证、通道、更新队列
│   ├─ display    把 capture 的帧转成 EGFX/位图 │
│   ├─ gfx        EGFX 编码与推流              │
│   └─ input      把 RDP 输入转成领域事件      │
└───────────┬──────────────────────┬───────────┘
            │ Frame { rect, data } │ InputEvent
            ▼                      ▼
┌───────────────────┐   ┌──────────────────────────┐
│ capture/          │   │ input/                   │
│ ext-image-        │   │ cutefish-computer-       │
│ copy-capture-v1   │   │ control-v1               │
│ (SHM → BgrX32)    │   │ (motion/button/axis/key) │
└─────────┬─────────┘   └────────────┬─────────────┘
          │                          │
          └──────── Wayland ─────────┘
                      │
                      ▼
        cutefish-compositor（信任列表按 /proc/<pid>/exe 校验）
                      │
                      ▼
              当前物理桌面 / seat

系统指针位图在启动时从已安装的 Xcursor 主题读取（不把第三方受许可证约束的
美术资源复制进仓库）；解析结果作为领域类型交给 rdp/。

clipboard/（src/clipboard/）：剪贴板领域类型（`mod.rs`：RDP→本地的 `Content`、本地文件条目）、
  MIME ↔ RDP 格式的唯一映射表（`mime.rs`）、载荷编解码（`adapter.rs`）、
  URI/路径/描述符互转（`files.rs`）、两侧 bridge（`bridge.rs`）
rdp/clipboard/：CLIPRDR backend + factory（`backend.rs`、`factory.rs`）、粘贴状态机
  （`incoming.rs`：决定向客户端取哪些格式（含文件列表），按序配对响应，超时作废未答的
  请求）、客户端文件下载（`download.rs`，状态每连接一份；剪贴板变化即作废下载）
wayland/clipboard/：wlr-data-control-v1 客户端（独立线程，wl_display 不跨线程）；
  `selection.rs` 跟踪哪个 offer 是剪贴板 selection，`transfer.rs` 是管道读写的非阻塞泵与超时
tray/（src/tray.rs）：托盘图标（StatusNotifierItem），提供服务启动/停止与退出
frame.rs：只保留最新帧的槽位，Wayland worker 与 RDP 层共享
```

**数据流不跨层反向调用**：`rdp/` 只消费 `capture/` 的帧和 `input/` 的接口；
Wayland 相关类型不得出现在 `rdp/` 的公开 API 中。

剪贴板的三个平台约束（改动 clipboard 相关代码前必读）：
- `data_offer` 同时用于 `selection` 和 `primary_selection`：只有随后的 `selection` 事件
  才说明一个 offer 属于剪贴板；主选区（划选的文字）绝不能进入剪贴板状态。
- cutefish-services 会读取并重新发布每一个新 selection：远端内容发布时附带
  `application/x-cutefish-clipboard`，否则同一内容会被重新发布一次，看起来像新的本地复制。
- 剪贴板管道的对端可能是非阻塞的、也可能随时停止读取：读写都只能由 worker 的 poll 循环
  非阻塞地推进，任何读写都不得在 Wayland 事件循环里阻塞等待。我们自己的读端是非阻塞的；
  交给数据提供方的写端保持阻塞，对方才能以普通 `write_all` 写入超过管道缓冲的数据。
- 剪贴板载荷有统一上限（`config.clipboard_max_bytes`，默认 20 MiB，环境变量
  `CUTEFISH_RDP_CLIPBOARD_MAX` 调整，范围 1 MiB–4 GiB）：本地读入、远端格式数据、
  单个下载文件、下载总量与对外文件广告各自不得超过它。文件下载按 4 MiB 分块流式
  写盘，协议的大小与偏移都是 64 位；真正受限的是下载落 tmpfs 的内存，以及文本/图片
  那类无法分块、单条消息就一格的格式数据。大载荷会挤占与显示更新共用同一 RDP
  连接的带宽，因此默认值必须保持小。

## 4. 模块边界与领域

| 目录 | 唯一职责 | 允许依赖 | 禁止 |
|---|---|---|---|
| `src/rdp/` | RDP 连接、认证、图形更新、输入与剪贴板事件收发（`mod.rs` 服务器构建与凭据，`display.rs` 显示更新，`gfx.rs` EGFX 编码与推流，`input.rs` 输入翻译，`clipboard/` CLIPRDR backend、粘贴状态机与客户端文件下载） | `ironrdp-server`, `ironrdp-cliprdr`, `ironrdp-cliprdr-format`, `wayland::capture`, `wayland::input`, `clipboard` 的领域类型, `frame`, `cursor`；文件传输可用 `std::fs`/`tokio::fs` | Wayland API、D-Bus、`clipboard/` 之外的直接文件 I/O |
| `src/clipboard/` | 剪贴板领域类型（`mod.rs`），MIME ↔ RDP 格式的唯一映射表（`mime.rs`），载荷编解码（`adapter.rs`），URI/路径与 RDP 描述符互转、本地文件枚举（`files.rs`），RDP backend ↔ Wayland worker 的领域桥（`bridge.rs`） | `ironrdp-cliprdr` 与 `ironrdp-cliprdr-format` 的类型, `image`, `std::fs`（仅 `files.rs`）, `tokio`（仅 `bridge.rs`） | Wayland API、IronRDP 会话状态 |
| `src/frame.rs` | 只保留最新帧的 `FrameSlot`，Wayland worker 与 RDP 层的桥接 | `wayland::capture`, `tokio` | Wayland API、RDP 类型 |
| `src/cursor.rs` | 启动时读取系统 Xcursor 主题并生成 RDP 指针领域类型 | `std::fs`, `ironrdp-server` 的指针类型 | Wayland API、RDP 会话状态 |
| `src/tray.rs` | 通过 StatusNotifierItem 暴露托盘图标和服务控制命令 | `ksni`（SNI D-Bus 客户端）、`tokio` | Wayland API、RDP 协议细节 |
| `src/i18n.rs` | 按系统 locale（LC_ALL → LC_MESSAGES → LANG）选择中英界面文本 | `std::env` | 直接硬编码界面字符串 |
| `src/wayland/` | 连接 compositor、枚举 global 与全部 wl_output、按名称/序号选择捕获目标（`mod.rs`）；`protocol.rs` 为私有协议 codegen；`capture/`、`input/`、`clipboard/` 为各领域子模块（`clipboard/selection.rs` 只跟踪剪贴板 selection，`clipboard/transfer.rs` 让管道读写不阻塞事件循环） | `wayland-client`, `protocols/`, `libc`（管道与 poll）, `clipboard` 的领域类型与 `mime` | RDP 类型、`clipboard::adapter` |
| `src/config.rs` | 解析并校验配置；缺项即报错 | `serde` | 默认值掩盖错误 |
| `src/error.rs` | 统一错误类型与上下文 | `thiserror` | 字符串裸 `Err` |
| `src/logging.rs` | 初始化 tracing，统一字段 | `tracing` | 在库模块里初始化 subscriber |

**领域类型**放在各模块的 `mod.rs`；跨模块传递的类型只用 `u16/u32`，不使用 `wl_*` 指针。

## 5. 技术选型

- RDP 协议：**IronRDP**（MIT OR Apache-2.0），`ironrdp-server` 的
  `RdpServerDisplay` / `RdpServerDisplayUpdates` / `RdpServerInputHandler` 是接入点。
  依赖固定在上游 commit（crates.io 的 0.17 尚未包含 32bpp 指针 AND mask 修复）；
  只读 pin，不 fork，不打补丁。
- 捕获：**ext-image-copy-capture-v1** + ext-image-capture-source-v1（SHM 优先）。
- 输入：**cutefish_computer_control_v1**（合成器授权，真实输入优先）。
- 剪贴板：**wlr-data-control-v1 / ext-data-control-v1**。
- 不采用：GNOME Remote Desktop（GPLv2、硬编码 Mutter D-Bus）；
  BUSL 许可证的 RDP server 实现；xrdp/Xwayland（非 Wayland 原生）。

## 6. 许可证

本项目自身以 **BSD-3-Clause** 发布，许可证全文在根目录 `LICENSE` 中；
`Cargo.toml` 的 `license` 字段必须与之一致。

### 依赖许可证政策

允许：MIT / Apache-2.0 / BSD-3-Clause / ISC。
禁止：GPL / LGPL（除系统运行时动态链接外）/ AGPL / BUSL / SSPL 的源码进入本仓库。
上游项目的源码（IronRDP、GNOME Remote Desktop、wayrdp 等）仅作只读参考，
不进入本仓库，也不作为本 crate 的依赖。

## 7. 构建与验证

- **只在 Docker 中构建**：`./scripts/build.sh check|build|test`。
- 构建镜像定义在 `docker/Dockerfile`；构建结束后清理 dangling 镜像。
- 构建依赖（rustc、cargo、wayland-dev）只存在于 Docker 镜像内。
- 每次提交前必须：`cargo fmt --check`、`cargo clippy -- -D warnings`、`cargo test`。
- 集成验证（probe、真实客户端连接）在真实的 Cutefish 图形会话中进行。
- 本仓库只包含构建、运行本项目所需的内容（源码、协议 XML、构建脚本、
  README、LICENSE、AGENTS.md）。评审记录、实施计划、研究笔记等内部工作
  文档放在仓库之外，不随仓库分发。

## 8. 路线图

已完成：Wayland 捕获、EGFX/NSCodec 图形、输入注入、系统指针、
显示器枚举与切换、托盘、i18n、剪贴板同步（文字、HTML、图片、文件与目录树，双向，
含 `CAN_LOCK_CLIPDATA`：对端 Lock 后旧文件选择继续可服务，Unlock 释放）。

不做：超过剪贴板上限（默认 20 MiB，可调，上限 4 GiB）的载荷——下载虽是
  流式分块，但 tmpfs 内存、单条格式数据消息的大小与显示流带宽才是真正的约束。
计划中：systemd user 单元、damage tracking、DMA-BUF、多显示器拼接、动态分辨率。
