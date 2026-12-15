# OCRX npm 主线安装需求 v0.3

状态：草案。范围与五项决策已于 2026-12-16 确认，待评审  
日期：2026-12-16  
适用产品：`ocrx`：新增 npm 主包与启动器，调整 `@ocrx/dsh`，重写 Skill 与文档  
范围边界：只解决"能正常访问 GitHub 与 npm 的用户如何方便地安装"。国内网络适配与 GPU 加装见 `followup-china-network-and-gpu.md`。

## 1. 目标

**两条命令、一句话拿到第一份 Markdown：`npm install -g ocrx`，`ocrx skill install`，然后对 Agent 说"把这个 PDF 转成 Markdown"。**

成功的标准：

- 冷缓存、registry 为官方源时 `npm install -g ocrx` 成功，`ocrx version` 退出码 0（Windows x64、Apple 芯片 Mac 各一次）。
- `ocrx skill install` 后，重启 Claude Code 或 Codex 能加载 Skill。
- 首次结果不超过 3 步人工动作、2 轮对话，不需要读文档。
- 装不上时第一次运行就给出原因和解法，且非零退出。

## 2. 本期问题

| # | 问题 | 根因 |
| --- | --- | --- |
| A1 | npm 上装不出 `ocrx` 命令 | `ocrx` 等名字 404；已发布的三个包都没有 `bin`；普通 npm 装插件报 `ETARGET` |
| A2 | README 的入口走不通 | 只写了 `ocrx skill install`，前提是已装好；归档里没有安装器 |
| A3 | 装了用不了却没有提示 | 平台不匹配时平台包被静默跳过；插件的修复建议在不支持的平台上是死路 |
| A4 | DSH 新版本拒装插件 | `engines.dsh` 停在 0.2.2 线，DSH `latest` 是 `0.3.0-rc.2` |
| A5 | Skill 过期 | 仍强制 OvisOCR2 与 `balanced`，默认模型已是只有 `quality` 的 OvisOCR3 |
| A6 | npm 页面链接 404，README 面向开发者 | 三个包的仓库链接指向不存在的地址；首屏没有效果示例 |
| A7 | 模型下载藏在第一次 `scan` 里 | 约 1 GB，默认没有进度，会撞上 Agent 的工具超时 |

## 3. 范围

做：主包与启动器、`@ocrx/dsh` 修复、`skill install` 增强（含 `doctor` 按宿主报告 Skill 状态）、Skill 重写、下载可见、文档与 npm 页面、发布验证。

不做：国内网络适配、GPU 加装、新增平台、MCP server、安装脚本、把模型打进 npm、遥测。本期 npm 安装的 Windows 版是 CPU 构建，Apple 芯片 Mac 是 Metal 构建，文档如实说明。

## 4. 用户旅程

| 步骤 | 用户 | 结果 |
| --- | --- | --- |
| 1 | 看 README 或 npm 页面 | 30 秒内看到效果示例和三步开始 |
| 2 | `npm install -g ocrx` | 得到 `ocrx` 命令，下载量不到 10 MB |
| 3 | `ocrx skill install` | 提示"重启 Agent 后直接说：把 xxx.pdf 转成 Markdown" |
| 4 | 对 Agent 说需求 | Agent：`doctor` → `ocrx model install`（有进度，超过 2 分钟放后台）→ `ocrx scan … --offline` → 交付 `document.md` 并请人复核 |
| 5 | 日常使用 | 长文档后台执行，中断后 `--resume` |

DSH 用户用法不变（`dsh plugin add @ocrx/dsh`），只修 A3、A4。

## 5. 方案

### 5.1 包结构

| 包 | 作用 | 本期变化 |
| --- | --- | --- |
| `ocrx`（新） | Node 启动器，带 `bin` | 新增 |
| `@ocrx/ocrx-win32-x64` | Windows x64 CPU 二进制 | 不变 |
| `@ocrx/ocrx-darwin-arm64` | Apple 芯片 Mac，Metal 构建 | 不变 |
| `@ocrx/dsh` | DSH 插件 | 放宽版本窗口、改缺包提示 |

