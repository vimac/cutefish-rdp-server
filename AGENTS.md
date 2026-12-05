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
   - 客户端接入默认需要本机确认（`CUTEFISH_RDP_CONFIRM=ask`）：确认点在
     TCP accept 之后、任何 RDP 协议字节之前（自定义 ConnectionSource），
     客户端停在 connecting 阶段、不触发握手超时；系统通知与托盘菜单都可
     决定；5 分钟滑动超时，重试连接复用同一决策并刷新倒计时。
     `auto` 模式只跳过确认，凭据校验永不跳过。确认模式切换不得影响进行中
     的决策与已建立的会话。
   - 输入注入只通过 `cutefish_computer_control_v1`，由合成器授权；绝不直接写 `/dev/uinput`。
   - 免弹窗必须走合成器自己的 RememberedApps 机制：用 `src/bin/launcher.rs`（Rust launcher） 作为稳定父进程，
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

clipboard/（规划中，wayland/clipboard/）：wlr-data-control-v1 ↔ RDP CLIPRDR
捕获失败状态流转：wayland worker 捕获失败后上报 WorkerReport::Failed 并
退避重建 CaptureSession（不永久退出）；主循环收到 Failed 时用 IronRDP 的
error_info_disconnect（GRAPHICS_SUBSYSTEM_FAILED，等同 GRD 的做法）通知
已连接客户端并停服，收到 Recovered 后自动恢复监听。绝不在没有帧的情况下
继续服务客户端。
confirm.rs：连接确认门。每个待决连接用 tokio oneshot 异步等待本机决定；
重试连接复用同一决策并刷新滑动超时，不叠加提示；模式切换只影响
之后的连接（Ask：系统通知 + 托盘确认，5 分钟滑动超时；Auto：直接放行）。
source.rs：自定义 ConnectionSource：TCP accept 后先经确认门，再交给
IronRDP；accept 不等待确认（取消安全），已批准的 socket 放共享队列。
确认发生在任何 RDP 协议字节之前，客户端停在 connecting 阶段、不会因
握手超时而断开。TCP accept 后 peek X.224 Connection Request：只有请求
HYBRID/HYBRID_EX 的真实会话才弹确认；SSL-only 的探测连接（Windows App
先发一条测端口）静默丢弃，避免"弹两次 + 探测连接握手失败"。
notify.rs：org.freedesktop.Notifications 通知桥，弹出带允许/拒绝按钮的确认
通知，ActionInvoked 回灌确认门；通知守护不可用时托盘兜底。
tray/（src/tray.rs）：托盘图标（StatusNotifierItem），提供服务启动/停止与退出
frame.rs：只保留最新帧的槽位，Wayland worker 与 RDP 层共享
```

**数据流不跨层反向调用**：`rdp/` 只消费 `capture/` 的帧和 `input/` 的接口；
Wayland 相关类型不得出现在 `rdp/` 的公开 API 中。

## 4. 模块边界与领域

| 目录 | 唯一职责 | 允许依赖 | 禁止 |
|---|---|---|---|
| `src/rdp/` | RDP 连接、认证、图形更新、输入事件接收（`mod.rs` 服务器构建与凭据，`display.rs` 显示更新，`gfx.rs` EGFX 编码与推流，`input.rs` 输入翻译） | `ironrdp-server`, `wayland::capture`, `wayland::input`, `frame`, `cursor` 的领域类型 | Wayland API、D-Bus、直接文件 I/O |
| `src/frame.rs` | 只保留最新帧的 `FrameSlot`，Wayland worker 与 RDP 层的桥接 | `wayland::capture`, `tokio` | Wayland API、RDP 类型 |
| `src/cursor.rs` | 启动时读取系统 Xcursor 主题并生成 RDP 指针领域类型 | `std::fs`, `ironrdp-server` 的指针类型 | Wayland API、RDP 会话状态 |
| `src/tray.rs` | 通过 StatusNotifierItem 暴露托盘图标和服务控制命令 | `ksni`（SNI D-Bus 客户端）、`tokio` | Wayland API、RDP 协议细节 |
| `src/i18n.rs` | 按系统 locale（LC_ALL → LC_MESSAGES → LANG）选择中英界面文本 | `std::env` | 直接硬编码界面字符串 |
| `src/confirm.rs` | 连接确认门：连接绑定阶段异步等待本机决定，通知/托盘解析请求，模式可运行时切换且不影响进行中的决策 | `std::sync`, `tokio::mpsc/oneshot/time` | 直接操作托盘或 RDP 类型 |
| `src/notify.rs` | org.freedesktop.Notifications 通知桥：弹出确认通知并把按钮选择回灌确认门 | `zbus`, `futures-util` | 直接操作确认门之外的 tray 状态 |
| `src/wayland/` | 连接 compositor、枚举 global 与全部 wl_output、按名称/序号选择捕获目标（`mod.rs`）；`protocol.rs` 为私有协议 codegen；`capture/`、`input/`、`clipboard/` 为各领域子模块 | `wayland-client`, `protocols/` | RDP 类型 |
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
显示器枚举与切换、托盘、i18n、连接确认。

计划中：剪贴板同步（CLIPRDR ↔ data-control）、systemd user 单元、
damage tracking、DMA-BUF、多显示器拼接、动态分辨率。
