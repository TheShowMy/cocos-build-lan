# cocos-build-lan

[English](README.en.md)

适用于 Windows x64 和 Apple 芯片 Mac 的内网 Cocos 构建工具。一个 Rust 服务提供 TUI、Web、正式打包和游戏预览。Ubuntu 网关独立提供已发布的游戏与配置。

## 运行

构建机安装 Node.js 22+、Git 和所需版本的 Cocos Creator。配置导出使用包内的 Rust 程序。保留自定义 Python 准备脚本时还需安装 uv 和对应的 Python。用内网 npm 启动服务。

```powershell
npx --yes --prefer-online --registry=http://192.168.2.33:4873 @tsixi/cocos-build-lan@latest
```

启动时查询 `latest`，运行中的程序保持当前版本。固定版本时使用 `@0.4.0`。内网仓库不可用时先恢复网络，不依赖缓存是否恰好存在。

TUI 显示本机和局域网地址、服务日志及任务关键进度。鼠标单击地址，或用 Tab/方向键选择后 Enter 打开；S 打开本机设置。空格暂停日志、PgUp/PgDn 翻页、End 恢复跟随。Q/Ctrl+C 先询问，确认后取消所有任务并退出。完整构建输出在 Web“构建日志”查看。`--no-tui` 使用普通日志模式，退出信号直接触发任务清理。

重复启动会提示已有实例及地址，不接管或关闭它。关闭旧实例后再启动新版。

## Web 设置

在服务机器访问本机地址或本机局域网地址，设置端口、Git 凭据、引擎路径和构建工作目录。远程访问上述区域会显示“请在服务启动的机器上访问设置。”；项目、飞书、任务参数及构建仍可远程管理，项目仍可选用已配置的引擎。

- Git Token 只写不读。留空保留，填新值替换，显式勾选清除才删除。仅向本机批准的仓库来源发送凭据。需要重定向的仓库请填写最终的克隆地址，包含服务要求的 `.git` 后缀。
- 引擎可选择 `CocosCreator.exe` 或 `CocosCreator.app`，也可手填安装目录或可执行文件完整路径。
- 工作目录支持系统目录窗口，必须存在且可写。推荐短路径，如 `D:\lan-workspaces`；切换不会搬移旧文件，可能需要重新初始化项目。
- 活动任务期间不能修改引擎与工作目录。端口变更保存后下次启动生效。
- 飞书机器人可在业务配置中管理，保存过的 webhook 在公开接口中留空。
- 正式任务开始前检查已有改动、未推送提交和锁。遇到问题先保留工作区并检查日志，再决定是否手动清理。

## 游戏预览

在 [Mac mini 管理端](http://192.168.2.27:44588/preview) 设置项目的测试仓库。点击“添加预览分支”，选择上游分支，再从该分支的 `python/config/channel.json` 对应渠道中选择配置分支，点击“添加并构建”。同一项目的每个分支只能添加一次。游戏版本与访问路径自动生成。

- 完整构建会合并基础分支、同步子模块，按原规则推送测试分支，并发布游戏和配置。
- 拉取配置只更新导出缓存。更新配置会复用当前游戏，重新发布配置及运行时设置。发布成功后资源版本递增。
- 预览与正式任务共用一个串行队列。预览按执行 ID 取消。开启每日检查后只检查各项目的 `master`，其他分支手动构建。
- 删除前请先等待或取消该分支的任务。确认删除会清理所有预览版本和专用工作副本，保留 Git 分支、正式打包数据和执行日志。清理中断后点击“重试删除”。
- [Ubuntu 预览首页](http://192.168.2.15:43148/) 可按项目、分支或版本搜索已发布游戏，复制链接或打开游戏、调试和配置页面。正式包继续通过 Git 交付。详情见[部署与切换说明](docs/preview-deployment.md)。

## 数据与日志

`tool.json` 中的 `tool_id` 不变。默认数据位置沿用各平台的应用数据目录，保留 `config/tool-settings.json`、`data/cocos-build/` 和 `logs/server.log`。配置、工作区和日志不放在 npm 安装目录中，删除 npm 缓存不会删除业务数据。

首次 npm 版本启动会把已有配置和运行态备份到数据目录的 `backups/before-npm-0.2/`，随后从配置中移除废弃更新字段。旧 releases/staging 文件不会再被使用，也不会自动清理用户磁盘文件。

读取已有的 `data/cocos-build/settings.json` 失败时，服务停止启动并保留原文件。先复制现场，根据报错位置修复 JSON 或恢复已核对的备份，再重新启动。

`COCOS_BUILD_LAN_DATA_ROOT` 可指定独立数据根目录进行测试；不要在正常升级时变更它。

## 开发

先阅读 [AGENTS.md](AGENTS.md)。Rust 1.97.1+，Web 需要 `wasm32-unknown-unknown`、Dioxus CLI、nightly 和 pnpm。

```powershell
cargo run -p cocos-build-lan-server
# 单独开发 Web：
$env:COCOS_BUILD_LAN_DEV_ORIGIN='http://127.0.0.1:8080'
# 设置该变量的终端启动 Rust 服务；另一个终端运行：
dx serve --package cocos-build-lan-app
```

`Dioxus.toml` 的代理默认指向 44588；改端口后同步修改代理。生产包从可执行文件相邻的 `web/` 与 `scripts/` 读取资源；开发时可用 `COCOS_BUILD_LAN_WEB_ROOT` 指定 Web 产物。

- `tool-server`：Web API、TUI、任务与受控子进程。
- `tool-app`：现有 Dioxus Web 业务界面。
- `tool-contract` 包含本机配置及预览接口类型。
- `preview-store` 提供对象存储客户端和独立预览网关。
- `tool-core`：工具身份、数据路径及活动任务保护。
- `obfuscation-cli`：原有混淆实现；长时间混淆通过受控工作进程执行。

## 发布

Apple 芯片 Mac 上需安装 cargo-xwin 和 Windows MSVC 目标，准备含导出器固定提交的游戏源码副本。Windows 构建机可用 `scripts/build-npm-release.ps1` 构建本平台分包。统一发布前要把两个平台的归档和统一入口放在同一台机器的 `dist/`。

```bash
export COCOS_EXPORT_SOURCE=/path/to/ddt2Core
node scripts/release.mjs build darwin-arm64
node scripts/release.mjs build win32-x64
node scripts/release.mjs next
npx --yes --prefer-online --registry=http://192.168.2.33:4873 @tsixi/cocos-build-lan@next
# 两个平台冷启动验收通过后，提升同一批归档
node scripts/release.mjs latest
```

同步修改 Cargo 工作区、`npm/package.json` 及两项 optionalDependencies 版本。保留 npm 可选依赖。发布前检查版本、只读资源、包体和敏感文件。平台包先发布，最后发布统一入口。提升前比对三份归档和仓库 `next` 的 SHA-512。构建和部署凭据不写入仓库。

## 验证

```powershell
cargo fmt --check
cargo test --workspace
cargo check --workspace
cargo clippy --workspace --all-targets -- -D warnings
```

另验证本机/远程权限、文件选择、TUI 退出、任务子进程清理和 npm 冷启动。仅面向可信局域网，不提供账号、配对或远程更新控制。服务日志不应记录 Git 凭据。
