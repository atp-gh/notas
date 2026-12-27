# Notas

<p align="center">
  <img src="../assets/readme/hero.svg" width="100%" alt="Notas — 本地优先的 Linux/Windows Markdown 笔记应用，使用纯文本文件，并可选支持端到端加密的 S3 兼容同步">
</p>

<p align="center">
  <a href="../README.md">English</a> | <strong>简体中文</strong>
</p>

Notas 是一款本地优先的 Linux 与 Windows Markdown 笔记桌面应用。仓库（vault）就是一个存放纯 UTF-8 Markdown 文件的文件夹，即使不用 Notas 也能正常使用：文件夹就是真实目录，附件存放在 `_assets/` 中，其他工具所做的修改也会被自动识别。可选的 S3 兼容同步可让多台设备保持一致，支持或不支持端到端加密均可。

## 功能特性

- **纯文件优先。** 在仓库树中创建笔记和文件夹。Notas 会自动保存编辑，对磁盘上发生变化的笔记提供保留 / 重新加载 / 保存两者副本三种选择，并将本地删除移入系统回收站。
- **源码与预览并排。** 在源码、分栏和预览之间切换（`Ctrl+1`、`Ctrl+2`、`Ctrl+3`），支持同步滚动、Markdown 格式工具栏、带语法高亮的围栏代码块、可点击的任务复选框，以及可缩放查看的 Mermaid 图表。在任意模式下都可用 `Ctrl++` / `Ctrl+-` 缩放笔记文字。
- **搜索标题与内容。** `Ctrl+P` 打开统一搜索，支持标题/文件夹模糊匹配和全文结果；`Ctrl+Shift+F` 直接搜索内容。SQLite FTS5 trigram 索引支持 CJK 与子串查询，结果可定位到匹配行。
- **将图片保存在仓库中。** 粘贴剪贴板图片或选择本地文件，Notas 会将其存入 `_assets/` 并插入相对 Markdown 链接。远程图片 URL 会按原样插入。
- **在冲突中保留双方更改的同步。** S3 兼容同步通过条件写入的清单（manifest）提交，对象不可变，同一笔记双方修改时以冲突副本保留两个版本而不是覆盖，并在执行破坏性删除计划前要求明确确认。
- **可选的端到端加密。** 加密远程清单和对象，将仓库密钥存储在操作系统的凭据存储中（Linux 为 Secret Service，Windows 为凭据管理器）或受 Argon2id 保护的密码文件中，通过六词校验配对设备，并使用 24 词恢复短语或二维码进行恢复。

## 快速开始