主包约束：零运行时依赖；无安装脚本；不声明 `engines`（启动器只用 Node 12 就有的 API，不制造额外门槛）；`optionalDependencies` 精确钉两个平台包；不声明 `os` / `cpu`；版本与 workspace 同节奏；包内 README 即 npm 页面。`ocrx` 这个名字无法预留，发布前再确认未被占用。

### 5.2 启动器 `bin/ocrx.js`

1. 按 `process.platform` 与 `process.arch` 查支持表（`win32-x64`、`darwin-arm64`）。
2. 不支持：stderr 输出提示，退出码 78。
3. 支持：用 `createRequire(__filename).resolve('@ocrx/ocrx-<key>/package.json')` 定位平台包，取相邻且版本一致的那份；找不到时 stderr 输出缺包提示，退出码 78。
4. 找到：必要时补 `OCRX_PDFIUM_LIBRARY`，然后 `spawn(binary, argv, { stdio: 'inherit' })`。
5. 参数、退出码原样透传；启动器不向 stdout 写任何内容。
6. 拦截 `SIGINT` / `SIGTERM` / `SIGHUP`，等子进程结束后透传其退出码，保住 130 与 checkpoint。
7. 子进程启动失败或退出码不小于 `0xC0000000`：提示重装，退出码原样透传。

### 5.3 错误与退出码

| 情形 | 提示要点 | 退出码 |
| --- | --- | --- |
| 平台不支持 | "暂不支持 `<key>`，当前支持 Windows x64 与 Apple 芯片 Mac"，附进度链接 | 78 |
| 缺平台包 | "跳过了可选依赖 → `npm install -g ocrx --include=optional`；安装被中断 → 重装" | 78 |
| 损坏或缺运行库 | "请重新安装" | 原样透传 |

文案中英双语。78 是启动器专用的新退出码，需写入 README 的退出码表。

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

### 5.6 CLI 改动

| # | 改动 | 优先级 |
| --- | --- | --- |
| N2 | 默认文本模式输出下载进度；扫描触发的自动安装也接进度观察者 | P0 |
| N4 | `model install` 无参数即推荐档 | P0 |
| N3 | `doctor` 增加 `model_installed`、`recommended_selection`、`binary_source`，文本模式给出下一步 | P1 |
| N6 | 扫描进度实时输出；每页耗时预估等有实测数据再做 | P1 |

### 5.7 Skill（替换 `assets/skills/ocrx/SKILL.md`）

1. 先 `ocrx doctor --report json`，再用 `ocrx model list` 判断模型是否已装。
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

顺序：预检 → 平台包 → `ocrx` → `@ocrx/dsh` → 验证 → 公告。预检中的"DSH `latest` 落在窗口内"只约束 `@ocrx/dsh`。

公告前必须通过（干净环境、冷缓存、registry 为官方源）：

1. `npm install -g ocrx@<版本>` 后 `ocrx version` 退出码 0，`ocrx doctor --report json` 可解析。
2. `npx ocrx@<版本> version` 成功。
3. 不支持的平台（Linux runner 或 `--os` / `--cpu` 覆盖）得到退出码 78 与提示。
4. 窗口内的 DSH 版本上 `dsh plugin add` 冒烟通过。
5. 空缓存完成一次 `ocrx model install` 和一次真实扫描。

其它：pnpm 11 的 24 小时 `minimumReleaseAge` 窗口之后再公告；每日检查 DSH `latest` 与 `next` 是否仍在窗口内；`npm deprecate 0.0.0-stage`；GitHub Release 降为支线。

## 6. 验收

