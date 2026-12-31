# HotMusic · 飞牛音乐无损扩展 (`hotmusic-fnos`)

基于 [lerdb/HotDownloader](https://github.com/lerdb/HotDownloader) 纯 Rust 共享下载与解密核心构建的 **飞牛 NAS（fnOS >= 1.2.0）原生 `.fpk` 飞牛音乐扩展应用**。

## 核心特性

1. **零侵入接管飞牛音乐，无缝在线搜歌播放**
   - 通过原子迁移 `/var/run/trim_music.socket` 透明接入官方「飞牛音乐」（不修改飞牛官方 Nginx、二进制或数据库；停用或卸载即自动无损还原）。
   - **默认免登录可用酷我音源**，其余平台（网易云音乐、QQ 音乐、酷狗音乐）可通过「音源认证」扫码登录，**或直接在「自定义音源」中导入洛雪音乐（LX Music）自定义 `.js` 脚本 / 第三方 HTTP 解析接口免登录解锁全部五大平台（酷我、QQ 音乐、网易云音乐、酷狗音乐、咪咕音乐）**；在「音源配置」中**选几个搜索几个**，支持**可选开启零耗时搜索文件大小过滤（可自由配置 MB 阈值，筛除低体积/普通低码率曲目）**、**飞牛端本地优先在线深分页**、飞牛网页版单次聚合返回条数调节（30–300 首）及 `关键词 @2` 快捷翻页。
2. **原生纯 Rust 洛雪（`lxmusic`）自定义音源沙箱 & 第三方 HTTP 音源互补**
   - 内嵌纯 Rust `boa_engine` JS 沙箱，完整实现 `globalThis.lx` / `window.lx` API（支持 `request`、`utils.crypto.{md5, aesEncrypt, rsaEncrypt, randomBytes}`、`utils.buffer`、`utils.zlib`），无需安装 Node.js 或 Docker；支持上传/拖拽 `.js` 文件、在线链接订阅更新、粘贴脚本代码，以及接入 `lx-music-api-server` 等通用 HTTP API 接口，并提供一键测速验证。
   - **原生母带解密与自定义源自动互补**：默认优先尝试原生直连解密（如酷我免登录臻品母带、已认证会员母带），当未登录平台账号或非 VIP 试听受限时自动无缝切换至自定义音源获取 `Hi-Res (flac24bit)` / `FLAC` 无损音频。
3. **三家认证平台专属「每日推荐」**
   - 仅面向已完成认证登录的 **网易云音乐**、**QQ 音乐**、**酷狗音乐** 开放选择（未认证不可选），选定后同步注入飞牛音乐左侧「歌单 → 📅 每日推荐」。
4. **无损母带实时解密落盘、自定义降级顺序 & 音频后缀过滤 & 飞牛下载记录同步清空**
   - 集成 `umc_qmc` + `kwDES` 解密能力，支持 **超清母带 / 臻品母带 / Hi-Res / 无损 FLAC / 320k MP3** 等 19 档音质，支持**拖拽自定义音质降级顺序、按需跳过指定档位**，以及**按后缀名（`.ape` / `.mp3` / `.ogg` / `.m4a` 等 10 种后缀）排除歌曲与音质**，自动嵌入高清封面与歌词标签，落盘后自动触发飞牛曲库增量扫描。
   - **飞牛端内下载**：在飞牛音乐将歌曲「添加到歌单 → `⬇ 下载无损到曲库`」或点击「收藏 ♡」即可自动无损下载到指定目录。
   - **下载记录双向同步清理**：支持「下载完成后自动清空记录」及手动一键清空，均会**同步清空飞牛音乐「`⬇ 下载无损到曲库`」歌单中的记录**（不影响已落盘的音频文件）。
5. **简洁白色左右分栏管理界面 & GitHub 新版本提醒**
   - 左侧功能列表（下载设置、音源认证、自定义音源、音源配置、每日推荐、下载记录、在线搜歌），右侧主工作区；支持弹窗浏览选择飞牛 NAS 目录、在线搜歌实时显示各曲目最高音质与文件大小、支持直接下载到本机浏览器。
   - 内置 **GitHub Releases 自动更新检测**（API + 302 零配额双通道容错），发布新版本后在界面内直接渲染 Markdown 更新日志并自动匹配当前飞牛设备架构（`x86_64` / `ARM64`）一键下载 `.fpk`。
6. **纯 Rust 静态单二进制（x86_64 & ARM64 双架构）**
   - 无 Docker、无 Python、无 Node.js 运行时依赖，同时提供 `x86` 与 `arm` 原生 `.fpk` 包，构建阶段自动通过飞牛官方 `fnpack` 规范校验，离线一键安装。

---

## 在飞牛 fnOS 上安装

1. 确保飞牛 **应用中心** 已安装并启动官方 **「飞牛音乐」**。
2. 从 Releases 按设备架构下载最新的 `hotmusic-fnos-x.y.z-x86.fpk`（Intel/AMD）或 `hotmusic-fnos-x.y.z-arm.fpk`（ARM64），在飞牛 **应用中心 → 手动安装** 上传安装（升级直接覆盖安装即可，配置、登录凭据与自定义音源均自动保留）。
3. 打开飞牛桌面 **「HotMusic 无损设置」**：
   - **下载设置**：弹窗选择飞牛音乐曲库目录、设置默认下载音质与自定义降级顺序。
   - **音源认证 / 自定义音源**：酷我默认就绪；可导入洛雪 `.js` 脚本 / HTTP 接口免登录解锁五大平台，或扫码登录网易云 / QQ 音乐 / 酷狗音乐获取会员母带。
   - **音源配置**：自由勾选参与搜索的已解锁音源（选几个搜几个）。
   - **每日推荐**：从已认证的三家平台中任选其一同步至飞牛音乐歌单。

---

## 本地开发与打包 `.fpk`

环境要求：Rust toolchain（含 `x86_64-unknown-linux-musl` 目标）+ Node.js（仅用于生成生命周期脚本与打包 `.fpk`）。

```bash
# 1. 运行单元测试与飞牛协议端到端集成测试
cargo test -p hotmusic-fnos

# 2. 交叉编译 Linux x86_64 或 ARM64 (aarch64) 静态二进制
RUSTFLAGS="--remap-path-prefix=${CARGO_HOME:-$HOME/.cargo}=/cargo --remap-path-prefix=$(pwd)=/src" \
  cargo build --release --target x86_64-unknown-linux-musl -p hotmusic-fnos
# ARM64: cargo build --release --target aarch64-unknown-linux-musl -p hotmusic-fnos

# 3. 生成 LF 脚本并按架构打包 .fpk（自动校验 ELF 架构头与 manifest platform）
node scripts/prepare_fpk_assets.js
node scripts/pack_fpk.js --platform x86 --bin target/x86_64-unknown-linux-musl/release/hotmusic-fnos
# ARM64: node scripts/pack_fpk.js --platform arm --bin target/aarch64-unknown-linux-musl/release/hotmusic-fnos
```

---

## 目录结构

- `crates/hotmusic-fnos`：飞牛音乐 Socket 代理、伪装 GUID 注册表、虚拟歌单与桌面设置页后端/前端
- `crates/hotdownloader-core`：基于上游 `HotDownloader` 的共享音源检索、解密下载核心（新增各平台 `recommend.rs` 日推模块）
- `libs/um_crypto`：`Project Unlock Music` QMCv2 / ekey 音频流解密库
- `fpk/`：飞牛应用中心 `.fpk` 打包骨架（`manifest`、`app/ui/config`、`cmd/*`、`config/*`、`wizard/install`）
- `scripts/`：`prepare_fpk_assets.js`（LF 生命周期脚本与图标生成）、`pack_fpk.js`（纯 Node `.fpk` 打包脚本）

---

## 上游致谢与变更说明

本项目基于以下优秀开源项目二次开发，并完整保留各上游项目的许可证与版权声明（详见 [LICENSE](LICENSE) 与 [NOTICE](NOTICE)）：

- **[lerdb/HotDownloader](https://github.com/lerdb/HotDownloader)**（Apache-2.0，Copyright 2026 lerd）：提供 `crates/hotdownloader-core` 多平台检索与下载核心。本项目在其基础上新增了 `platforms/{kuwo,netease,qqmusic,kugou}/recommend.rs` 每日推荐获取模块。
- **[Project Unlock Music (`um_crypto`)](https://git.um-react.app/um/lib_um_crypto_rust)**（MIT / Apache-2.0，Copyright 2024 Project Unlock Music）：提供 `libs/um_crypto` 音频解密库。
- **[MakcRe/KuGouMusicApi](https://github.com/MakcRe/KuGouMusicApi)**（MIT，Copyright 2023 MakcRe）：酷狗平台接口协议参考。

---

## 开源许可与免责声明

本项目基于 **Apache License 2.0** 开源（详见 [LICENSE](LICENSE)）。

本项目仅供个人学习与技术研究使用，不存储、不托管、不分发任何受版权保护的音频内容。音频播放与下载能力取决于上游音乐平台及用户自身合法账号权益，请严格遵守所在地区法律法规及各音乐平台用户协议，并在合理范围内使用。
