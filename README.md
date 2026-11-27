# NetDog (Rust + GPUI)

轻量级 Windows 网络丢包、延迟、实时网速与按应用流量常驻监控工具，使用 **Rust + GPUI (`gpui-component`) + Windows 原生 Win32 API + SQLite** 重构。

完全兼容原 Python 版 `%APPDATA%\NetDog\config.json` 与 `%APPDATA%\NetDog\netdog.db` 数据格式，可无缝迁移历史记录与配置。

## 核心特性

- **GPU 加速原生界面（GPUI + `gpui-component`）**：统一仪表盘布局（顶部状态栏 + Ping 目标与实时网速等高概览卡片 + 全高度五标签页），流畅绘制实时延迟/丢包曲线、实时上下行网速曲线与 24 小时丢包率柱状图（支持鼠标悬停读数）。
- **零子进程多目标 ICMP 探测**：线程局部复用 `iphlpapi.dll` 的 `IcmpCreateFile` / `IcmpSendEcho` 句柄，配合 `GetBestRoute` 自动识别默认网关。
- **64 位网卡流量与实时网速**：通过 `GetIfTable2` 64 位计数器采集，自动排除 NDIS 过滤驱动与回环，支持「全部物理网卡 / 自动默认路由 / 指定网卡」及 `B/s` / `bps` 切换。
- **按应用连接速度与用量（ETW 内核级）**：订阅 `Microsoft-Windows-Kernel-Network` 实时事件统计各应用下载/上传速度与会话/24 小时用量，并结合 `GetExtendedTcpTable`/`GetExtendedUdpTable` 统计活跃 TCP/UDP 连接数；普通权限下支持一键 UAC 提权平滑重启。
- **始终置顶的悬浮网速条**：轻量级 Win32 悬浮窗（`WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TOPMOST`），自动适配系统浅色/深色主题、支持自由拖拽记忆与「屏幕顶部居中 / 屏幕右上角 / 任务栏托盘左侧」一键停靠。
- **系统托盘与单实例保护**：4 色网络状态托盘灯、动态网速悬停提示与 Windows 命名互斥锁（支持 `--minimized` 与 `--wait-mutex`）。

## 构建与运行

```powershell
cargo test                    # 运行单元测试
cargo run                     # 调试运行
cargo run -- --minimized      # 启动后直接驻留托盘
cargo build --release         # 构建单文件 target\release\NetDog.exe
```
