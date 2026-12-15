# Windows 托盘空闲占用修复

此目录来自 crates.io 的 eframe 0.31.1（Apache-2.0），原包 SHA-256 为
d0dfe0859f3fb1bc6424c57d41e10e9093fe938f426b691e42272c2f336d915c。

仅修改 src/native/run.rs 的 check_redraw_requests。Windows 隐藏窗口后可能不再收到 WM_PAINT。
原版请求重绘后设置 Poll，且最后一个定时任务结束后可能保留过期的 WaitUntil，导致事件循环空转。
这里保留 request_redraw，有定时任务时等待最近的截止时间，否则等待新消息。其他平台维持原逻辑。

升级 eframe 时，若上游已有对应修复，可移除根 Cargo.toml 的补丁和此目录，更新锁文件后复测。
退出已运行的邻传，用 PowerShell 7.4 或更高版本运行以下命令（参数为解压后的程序路径）。

    ./tests/windows-tray.ps1 -Exe ./dist/latest/LanTransfer-0.3.1-Windows-x64/LanTransfer.exe

脚本用临时设置启动到托盘，再通过单实例消息打开窗口并关闭到托盘五次。
每次隐藏后采样两秒，若 CPU 时间超过 0.4 秒则报告失败。测试时请勿操作窗口。
