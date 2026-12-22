<p align="center"><img src="crates/app/assets/brand/arke.svg" width="96" alt="资源管理标志"></p>

<h1 align="center">资源管理</h1>

<p align="center">英文名 <b>PCExplorer</b>：下载的文件叫 <code>PCExplorer_V&lt;版本&gt;.exe</code>。</p>

<p align="center"><b>永远不卡的 Windows 文件管理器。</b><br>
GPU 渲染，用 Rust 写成，只有一个小小的 exe。</p>

<p align="center">
  <a href="https://github.com/chshch1/PC-Exp/releases"><img src="https://img.shields.io/github/v/release/chshch1/PC-Exp?label=version&color=c2410c" alt="最新版本"></a>
  <img src="https://img.shields.io/badge/Windows-10%20%7C%2011-c2410c" alt="Windows 10 和 11">
  <img src="https://img.shields.io/badge/语言-简体中文-c2410c" alt="简体中文">
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-AGPL--3.0-c2410c" alt="AGPL-3.0"></a>
</p>

<picture>
  <source media="(prefers-color-scheme: dark)" srcset=".github/assets/hero-dark.webp">
  <img src=".github/assets/hero.webp" alt="资源管理显示一个文件夹，带预览窗格和右键菜单">
</picture>

<div align="center">

### 下载

