# Agent 契约

> 本文是 ocrx 机器接口的正式参考，从 README 移入（npm-primary-distribution v0.3 §5.8）。
> 与 CLI 参数同样受版本兼容门槛约束——下面这些行为不是实现细节，是可以依赖的接口。

**Agent 契约（Agent Contract）是 ocrx 机器接口的正式名称**，与 CLI 参数同样受版本兼容门槛约束——下面这些行为不是实现细节，是可以依赖的接口。默认报告是一行人类可读摘要（`--report text`）；下面的机器契约需要显式 `--report json`。

**读 stdout，盯 stderr。** 单输入扫描加 `--report json` 时，stdout 恰好输出一个 JSON 对象——`result.json`。多输入扫描时，stdout 恰好输出一个 JSON 对象——聚合的 `scan-summary.json`，逐文档 JSON 落盘。JSON 模式下的错误也是结构化对象（`code`、`kind`、`message`、`cause`、`suggestion`），单输入走 stdout，多输入走 stderr。其余一切——包括 `--progress jsonl` 的行——都在 stderr。

**进度行**（`--progress jsonl`），每行一个 JSON 对象，输出到 stderr（CLI 会对进度输出做缓冲、在运行完成时写出——把它当作可解析的运行记录，而不是实时流）：

```text
{"schema_version":1,"event":"analyzing","page":null,"completed":12,"total":30}
{"schema_version":1,"event":"recognizing","page":3,"completed":418,"total":1024}
```

**退出码：**

| 退出码 | 含义 |
| --- | --- |
| `0` | 成功 |
| `2` | 用法错误（参数错误、多输入缺 `--output-dir`、页选择越界） |
| `3` | 输入/PDF 失败（PDF 缺失或无法读取） |
| `4` | 模型失败（模型准备或安装错误） |
| `5` | 离线/磁盘/结果写盘失败 |
| `6` | 运行时失败（请求的设备不可用、配置档推荐失败） |
| `9` | 输出策略拒绝（已有输出且未给 `--overwrite`/`--resume`） |
| `10` | 部分成功——部分页面失败、截断或退化；详见 `result.json` |
| `78` | 启动器专用：npm 启动器找不到或无法启动平台二进制（stderr 给出解法） |
| `130` | 已取消（第一次 Ctrl-C 优雅退出；可用 `--resume` 续扫） |

多输入运行聚合为单一退出码：任一 `130` → `130`；任一其他硬失败 → `3`；否则任一 `10` → `10`；否则 `0`。逐文档结果见 `scan-summary.json`。

**部分结果必有标记，绝不静默。** 退化（重复循环）或截断的页面会计入 `result.json`（`pages.degenerated` / `pages.truncated`），并在 `document.md` 中以可见的 `⚠️ ocrx` 引用块内联标记——绝不要把它们当作最终内容呈现。退化页面永远不会从检查点复用；用 `--resume` 重跑时会自动重试。内置 Skill 还提供了分诊指引（例如：异常狭长的单页应切分后重扫，而不是反复重试）。

**续扫语义。** `--resume` 只复用检查点与兼容性身份匹配的页面：输入哈希、PDF 身份、模型/revision/配置档/运行时/adapter、以及 prompt 版本——任何一项变化都会重新处理。`--resume` 与 `--overwrite` 互斥。
