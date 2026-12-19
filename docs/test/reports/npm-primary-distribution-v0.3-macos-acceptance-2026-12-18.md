# npm-primary-distribution v0.3 macOS 真机验收

日期：2026-12-18  
源码：`main` at `bfc2ba8`（PR #33 已合并）  
验收主机：Mac14,3 / Apple M2 / arm64 / 16 GB，macOS 26.5.2  
工具链：Node v26.4.0、npm 11.17.0、Rust 1.97.1、CMake 4.4.2

## 结论

| 项目 | 结果 | 说明 |
| --- | --- | --- |
| Apple 芯片 release 构建与 Metal 后端 | PASS | 本机 release 二进制为 arm64，链接 Metal/MetalKit；`doctor` 报告 `backend=Metal`、`metal_available=true`。真实模型加载日志识别到 Apple M2 的 MTL0。 |
| 本地 npm tarball 安装及命令启动 | PASS | 将本机打包的 `@ocrx/ocrx@0.2.1` 与 darwin-arm64 平台 tarball 冷安装到独立 prefix；`ocrx version` 输出 `ocrx 0.2.1`，doctor JSON 可解析且字段符合契约。没有改动全局 npm 安装。 |
| 官方 npm registry 冷安装 | BLOCKED | `npm view @ocrx/ocrx@0.2.1` 返回 404；需求文档也注明该包尚未发布。故不能声称官方 registry 安装验收通过。 |
| 冷缓存首次扫描与真实 Metal 扫描 | PASS | 全新 `OCRX_MODEL_CACHE` 下直接启动图片 PDF 扫描，CLI 自动下载 OvisOCR3 quality 模型与 mmproj，并显示进度；两项大小和 SHA-256 校验通过，扫描 `result.json` 为 `status=success`、`backend=metal`，产出 Markdown 与图片裁剪文件。另单独执行 `model install` 的进度路径也通过。 |
| macOS 启动器 SIGTERM 与续扫 | PASS | 记录启动器 PID 61203、CLI 子进程 PID 61209；只向启动器发送 SIGTERM 后其退出码为 130，子进程退出，留下 checkpoint；同一批 12 份输入用 `--resume` 完成，summary 中 12/12 均为 success。 |
| Claude-only Skill 安装 | PASS | 使用隔离 HOME 和 `OCRX_SKILL_TARGET=claude`，只创建 `.claude/skills/ocrx/SKILL.md` 一份文件，文件中写入实际平台二进制路径。 |
| Gatekeeper / 签名 | PARTIAL | npm 本地 tarball 安装出的二进制没有 `com.apple.quarantine`，直接执行 `ocrx version` 成功；与其内容相同的本机自建二进制是 ad-hoc 签名，`spctl --assess --type execute` 返回 3（rejected）。由于官方 npm 包未发布，尚未能对发布包进行 Gatekeeper 验收；不能据此宣称严格策略评估通过。 |

## 执行证据

- Release 构建：`cargo build --release --locked -p ocrx`，完成于本机 arm64。二进制 `otool -L` 含 `Metal.framework` 与 `MetalKit.framework`；`ocrx doctor --report json` 输出：
  - `version=0.2.1`
  - `platform=macos`
  - `backend=Metal`
  - `metal_available=true`
  - `recommended_device=metal`
- 下载并校验发布 workflow 固定的 PDFium arm64 archive：`chromium/7961`，SHA-256 `1193a771e0bd934530afa3df73a0d44551d8f4078442e290054e6dd38ded960f`。
- 运行 `scripts/package-macos-arm64.sh`，再用 `plugins/npm/build-platform-packages.mjs` 打出 darwin-arm64 包。打包器确认 22 个 staged 文件与 `SHA256SUMS` 一致；平台 tarball 为 8,356,561 bytes。主包 tarball 的压缩大小为 9,223 bytes。
- 两个本地 tarball 使用全新的 `/tmp/ocrx-macos-acceptance/npm-cache` 安装到 `/tmp/ocrx-macos-acceptance/prefix`。随后版本输出与 doctor JSON 检查通过；隔离 `OCRX_MODEL_CACHE` 指向 `/tmp/ocrx-macos-acceptance/cache`。
- 模型安装：`ocrx model install quality --non-interactive`。模型资产：811,843,712 bytes，SHA-256 `11af29712f08d7f76e6ec06e25d368cc5e25259d51d9fe6cf5ddbb9f1b894ca6`；mmproj：204,987,136 bytes，SHA-256 `698d199cf44ff10f99825bbd71ad9715e03a6cf7ad041c8ec1db979bfce905cd`。CLI 输出了下载进度，并为两项资产报告 `sha256_ok=true size_ok=true`。
- 冷缓存首次扫描：以另一全新目录 `/tmp/ocrx-macos-acceptance/cache-first-scan` 设置 `OCRX_MODEL_CACHE`，直接扫描 `benchmarks/fixtures/pdf/figure-1-page.pdf`，未预先安装模型。扫描流程自动下载两项模型资产并打印进度，SHA-256 与文件大小校验通过，随后进入 Metal 推理并成功产出结果。
- 单页真实识别样本：`benchmarks/fixtures/pdf/figure-1-page.pdf`，以 `--device auto --pdf-mode ocr` 扫描。Metal 日志报告 `GPU name: MTL0 (Apple M2)`；结果 status 为 success、backend 为 metal。
- 信号检查使用同一图片 PDF 的 12 个不同路径副本。取消后 summary 将处理中任务记为 cancelled、exit 130，checkpoint 存在；恢复扫描后 `scan-summary.json` 中 12 项状态全为 success。
- Gatekeeper 检查针对本机 release 构建（与 tarball 内二进制内容相同）：`codesign` 显示 `Signature=adhoc`，`spctl` 严格评估拒绝；tarball 安装路径下的副本没有 quarantine 属性且可以直接运行。官方 npm 发布包的实测仍待发布后完成。

