# 邻传 · LAN Transfer

Mac 菜单栏 / Windows 系统托盘中的局域网文件互传工具。

当前版本 **0.3.3**。基于本项目轻量 Rust 核心开发，LocalSend 官方源码保留在 `localsend/` 作为参考；没有修改、重命名或重新打包 LocalSend。

## 0.3.3 更新

- 修复 Windows 窗口关闭到托盘后可能持续占用一个 CPU 核心的问题。
- 增加托盘空闲占用测试，并修正高速传输时断点续传测试的时序问题。

## 0.3 的变化

- **不再需要连接密钥。** 每台电脑首次运行时生成自己的设备密钥，启动时会扫描一次同一网络的其他电脑，之后点击“附近的设备”旁的“刷新”重新扫描；收到对方应答或离线通知时列表会即时更新。
- **整批只确认一次。** 一次发送的所有文件、文件夹作为一个请求，确认框列出全部内容和总大小。
- **信任设备。** 确认时勾选“信任此设备”，以后这台设备发来的文件直接保存；可在设置中移除，也可开启“只接收已信任设备”。
- **发送文件夹和文字。** 文件夹保留目录结构（跳过符号链接和 .DS_Store 等系统文件）；文字和链接对方可一键复制或打开。
- **界面重新设计。** 主页＝附近的设备＋发送内容＋发送按钮；传输记录与设置为子页面。传输进度显示在主页底部，失败可重试，收到的文件可直接打开或在访达 / 资源管理器中显示。设置即时生效。浅色 / 深色跟随系统。
- Mac 上 ⌘Q 在有传输时会先询问（关闭了 winit 的默认菜单）。

之后新增（未发版）：

- **开机时自动启动**（设置 › 通用）。启动后直接留在菜单栏 / 托盘，不弹窗口。Mac 写入 `~/Library/LaunchAgents/app.lantransfer.desktop.plist`，Windows 写入 `HKCU\…\CurrentVersion\Run`；每次启动会按程序当前位置更新。
- **系统通知**（默认开启，可在设置中关闭）。窗口隐藏或不在前面时，收到、发送完成或失败会弹出系统通知。Windows 上点通知会打开窗口。
- **传输记录会保存**在设置目录的 `history.json`，重启后仍在（最多 200 条，含文字消息内容）；“清除已完成”也会同步清除。
- **断点续传**。传输中断后，接收方保留已收到的文件和当前文件已收到的部分（`.lantransfer-….part`，保留一周）；发送方点“重试”会从中断处继续。文件在两次发送之间被修改过则从头传。两台电脑都需要是新版本。
- **收到的文件带来源标记**：Mac 写入 `com.apple.quarantine`，Windows 写入 `Zone.Identifier`（Internet 区域），打开收到的程序时系统会先检查。
- **检查新版本**（默认开启）：每天用系统自带的 curl 查一次 GitHub Releases，有新版时提示并可下载。
- **限制占用接收名额的连接**：新连接须在 20 秒内完成握手并发出请求，同一地址最多同时占用 4 个连接（总数 8 个）。

**0.3 与 0.2 协议不兼容**，两台电脑都需要更新。旧设置中的名称、保存位置、接收与托盘选项会保留，旧的连接密钥和“自动接收”不再使用。

详见 [改版说明](docs/改版说明-2026-09-24.md)，使用方法见 [使用说明](packaging/使用说明.txt)。

## 协议

