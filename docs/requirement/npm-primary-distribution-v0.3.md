# OCRX npm 主线安装需求 v0.3

状态：草案，已按 2026-12-16 的评审意见修订，待复审（`docs/review/npm-primary-distribution-v0.3-requirement-review-2026-12-16.md`）。范围与前五项决策已确认；决策 1（包名）修订为 `@ocrx/ocrx`，决策 6 改为首发即 0.2.1；主包启动器已实现（`packages/ocrx/`，未发布）
日期：2026-12-16
适用产品：`ocrx`：新增 npm 主包与启动器，调整 `@ocrx/dsh`，重写 Skill 与文档
范围边界：只解决"能正常访问 GitHub 与 npm 的用户如何方便地安装"。国内网络适配与 GPU 加装见 `followup-china-network-and-gpu.md`。

## 1. 目标

**两条命令、一句话拿到第一份 Markdown：`npm install -g @ocrx/ocrx`，`ocrx skill install`，然后对 Agent 说"把这个 PDF 转成 Markdown"。**

成功的标准：

- 冷缓存、registry 为官方源时 `npm install -g @ocrx/ocrx` 成功，`ocrx version` 退出码 0（Windows x64、Apple 芯片 Mac 各一次）。
- `ocrx skill install` 后，重启 Claude Code 或 Codex 能加载 Skill。
- 首次结果不超过 3 步人工动作、2 轮对话，不需要读文档。
- 装不上时第一次运行就给出原因和解法，且非零退出。

## 2. 本期问题

| # | 问题 | 根因 |
| --- | --- | --- |
| A1 | npm 上装不出 `ocrx` 命令 | 不带 scope 的 `ocrx` 查询为 404，但注册表拒绝注册它；已发布的三个包都没有 `bin`；普通 npm 装插件报 `ETARGET` |
| A2 | README 的入口走不通 | 只写了 `ocrx skill install`，前提是已装好；归档里没有安装器 |
| A3 | 装了用不了却没有提示 | 平台不匹配时平台包被静默跳过；插件的修复建议在不支持的平台上是死路 |
| A4 | DSH 新版本拒装插件 | `engines.dsh` 停在 0.2.2 线，DSH `latest` 是 `0.3.0-rc.2` |
| A5 | Skill 过期 | 仍强制 OvisOCR2 与 `balanced`，默认模型已是只有 `quality` 的 OvisOCR3 |
| A6 | npm 页面链接 404，README 面向开发者 | 三个包的仓库链接指向不存在的地址；首屏没有效果示例 |
| A7 | 模型下载藏在第一次 `scan` 里 | 约 1 GB，默认没有进度，会撞上 Agent 的工具超时 |
| A8 | npm 上的 Windows 平台包不是 CI 产物 | v0.2.0 的 CI 发布作业因 `EOTP`（发布需一次性验证码）失败，随后从本机补发。Windows 包里的 `ocrx.exe` 构建于 11-27，早于 tag，自报 `0.1.0`；与 tag 的代码差距只有版本号和表格结构重读的修复，实测功能一致。macOS 包与 CI 产物逐字节相同 |

## 3. 范围

做：主包与启动器、`@ocrx/dsh` 修复、`skill install` 增强（含 `doctor` 按宿主报告 Skill 状态）、Skill 重写、下载可见、文档与 npm 页面、发布验证。

不做：国内网络适配、GPU 加装、新增平台、MCP server、安装脚本、把模型打进 npm、遥测。本期 npm 安装的 Windows 版是 CPU 构建，Apple 芯片 Mac 是 Metal 构建，文档如实说明。

## 4. 用户旅程

| 步骤 | 用户 | 结果 |
| --- | --- | --- |
| 1 | 看 README 或 npm 页面 | 30 秒内看到效果示例和三步开始 |
| 2 | `npm install -g @ocrx/ocrx` | 得到 `ocrx` 命令，下载量不到 10 MB |
| 3 | `ocrx skill install` | 提示"重启 Agent 后直接说：把 xxx.pdf 转成 Markdown" |
| 4 | 对 Agent 说需求 | Agent：`doctor` → `ocrx model install`（有进度，超过 2 分钟放后台）→ `ocrx scan … --offline` → 交付 `document.md` 并请人复核 |
| 5 | 日常使用 | 长文档后台执行，中断后 `--resume` |