| | x64 |
| --- | --- |
| **便携版** | [PCExplorer_V*.exe](https://github.com/chshch1/PC-Exp/releases/latest) |

一个 exe 加一个签名，免安装，只有 x64 的 Windows 版本。

[所有版本](https://github.com/chshch1/PC-Exp/releases)

</div>

> [!IMPORTANT]
> 这是 [Arke](https://github.com/Koimsurai/Arke)（AGPL-3.0）的简体中文构建，英文名 **PCExplorer**：界面只保留简体中文，只发 x64 的 Windows 便携版，更新也从本仓库的 [GitHub Releases](https://github.com/chshch1/PC-Exp/releases) 获取。每个版本就是两个文件：`PCExplorer_V<版本>.exe` 和它的 `.minisig` 签名，程序只安装用本项目密钥签名过的文件。第一次启动不会要求管理员权限。

<table align="center">
  <tr>
    <td align="center" width="25%"><h3>22 秒</h3>复制 2 万个小文件<br><sub>文件资源管理器：3 分半</sub></td>
    <td align="center" width="25%"><h3>0.2 秒</h3>2 万个文件的文件夹进回收站<br><sub>文件资源管理器：22 秒</sub></td>
    <td align="center" width="25%"><h3>3 秒</h3>在整个 C 盘找到一个文件<br><sub>文件资源管理器：90 秒后仍没有结果</sub></td>
    <td align="center" width="25%"><h3>0</h3>没有遥测、账号<br>和广告<br><sub>免费、开源</sub></td>
  </tr>
</table>

## 为什么用资源管理

- **不会卡住。** 列目录、排序、缩略图、搜索和文件操作全都不在界面线程上运行。离线的网络共享、十万个文件的文件夹，都不会让你滚动、打字或切换标签页时停住。
- **处理文件也很快。** 复制时会同时处理好几个文件，整个文件夹不管有多少文件，都一次放进回收站。
- **什么都找得到，而且马上。** 资源管理为本地磁盘维护一份文件名索引，打开时就是最新的。
- **同时开很多文件夹也顺手。** 标签页放在竖排侧边栏里，可以存成工作区；两个窗格能同步浏览，或比较两边的内容。
- **不乱动你的系统。** 你没要求就不会更改 Windows（[会改动什么、怎么还原](docs/system-changes.md)，英文）。其他程序的 Shell 扩展在独立进程里运行，出问题的扩展不会让资源管理崩溃。

如果资源管理对你有帮助，在 GitHub 点个 ⭐，能让更多人找到它。

## 功能

<table>
  <tr>
    <td width="50%" valign="top"><picture><source media="(prefers-color-scheme: dark)" srcset=".github/assets/layout-editor-dark.webp"><img src=".github/assets/layout-editor.webp" alt="把工具栏的删除按钮拖进布局编辑器的垃圾桶"></picture><br><b>布局编辑器</b><br>直接在窗口上拖动工具栏的按钮和侧边栏的区块，用不到的可以隐藏。</td>
    <td width="50%" valign="top"><picture><source media="(prefers-color-scheme: dark)" srcset=".github/assets/photos-dark.webp"><img src=".github/assets/photos.webp" alt="滚动浏览照片视图，旁边标出月份和年份"></picture><br><b>照片视图</b><br>照片按原本的长宽比排列，不裁切，旁边标出月份和年份。</td>
  </tr>
  <tr>
    <td width="50%" valign="top"><picture><source media="(prefers-color-scheme: dark)" srcset=".github/assets/split-view-dark.webp"><img src=".github/assets/split-view.webp" alt="分成左右两个窗格的标签页，左边详细信息、右边图标"></picture><br><b>拆分视图</b><br>一个标签页里放两个窗格，同步浏览或比较两边的内容。</td>
    <td width="50%" valign="top"><picture><source media="(prefers-color-scheme: dark)" srcset=".github/assets/quick-look-dark.webp"><img src=".github/assets/quick-look.webp" alt="快速预览 Markdown 文件"></picture><br><b>快速预览</b><br>按空格键就能查看图片、相机 RAW 文件、PDF、Office、Markdown、代码、压缩包、视频和音频。</td>
  </tr>
  <tr>
    <td width="50%" valign="top"><picture><source media="(prefers-color-scheme: dark)" srcset=".github/assets/context-menu-dark.webp"><img src=".github/assets/context-menu.webp" alt="资源管理的右键菜单"></picture><br><b>快速的右键菜单</b><br>资源管理自己的菜单；完整的 Windows 菜单也只差一次点击。</td>
    <td width="50%" valign="top"><picture><source media="(prefers-color-scheme: dark)" srcset=".github/assets/themes-dark.webp"><img src=".github/assets/themes.webp" alt="浅色与深色的主题和强调色设置"></picture><br><b>自己的配色</b><br>浅色、深色、深灰三种主题，可以换强调色、背景色调或背景图片。</td>
  </tr>
</table>

- **搜索**：边打边找，范围可以是文件夹或整台电脑，能按类型、大小、日期筛选，也能搜索文件内容（[搜索语法](docs/search.md)，英文）。
- **视图**：详细信息、列表、图标、分栏和照片；每个文件夹会记住自己的视图、排序、分组和列。
- **文件操作**：每个任务都能单独暂停，能撤销和重做；批量重命名；用暂存架收集文件。
- **位置**：网络共享离线时马上告诉你，大量小文件会同时传输；也支持 OneDrive 状态、手机、SFTP 和 WebDAV（实验性），以及 zip、7z、tar、RAR 压缩包。
- **Windows 集成**：可以选择让文件夹改用资源管理打开；启动器和脚本也能跟它交互（[集成说明](docs/integration.md)，英文）。
- **键盘与屏幕阅读器**：所有操作都能用键盘完成，快捷键都能更改（[键盘指南](docs/keyboard.md)，英文）；支持屏幕阅读器，已用 NVDA 检查过。

[完整功能](docs/features.md)（英文）· [更新日志](CHANGELOG.zh-CN.md)

## 性能

<p align="center"><img src=".github/assets/responsive.gif" alt="资源管理面对十万个文件的文件夹：列出文件的同时滚动、反向排序、打开搜索；接着报告离线的服务器，浏览则照常进行（真实速度）"></p>

在同一台电脑、同样的文件上并排比较，从按下按键开始计时（计时器是真实秒数）：

<p align="center"><img src=".github/assets/copy-compare.gif" alt="把一个有 20,011 个文件（154 MB）的文件夹复制到另一个文件夹：资源管理 22.2 秒，文件资源管理器 208.1 秒（8 倍速，计时器是真实秒数）"><br><sub>复制 20,011 个文件（154 MB）到另一个文件夹 · 8 倍速</sub></p>

<p align="center"><img src=".github/assets/delete-compare.gif" alt="把一个有 20,011 个文件的文件夹删除到回收站：资源管理 0.2 秒，文件资源管理器 22.0 秒（2 倍速，计时器是真实秒数）"><br><sub>把那个文件夹删除到回收站 · 2 倍速</sub></p>

<p align="center"><img src=".github/assets/search-compare.gif" alt="在 Windows Search 没有建立索引的位置，搜索整个 C 盘里的 mintty.exe：资源管理 3.4 秒找到，文件资源管理器 90 秒后仍没有结果（6 倍速，计时器是真实秒数）"><br><sub>在整个 C 盘找一个文件 · 6 倍速</sub></p>

| | 资源管理 | 对照 |
| --- | --- | --- |
| 复制 20,011 个文件（154 MB）到另一个文件夹 | 22.2 秒 | 文件资源管理器：208.1 秒 |
| 把有 20,011 个文件的文件夹删除到回收站 | 0.2 秒 | 文件资源管理器：22.0 秒 |
| 永久删除有 20,011 个文件的文件夹（Shift+Delete） | 9.1 秒 | 文件资源管理器：35.3 秒 |
| 把 20,000 个文件移到同一个磁盘的另一个文件夹 | 33.6 秒 | 文件资源管理器：82.1 秒 |
| 从 ZIP 解压 10,019 个文件 | 7.7 秒 | 文件资源管理器：120.2 秒 |
| 复制 2,050 个小文件到网络共享文件夹‡ | 21.8 秒 | 文件资源管理器：85.5 秒 |
| 复制 1 GB 的文本日志文件到网络共享文件夹‡ | 15.8 秒 | 文件资源管理器：46.0 秒 |
| 在整个 C 盘找一个文件\* | 3.4 秒 | 文件资源管理器：90 秒后仍没有结果 |
| 打开一个有 100 万个文件的文件夹† | 2.5 秒，319 MB | File Pilot 0.8.5：3.1 秒，667 MB · 文件资源管理器：5.7 秒 |
| 从零建好 ReFS 磁盘的索引（130 万个项目） | 10.2 秒 | Everything 1.4.1：118 秒 |

以上都在同一台装有公司统一管理的杀毒软件的电脑上测得，杀毒软件会拖慢每个程序。只有 Microsoft Defender 时差距较小：[另一台电脑的数据](docs/benchmarks.md#with-microsoft-defender-alone)（英文）。<br>
\* 文件放在 Windows Search 没有建立索引的位置；在有索引的文件夹里，文件资源管理器会快很多。<br>
† 每次启动时，杀毒软件检查期间资源管理的窗口要 2 到 4 秒才会出现。从窗口出现到完整列出：资源管理 0.3 秒，File Pilot 2.7 秒，文件资源管理器 5.3 秒。<br>
‡ 笔记本电脑通过 Wi-Fi（约 20 MB/s）连到 Windows 共享文件夹。资源管理会同时复制好几个文件，并请求 SMB 压缩，对文本文件帮助最大；已经压缩过的文件提升较小。<br>
[测量方式](docs/benchmarks.md)（英文）

## 使用

下载的 `PCExplorer_V<版本>.exe` 就是完整的资源管理，免安装：放到任意文件夹（或 U 盘）双击运行，想固定下来自己建个快捷方式，重命名成 `资源管理.exe` 也不影响使用。旁边那个 `PCExplorer_V<版本>.exe.minisig` 是它的签名，更新时要对，别删。

要删除：先 设置 › 关于与更新 › **从这台电脑卸载资源管理**（还原可选的搜索服务与“用资源管理打开文件夹”），再删掉这个 exe。

**设置文件在哪**：默认就是程序旁边，`PCExplorer_V<版本>.exe` 同目录的 `settings.json`，不进 `%APPDATA%`。要换个地方，任选一种：

- 在程序目录放一个 `settings-location.txt`，里面写一行目标文件夹（写一个以 `.json` 结尾的路径也行；相对路径算相对程序目录）；
- 或者用环境变量 `ARKE_SETTINGS_FILE` 指同样的位置。

下次启动生效，第一次在新位置运行会把原来的 `%APPDATA%\Arke\settings.json` 复制过去，设置不丢。程序目录写不进去时（例如放在 Program Files），仍退回 `%APPDATA%\Arke`。

资源管理大约每小时向 GitHub 检查一次新版本（本仓库的 Releases），下载的也是本仓库的文件，而且只装用自己密钥签名过的。exe 没有 Windows 的代码签名，第一次运行时 SmartScreen 可能会让你确认。

## 常见问题

<details>
<summary><b>AGPL 对我有影响吗？我只是在家里或公司里用。</b></summary>

没有。许可证只在你分发修改过的资源管理（或通过网络提供它）时才有义务；单纯使用，包括在公司内部使用，都没有任何义务。

</details>

<details>
<summary><b>它会改动我的系统吗？怎么移除？</b></summary>

你不要求就不会。可选的搜索服务和可选的“用资源管理打开文件夹”设置会写注册表，关掉或卸载时都会还原。每个注册表项和文件都列在 [What 资源管理 changes on your system](docs/system-changes.md)（英文）。用 设置 › 关于与更新 › **从这台电脑卸载资源管理** 就能全部移除。

</details>

<details>
<summary><b>为什么 SmartScreen 或杀毒软件会警告？</b></summary>

exe 没有代码签名，新的未签名 exe 在 SmartScreen 那里没有信誉。每个版本都附 minisign 签名，公钥内置在程序里，程序自己也只接受这个密钥签过名的更新。想自己核对：把 `PCExplorer_V<版本>.exe` 和它的 `.minisig` 放在一起，运行 `minisign -Vm PCExplorer_V<版本>.exe -P RWSXL6NQbARdf5OVwPaA+PR5+3Strph1poJEPAdcU0iCWln36NRU1pDT`；也可以从源代码自己编译。

有些杀毒软件会拦截每个新版本，直到你允许为止。如果更新后新版本被拦截，资源管理会换回你原来的版本并告诉你；允许 `资源管理.exe` 后再更新一次即可。

</details>

<details>
<summary><b>会有 Linux 或 macOS 版吗？</b></summary>

这份构建只有 Windows x64 版，Linux 和 macOS 都没有。上游的 [Arke](https://github.com/Koimsurai/Arke) 有 Linux 预览版，需要 Linux 版可以从那里取。

</details>

## 资源管理不会做的事

这些需求经常被提出，答案也已经确定；[原因和替代做法](docs/what-arke-wont-do.md)（英文）。

- **在资源管理里运行的插件。** 其他程序通过[集成 API](docs/integration.md)（英文）与它配合。
- **默认把代码放进其他程序。** 替换它们的“打开”和“保存”对话框就得这么做，[目前的情况看这里](https://github.com/Koimsurai/Arke/discussions/1288)。
- **自己以管理员身份运行。** 只有需要权限的那项操作才会询问。
- **为单个程序做专门支持。**
- **换成 Windows 原生的右键菜单。** 其他程序的项目在资源管理的菜单里也有，想全部放在第一层，打开 设置 › 右键菜单 ›“直接在菜单中显示‘更多选项’的项目”。
- **你没要求的网络连接**，或遥测。
- **网页浏览器**。
- **每个偏好都有设置**，或**任何让资源管理变慢的东西**。
- **Pull request**，大约到 1.0 才会开放。

## 反馈

**设置 › 关于与更新 › 反馈问题** 会填好版本信息、主要设置和最近的日志，账户、计算机、服务器和文件名都会先去掉。另外也会附上 Arke 的安装方式（文件夹名称去掉）和内存用量、Windows 安全中心列出的杀毒软件及是否开启、杀毒的文件系统筛选器，以及每个磁盘的类型、文件系统、是否为 Dev Drive、BitLocker 是否锁定和剩余空间（卷标去掉）。发送前会先看到完整内容。如果 Arke 打不开，日志文件在 `%LOCALAPPDATA%\Arke\arke.log`（Linux 上是 `~/.local/state/arke/arke.log`）。想法和翻译用词的指正也欢迎提交 [issue](https://github.com/Koimsurai/Arke/issues)。

## 支持资源管理

资源管理免费、开源，没有付费版，所有功能每个人都能用。如果想表达感谢，可以通过[爱发电](https://afdian.com/a/koimsurai)（微信支付、支付宝）或 [Ko-fi](https://ko-fi.com/koimsurai) 支持。收到的钱只会花在开发用的 AI 工具和测试用的机器上。赞助不会解锁任何东西，不赞助也完全没关系。

## 从源代码编译

需要 Windows 10 或 11、MSVC 生成工具和 rustup。

```bash
cargo arke                     # run
cargo nextest run --workspace  # tests
```

开发约定和发版流程见 [CONTRIBUTING.md](CONTRIBUTING.md)（开发与发布细节为英文：[docs/contributing-development.md](docs/contributing-development.md)），代码结构见 [docs/architecture.md](docs/architecture.md)（英文）。

## 代码签名政策

这份构建没有代码签名证书：exe 由本仓库的 GitHub Actions 从 tag 构建，附 SHA-256 与 minisign 签名，不经过 Windows 的 Authenticode 签名。上游资源管理的签名由 [SignPath.io](https://about.signpath.io/) / [SignPath Foundation](https://signpath.org/) 提供，与这份构建无关。

## 隐私

资源管理不会收集或发送任何关于你或你的文件的数据。它只会在这些时候联网：到 GitHub 检查新版本（可以关闭）、下载新版，以及连接到你自己打开的网络位置（[详细说明](docs/system-changes.md#network-access)，英文）。

## 致谢

资源管理基于 Zed 编辑器的界面框架 [GPUI](https://github.com/zed-industries/zed/tree/main/crates/gpui)。搜索语法参考了 [Everything](https://www.voidtools.com/)，外观深受 [Files](https://files.community/) 影响，标签页侧边栏则致敬了 Arc 浏览器。感谢 [LINUX DO](https://linux.do) 社区。

Arke 是播客 [Windows Weekly 第 1013 期](https://twit.tv/shows/windows-weekly/episodes/1013)的推荐应用，登上了[阮一峰《科技爱好者周刊》第 420 期](https://www.ruanyifeng.com/blog/2026/11/weekly-issue-420.html)，[Thurrott](https://www.thurrott.com/windows/windows-11/344630/tip-get-this-free-rust-based-file-explorer-replacement)、[Neowin](https://www.neowin.net/news/all-new-windows-11-file-explorer-shows-insane-speed-feats-vs-official-microsoft-app/)、[Wccftech](https://wccftech.com/this-free-rust-based-windows-11-file-explorer-alternative-sends-20000-files-to-the-recycle-bin-in-just-0-2-seconds-over-200x-faster-than-microsofts-own/)、日本的[窗之杜](https://forest.watch.impress.co.jp/docs/review/2163895.html)、德国的 [WinFuture](https://winfuture.de/news,163197.html) 和法国的 [IT-Connect](https://www.it-connect.fr/arke-alternative-explorateur-fichiers-windows/) 也介绍过它。Arke 还收录在 [awesome-rust](https://github.com/rust-unofficial/awesome-rust)、[awesome-gpui](https://github.com/zed-industries/awesome-gpui) 和 [AlternativeTo](https://alternativeto.net/software/arke/about/)。

## 名字的由来

在希腊神话里，资源管理（读作 AR-kee）是彩虹女神、众神信使 Iris 的双胞胎姐妹。我一开始想叫它 Iris：快、漂亮，总是把东西从一个地方带到另一个地方。但 Iris 大家都认识了。资源管理原本也有闪着虹光的翅膀，后来她站到了泰坦那一边，翅膀被宙斯收走。也有人说，她就是姐妹身旁那道比较淡的第二道彩虹，下次看到双彩虹，不妨找找她。这个名字也是在向 Arc 浏览器致敬。

## Star 趋势

<a href="https://www.star-history.com/#Koimsurai/Arke&Date">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="https://api.star-history.com/svg?repos=Koimsurai/Arke&type=Date&theme=dark">
    <img src="https://api.star-history.com/svg?repos=Koimsurai/Arke&type=Date" alt="Arke 的 GitHub star 数变化">
  </picture>
</a>

## 许可证

[AGPL-3.0](LICENSE)。第三方声明见 [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md)，依赖项的许可证文本见 [THIRD_PARTY_LICENSES.md](THIRD_PARTY_LICENSES.md)。

Copyright © 2026 Koimsurai ([NOTICE](NOTICE))