预编译版本发布在 [GitHub Releases](https://github.com/atp-gh/notas/releases)：下载 `notas-<version>-linux-x64.tar.gz` 或 `notas-<version>-windows-x64.zip`，解压后运行 `notas` 或 `notas.exe`。压缩包内包含可执行文件、`README.md` 和 `LICENSE`。

从源码构建需要 Rust 1.100 或更高版本，以及 Linux 桌面环境（Wayland 或 X11）或 Windows 10/11（需安装 Visual Studio C++ 生成工具和 Windows SDK）。

```bash
cargo build --release -p notas-app
./target/release/notas        # Linux
.\target\release\notas.exe    # Windows
```

推送与 `Cargo.toml` 中 `notas-app` 版本一致的 `v*` tag（例如 `v0.1.0`）会触发 Build 工作流，分别在 Linux 和 Windows 上生成上述两个压缩包并发布到 GitHub Release；手动运行该工作流只会上传 Actions artifact，不会创建 Release。

首次启动时，选择一个文件夹作为仓库，然后：

1. 使用 `Ctrl+N` 创建笔记（或使用 `Ctrl+Shift+N` 创建文件夹）。
2. 在源码模式下编写，或切换到分栏/预览；使用工具栏格式化 Markdown，或使用图片按钮粘贴/插入图片。
3. 按 `Ctrl+P` 按标题或内容查找笔记。

| 操作                      | 快捷键                         |
| ------------------------- | ------------------------------ |
| 源码 / 分栏 / 预览        | `Ctrl+1` / `Ctrl+2` / `Ctrl+3` |
| 搜索标题和内容 / 搜索内容 | `Ctrl+P` / `Ctrl+Shift+F`      |
| 新建笔记 / 新建文件夹     | `Ctrl+N` / `Ctrl+Shift+N`      |
| 重命名笔记                | `F2`                           |
| 切换侧边栏                | `Ctrl+B`                       |
| 立即保存 / 设置           | `Ctrl+S` / `Ctrl+,`            |
| 放大 / 缩小 / 重置笔记缩放 | `Ctrl++` / `Ctrl+-` / `Ctrl+0` |

## 使用 S3 兼容存储同步

打开 **设置**（`Ctrl+,`），在 **同步** 页填写：端点（留空表示使用 AWS S3）、区域、存储桶、前缀、Access key ID 和 Secret access key。在启用同步前，可用 **测试连接** 校验凭据。如果服务商要求，请启用 **使用路径样式请求**；**允许 HTTP** 仅用于本地测试环境。

Notas 同步 Markdown 笔记、`_assets/` 下的二进制附件以及删除操作（以 tombstone 记录）：

- 远程清单是唯一的提交点，并通过条件写入（`If-Match` / `If-None-Match`）更新，因此并发设备会重新读取并合并，而不是相互覆盖。
- 当双方修改了同一篇笔记时，Notas 会在本地写入冲突副本以保留两个版本。
- 在明文模式下，不可变对象以 BLAKE3 哈希寻址；加密模式则存储随机化的密文对象。
- 删除计划会绑定到该计划的精确指纹并要求确认；删除整个仓库有单独的警告。
- **设置** → **同步** → **恢复…** 会将当前远程笔记下载到不存在或为空的仓库文件夹，且不会修改远程清单。
- 关闭同步会保留 S3 配置，并暂停自动同步和手动同步。

凭据以明文形式保存在[数据存放位置](#数据存放位置)所列的配置文件中，仅当前用户账户可读。请使用仅限所同步存储桶和前缀的专用访问密钥。

### 端到端加密（可选）

打开 **设置** → **加密**，开启 **启用端到端加密** 即可设置加密同步；解锁和配对也在此页完成。加密启用后无法关闭。加密仓库存储经过认证的清单（隐藏路径和元数据）、随机化的密文对象以及不可变的密钥集信封（keyset envelopes）。载荷使用 XChaCha20-Poly1305；设备信封使用 X25519 与 HKDF-SHA256。

- **配对：** 在新设备上发布配对请求，在已授权设备上批准，并核对两块屏幕显示的六个单词。请求十分钟后过期。
- **恢复：** 保存设置时显示的 24 词恢复短语（或其二维码）。重置访问权限或撤销设备时需要它，更换恢复短语会轮换密钥集。
- **撤销：** 撤销会轮换仓库密钥并移除设备的访问权限。恢复重置会撤销所有其他设备，并要求它们重新配对。
- **明文 → 加密迁移：** 是显式的两阶段流程，目标为不同的前缀，并保持源前缀不变。Notas 绝不会远程删除旧的明文备份——请在验证加密仓库后自行删除，并在界面中确认该清理操作。
- 要求加密的仓库采用 fail closed 策略：一旦仓库要求加密，Notas 绝不会回退到明文同步。

E2EE 仅保护远程数据。本地仓库文件、`_assets/`、SQLite 搜索索引、同步状态和配置在本机上仍以明文保存。

## 数据存放位置

| 数据                                     | Linux                                             | Windows                                           |
| ---------------------------------------- | ------------------------------------------------- | ------------------------------------------------- |
| 笔记、文件夹、附件                       | 你选择的仓库文件夹（受管理的图片位于 `_assets/`） | 你选择的仓库文件夹（受管理的图片位于 `_assets/`） |
| 配置（包括 S3 凭据）                     | `$XDG_CONFIG_HOME/notas/config.toml`（`0600`）    | `%APPDATA%\notas\config.toml`                     |
| 设备 ID                                  | `$XDG_DATA_HOME/notas/device_id`                  | `%LOCALAPPDATA%\notas\device_id`                  |
| 搜索索引、同步基线、界面状态、密码密钥库 | `$XDG_DATA_HOME/notas/vaults/<vault-key>/`        | `%LOCALAPPDATA%\notas\vaults\<vault-key>\`        |
| 加密同步的仓库密钥                       | Secret Service，或上文的密码密钥库                | Windows 凭据管理器，或上文的密码密钥库            |

`NOTAS_VAULT`、`NOTAS_S3_*` 和 `NOTAS_SYNC_ENABLED` 会在启动时覆盖配置。

## 许可证

Notas 基于 [MIT + No Capture License (MITNC-1.1)](../LICENSE) 源码开放。它并非 OSI 批准的开源许可证；完整条款请查看许可证文件。