DSH 用户用法不变（`dsh plugin add @ocrx/dsh`），只修 A3、A4。

## 5. 方案

### 5.1 包结构

| 包 | 作用 | 本期变化 |
| --- | --- | --- |
| `@ocrx/ocrx`（新） | Node 启动器，带 `bin`，命令名是 `ocrx` | 新增；源码在 `packages/ocrx/`，已通过单测与本机安装验证 |
| `@ocrx/ocrx-win32-x64` | Windows x64 CPU 二进制 | 重发为 CI 产物（A8） |
| `@ocrx/ocrx-darwin-arm64` | Apple 芯片 Mac，Metal 构建 | 不变（已核对与 CI 产物一致） |
| `@ocrx/dsh` | DSH 插件 | 放宽版本窗口、改缺包提示 |

主包约束：零运行时依赖；无安装脚本；不声明 `engines`（启动器只用 Node 12 就有的 API，不制造额外门槛）；`optionalDependencies` 精确钉两个平台包；不声明 `os` / `cpu`；版本与 workspace 同节奏；包内 README 即 npm 页面。不带 scope 的 `ocrx` 无法预留：2026-12-16 实测查询为 404，但发布被注册表以"与已有包名过于相似"拒绝（见决策 1）。

### 5.2 启动器 `bin/ocrx.js`

1. 按 `process.platform` 与 `process.arch` 查支持表（`win32-x64`、`darwin-arm64`）。
2. 不支持：stderr 输出提示，退出码 78。
3. 支持：从启动器所在目录逐级向上，找最近的 `node_modules/@ocrx/ocrx-<key>/package.json`，二进制取其 `bin/` 下。找不到时 stderr 输出缺包提示，退出码 78。
4. 找到：`spawn(binary, argv, { stdio: 'inherit' })`。不设置任何环境变量，PDFium 由二进制按自身位置查找（`main.rs:2497-2516`）。
5. 参数、退出码原样透传；启动器不向 stdout 写任何内容。平台包版本与主包不一致时在 stderr 告警。
6. 信号：自己不理会 `SIGINT` 与 `SIGHUP`，等子进程结束后透传其退出码。不向子进程转发 Ctrl-C：终端已直接送达它，而 `ocrx` 把第二次中断当作强制退出（`main.rs:2798`）。单独发给启动器的 `SIGTERM` 只在非 Windows 平台转发。Windows 上启动器不做清理：libuv 会把未设 `detached` 的子进程放进"关闭即终止"的 Job Object，启动器无论怎样退出，系统都会终止二进制。
7. 子进程无法启动（`spawn` 报错或抛异常）：提示重装，退出码 78。退出码不小于 `0xC0000000`：提示缺运行库，退出码原样透传。

### 5.3 错误与退出码

| 情形 | 提示要点 | 退出码 |
| --- | --- | --- |
| 平台不支持 | "暂不支持 `<key>`，当前支持 Windows x64 与 Apple 芯片 Mac"，附进度链接 | 78 |
| 缺平台包 | "跳过了可选依赖 → `npm install -g @ocrx/ocrx --include=optional`；仍失败查 `npm config get omit`，不得含 `optional`" | 78 |
| 二进制无法启动 | "可能是安装不完整，请重新安装" | 78 |
| 加载器失败（退出码不小于 `0xC0000000`） | "可能缺运行库或安装不完整，请重新安装" | 原样透传 |

文案中英双语。78 是启动器专用的新退出码，需写入 README 的退出码表。

启动器被终止时的结果。"结束启动器"指只结束启动器进程本身，不是整个进程树：

| 场景 | Windows | macOS |
| --- | --- | --- |
| 终端 Ctrl-C | 终端同时通知启动器与二进制。二进制优雅退出，透传 130，检查点可续扫 | 同左 |
| 结束启动器进程 | 系统随即终止二进制，不走优雅路径 | `SIGTERM` 被转发，二进制走取消路径退出，透传 130，检查点可续扫。前提是 N7 启用，尚未在真机验证 |
| 强制杀死启动器 | 同上 | **二进制继续运行**，本期不处理 |
| 结束整个进程树 | 两者都被终止，不走优雅路径 | 同左 |

