# 更新日志

## v1.0.2 (2026-12-18)

- 修复「只打开软件、未开启任何限速也会拖慢下载」的问题。原实现启动即打开 WinDivert 拦截句柄，所有流量逐包经用户态重注入，高速下载时往返开销导致降速。改为零延迟 sniff 句柄常开做统计，拦截句柄仅在有生效限速规则时按需打开。
- 引擎诊断的 `handles_open` 改为动态反映当前句柄数（1 或 2）。

## v1.0.1 (2026-12-13)

- 新增 GitHub Actions 自动构建：单测 → 编译 → 绿色版 zip → NSIS 安装包 → 上传 artifact；推 tag 时自动发布 GitHub Release 并挂载 zip 与 setup.exe。
- 此前 v1.0.0 的 Release 由 CNB 流水线发布，只有 zip 没有安装包；v1.0.1 起 Release 同时提供安装包。

## v1.0.0 (2026-11-11)

- FlowRule 首个正式版：按进程限速（Rust + Tauri 2 + WinDivert），四线程引擎（flow-events / engine / drainer / aggregator）。
- 进程实时速率表、每进程独立上下行限速与阻断、master 总开关、其他流量兜底、60 秒速率曲线。
- IPv6 TCP/UDP 归属、令牌桶 200ms 突发、规则与设置持久化。
