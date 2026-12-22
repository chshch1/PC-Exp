<div align="center">

<img src="crates/app/assets/brand/arke.svg" width="76" height="76" alt="资源管理 Logo" />

# 资源管理 · PCExplorer

<p align="center">
  <strong>永远不卡的 Windows 文件管理器 · 一个 exe 免安装</strong>
</p>

<p align="center">
  <a href="https://github.com/chshch1/PC-Exp/releases/latest">
    <img src="https://img.shields.io/github/v/release/chshch1/PC-Exp?label=Release&color=c2410c&logo=github&style=flat" alt="Release" />
  </a>
  <a href="https://www.microsoft.com/windows">
    <img src="https://img.shields.io/badge/Platform-Windows%2010%20%7C%2011-c2410c?style=flat&logo=windows" alt="Windows 10 / 11" />
  </a>
  <a href="https://www.rust-lang.org">
    <img src="https://img.shields.io/badge/Rust-1.100.0-c2410c?style=flat&logo=rust" alt="Rust 1.100.0" />
  </a>
  <a href="https://github.com/chshch1/PC-Exp/blob/main/LICENSE">
    <img src="https://img.shields.io/badge/License-AGPL--3.0-c2410c?style=flat" alt="License" />
  </a>
</p>

</div>

---

## 📖 项目简介