Windows 一列已实测。macOS 一列均未实测：Ctrl-C 与强杀两行按现有代码推断；SIGTERM 一行依赖 N7，N7 启用前二进制会被信号直接终止，启动器退出 143。

### 5.4 `@ocrx/dsh`

- 在 DSH 0.3.0-rc.2 上通过装载冒烟后扩窗到 `>=0.2.2-rc.5 <0.4.0-0`（已决策）。
- `binary_not_found` 先判断平台是否支持：不支持就直说，支持再给重装与 `Config.command`。
- 依赖关系不变，仍用 `optionalDependencies`。发布单独受 DSH 窗口门禁约束。

### 5.5 `ocrx skill install`

- 自动识别宿主：有 `~/.claude` 装 Claude Code，有 `~/.codex` 装 Codex，都没有则都装。现有三个环境变量保留为覆盖。
- 把 `current_exe()` 的绝对路径写进 SKILL.md，不依赖 PATH；路径失效再回退 PATH。
- 输出先给人看的一句话（装了哪些宿主、下一步说什么），再附机器可读行。
- `doctor` 按宿主报告 Skill 状态（现在只看 `.codex`）。
- 从 npx 缓存目录运行时不写入缓存里的路径，提示先全局安装。
- 安装器要能升级旧版装下的文件。现在它只替换首尾标记与当前版本完全一致的文件，标记里写死了 `version=0.1.0`（`src/ocrx-skill/src/lib.rs` 的 `START`），版本一变就会把旧文件当成"非自有文件"拒绝覆盖。

### 5.6 CLI 改动

| # | 改动 | 优先级 |
| --- | --- | --- |
| N2 | 默认文本模式输出下载进度；扫描触发的自动安装也接进度观察者 | P0 |
| N4 | `model install` 无参数即推荐档 | P0 |
| N3 | `doctor` 增加 `model_installed`、`recommended_selection`、`binary_source`，文本模式给出下一步 | P1 |
| N6 | 扫描进度实时输出；每页耗时预估等有实测数据再做 | P1 |
| N7 | 启用 `ctrlc` 的 `termination` feature，让 `SIGTERM` 与 `SIGHUP` 进入现有的取消处理器：第一次请求取消，第二次退出 130。现在只处理 `SIGINT`，`SIGTERM` 会由系统直接终止进程 | P0 |

### 5.7 Skill（替换 `assets/skills/ocrx/SKILL.md`）

1. 先 `ocrx doctor --report json`，用 `installed_profiles` 判断模型是否已装。`ocrx model list` 列的是可选模型目录，一台没装任何模型的机器上输出也相同，不能用来判断。
2. 模型未装：用 `ocrx model recommend --report json` 取体积并告知用户，执行 `ocrx model install`，预计超过 2 分钟放后台。
3. 扫描带 `--offline`，路径用绝对路径。
4. 不指定 `--model`，用默认模型。
5. 退出码：`10` 读 `result.json` 的退化与截断计数；`130` 用 `--resume`；`78` 转述启动器的提示；其余报告后停止。
6. 交付时请人复核，不把带 `⚠️ ocrx` 标记的页面当最终内容。
7. 全程本地，不上传任何内容。
8. 删除依赖 Python 的长页切分步骤。

`scripts/validate-skill.py` 加断言：Skill 不得出现 `--model ovisocr2` 与 `--model-profile balanced`。

### 5.8 文档与 npm 页面

- README 首屏：一句话与前后对照、三步开始、需要什么、隐私与常见问题。契约、退出码表、自定义模型移到独立文档。只写有实测数据的耗时数字。
- npm 页面取 README 精简版，中英双语；keywords 覆盖 `ocr`、`pdf-to-markdown`、`claude-code`、`codex`、`agent`。
- 修正三个已发布包的 `repository`、`homepage`、`bugs` 及两个平台包模板。
- 归档内 `INSTALL.txt` 改为真实步骤，删掉对不存在的 `scripts\install.ps1` 的引用。

### 5.9 发布流程

发布顺序：预检 → 平台包 → `@ocrx/ocrx` → `@ocrx/dsh` → 验证 → 公告。预检中的"DSH `latest` 落在窗口内"只约束 `@ocrx/dsh`。预检要在发布任何平台包之前确认四个包后续版本的发布路径都通，避免平台包已发而主包发不出去。

