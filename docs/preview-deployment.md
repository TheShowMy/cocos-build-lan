# Mac mini 构建与 Ubuntu 预览部署

| 入口 | 负责的工作 |
| --- | --- |
| [Mac mini 管理端](http://192.168.2.27:44588/) | 正式任务、预览、配置导出、调度、飞书。引擎、工作目录、端口和 Git 凭据只能在本机设置 |
| [Ubuntu 预览首页](http://192.168.2.15:43148/) · [健康检查](http://192.168.2.15:43148/healthz) | 已发布分支列表、游戏、调试页、在线配置。构建机离线时仍可使用 |
| Mac mini 的 `127.0.0.1:18333` | SSH 隧道转发至 Ubuntu 的 `127.0.0.1:8333`。仅构建服务使用写凭据 |

仅部署在可信内网。正式包继续通过 Git 交付。首页的“进入游戏”和“复制链接”默认使用调试预览 `view/`，“纯游戏预览”直接打开 `entry/`，“配置”打开 `db/` 清单。旧机地址没有转发。更改网关地址时需同时核对 `tool-contract/src/preview.rs` 的 `PUBLIC_BASE`、网关 `publicOrigin` 及已发布游戏的运行时设置。

## 1. 构建账号与引擎

用 Apple 芯片 Mac 的普通登录账号安装 Xcode 命令行工具、Git、Node.js 22+ 和 npm。当前使用 Node 24.24.0。仅保留自定义 Python 准备脚本时需要 uv 和对应的 Python，现场使用 Python 3.14.2。确认登录代理的 PATH 包含这些程序。

Creator 应用放在 `~/Applications/Cocos/Creator/<版本>/CocosCreator.app`。校验原始应用签名，用构建账号完成 Creator 的首次启动和登录。在 Creator 设置中指定对应的自定义 JavaScript 引擎，原生引擎保持内置。两个项目需要各自的定制引擎。

| 项目 | Creator | 内部 Git 仓库与已验收提交 | 用户目录下的 JS 引擎 |
| --- | --- | --- | --- |
| 斗斗堂 | 3.5.2 | `DDT2_2.0/client/creatorDDT2/engine3.5.2.git`，`bff6b1b0cc9223af2e18bddf1f5cd443cfda6204` | `Applications/Cocos/Engines/engine3.5.2/engine` |
| 红包版 | 3.8.8 | `DDT2_2.0/client/creatorDDT2_3.8/engine3.8.8.git`，`d4ae456c9ac12555470279f3603c5c78b6fe0f5f` | `Applications/Cocos/Engines/engine3.8.8` |

3.5.2 的仓库带依赖，路径须指到内层 `engine`。3.8.8 在全新克隆中运行以下准备步骤。先核实应用与引擎版本匹配，再从同版应用补齐仓库忽略的两份资源。已有引擎目录出现改动时先保留现场。

```bash
cd "$HOME/Applications/Cocos/Engines/engine3.8.8"
builtin="$HOME/Applications/Cocos/Creator/3.8.8/CocosCreator.app/Contents/Resources/resources/3d/engine"
npm ci --ignore-scripts --no-audit --no-fund
ditto "$builtin/native/external" native/external
ditto "$builtin/cocos/spine/lib" cocos/spine/lib
npm run build:const
npm run build:debug-infos
```

在 `~/.CocosCreator/profiles/v2/packages/engine.json` 核实 `engine.352` 和 `engine.388` 的 `javascript.builtin` 均为 false、`javascript.custom` 是对应绝对路径、`native.builtin` 为 true。保留已有其他版本配置。3.5.2 依赖此用户配置。构建日志应出现定制引擎路径，浏览器须能通过资源加载阶段。遇到零场景或大批 `.meta` 异常，按[退出与任务清理](restart-safety.md)排查。

配置导出器由 `scripts/build-exporter.mjs` 从指定提交隔离构建，使用 `@tsixi/export-config` 0.1.2 对应源码，项目识别改为检查 `python/config/channel.json`。服务固定配置提交后直接运行平台包中的 `export_config`。正式任务提审优先，其次按发布或测试模式选分支，空值沿用 `master`。导出结果需比对数据表、多语言、生成的 TypeScript 和资源路径。

## 2. Ubuntu 对象存储与网关

1. 挂载数据盘至 `/data`，配置开机挂载，检查 `mountpoint /data` 与 `df -h /data`。启用 Docker，安装 Compose v2。将 `deploy/ubuntu/` 的脚本、Compose、Dockerfile 和 `.dockerignore` 复制到权限 0700 的 `/opt/cocos-preview`。保留隐藏文件，避免密钥进入镜像。
2. 在有 Rust、Zig 和 cargo-zigbuild 的开发机执行下面的命令。核对 `file` 结果为静态 Linux x86-64，再通过 SSH 传输二进制至部署目录，命名为 `preview-gateway`，设为可执行。

```bash
rustup target add x86_64-unknown-linux-musl
cargo zigbuild --release --locked --target x86_64-unknown-linux-musl -p preview-store --bin preview-gateway
file target/x86_64-unknown-linux-musl/release/preview-gateway
```

3. 在部署目录以 root 执行 `sh init.sh`。首次生成独立读写身份、创建 `cocos-preview` 桶并启动服务。SeaweedFS 4.59 的数据目录为 `/data/seaweedfs`，属主 1000。单独安全备份 `secrets/` 和数据盘。恢复已有卷时先恢复原密钥。禁止用空目录替代未挂载的数据盘。
4. 在 `secrets/gateway.json` 设置 `builder` 为 `"192.168.2.27:44588"`，保留原只读身份、文件属主 65532 与权限 0400。执行 `docker compose up -d --no-deps --force-recreate --wait gateway`。检查 `docker compose ps` 和 `/healthz`。网关只转发特定预览分支的状态、任务、构建、拉取和更新操作。POST 校验 Host 与 Origin。
5. 在 Mac mini 新建专用 Ed25519 密钥 `~/.ssh/id_cbl_store`。将公钥通过 SSH 标准输入交给 Ubuntu 的 `sh /opt/cocos-preview/authorize-builder.sh`。该账号仅接受指定构建机到 S3 的本地转发。先在服务器本机核对 SSH 主机公钥指纹，再写入构建账号的 `~/.ssh/cbl_store_hosts`，核对安装脚本固定的指纹。运行 `bash scripts/install-store-tunnel.sh`。本地 18333 对匿名桶请求应返回 403。
6. 完成下一节的配置安装后，单独通过 SSH 将 `secrets/builder.json` 放入 Mac mini 数据根目录下的 `data/cocos-build/preview-store.json`，归构建账号所有，权限 0600。禁止将凭据写入日志、Web 配置或 npm 包。

仅升级网关时，先保留旧镜像、二进制和 Compose 文件。核实镜像版本后运行 `docker compose build gateway` 和 `docker compose up -d --no-deps --wait gateway`。验收失败时恢复上一组文件与镜像标签，使用 `--no-build` 启动。不要清理存储卷。

## 3. 一次性迁移

只在空目标目录执行一次。已有正式数据时禁止重跑安装。保留两台 Windows 的配置、任务记录、产物、缓存和 Git 工作区。Mac 只接收配置，重新初始化工作区。临时目录用 0700，文件用 0600。源文件含凭据，不要打印或附在问题报告中。

1. 在 Mac mini 准备 `~/transfer-cbl`。比对两端 `scripts/migrate.mjs` 的 SHA-256，独立核对 SSH 主机指纹。Windows 打包机只需有 Node 和 SSH 客户端，在该机执行 `node.exe migrate.mjs send-formal tsixi@192.168.2.27`。可追加源数据根目录。脚本通过 SSH 传输并验证摘要。
2. 在预览机执行 `node.exe migrate.mjs collect preview <原数据根目录> <模板所在目录>`，通过 SSH 将标准输出直接写到目标的 `preview.json`。使用不转换字节编码的管道。禁止打印到终端。正式机也可用 `collect formal`。
3. 在 Mac mini 创建 `mapping.json`。用 `engines` 把版本映射到应用绝对路径，用 `workspaceRoot` 指定空的可写目录，用 `paths` 映射旧 Windows 路径。渠道差异目录映射到 `${project_path}/channelDifferentiation`。需要完整克隆地址的 Git 来源放入 `gitSuffixOrigins`，仅列受信任的来源。
4. 先执行预检。核对重复项目、同名引擎、任务和方案关联、脚本、版本线、冻结状态和调度时间。凭据不一致时单独确认来源，不把值放入报告。仅在 `problems` 为空且目标不存在时运行安装。

```bash
cd "$HOME/transfer-cbl"
umask 077
root="$HOME/Library/Application Support/dev.lan-toolkit.lan-toolkit/f283347b-6699-4940-911e-e41d968937f3"
node migrate.mjs check formal.json preview.json mapping.json "$root"
# 核对报告后执行一次
node migrate.mjs install formal.json preview.json mapping.json "$root"
```

迁移后定时检查默认关闭。核实本机 Git 凭据来源、各个仓库的读取权限和引擎路径。冻结版本线保持冻结，旧产物不进入新桶。确认任务组、版本线和新工作区可用后清理临时传输文件。

## 4. 登录服务与 MCP

构建账号在 Mac mini 登录图形桌面后执行以下步骤。首次运行 `probe` 会创建本地签名的 `~/Applications/Cocos Build LAN.app`，用于稳定标识授权主体。在“系统设置 → 隐私与安全性 → 本地网络”允许 Cocos Build LAN。SSH 终端能访问 npm 与 Git 并不能证明用户代理也能访问，见 [Apple TN3179](https://developer.apple.com/documentation/technotes/tn3179-understanding-local-network-privacy)。

```bash
bash scripts/install-mac-agent.sh probe
bash scripts/install-mac-agent.sh next
launchctl print "gui/$(id -u)/com.tsixi.cocos-build-lan"
launchctl print "gui/$(id -u)/com.tsixi.cocos-preview-store"
curl -fsS http://127.0.0.1:44588/healthz
```

代理以 `caffeinate -is` 运行 npm 入口，异常退出后重启。保持构建账号登录，允许锁屏。核对供电时系统睡眠设置。启动失败时检查 `~/Library/Logs/cocos-build-lan.log` 和 `~/Library/Logs/cocos-preview-store.log`。正常升级复用同一个应用和数据目录，避免重建或重签已授权应用。确认队列空闲后再切换版本。

MCP 仅在 macOS 使用 `--enable-mcp`。将开发机专用 Ed25519 **公钥**通过标准输入交给构建账号的 `bash scripts/install-mcp-key.sh <开发机内网IPv4>`。私钥留在开发机。SSH 入口固定为 `~/.local/bin/cocos-build-mcp`，只连接登录用户的 Unix 套接字。开发机 IP 变更后核实并更新该专用公钥的来源限制。开发机可按以下方式接入。

```bash
codex mcp add cocos-build-lan -- /usr/bin/ssh -T -F /dev/null \
  -o IdentitiesOnly=yes -o BatchMode=yes -o StrictHostKeyChecking=yes \
  -i "$HOME/.ssh/id_cbl_mcp" tsixi@192.168.2.27
```

`status` 列出方案、预览分支、执行记录与受管目录 ID。为兼容已有客户端，`environments` 返回各分支的 ID，`run_preview` 的 `environment` 仍使用该 ID。`logs` 按正式任务 ID 或预览执行 ID 取脱敏日志。`run_scheme` 和 `run_preview` 可触发现有 Git 推送和通知。`cancel` 只接受相应执行 ID。普通预览页无 MCP 权限。

- `command` 只接受目录 ID、程序名和参数数组。常用诊断按完整参数匹配，例如 `git status --short --branch`、`git fsck --connectivity-only`、`lsof .git/index.lock`。其他允许的系统工具须在 Mac mini 弹窗核实目录、程序、参数及风险，仅本次授权。超时默认拒绝。执行前重验，沙盒限定工作区，命令限时 30 秒并记录结果。
- `repair_missing_modules` 只在空闲、无锁、无本地改动、无未推送提交且仓库完整时补齐当前提交声明的子模块。遇到锁先定位占用。出现损坏时保留原目录，在独立目录核验新副本，切换前取得确认。共享主库不得套用私有仓库的锁恢复逻辑。

## 5. 预览构建与发布

在项目下点击“添加预览分支”，选择 upstream 分支后读取其 `python/config/channel.json`，按渠道分组展示配置仓分支。切换业务分支后重新选择。点击“添加并构建”后一次保存分支和完整构建任务。要修改渠道或配置分支，请点击“编辑配置”，保存后手动更新配置或完整构建。

新预览优先提取分支名中的三段数字游戏版本，例如 `6.8.2.0_dev` 对应 `6.8.2`。无版本号时依次参考项目已保存的 `master`、已发布的最高游戏版本、项目默认版本，均不可用时取 `1.0.0`。新地址为 `/{项目路径}/{游戏版本}/{分支路径}/`，其中 `master` 保留原名，其他分支附加稳定摘要，兼容斜杠和中文。导入的旧预览继续使用原地址和资源版本。

| 操作 | Git 与构建行为 | 发布结果 |
| --- | --- | --- |
| 完整构建 | 运行时锁定业务分支和基础分支的提交，合并并校验子模块，推送测试分支，导出配置，运行 Creator | 新游戏、配置、运行时设置，资源版本加一 |
| 拉取配置 | 只拉取所选配置并执行导出 | 保留原发布清单与资源版本 |
| 更新配置 | 重新拉取并导出，无需 Creator | 复用清单中的游戏，更新配置及运行时设置，资源版本加一 |
| 定时检查 | 每个项目仅检查 `master` 与基础分支的提交，跳过已排队的完整构建、冻结或删除中的分支 | 有变化时完整构建，仅配置变化需手动更新 |

Web、定时检查和 MCP 共用串行执行器。预览入队时固定项目分支、渠道与配置分支，工作区为 `preview/runs/<执行 ID 去掉连字符>/project`。优先从已有的 `origin/test/<业务分支>` 合并 upstream 和 `test-infra`。存在名为 `test` 的分支时改用 `test-<业务分支>` 并将分支名中的斜杠替换为连字符。按最终提交检查子模块，避免先切到没有声明 SDK 的基础分支。合并冲突时停止并保留现场。成功推送测试分支后若后续构建失败，已推送的提交仍在，线上清单不变。

每个地址在桶中独立保存 `runs/<执行 ID>/` 和 `current.json`。所有文件上传、回读比对成功后才按旧清单 ETag 条件切换。游戏资源取自 `game` 所指执行，配置和 `entry/src/settings.json` 取自最新执行。保留最近三份成功记录及其引用的游戏。不要根据目录日期清理复用中的资源。只允许一个构建服务向同一地址发布。

构建服务独占一个预览桶，在启动、分支变更和发布时同步私有目录 `_preview/directory.json`。网关沿用只读身份，读取该目录并检查当前清单、游戏入口、运行时设置和配置清单，向首页提供 `GET /_preview/list`。调试或验收服务必须使用独立测试桶，避免覆盖生产目录。

通过管理端确认删除后，服务会阻止该分支再次入队，只清理带归属标记的预览工作副本，再核对 OSS 当前执行 ID 和路径。清除发布清单后，旧链接返回 404。随后分批删除该路径下的全部执行对象并回查，最后移除目录项、分支配置和资源版本记录。文件锁、存储离线或请求中断时先处理异常，再点击“重试删除”。Git 分支、正式包、共享缓存、历史任务和日志保留。网关不转发删除接口。

## 6. 验收、切换与回退

1. 按 [README 发布流程](../README.md#发布)先推送 `next`。Windows x64 和 Mac ARM64 均使用空 npm 缓存与独立数据目录验证 `--version`、TUI、退出、Web 本机与远程权限。运行 `node scripts/test-npm-tui.cjs <验收安装目录>` 前先在该目录安装候选包与 `node-pty@1.1.0`。检查重复启动、异常退出恢复和队列取消。
2. 保持新调度关闭。在独立测试桶验证完整构建、拉取与更新配置。正式验收用没有远端的本地裸仓，关闭通知，检查最终 Git 树及入口实际引用的引擎文件。正式仓库的可读性不等于推送已验证。
3. 核对旧机没有活动任务、版本和分支未被修改。按项目分支执行完整预览。校验游戏能加载到登录界面、调试页节点树、版本、配置清单和多语言。验证构建机离线时入口、调试页与配置可用，发布失败或取消后原版仍可访问。
4. 比对统一包和两个平台包的 SHA-512 后，直接提升相同归档至 `latest`，空闲时运行 `bash scripts/install-mac-agent.sh latest`。复查 `/healthz`、任务与配置数量、服务的 Git 访问、MCP、预览和清单。先关闭旧预览机调度并回读，再按原本地时间在新机启用。检查两端的调度状态和下一次执行记录。
5. 需要回退程序时，在空闲时用已验收的准确版本号替代 `latest`，保留数据根和已签名应用。若新机无法接管，先确认其调度关闭，再恢复旧机原调度。旧站与新站分别使用自己的地址。构建程序回退不改变 Ubuntu 已发布内容。内容需要更换时从确认可用的代码和配置重新发布，保持资源版本递增。