- **发现**：UDP 45873。启动及手动刷新时进行约 3 秒扫描。收到的设备要先完成一次和列表里相同的加密握手才会出现。退出或关闭接收时发送 `bye`；只有来自该设备当前地址的 `bye` 会立刻移除它。空闲时只监听，不周期广播。列表最多 64 台。
- **传输**：TCP 45873，一个连接传一批。握手为 Noise XX（X25519 / ChaCha20-Poly1305 / SHA-256），双方证明各自的设备密钥（公钥即设备 ID），每个连接使用新的会话密钥。之后：发送方 `Offer`（全部条目或文字）→ 接收方 `Reply`（未信任时先询问用户）→ 按顺序逐个文件发送数据帧和 SHA-256 → 接收方 `Receipt`。
- 接收方先完整校验条目（路径穿越、Windows 保留名与非法字符、方向控制字符、大小写重复、文件与文件夹冲突、数量与大小上限）再写盘；文件先写临时文件，校验通过后以不覆盖方式落盘，顶层重名时编号。
- 首次连接为“首次信任”模型：未信任设备的请求需要用户确认，确认框显示对方指纹，可与对方设置页的本机指纹核对。

## 工程结构

- `src/main.rs`：入口、单实例、窗口与菜单栏 / 托盘启动。
- `src/model.rs`：设置、设备身份、共享状态与格式化。
- `src/wire.rs`：Noise 握手与加密分帧。
- `src/network.rs`：批量发送与接收、条目扫描与校验。
- `src/discovery.rs`：设备发现。
- `src/autostart.rs`：开机启动项；`src/notify.rs`：系统通知；`src/registry.rs`：Windows 注册表读写；`src/resume.rs`：断点续传的接收进度；`src/update.rs`：检查新版本。
- `src/ui/`：`mod.rs`（窗口框架、页眉、提示条、拖放）、`home.rs`（主页）、`transfers.rs`（传输记录）、`settings.rs`（设置）、`dialogs.rs`（收件确认、收到文字、退出确认、输入 IP）、`widgets.rs`、`theme.rs`、`icons.rs`、`tray.rs`、`demo.rs`（截图用演示数据）。
- `assets/`：界面字体、应用图标及字体许可。`NotoSansSC.ttf` 是可变字体源文件，仅供 `make_fonts.py` 生成两个静态字体，不打包进程序。
- `packaging/`：Windows 资源、清单及使用说明。
- `scripts/`：构建打包、字体与图标生成。
- `prototypes/`：早期命令行原型及其测试脚本存档。
- `localsend/`：独立克隆的上游参考仓库。

## 构建与打包

在 Mac 上运行：

```
python3 scripts/build_release.py
```

生成 `dist/` 下的 Mac 通用版（zip 与 dmg）和 Windows x64 便携包。需要 Rust 1.85 或更新（`rustup update`）、Apple Command Line Tools，以及项目目录 `.build-tools/` 中的 LLVM-MinGW 工具链。脚本会添加所需的 Rust 目标，不安装或启动应用，也不执行测试。

字体与图标已生成在 `assets/` 中，通常无需重新生成：

- `python3 scripts/make_fonts.py`：从可变字体生成 `NotoSansSC-Regular.ttf` 与半粗子集 `NotoSansSC-SemiBold.ttf`，需要 `python3 -m pip install fonttools`。界面新增 GB 2312 以外的汉字时，测试 `heading_font_covers_every_ui_character` 会提示重新生成。
- `python3 scripts/make_icons.py`：生成 `AppIcon.icns` 与 `AppIcon.ico`。

## 测试

`cargo test --locked -- --test-threads=1`。测试共用一把锁，并行跑也不会写到同一个设置目录。说明见 `tests/README.md`。

Linux 仅用于开发和测试：`Cargo.toml` 为 Linux 打开 eframe 的 X11 支持，Linux 版不显示托盘。截图用演示数据：`cargo build --release --features demo` 后以 `LAN_TRANSFER_DEMO=<场景>`（home、busy、text、transfers、settings、request、message、address、exit、toast、empty）和 `LAN_TRANSFER_THEME=dark` 启动；演示模式不收发任何数据。`LAN_TRANSFER_CONFIG_DIR` 可指定独立的设置目录。

## 参考来源

- [LocalSend](https://github.com/localsend/localsend)
- [Noise Protocol Framework](https://noiseprotocol.org/) · [snow](https://github.com/mcginty/snow)
- [egui](https://github.com/emilk/egui)
- [tray-icon](https://github.com/tauri-apps/tray-icon)