**源码基线。** 0.2.1 从 `main` 切出 release 分支，不从未合并的功能分支发布。`main` 比 v0.2.0 多 71 个提交，主要是 custom-models 与 o3-escape-spike，它们随 0.2.1 一起发布。回归清单：`cargo test --workspace --locked`（CI 现有门禁；main 的四个主要 crate 比 v0.2.0 多 99 个单测），点名 `src/ocrx-runtime/tests/ovisocr3_escape_probe.rs` 与 `src/ocrx-cli/tests/cli_subprocess.rs`；真实扫描两处，custom-models 用 `assets/manifests/custom-model-template` 的样例走一遍 `ocrx model check` 与 `ocrx model register`，o3-escape 扫描一份退化样本并核对退化计数与页面标记。退化样本目前只有本机未入库的 `benchmarks/omnidocbench/pdfs-degen-smoke`，发布前要把它纳入仓库或写明固定来源。缓存根的统一修复 `6448a1b` 在 main 上，它和 custom-models M6 捆在同一个 13 文件的提交里，从 v0.2.0 做 hotfix 无法干净挑拣，所以不走 hotfix。只允许下列改动进入 release 分支：主包与启动器、`@ocrx/dsh` 修复、`skill install` 增强、Skill 重写、N2、N4 与 N7、文档、CI 改造。打包前把 workspace、主包、两个平台包、DSH 插件的版本统一为 0.2.1，保留 tag 与 workspace 一致性门禁。

**首发引导。** `@ocrx/ocrx` 在 npm 上还不存在，而 trusted publisher 只能在已存在的包上配置，首个版本不能走 OIDC（npm 有意未纳入，`github.com/npm/cli/issues/8544` 仍未关闭）。首版由人本机发布：从 release 分支执行 `npm pack`，发布的就是这个 tarball，记录并核对它的 SHA-256 与包内文件清单，避免人工发布的内容与 release 不一致；凭据要能创建该包，2FA 在浏览器完成。发布后立即在包设置里为它配置 trusted publisher。

**CI 发布。** 平台包只能取 CI 产物，不从本机暂存目录打包（A8）。发布作业增加 `permissions: id-token: write`，用 `npm publish --provenance` 走 OIDC，去掉 `NODE_AUTH_TOKEN: secrets.NPM_TOKEN`；四个包配置相同的 workflow 文件名与环境名。上线前做一次不带任何令牌的发布演练，确认没有回退到令牌。背景：需要 2FA 的账户用令牌发布会报 `EOTP`；绕过 2FA 的令牌已不能做账户管理，并将在 2027 年初失去直接发布权限。

**缓存根门禁。** 线上 v0.2.0 的 `doctor` 认 `OCRX_MODEL_CACHE` 而 `scan` 不认，HEAD 已统一。发布前在非默认 `OCRX_MODEL_CACHE` 的空目录里依次执行 `ocrx doctor --report json`、`ocrx model install`、`ocrx scan … --offline`，断言三者用同一个缓存根，且不回退到默认缓存。

公告前必须通过（干净环境、冷缓存、registry 为官方源）：

1. `npm install -g @ocrx/ocrx@<版本>` 后 `ocrx version` 退出码 0，输出的版本号等于 `<版本>`，`ocrx doctor --report json` 可解析。
2. `npx @ocrx/ocrx@<版本> version` 成功。
3. 不支持的平台（Linux runner 或 `--os` / `--cpu` 覆盖）得到退出码 78 与提示。
4. 窗口内的 DSH 版本上 `dsh plugin add` 冒烟通过。
5. 空缓存完成一次 `ocrx model install` 和一次真实扫描。
6. 缓存根门禁通过。

其它：pnpm 11 的 24 小时 `minimumReleaseAge` 窗口之后再公告；每日检查 DSH `latest` 与 `next` 是否仍在窗口内；`npm deprecate 0.0.0-stage`；GitHub Release 降为支线。

## 6. 验收