所有生成的包、模型缓存、扫描输出及隔离 Skill HOME 均位于 `/tmp/ocrx-macos-acceptance/`，没有写入仓库跟踪文件或用户真实的 Claude/Codex Skill 目录。

## 尚待完成

1. 发布 `@ocrx/ocrx@0.2.1` 与对应平台包后，在干净 npm cache / prefix 下从官方 registry 完成 `npm install -g`、`npx` 与版本/doctor 检查。
2. 对官方 registry 安装出的文件检查 quarantine、签名和 `spctl`，并在实际 npm 安装/启动路径上确认 Gatekeeper 不拦截。
3. 在真实 Claude Code 或 Codex 宿主中重启并确认 Skill 被发现；本轮仅验证了安装位置和文件内容。

## 官方 registry 冷装验收（2026-12-18 补录，Windows 侧协作记录）

前一日"尚待完成"三项在 v0.2.1 正式发布（四包 OIDC 上架，CI run 50352974458）后执行：

| 项目 | 结果 | 说明 |
| --- | --- | --- |
| 官方 registry 冷装 + version/doctor | **PASS（带保留）** | 显式 `npm install -g @ocrx/ocrx@0.2.1 --include=optional` 后 darwin-arm64 平台包安装成功，`ocrx version` 输出 0.2.1，doctor JSON 可解析且报 Metal 可用 |
| 裸 `npm install -g @ocrx/ocrx@0.2.1`（无 --include=optional） | **待复核** | 临时 global prefix 中 optional 平台包未安装。可能原因：(a) darwin 0.2.1 发布后 registry 传播未完成时执行；(b) npm 11.17 的 optionalDependencies 默认行为。传播完成后需复跑一次确认。**缓解已验证**：退出码 78 的缺包提示给出的 `--include=optional` 解法实测有效 |
| 冷缓存模型下载 + 真实 Metal 扫描 | **PASS** | 全新 `OCRX_MODEL_CACHE` 下模型与 mmproj 下载、SHA-256 校验通过，扫描 1/1 页成功，`backend=metal` |
| npx 路径 | **中止** | `npx @ocrx/ocrx@0.2.1 version` 持续无输出后中止，未计为通过；待复核（疑似 npx 对未缓存包的安装确认提示在非 tty 下挂起） |
| Gatekeeper / 签名 | **未通过（严格评估）；npm 路径实际可用** | 官方 registry 安装的二进制无 `com.apple.quarantine` 标记，直接执行成功——npm 安装路径不被拦截（§6 验收项通过）。但二进制为 ad-hoc 签名，`spctl --assess --type execute` 返回 rejected：若文件带 quarantine（如浏览器下载），严格策略会拦截。这是 cargo/ad-hoc 签名的固有限制，与 v0.1 一致（非回归）；如需严格策略通过需正式签名 + 公证（另行决策） |

验收文件与缓存：`/tmp/ocrx-v021-official-acceptance/`。

## Windows 复现与恢复路径（2026-12-19 补录，Windows 11 / npm 10.9.2）

Mac 发现的"裸安装跳过 optional 平台包"在 Windows npm 10.9.2 上复现，且**显式 `--include=optional` 同样失败**（npm 10.x Windows 全局安装 + optionalDependencies + os/cpu 组合的行为缺陷域；Mac npm 11.17 显式包含则成功）。已发布包本身无问题：registry tarball integrity (sha512) 验证通过，直接安装平台包完整落地（ocrx.exe + vulkan-1.dll + pdfium.dll + CRT）。

**已验证的有效恢复路径**：`npm install -g @ocrx/ocrx-win32-x64@0.2.1`（直接全局安装平台包，与已装的启动器同树）→ 启动器同树找到平台二进制 → `ocrx version` = 0.2.1 → `doctor` 报 `backend: Vulkan`——CI 发布的 Windows Vulkan 二进制在真机（RTX 4090 D）上完整可用。

**跟进（0.2.2 候选）**：启动器退出码 78 的提示文案当前指向 `--include=optional`，在 npm 10.x Windows 上不可靠；应改为直接安装平台包的命令（`npm install -g @ocrx/ocrx-win32-x64@0.2.1` 或按平台选择）。