**资源管理（PCExplorer）** 是 [Arke](https://github.com/Koimsurai/Arke)（AGPL-3.0）的**简体中文 Windows 便携构建**。上游用 Rust + GPUI 写成的 GPU 渲染文件管理器，这个仓库把界面收成只剩简体中文，并且只发布 x64 的免安装单文件版本。

- **界面只有简体中文**：`zh-CN` 一套语言包，没有语言切换；仓库里也只有这一份中文 README。
- **每个版本两个文件**：`PCExplorer_V<版本>.exe` 和它的 `.minisig` 签名，没有别的。没有安装程序、没有 pdb、没有 Linux/macOS 包（资产名只能是 ASCII，程序自己叫 `资源管理.exe`）。
- **更新只认自己人**：检查更新与下载全部指向本仓库的 Releases，并且只安装用本项目密钥签名过的文件。
- **设置跟着程序走**：`settings.json` 默认在 exe 旁边，不进 `%APPDATA%`（见 [设置文件在哪](#设置文件在哪)）。
- **不要求管理员、不写遥测**：第一次启动不提权，没有账号、广告和上报。

<picture>
  <source media="(prefers-color-scheme: dark)" srcset=".github/assets/hero-dark.webp">
  <img src=".github/assets/hero.webp" alt="资源管理显示一个文件夹，带预览窗格和右键菜单">
</picture>

## ⚡ 实测

同一台电脑、同样的文件，并排和文件资源管理器比较，从按下按键开始计时（计时器是真实秒数）：

<p align="center"><img src=".github/assets/copy-compare.gif" alt="复制 20,011 个文件（154 MB）到另一个文件夹：资源管理 22.2 秒，文件资源管理器 208.1 秒"><br><sub>复制 20,011 个文件（154 MB）· 8 倍速</sub></p>

<p align="center"><img src=".github/assets/delete-compare.gif" alt="把有 20,011 个文件的文件夹删除到回收站：资源管理 0.2 秒，文件资源管理器 22.0 秒"><br><sub>把那个文件夹删除到回收站 · 2 倍速</sub></p>

<p align="center"><img src=".github/assets/search-compare.gif" alt="在整个 C 盘找 mintty.exe：资源管理 3.4 秒找到，文件资源管理器 90 秒后仍没有结果"><br><sub>在整个 C 盘找一个文件 · 6 倍速</sub></p>

| | 资源管理 | 对照 |
| :--- | :--- | :--- |
| 复制 20,011 个文件（154 MB）到另一个文件夹 | 22.2 秒 | 文件资源管理器：208.1 秒 |
| 把有 20,011 个文件的文件夹删除到回收站 | 0.2 秒 | 文件资源管理器：22.0 秒 |
| 永久删除有 20,011 个文件的文件夹（Shift+Delete） | 9.1 秒 | 文件资源管理器：35.3 秒 |
| 把 20,000 个文件移到同一个磁盘的另一个文件夹 | 33.6 秒 | 文件资源管理器：82.1 秒 |
| 从 ZIP 解压 10,019 个文件 | 7.7 秒 | 文件资源管理器：120.2 秒 |
| 在整个 C 盘找一个文件\* | 3.4 秒 | 文件资源管理器：90 秒后仍没有结果 |
| 打开一个有 100 万个文件的文件夹† | 2.5 秒，319 MB | File Pilot 0.8.5：3.1 秒，667 MB · 文件资源管理器：5.7 秒 |
| 从零建好 ReFS 磁盘的索引（130 万个项目） | 10.2 秒 | Everything 1.4.1：118 秒 |

\* 文件放在 Windows Search 没有建立索引的位置。<br>
† 从窗口出现到完整列出：资源管理 0.3 秒，File Pilot 2.7 秒，文件资源管理器 5.3 秒。

## ✨ 功能

### 浏览与搜索

- **不会卡住**：列目录、排序、缩略图、搜索和文件操作都不在界面线程上跑；离线的网络共享、十万个文件的文件夹，都不会让你滚动、打字或切标签页时停住。
- **文件名索引**：为本地磁盘维护一份文件名索引，打开时就是最新的；搜索边打边找，可按类型、大小、日期筛选，也能搜文件内容。
- **压缩包当文件夹**：zip、7z、tar、RAR 直接浏览与解压；另外支持 OneDrive 状态、手机、SFTP 和 WebDAV（实验性）。
- **离线位置马上说**：网络共享断开会立刻报出来，而不是转圈。

### 文件操作

- **多文件同时处理**：复制时并行处理多个文件，整个文件夹不管多少个文件都一次进回收站。
- **可暂停、可撤销**：每个任务都能单独暂停，能撤销和重做；支持批量重命名和暂存架收集文件。
- **两种窗格**：一个标签页里放两个窗格，同步浏览或比较两边内容。

### 界面与自定义

- **五种视图**：详细信息、列表、图标、分栏和照片；每个文件夹记住自己的视图、排序、分组和列。
- **标签页侧边栏**：竖排标签页可存成工作区；布局编辑器能直接把工具栏按钮、侧边栏区块拖走或隐藏。
- **快速预览**：按空格看图片、相机 RAW、PDF、Office、Markdown、代码、压缩包、视频和音频。
- **配色与键盘**：浅色 / 深色 / 深灰三种主题，可换强调色、背景色调或背景图；所有快捷键都能改，屏幕阅读器已用 NVDA 验过。

### 这份中文构建的不同

- **显示文件夹的真实名称**（`settings.show_real_names`，默认关）：关着时按 `desktop.ini` 或侧边栏给的名字显示「桌面 / 视频 / 图片」，打开后显示磁盘上真实的文件夹名。
- **没有安装程序**：只发便携 exe，没有 Inno Setup 的安装包，也没有 ARM64 和 Linux 构建。

## 🏗️ 目录结构

```text
PC-Exp/
├── crates/
│   ├── app/          主程序：窗口、视图、设置、右键菜单、更新
│   ├── ui/           界面组件：表格、侧边栏、预览、布局编辑器
│   ├── core/         索引、后台任务与文件操作
│   ├── indexd/       文件名索引服务（第二个二进制）
│   ├── platform/     平台层：路径、图标、回收站、Shell 集成
│   ├── formats/      压缩包与文件格式解析
│   ├── remote/       SFTP / WebDAV / 手机等远程位置
│   ├── video/        视频缩略图与解码
│   ├── video-host/   视频宿主进程
│   ├── lang/         语言列表与英文回退源
│   └── notes/        更新说明（changelog）使用的语言
├── tools/
│   ├── xtask/        构建、签名、发版与 i18n 检查（cargo xtask）
│   └── genicon/      从 SVG 生成图标与向导图
├── .github/workflows/
│   └── release.yml   推 v* tag 自动构建 → 签名 → 发布
└── Cargo.toml        workspace 与版本号
```

## 🛠️ 技术栈

| 模块 | 方案 |
| :--- | :--- |
| 语言 | Rust 1.100.0（edition 2024，`rust-toolchain.toml` 锁定） |
| 界面 | GPUI（Zed 编辑器的 GPU 渲染框架） |
| 平台 | Windows 10 / 11 · x64，静态 CRT（不需要 VC++ 运行库） |
| 语言包 | `crates/*/locales/*.yml`，en 为回退源，zh-CN 为唯一界面语言 |
| 交付 | 单个便携 exe（`cargo xtask build stable --arch x64 --no-setup`），无安装程序 |
| 更新 | GitHub Releases + minisign 签名，公钥内置在程序里 |
| 设置 | `settings.json` 跟随 exe，可用 `settings-location.txt` 或 `ARKE_SETTINGS_FILE` 改位置 |
| CI | `.github/workflows/release.yml`（tag 触发，构建 → 签名 → 发布） |
| 许可证 | AGPL-3.0 |

## 🚀 下载与使用

| | x64 |
| :--- | :--- |
| **便携版** | [PCExplorer_V*.exe](https://github.com/chshch1/PC-Exp/releases/latest) |

每个版本只有两个资产：`PCExplorer_V<版本>.exe` 和 `PCExplorer_V<版本>.exe.minisig`。

1. 两个文件一起下载，放在同一个文件夹（放 U 盘也行），双击 exe 就能用。
2. 想固定下来自己建个快捷方式；重命名成 `资源管理.exe` 不影响使用。
3. 别删 `.minisig`，自动更新要核对它。
4. 卸载：设置 › 关于与更新 › **从这台电脑卸载资源管理**（还原可选的搜索服务与「用资源管理打开文件夹」），再删掉 exe。

### 设置文件在哪

- **默认**：exe 同目录的 `settings.json`，不进 `%APPDATA%`。
- **换个地方**：在 exe 旁边放一个 `settings-location.txt`，里面写一行目标文件夹（写以 `.json` 结尾的路径也行，相对路径算相对 exe）；或者用环境变量 `ARKE_SETTINGS_FILE` 指同一个位置。
- **程序目录写不进去时**（比如放在 `Program Files`）：退回 `%APPDATA%\Arke\settings.json`。

下次启动生效；第一次在新位置运行会把原来的设置**复制**过去，设置不丢。

## 🔐 校验与自动更新

```bash
# 把 exe 和 .minisig 放在同一目录，然后：
minisign -Vm PCExplorer_V<版本>.exe -P RWSXL6NQbARdf5OVwPaA+PR5+3Strph1poJEPAdcU0iCWln36NRU1pDT
```

- 程序内置同一把公钥，只安装签名对得上的更新；大约每小时向本仓库的 Releases 检查一次（可以关闭）。
- 更新失败或被杀毒软件拦截时，会换回原来的版本并告诉你。
- exe **没有** Windows 的 Authenticode 代码签名，第一次运行 SmartScreen 可能要你确认；上游 Arke 的 SignPath 签名与这份构建无关。

## 🧱 从源代码编译

需要 Windows 10 / 11、MSVC 生成工具和 rustup（工具链由 `rust-toolchain.toml` 指定为 1.100.0）。

```bash
cargo arke                                         # 运行
cargo nextest run --workspace                      # 测试
cargo xtask i18n check                             # 语言包与列举语言的地方是否一致
cargo xtask build stable --arch x64 --no-setup     # 构建便携 exe 到 dist/
```

发版就是把版本号写进 `Cargo.toml`、打上同名的 `v*` tag 推上来，工作流会构建、签名（`MINISIGN_SECRET_KEY`）并发布。

## 🔗 关联仓库

- [Csc-TV](https://github.com/chshch1/Csc-TV)：河北联通 IPTV 的播放列表、EPG 节目单与频道台标。
- [TV-Store](https://github.com/chshch1/TV-Store)：Android TV 侧载应用商店，批量安装与更新检测。
- [TV-Launcher](https://github.com/chshch1/TV-Launcher)：Android TV 桌面。
- [Csc-Bus](https://github.com/chshch1/Csc-Bus)：全国实时公交。
- [Csc-Nav](https://github.com/chshch1/Csc-Nav)：灵动书签管家。
- [Pvd-Cal](https://github.com/chshch1/Pvd-Cal)：真空预压塑料排水板间距计算工具。

## ⚠️ 免责声明

- 本仓库是 [Arke](https://github.com/Koimsurai/Arke) 的第三方简体中文构建，与原作者的发布无关；用这个构建出的问题请提到本仓库的 [Issues](https://github.com/chshch1/PC-Exp/issues)，不要打扰上游。
- 程序按现状提供，不附带任何明示或暗示的担保；重要数据请自行备份，文件操作前先确认。
- 只发布 Windows x64；Linux 和 macOS 请使用[上游](https://github.com/Koimsurai/Arke)。
- 系统改动、网络访问等细节的完整说明见[上游文档](https://github.com/Koimsurai/Arke/tree/main/docs)。

## 📄 许可证

[AGPL-3.0](LICENSE)。上游作者 Koimsurai，版权声明见 [NOTICE](NOTICE)；第三方声明见 [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md)，依赖项的许可证文本见 [THIRD_PARTY_LICENSES.md](THIRD_PARTY_LICENSES.md)。

Copyright © 2026 Koimsurai