- Windows x64 与 Apple 芯片 Mac：冷缓存安装成功，各完成一次真实首次扫描（含模型下载）。
- 移除平台包后 `ocrx doctor` 退出码 78，提示含解法；不支持的平台退出码 78，提示含支持列表。
- `ocrx version` 退出码 0，输出等于 `ocrx <发布版本>`；`ocrx doctor --report json` 的 stdout 只有一个 JSON 对象，其 `version` 字段等于发布版本。`version` 命令只有文本输出，`--report` 不是全局参数：实测 `ocrx --report json version` 报 `unsupported or incomplete command: --report`，退出码 2。
- 进程终止按 5.3 的表逐项验证，并记录启动器与二进制的 PID：扫描中 Ctrl-C 透传 130，checkpoint 完整，`--resume` 可续扫；macOS 上只向启动器发 `SIGTERM` 后，二进制走取消路径退出，启动器透传 130，checkpoint 完整，`--resume` 可续扫；Windows 上结束启动器进程后 `ocrx.exe` 不再存在。强制杀死类 Unix 启动器后二进制继续运行，是已知限制，不计入验收。
- `ocrx skill install`：只装 Claude Code 的机器只写 `~/.claude/skills/ocrx/SKILL.md`，文件含真实二进制路径。
- 干净机器上 Agent 两轮对话内完成首次扫描，下载有进度输出。
- DSH 0.3.0-rc.2 上 `dsh plugin add @ocrx/dsh` 成功并注册四个工具。
- macOS 真机确认 npm 安装的二进制不被 Gatekeeper 拦截。
- 测试：启动器单测用 Node 自身冒充二进制，覆盖参数、stdio 与退出码透传，二进制无法启动，Windows 上启动器死亡后二进制终止，类 Unix 上 `SIGTERM` 转发；另有 CLI 集成与 Skill 断言；CI 覆盖 PowerShell、cmd、Git Bash、zsh。

## 7. 优先级

- P0：主包与启动器、错误提示与退出码、`@ocrx/dsh` 修复、`skill install` 增强、Skill 重写、N2、N4 与 N7、文档与 npm 页面、平台包改由 CI 产物重发（A8）、发布验证、清理占位。Skill 重写必须与主包同批上线。
- P1：N3、DSH 版本跟踪任务、扫描进度实时输出（N6）、GitHub Release 支线化。

## 8. 决策记录（2026-12-16）

1. **主包名 `@ocrx/ocrx`，命令名 `ocrx`（2026-12-16 修订，原定 `ocrx`）。** 不带 scope 的 `ocrx` 被 npm 以"与已有包名 rx、ora、cpx、crc、docx 过于相似"拒绝注册，这是服务端的防抢注规则。带 scope 的名字不受该检查，又落在已有的 `@ocrx` 组织里，别人无法占用；只授权 `@ocrx` scope 的发布令牌也能用。想要回不带 scope 的名字只能向 npm Support 申诉，周期与结果都不可控，不作为计划内的路。过程中曾误发 `@ocrx/cli@0.2.0`，当天已删除，官方源查询为 404。
2. **启动器退出码 78。** 新增的专用值，写入 README 退出码表；真实 CLI 不会产生它。
3. **`engines.dsh` 扩到 `>=0.2.2-rc.5 <0.4.0-0`。** 前提是在 DSH 0.3.0-rc.2 上通过装载冒烟。0.3 线里未验证的补丁版本由 DSH 版本跟踪任务（P1）兜底。
4. **`scan` 保留自动下载。** 人类直接使用的行为不变；Agent 路径由 Skill 规定先装模型、再带 `--offline` 扫描。取消自动下载属于破坏性变更，下个版本单独评估。
5. **首次使用的改动只留 N2 与 N4，N3 降到 P1。** N3 的能力暂由 `doctor` 的 `installed_profiles` 与现有的 `ocrx model recommend` 替代。
6. **首发即 0.2.1（2026-12-16 评审后修订）。** 原先的"先发 0.2.0"被否决：它违反第 7 节"Skill 重写必须与主包同批上线"，而且不公告也挡不住用户从 `latest` 装到带旧 Skill 的版本。包名已在 `@ocrx` 组织内，不存在被抢的问题，没有抢发布的理由。`@ocrx/ocrx` 的首个公开版本就是 0.2.1，首发按 5.9 的引导步骤执行。
7. **macOS 上 `SIGTERM` 走优雅退出（N7，2026-12-16 复审后新增，待确认）。** 现状是二进制只处理 `SIGINT`，`SIGTERM` 由系统直接终止进程：启动器退出 143，没有最终产物，Skill 也不会触发 `--resume`。Agent 停止后台扫描用的正是 `SIGTERM`，所以改为进入现有的取消处理器，首次请求取消，第二次退出 130。代价是 Cargo 配置里启用一个 feature（不引入新依赖）和一次 macOS 真机验证，而 0.2.1 本来就要重新构建二进制并在 macOS 上做真实扫描验收。备选是保持现状，把文档如实记为"二进制被信号终止，启动器退出 143，不保证优雅收尾"。