- Windows x64 与 Apple 芯片 Mac：冷缓存安装成功，各完成一次真实首次扫描（含模型下载）。
- 移除平台包后 `ocrx doctor` 退出码 78，提示含解法；不支持的平台退出码 78，提示含支持列表。
- `ocrx --report json version` 的 stdout 只有一个 JSON 对象。
- 扫描中 Ctrl-C：透传 130，checkpoint 完整，`--resume` 可续扫；启动器被终止后不遗留子进程。
- `ocrx skill install`：只装 Claude Code 的机器只写 `~/.claude/skills/ocrx/SKILL.md`，文件含真实二进制路径。
- 干净机器上 Agent 两轮对话内完成首次扫描，下载有进度输出。
- DSH 0.3.0-rc.2 上 `dsh plugin add @ocrx/dsh` 成功并注册四个工具。
- macOS 真机确认 npm 安装的二进制不被 Gatekeeper 拦截。
- 测试：启动器单测（假平台包）、CLI 集成、Skill 断言；CI 覆盖 PowerShell、cmd、Git Bash、zsh。

## 7. 优先级

- P0：主包与启动器、错误提示与退出码、`@ocrx/dsh` 修复、`skill install` 增强、Skill 重写、N2 与 N4、文档与 npm 页面、发布验证、清理占位。Skill 重写必须与主包同批上线。
- P1：N3、DSH 版本跟踪任务、扫描进度实时输出（N6）、GitHub Release 支线化。

## 8. 决策记录（2026-12-16）

1. **主包名 `ocrx`。** 包名等于命令名。它是公共名字，首个版本发布前再确认未被占用。
2. **启动器退出码 78。** 新增的专用值，写入 README 退出码表；真实 CLI 不会产生它。
3. **`engines.dsh` 扩到 `>=0.2.2-rc.5 <0.4.0-0`。** 前提是在 DSH 0.3.0-rc.2 上通过装载冒烟。0.3 线里未验证的补丁版本由 DSH 版本跟踪任务（P1）兜底。
4. **`scan` 保留自动下载。** 人类直接使用的行为不变；Agent 路径由 Skill 规定先装模型、再带 `--offline` 扫描。取消自动下载属于破坏性变更，下个版本单独评估。
5. **首次使用的改动只留 N2 与 N4，N3 降到 P1。** N3 的能力暂由现有的 `ocrx model list` 与 `ocrx model recommend` 替代。

## 9. 依据

- 实测（2026-12-15，Windows 11，npm 10.9.2，pnpm 9.15.9）：`ocrx` 等四个名字均为 404；三个已发布包无 `bin`；npm 不带 `--legacy-peer-deps` 时三种平台均 `ETARGET`；模拟 linux/x64、darwin/x64、win32/arm64 都只装插件且退出码 0。
- 启动器必要性（2026-12-16 实验）：只让平台包声明 `bin`（指向原生 exe）、主包不声明 `bin` 时，全局安装后 npm 只为主包建命令，不生成任何 `ocrx` 命令文件。所以需要一个跨平台的入口，npm 自带的 Node 是现成的那个。
- DSH：`latest` 为 `0.3.0-rc.2`（12-14 发布）；其插件管理器在不满足窗口且无豁免时抛 `incompatible-version`。未在真机复现。
- 源码：进度观察者只在 `model install` 且仅 `--report json`（`src/ocrx-cli/src/main.rs:2099-2173`）；Skill 嵌入 `main.rs:2276`；`skill_installed` 只查 `.codex`（`main.rs:3839-3844`）；归档说明 `scripts/package-windows-x64.ps1:266-297`；缺包提示 `plugins/ocrx-dsh/src/binary.ts:146-158`。
- 未验证：Codex 沙箱与 macOS 非登录 shell 的 PATH 是推断；中文与空格路径只在 Windows 11 验证；`ocrx model list` 与 `ocrx model recommend` 的输出格式只在 README 里见过，需在 0.2.0 上确认。