## 9. 依据

- 实测（2026-12-15，Windows 11，npm 10.9.2，pnpm 9.15.9）：`ocrx` 等四个名字均为 404；三个已发布包无 `bin`；npm 不带 `--legacy-peer-deps` 时三种平台均 `ETARGET`；模拟 linux/x64、darwin/x64、win32/arm64 都只装插件且退出码 0。
- 启动器必要性（2026-12-16 实验）：只让平台包声明 `bin`（指向原生 exe）、主包不声明 `bin` 时，全局安装后 npm 只为主包建命令，不生成任何 `ocrx` 命令文件。所以需要一个跨平台的入口，npm 自带的 Node 是现成的那个。
- DSH：`latest` 为 `0.3.0-rc.2`（12-14 发布）；其插件管理器在不满足窗口且无豁免时抛 `incompatible-version`。未在真机复现。
- 源码：进度观察者只在 `model install` 且仅 `--report json`（`src/ocrx-cli/src/main.rs:2099-2173`）；Skill 嵌入 `main.rs:2315`；`skill_installed` 只查 `.codex`（`main.rs:3839-3844`）；归档说明 `scripts/package-windows-x64.ps1:266-297`；缺包提示 `plugins/ocrx-dsh/src/binary.ts:146-158`。
- 启动器与真实扫描（2026-12-16，Windows 11，npm 10.9.2，Node 22.16，CPU）：`packages/ocrx` 单测 12 项，Windows 上 11 项通过，1 项类 Unix 专用跳过；`npm pack` 只含 LICENSE、README.md、`bin/ocrx.js`、package.json（8.1 kB）；装入临时全局前缀后 `ocrx`、`ocrx.cmd`、`ocrx.ps1` 三个入口都能运行，`doctor --report json` 的 stdout 是单个 JSON 对象，中文加空格的路径原样到达，移除平台包后退出码 78。用 npm 上现有的平台包扫描一页中文带公式的 PDF：退出码 0，49 秒，`result.json` 为 1 页完成、0 截断、0 退化。`skill install` 指向临时项目目录可用，未改动真实的 `~/.claude` 与 `~/.codex`。macOS 与 Ctrl-C 行为未验证。
- 平台包核对（2026-12-16）：CI 运行 46328460633 的 `publish npm packages` 作业在 15:15 UTC 因 `EOTP` 失败，三个包的 0.2.0 都在 15:26–15:34 UTC 发布。Windows 包里的 `ocrx.exe` 自报 `ocrx 0.1.0`，文件头时间戳为 11-27 09:06（+0800），早于 tag 提交（11-30 05:48）；它与 tag 的 Rust 差异共 147 行，除版本号外都是表格结构重读的修复，该功能需要 Python 边车。与 CI 构建的 v0.2.0 逐项对比，`doctor`、`model`、`skill` 各命令的输出只有 `version` 字段不同。macOS 包里的 `bin/ocrx` 与 CI 产物的 SHA-256 相同。
- npm 包内 Skill：`skill install` 写出的 SKILL.md 标记 `version=0.1.0`，第 14 行要求 `--model ovisocr2`，第 2、5 条禁止下载模型并要求只用已安装的 OvisOCR2。它规定的命令在 npm 二进制上可运行（28 秒，退出码 0）。
- 首发凭据（2026-12-16 实测）：用本机 `.npmrc` 里的令牌发布 `ocrx`，`PUT https://registry.npmjs.org/ocrx` 返回 403 `You may not perform that action with these credentials`，没有进入两步验证。该令牌与账户上列出的可写令牌不是同一个，与 `docs/develop/dsh-plugin-npm-setup-guide-2026-11-26.md` 里只授权 `@ocrx` scope 的那一枚吻合；不带 scope 的 `ocrx` 不在其范围内。换成 All packages 的细粒度令牌后过了这一关，注册表随即以另一条理由拒绝：`Package name too similar to existing packages rx,ora,cpx,crc,docx`，并建议改成带 scope 的名字。可见"查询为 404"不等于"能注册"。创建新包需要对它有权限的凭据：交互式登录得到的凭据，或 Packages and scopes 选 All packages 的细粒度令牌；发到 `@ocrx` scope 下则原有的 scope 令牌即可。npm 10.9.2 的 `npm login` 会覆盖 `.npmrc` 中该源的令牌且不吊销旧令牌，`npm logout` 会请求吊销。
- npm 令牌政策：自 2026-07-31 起绕过 2FA 的令牌不能再做账户与包管理，直接发布权限随后取消；官方建议自动发布改用 trusted publishing（OIDC）或 staged publishing（`blog.github.com/changelog/2026-07-31-restricting-npm-bypass-2fa-granular-access-tokens/`）。用令牌发布直接 403 也是一个未关闭的公开问题（`github.com/npm/cli/issues/9268`）。
- 未验证：Codex 沙箱与 macOS 非登录 shell 的 PATH 是推断；中文与空格路径只在 Windows 11 验证。空缓存下的首次模型下载没有实测，这台机器连不上 huggingface.co。
- 缓存根（2026-12-16 实测，线上 v0.2.0）：把 `OCRX_MODEL_CACHE` 指向空目录后，`doctor` 报 `installed_profiles` 为空，`scan --offline` 仍从默认缓存加载模型并成功，CI 构建的 v0.2.0 表现相同。原因是 tag 里的 `default_cache_root()` 不读该变量。HEAD 已在 `6448a1b` 统一，该提交在 main、不在 v0.2.0。
- `version` 命令（2026-12-16 实测，v0.2.0 二进制）：`ocrx --report json version` 与 `ocrx version --report json` 都报 `unsupported or incomplete command`，退出码 2。源码里 `version` 只在无参数或单独出现时被识别，`--report` 只在各子命令内部解析，执行分支固定输出文本。
- Windows 进程终止（2026-12-16 实测，Windows 11 26300，Node 22.16）：用三种方式启动启动器（隐藏控制台、重定向 stderr、Agent 式管道加无窗口），在真实的 `ocrx.exe` 扫描中途只结束启动器进程，二进制都在 10 秒内消失，输出目录没有产物。对照组里 PowerShell 做父进程时，`ping` 在父进程被杀后照常存活。机制是 libuv 的 Job Object（`src/win/process.c`，`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`，只对未设 `UV_PROCESS_DETACHED` 的子进程生效）。已加为单测。
- 信号处理（2026-12-16 源码核对）：`ctrlc = "3.5.2"` 没有启用任何 feature。本机 cargo 缓存里的 ctrlc 3.5.2 只在 `termination` feature 下注册 `SIGTERM` 与 `SIGHUP`，该 feature 不引入依赖。处理器对第一次信号请求取消，第二次 `exit(130)`（`main.rs:3789-3796`）。`ocrx-models` 的下载路径另有一处 `set_handler`（`install.rs:612`），按 Cargo 的 feature 合并规则推断，启用后它同样会收到 `SIGTERM`，需要在实现 N7 时确认。
- git 基线（2026-12-16）：`main` 比 v0.2.0 多 71 个提交，其中 custom-models 13 个功能提交、o3-escape-spike 约 24 个，其余是打包修复与文档；`feat/paddleocr-vl` 比 main 多 69 个（paddleocr-vl、table-structure、layout 等），比 v0.2.0 多 111 个。`packages/ocrx` 与本文档目前只在该功能分支上。
- OIDC 首发限制：评审引用的 `github.com/npm/cli/issues/8544` 已核实，npm 维护者 owlstronaut 于 2025-09-05 说明首版发布是有意不纳入 OIDC 的首发范围，该问题仍未关闭。`.github/workflows/release.yml` 没有 `id-token` 权限，四处使用 `secrets.NPM_TOKEN`。
