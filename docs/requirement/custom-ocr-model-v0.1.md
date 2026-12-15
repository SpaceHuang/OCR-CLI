# 用户自定义 OCR 模型需求 v0.1（兼容架构约束）

状态：**复审通过**（v0.4 定稿：2026-11-29 第三轮复审 PASS、阻断 0——R2BLK-1 已解除（D-23 凭据闭环：资产 URL 与 provenance.url 拒绝 userinfo/查询/片段、effective URL 统一脱敏、B.0 凭据例外），D-18~D-22 回归无新矛盾；评审历程：首轮 BLOCK×7 → 重审 RBLK×5 → 二轮重审 R2BLK×1 → PASS；报告 `docs/review/custom-ocr-model-v0.1-requirement-review-2026-11-29.md`、`…-re-review.md`、`…-re-review-2.md`）  
日期：2026-11-28（v0.2–v0.4 修订 2026-11-29；同日第三轮复审 PASS 定稿）  
工作名称：自定义 OCR 模型注册（Custom OCR Model Registration）  
适用产品：`ocrx`（CLI 模型管理面与扫描执行面扩展；DSH 插件影响见 §13；layout/table sidecar 不在本期范围）

## 1. 背景与问题

### 1.1 现状：模型目录 100% 编译期冻结

模型后端可扩展架构重构（`docs/develop/model-backend-extensibility-refactoring-*.md`）与 OvisOCR3 接入（`docs/develop/ovisocr3-integration-development-plan.md`）完成后，`ocrx` 的模型管理已经是"数据形状"的——通用 manifest v2、registry 绑定校验、ProtocolAdapter/RuntimeFactory 端口全部就位——但目录本身仍然是**编译进二进制的硬编码 match**（现状事实清单见附录 A）：

- `ocrx-models/src/catalog.rs` 模块注释明示"no dynamic registration, no directory scanning, no plugin loading"；`list()` 返回硬编码 `vec![ovisocr2, ovisocr3]`。
- CLI 解析期以 `SUPPORTED_MODELS: [&str; 2]` 白名单拒绝未知模型 id（`main.rs:43`、`main.rs:228`）。
- 五处按 model id 的 match 派发执行语义（adapter/prompt pack/退化阶梯/批深地板/image tokens，附录 A 表 A-2）；另有评审补充的三处硬门（绑定身份按 model id 查表、管理命令 revision 展示的 `unreachable!`、scan 双缓存根分叉——附录 A-A6）。

### 1.2 用户场景

以下场景今天全部无法满足，且它们共同的特征是**权重不同、架构相同**：

1. **社区量化变体**：想用内置目录之外的量化档（如 ovisocr3 的 Q5_K_M 社区转换、某个更新 revision 的 GGUF 仓库）。
2. **自微调模型**：用户在 Ovis 底座（Qwen3.5-0.8B，与 ovisocr2/ovisocr3 同底座）上微调出的文档理解模型，转成 GGUF+mmproj 后想接入 `ocrx scan` 的完整管线（路由、退化阶梯、checkpoint、Markdown 合并）。
3. **离线/气隙环境**：权重已在本地（内部转换产物、企业内网分发），需要本地导入而非下载。
4. **评测对照**：在不改代码的前提下以独立模型 id 注册同一权重的不同 revision/量化，跑回归对照（依赖"跨模型 checkpoint 不复用"的既有隔离语义）。

### 1.3 代价量化

每接入一个"同架构、仅权重不同"的模型，今天需要修改 8+ 处 match/常量（附录 A 表 A-1/A-2）并重新编译、发版、走门禁。而架构重构的既定结论（§5.8 缺口评估 P2 第 8 条）是"多模型 manifest 注册（§5.2 设计本为此设）"——本需求即补齐这最后一层：**把"注册一个模型"从编译期动作变成用户侧数据动作**。

### 1.4 关键架构事实（本需求的可行性基线）

`ModelManifest` v2 已经把 **model id 与 adapter id 分离**（`adapter_binding.adapter` 独立字段，`ocrx-inference-api/src/asset.rs`）。这正是"只接受兼容架构"的天然约束点：用户模型可以有自己的 id，但其 adapter 绑定必须指向**已注册的协议 adapter**（`ovisocr2` / `ovisocr3`），runtime 绑定必须等于冻结 pin。绑定校验（`BindingVerifier` 端口、`check_binding`）已在 `model verify` 与 `prepare` 两处强制执行——用户模型无需新增任何运行时门禁，只需在注册入口复用同一语义。

## 2. 目标与非目标

### 2.1 北极星

**用户拿到一对兼容的 GGUF+mmproj 文件（或其 pinned HTTPS URL），用一个清单文件加一条 `ocrx model register` 命令，即可让该模型进入 `model list / install / verify / info / recommend / doctor / scan --model` 的全部现有链路——无需重新编译 ocrx，且在架构上不可能注册任何需要新代码才能运行的模型。**

### 2.2 产品目标

- **G1 注册闭环**：远程序单（pinned HTTPS URL + 逐文件 sha256）与本地导入（`--assets` 目录，本地资产一律实算哈希并固定）两条注册路径可用，注册为**单事务**（任一步失败零残留，§7.2）；本地模型重装按 D-13（显式 `--assets`，或注册表记录的原目录且全部文件命中 pin；**绝不联网兜底**）。
- **G2 内置行为字节不变（一项显式豁免）**：未注册任何用户模型的环境中，`model list/info/recommend/install/verify/remove`、`doctor`（无参与 `--model`）、`scan`（内置模型）的全部文本/JSON 输出、退出码、checkpoint/result 产物与 main 现状逐字节一致。**唯一豁免（D-22，重审 RBLK-4）**：仅当设置 `OCRX_MODEL_CACHE` 且它与旧 scan 默认根的就绪状态/路径不同时，内置 scan 按统一后的单一根执行——D-14 修复的正是现状双根 bug；除此之外无任何差异。
- **G3 兼容架构约束可执行**：非法 adapter、非冻结 runtime 绑定、角色集外的资产、id 冲突、非 HTTPS、远程序单缺哈希等全部在注册期被拒，错误信息可操作；约束规则只有一处权威定义（§5）；配套零副作用的 `model check` 静态预检与分阶段收敛的检测/提示时序（§5.4/§5.5），用户在事前、注册、安装、实跑各阶段都能得到明确的兼容性结论。
- **G4 执行语义派生正确**：用户模型继承其声明 adapter 的全部执行语义（prompt pack、退化阶梯、批深地板、image tokens 默认值），身份/生成参数不可被清单覆盖。
- **G5 checkpoint 隔离**：换用户模型、同 id 改清单、换 profile 均触发全量重扫（判别测试钉死）；跨用户/内置模型绝不复用。
- **G6 扫描全链路**：`scan --model <用户模型>` 走通 native/empty/OCR 路由、续扫、取消、多文档编排、退化阶梯；`result.json` 模型对象可审计地标识用户来源。

### 2.3 非目标

1. **不支持新架构**：新协议 adapter、新 runtime、需要新 chat template/新输出协议/新 token 网格语义的模型——无法通过清单语言表达（清单没有对应字段，§5.1）；非 GGUF 文件（AWQ/safetensors 等）在注册期被后缀规则**显式拒绝**（D-15）；无 mmproj 的单文件模型被角色集规则拒绝。接入新架构仍走"开发 + 门禁 + 发版"的既有立项路径（参照 ovisocr3 接入计划）。
2. 不做模型市场、在线清单托管、自动发现。
3. 不做自定义 prompt、输出协议、后处理或任何生成参数覆盖（prompt pack 冻结归 adapter）。
4. 不做持久化默认模型（无 `model use`/配置文件）；用户模型只能经显式 `--model` 选用（隐式默认与 `auto` 永不解析到用户模型，见 D-7）。
5. 不改变内置模型的任何行为、清单 pin 与输出（G2 字节不变集）。
6. 不做微调/训练/权重转换工具（GGUF 转换由外部工具完成）。
7. DSH 插件侧改动不随 CLI P0 交付（独立发布节奏；支持方案与三增量分期见 §13，CLI P0 只交付插件所需数据面）。
8. layout（pp-doclayout-v2）与 table sidecar 模型的用户自定义不在本期（独立链路，另立需求）。
9. 下载续传/镜像/ETag 不在本期（与内置模型同等待遇，已知限制维持）。

## 3. 术语

| 术语 | 定义 |
|---|---|
| 内置模型（builtin） | 编译进 `ocrx-models::catalog` 的模型（ovisocr2、ovisocr3）。 |
| 用户模型（custom） | 经 `model register` 登记到用户注册表、由用户清单描述的模型。 |
| 用户清单（user manifest） | 用户提供的单个 JSON 文件，描述一个用户模型的资产与 adapter 绑定（§6）。 |
| 用户注册表（user registry） | 磁盘上的注册表目录，每模型一个 JSON 条目（§7.1）。 |
| 兼容架构（compatible architecture） | 分两级判定（§5.1）：**静态可注册**（绑定三元组 + `.gguf` 后缀规则通过）与**运行兼容**（冻结 pin 的 llama.cpp 实际可加载）——前者是后者的必要非充分条件。 |
| 冻结 pin | runtime 绑定的固定值：`llama.cpp` / wrapper 0.1.161 / sys 0.1.161 / upstream `d8123504…`。 |
| TOFU | Trust On First Use——本地导入时以实际文件计算哈希并固定，此后按固定哈希校验。 |

## 4. 关键决策

| ID | 决策 | 理由 |
|---|---|---|
| D-1 | **约束载体 = 清单绑定三元组**：adapter ∈ {ovisocr2, ovisocr3}、runtime = 冻结 pin、资产角色 ⊆ {model, mmproj}（§5.1）。 | `ModelManifest` 已分离 model id 与 adapter id；`BindingVerifier`/`check_binding` 在 verify 与 prepare 已强制同一语义——约束零新增运行时机制，只新增注册入口。 |
| D-2 | 用户清单是**独立 schema v1**（§6.1），不直接暴露内部 manifest v2；`runtime_binding` 字段**不出现在用户清单**，由 CLI 按冻结 pin 强制填充。 | 绑定不是用户可声明的自由度，是约束的载体；暴露 runtime 字段会诱导用户改 pin，制造"看似可调实则必拒"的陷阱面。 |
| D-3 | 内部 revision = **有效规范化清单完整 SHA-256 的前 12 hex**（内容寻址）。有效清单 = 全部资产 pin 落定后的清单（本地模式含实算哈希）；源目录/注册时间/原清单路径不进哈希输入，**JSON 键序亦不进语义**（等价重排同 revision；`auto` 解析用 D-20 固定词表序，重审 RBLK-2）；注册表另存完整哈希，前缀相同而完整哈希不同 → `revision_collision` 拒绝（§6.4）。 | 清单或权重任何变化 → 新 revision 目录 → 与旧缓存/checkpoint 自然隔离；同一 JSON 指向不同内容文件 = 不同有效清单 = 不同 revision（不会错误 no-op，评审 BLOCK-2）；用户清单的 `source_revision` 降级为纯审计展示字段。 |
| D-4 | 用户清单 profile 名 v0.1 **必须取自四词表 {compact, balanced, quality, reference} 的非空子集**。 | CLI 位置参数解析冻结四词表（`main.rs:1058` 一带）、DSH 插件枚举、recommend 内存阶梯全部以四词表为词汇；自由命名放 P2（OQ3）。 |
| D-5 | 用户注册表随缓存根存储（`OCRX_MODEL_CACHE` 覆盖同根）。 | 与既有缓存生命周期一致（清缓存 = 回到干净环境）；独立同步/企业分发登记为 OQ1/P2。 |
| D-6 | 执行语义（prompt pack、退化阶梯、批深地板、image tokens 默认）从按 model id 键控改为**按 adapter id 键控派生**；内置模型行为等价（内置 ovisocr2 的 adapter 恰为 ovisocr2）。 | 附录 A 表 A-2 的五处 match 全部有 adapter 维度的自然归属；用户模型"换权重不换协议"，执行语义随协议走是唯一自洽语义。 |
| D-7 | **隐式默认与 `auto` 永不解析到用户模型**；显式 `--model <用户模型>` 冻结不跨模型回退（沿用 D-50 语义）。 | 默认体验由产品门禁控制（默认模型切换是独立产品决策的铁律）；用户点名就要，装不上给清晰错误。 |
| D-8 | 用户模型 `model install` **恒需显式同意**：交互式展示摘要后确认；`--non-interactive` 必须搭配**显式 CLI 接受参数 `--license-accepted`（单次生效，D-18）**，否则 `LicenseRequired`。 | 内置资产许可证已知（apache-2.0），`TrustedInstallInteraction` 恒接受仅对内置成立；用户模型许可证未知，责任边界必须显式（§11）。 |
| D-9 | **条件加法字段总规则**：`origin`、`license_id`、`provenance_url`、逐资产**来源（模式感知互斥形状，D-21）与 `sha256`** 等新字段**仅在 custom 输出**（serde `skip_serializing_if`），统一适用于 `result.json` 模型对象与 InstallPlan——内置输出零新键；**`size_bytes` 是既有内置/custom 共用字段，不属于新增**（重审 RBLK-3）。 | G2 内置字节不变是铁律（含 InstallPlan JSON，评审 BLOCK-4）；加法字段只出现在用户模型面，同时保住可审计性与插件数据面。 |
| D-10 | 本地导入 = **复制**（非移动/链接）+ **全量实算哈希**：本地资产无论是否声明 pin，一律从实际文件计算；已声明 pin 与实算不符 → **复制前**拒绝（`asset_pin_mismatch`）。远程序单 = 逐资产 sha256 **强制声明**，缺失即拒。 | 复制对源文件无破坏、跨设备安全；实算+预检消除"错误 pin 复制后才被抓"的窗口（评审 BLOCK-2）；无哈希下载破坏全部完整性保障，没有折中余地。 |
| D-11 | `model list` 无用户模型注册时逐字节不变；有则**追加**行（不改动内置行）。 | 与 OvisOCR3 接入时"model list 无参输出新增行"的先例同构（预期差异显式登记）。 |
| D-12 | DSH 插件不随 CLI P0 强耦合：CLI P0 先交付数据面（InstallPlan 条件加法字段、失败 kind 扩展）；插件侧按自身发布节奏以三增量接入（参数放行 → register 工具+同意增强 → `--from-hf`）。目标旅程与信任设计见 §13。 | 插件是独立 npm 发布火车、有自己的门禁；但 custom 模型不能沦为"CLI 用户专属"——数据面 P0 就位后，插件每个增量都是纯插件侧改动。 |
| D-13 | **本地模型重装数据模型**：注册表记录来源模式（remote|local）与原始 `--assets` 目录（仅提示）；重装 = `model install --model <id> <profile> --assets <dir>`（显式）或原目录仍存在且全部文件命中 pin（隐式）；两者皆不可用 → `asset_source_changed`，**绝不联网兜底**。内部 `AssetDescriptor` 来源窄扩展为 `AssetSource`（Https \| Local，Local 不做 HTTPS 校验），安装传输增加 LocalCopyTransport（同一 staging/哈希/事务管线）。 | 评审 BLOCK-1：内部 `source_url` 无条件 HTTPS + 无本地传输，使"本地导入可重装"在原设计下不可实现；重装来源必须真实存在且可校验，不得伪造 URL 掩盖。 |
| D-14 | **唯一缓存根解析入口**：register/check/model/doctor/scan 全部经同一入口解析 `OCRX_MODEL_CACHE` 覆盖（修复 scan 的 compose 路径不读覆盖值、与 model 管理命令分叉的现状，附录 A-A6）。 | 评审 BLOCK-3：双缓存根使"覆盖根注册、默认根扫描"完全不可见——D-5 的"覆盖同根"必须落到唯一解析入口才成立。 |
| D-15 | **GGUF 后缀规则**：model 与 mmproj 的 `file` 必须以 `.gguf` 结尾，check/register 拒绝（`asset_format_rejected`）。后缀 ≠ 格式证明：伪 GGUF/不支持量化仍在加载期失败。 | 评审 BLOCK-5：消除"非 GGUF 无法表达"与附录 B-03"警告后通过"的矛盾——改为注册期显式拒绝、口径唯一。 |
| D-16 | **绑定身份解析泛化**：registry 的 adapter 实际身份按 **adapter id 白名单 + 冻结版本** 解析（prepare/RegistryVerifier/static_identity 共用同一来源），未知 adapter 严格拒绝；install/verify/remove 的 revision 展示统一读自已解析 manifest，删除 custom 可达的 `unreachable!`。 | 评审 BLOCK-3：现状按 model id 查 adapter 身份会直接拒 custom；revision 展示的内置 match 会让管理命令 panic。 |
| D-17 | **custom 模型对象的 JSON 输出必须经结构化序列化**（serde）或统一 JSON escaping；内置旧分支的输出形态单独冻结（G2）。 | 评审 BLOCK-6：现状非 ovisocr2 分支 `format!` 裸拼接展示字段，用户字符串含引号/反斜杠/换行会产生不可解析 JSON（附录 A-A6）。 |
| D-18 | **显式同意 CLI 通道**：`model install --license-accepted`——单次生效的显式接受位，help/解析/policy 接线/receipt 与 DSH argv 同步（插件仅在本次同意门通过后追加、恰好一次）；**不经环境变量、不持久化**，杜绝暗中扩大授权。内置模型 install 既有接线不变。 | 重审 RBLK-1：现状解析器无接受位、生产 install 硬编码 `true`、DSH argv 无法表达同意（附录 A-A7）——"已同意后成功"必须有真实命令契约，否则非交互 custom 安装只剩"绕过"与"永远失败"两条路。 |
| D-19 | **custom scan 绝不自动取数**：`scan --model <custom>` 缺资产 → 就绪检查失败 → `model_not_installed`（零网络）→ 指引 `model install`（同意门所在）；custom 路径废除现状 `license_accepted: true` 硬编码接线；内置 scan 保持现状自举行为（G2）。 | 重审 RBLK-1：scan 的硬编码 true 是第二条绕过同意门的路径；"就绪检查失败 + 指引安装"与 dsh 自举环语义同构（§13.3-3），不需要 scan 自带安装。 |
| D-20 | **`auto` profile 解析 = 固定词表优先序**：显式 custom 模型的 `auto` 解析为四词表 {compact, balanced, quality, reference} 固定顺序中**首个已声明项**，与 JSON 键序无关；recommend/prepare/static identity 共用同一解析；等价重排不改写有效清单与 revision。 | 重审 RBLK-2：有效清单键排序后"声明序"不复存在，两个顺序来源会使推荐与实跑选择不同档位；固定词表序唯一、免 schema 扩展，且与 D-4 词表同源。 |
| D-21 | **InstallPlan 来源形状模式感知（互斥）**：custom 计划逐资产 `source: {kind: "https", url}` ｜ `{kind: "local", dir, file}`（条件加法，仅 custom）；**`size_bytes` 是既有内置/custom 共用字段**（`plan.rs:19-25`），原位原序列化，不属于本次新增。remote 同意面展示 URL，local 同意面展示实际复制目录 + 零网络声明（B-13/B-13b）。 | 重审 RBLK-3：Local 资产没有 `source_url`，逐资产 URL 必填会逼出伪 URL（重蹈前轮 BLOCK-1）；`size_bytes` 误列新增会让内置 golden 出现两种解释；互斥形状让插件从 `source.kind` 零启发式区分下载与复制。 |
| D-22 | **缓存根统一修复 = G2 显式豁免项**：D-14 的唯一根解析保留，但登记唯一的预期差异——仅当设置 `OCRX_MODEL_CACHE` 且与旧 scan 默认根的就绪状态/路径不同时，内置 scan 按统一根执行（与 main 不同）；其余内置行为不变（G2/V1 措辞同步收窄）。 | 重审 RBLK-4：覆盖根反例下"修正根解析"与"所有内置行为逐字节不变"不可兼得；双根是 bug 不是兼容面——显式豁免 + 范围登记，优于撤回修复。 |
| D-23 | **URL 凭据与重定向治理（含输出面统一脱敏，二轮重审 R2BLK-1）**：① custom 资产 URL **与 `provenance.url`** 一律**拒绝 userinfo/查询/片段**（`url_credentials_rejected` / `url_query_rejected`；provenance 空串语义不变；签名 URL 支持列 P2，OQ6）；② `source_url` 口径 = **声明的初始请求 URL**——传输沿用冻结 `--location`（HTTPS 重定向是 HF resolve→CDN 等合法场景），同意文本披露重定向可能；③ **统一脱敏边界**：重定向后的 effective URL 原值仅存于传输内存态，receipt 留痕的 `effective_url` 一律为**脱敏形态**（`scheme://host/path`——去除 userinfo/query/fragment），不得声称是完整原始 URL；原始 effective URL 不得进入 stdout/stderr、plan、receipt 或日志（重定向目标携带 `X-Amz-Signature` 等签名查询是常态而非例外）。内置 receipt 不变。 | 重审 RBLK-5 + 二轮重审 R2BLK-1：入口校验覆盖不了网络运行时产生的 URL（重定向目标可携带签名查询），也覆盖不了非下载但进 plan/同意面的 provenance；"无凭据可泄"必须由入口拒绝 + 输出面统一脱敏共同成立。 |

## 5. 兼容架构约束（核心）

### 5.1 定义（静态可注册 ≠ 运行兼容，评审 BLOCK-5 修订）

"兼容"拆成两个必须分开陈述的判定，不再使用充要条件表述：

**静态可注册（check/register 期可判定）**——用户清单合法当且仅当：

1. `adapter` ∈ `{ovisocr2, ovisocr3}`（已注册协议 adapter，版本等于注册版本 0.1.0）；
2. runtime 绑定 = 冻结 pin（`llama.cpp` / wrapper 0.1.161 / sys 0.1.161 / upstream `d8123504…`——由 CLI 强制填充，用户不声明，见 D-2）；
3. 资产角色集 = 恰好 `{model, mmproj}` 两个 required 角色（`SUPPORTED_ASSET_ROLES` 现值，`registry.rs:28`）；
4. model 与 mmproj 的 `file` 以 `.gguf` 结尾（D-15）。

**运行兼容（只有运行时才能收敛）**——文件真实为 GGUF、被冻结 pin 的 llama.cpp 接受（量化变体/元数据/损坏）、mmproj 与模型匹配。静态规则**不构成**运行兼容的充分条件：后缀检查不是格式证明，伪 GGUF 与不支持的量化在加载期失败（附录 B-B12）。判定链按 §5.5 分阶段收敛。

拒绝面（修正口径）：AWQ/safetensors 等**非 GGUF 文件**在注册期被后缀规则**显式拒绝**（错误可操作，B-03）；需要新 chat template / 新输出协议 / 新 MTMD 之外网格语义的模型则**无法通过清单语言表达**（清单没有对应字段）。

### 5.2 约束实施点（五层，一处权威定义）

| 层 | 时机 | 机制 |
|---|---|---|
| 注册静态校验 | `model register` / `model check` | 清单 schema + 字段规则（§6.2，含 `.gguf` 后缀与 URL 凭据拒绝）+ 绑定三元组校验（经 `BindingVerifier` 端口；**registry 侧需按 adapter id 解析实际身份**——现状按 model id 查表会拒 custom，D-16） |
| 内容校验 | `model install`（下载/复制后）/ `model verify` / 每次 scan 的就绪检查 | 逐资产 sha256 + 字节数（幂等短路管线复用；本地复制走 LocalCopyTransport，D-13） |
| 绑定复核 | `model verify` / `prepare` / `static_identity` | `check_binding` 硬门（语义复用；身份来源随 D-16 泛化，非"零改动"） |
| 运行时加载 | 每次 scan | 冻结 pin llama.cpp 实际加载——静态规则的最终裁决者（伪 GGUF/不支持量化在此暴露，B-12） |
| 结构防御（P1） | install/verify | GGUF 元数据 arch 串白名单校验（如 `qwen35`；白名单值实现期核实，OQ2），在加载前拦截"清单合法但文件非所属架构"的错配 |

上表是机制视角；用户旅程视角的检测时序与提示规范见 §5.5。

### 5.3 "数据可扩展、代码不可扩展"原则

用户清单是**纯数据**：只描述资产（文件、哈希、字节、URL）与 adapter 归属。清单语言**不携带任何可执行语义**——无脚本、无 hook、无 prompt 覆盖、无生成参数（temperature/max tokens/context/DPI/像素预算）、无网格语义声明。执行语义全部由 adapter id 键控派生（§9）。

这条原则的**准确边界**（评审 BLOCK-7 收窄）：清单不提供脚本、hook 或生成参数执行入口；但 GGUF/mmproj 本身是交给 llama.cpp **原生解析器**处理的不可信二进制输入（进程内加载，v0.1 无沙箱）——哈希固定只证明字节未被替换，不证明文件无恶意解析器触发面。"只安装你信任的来源的权重"是唯一防线，同意文案与 README 必须保留该剩余风险（§11.1、B-13 note）；进程沙箱列为未来边界，不声称风险不存在。

### 5.4 用户如何判断兼容（事前指引）

用户不需要读代码。给出三个可自查信号与一个诚实边界：

**三个自查信号（全部满足才值得尝试注册）：**

1. 权重是 **GGUF 格式**，且**有配套 mmproj 投影器文件**（常名 `mmproj-*.gguf`）——两个文件缺一不可；
2. 模型是 **Ovis 家族**（OvisOCR2 / OvisOCR3 或其同底座微调，即"说 Ovis 协议"的模型）；
3. 来源能提供每个文件的 **sha256**（远程序单），或文件已在本地（走 `--assets` 导入）。

**诚实边界（静态判定做不到、必须言明的）：**

"这份 GGUF 能否被冻结 pin 的 llama.cpp 实际加载"**只有运行时才知道**——转换工具版本、量化变体、元数据差异都可能让一份"看起来对"的清单在加载期失败。因此兼容性判定是**分阶段收敛**的，不是一次性的：

```text
清单静态规则（check/register） → 哈希完整性（install/verify）
→ GGUF arch 结构校验（P1） → smoke 加载验证（P1） → scan 实跑（每次）
```

每个阶段的失败都有专属错误与修复指引（§5.5、§11.2），用户永远不会遇到"不知道卡在哪"的静默失败。

**官方预检入口（P0 新增）：`ocrx model check <manifest.json> [--assets <dir>]`**

零注册副作用的静态预检：执行 §6.2 + §5.1 全部静态可查项，输出逐项判定表——

```text
schema .............. ✓ v1
model id ............ ✓ my-ovis2-finetune
adapter ............. ✓ ovisocr2 (registered)
asset roles ......... ✓ model + mmproj
file format ......... ✓ 2/2 .gguf (suffix only — not a format proof, D-15)
hashes .............. ✓ 2/2 declared
urls ................ ✓ 2/2 https, no credentials
local files ......... ✓ 2/2 found (with --assets)
runtime loadability . ? unknown until install / model smoke
```

这是用户"试之前"的第一个权威答案；最后一行明示静态判定的边界。

### 5.5 检测点与提示时序（用户旅程）

| # | 用户动作 | 检测内容 | 通过时的提示 | 失败时的提示 |
|---|---|---|---|---|
| 0 | （事前）读 README/SKILL 兼容清单 | — | §5.4 三信号自查 | — |
| 1 | `model check` | 清单 schema、id 规则、adapter 白名单、角色集、哈希/URL 完备性；`--assets` 时文件在位 | 逐项判定表（§5.4），末行明示可加载性未知 | §11.2 对应 kind + 三段式指引 |
| 2 | `model register`（远程） | 同 1 全量静态 + 绑定三元组 + 注册表冲突 | 注册摘要（id/adapter/profiles/派生 revision）+ "哈希将在 install 时验证" | 同上，不写任何注册表状态 |
| 3 | `model register --assets`（本地导入） | 同 2 + 锁内文件定位 + **全量实算哈希**（已声明 pin 与实算不符即拒，复制前，D-10） | 摘要明示"哈希已从本地文件固定，此后任何篡改都会被拒绝" | `asset_missing` / `asset_pin_mismatch` + 缺失/不符文件清单与 `--assets` 目录解析结果 |
| 4 | `model install`（远程下载 / 本地重装） | 逐资产 sha256 + 字节数（事务内，失败回滚） | 同意门**逐资产展示实际下载源（模式感知，D-21）**：remote = `source_url`（**声明的初始请求 URL** + 重定向披露，D-23）｜local = 实际复制目录 + 零网络声明（B-13/B-13b）；provenance 仅作自述并列（评审 BLOCK-7）；"内容校验通过；绑定 = 冻结 pin ✓"；receipt 留痕（实际来源/同意/哈希状态；remote 另记**脱敏后** effective URL，D-23③） | `hash_mismatch`（自动回滚）+ 指引核对清单或重新获取权重；local 源问题 → `asset_source_changed`（B-16） |
| 5 | `model verify` | 磁盘重哈希 + 绑定复核 | 逐档位 verify OK | 定位到具体资产文件或绑定字段 |
| 6 | **`scan --model <id>`（每次实跑）** | 资产就绪检查（复用安装幂等短路，**从磁盘重算哈希**——缓存被篡改在此抓获；**custom 缺资产绝不自动取数，D-19**）→ `check_binding` 绑定硬门 → 运行时加载 | 正常扫描；`result.json` 含 `origin=custom` 可审计 | ① 哈希不匹配 → 失败对象指向 `model verify` / 重装；② 加载失败（结构损坏 / 冻结 pin 不支持的量化变体）→ 失败对象 suggestion 指向 `model smoke`（P1）/ 重新转换 / 换量化档；③ custom 资产缺失 → `model_not_installed`（零网络）→ 指引 `model install`（同意门所在），内置模型保持现状自举 |
| 7 | （P1）`model smoke <id>` | 真实加载 + 单图解码 + EOS 检查 | "可加载、可解码"结论（注册后立即可自证） | 加载失败的具体阶段（模型文件 / mmproj / mtmd 初始化 / 解码） |
| 8 | （P1）install/verify 期 GGUF arch 白名单 | GGUF 元数据 arch 串 ∈ adapter 声明白名单 | — | "文件架构与声明 adapter 不符" + 换 adapter 声明 / 重新转换指引 |

**呈现原则（对所有行生效）：**

1. 一切失败走既有失败对象面（schema v1 `{schema_version, code, kind, message, cause, suggestion}`）与冻结退出码——DSH 插件的错误推导链零适配兼容；
2. 每条兼容性错误必须三段式：**哪里失败（字段/文件）→ 违反哪条规则（§5.1/§6.2 条目引用）→ 怎么办（修复路径）**；
3. 通过时的提示同样要明示"尚未检测什么"（注册成功 ≠ 可加载；install 成功 ≠ 输出质量合格——输出质量是权重的责任，见 §11.1 责任边界），不制造虚假安心。

按场景展开的样例消息目录（自说明规范）见附录 B。

## 6. 用户清单规范

### 6.1 文件格式（schema v1，一个模型一个 JSON）

P0 随版本分发**示例清单文件**（含远程与本地两个填空模板），README/SKILL 提供"去哪里取 sha256"（HF 文件行 / `huggingface-cli` / 本地 `sha256sum`）与三信号自查指引（§5.4）——写清单是本流程最大摩擦点，模板即交付物。

```json
{
  "schema_version": 1,
  "model": "my-ovis2-finetune",
  "display_name": "My OvisOCR2 Finetune (v2 corpus)",
  "family": "Ovis",
  "adapter": "ovisocr2",
  "license_id": "apache-2.0",
  "provenance": { "provider": "self-converted", "url": "https://git.example.com/ml/finetune-2" },
  "source_revision": "8a22290a0c42dbcf84739d6d4c2763f877494ae0",
  "projector": {
    "file": "mmproj-F16.gguf",
    "sha256": "7e371704e8f3c88638830e52866dfa88b2fd383155e3a0f9484e4ce037fdd42f",
    "size_bytes": 204987079,
    "source_url": "https://huggingface.co/Abiray/OvisOCR2-GGUF/resolve/8a22290a/mmproj-F16.gguf"
  },
  "profiles": {
    "balanced": {
      "file": "finetune-Q5_K_M.gguf",
      "sha256": "…64 hex…",
      "size_bytes": 577998720,
      "quantization": "Q5_K_M",
      "source_url": "https://git.example.com/ml/finetune-2/releases/download/v2/finetune-Q5_K_M.gguf"
    }
  }
}
```

### 6.2 字段规则

| 字段 | 规则 | 违例错误（§11 拒绝矩阵） |
|---|---|---|
| `schema_version` | 必须 = 1 | `manifest_schema` |
| `model` | 唯一必填标识。字符集 `[a-z0-9-]`，长度 1–32，不得等于内置 id（`ovisocr2`/`ovisocr3`）或保留字 `auto`；注册表内唯一 | `model_id_invalid` / `model_id_conflict` |
| `display_name` / `family` / `quantization`（每 profile） | 非空展示字段；**不参与执行身份与 checkpoint 比较**（沿用 ModelDisplayMeta 报告专用语义） | `manifest_field` |
| `adapter` | 必填；∈ `{ovisocr2, ovisocr3}` | `incompatible_binding` |
| `license_id` | 必填非空（SPDX 建议但不强制解析）；展示于同意门与 receipt | `manifest_field` |
| `provenance` | 必填 `{provider, url}`；url 需 HTTPS 或空串（本地自述可空）；**与 `source_url` 同规则拒绝 userinfo/查询/片段**（D-23①，二轮重审 R2BLK-1——provenance 进 plan/同意面/receipt，是同等的凭据输入通道） | `manifest_field` / `url_credentials_rejected` / `url_query_rejected` |
| `source_revision` | 可选审计字段，自由文本 ≤128 | `manifest_field` |
| `source_url`（远程资产） | HTTPS；**含 userinfo（`user:pass@`）或查询/片段（`?…`/`#…`）一律拒绝**（评审 BLOCK-7/重审 RBLK-5：签名 URL 的 token 常在查询参数，展示面与 receipt 不得存储/透传凭据；签名 URL 支持列 P2，OQ6）；`source_url` 口径 = **声明的初始请求 URL**（传输可经 HTTPS 重定向至最终主机，同意面披露重定向；custom receipt 留痕**脱敏后** effective URL——统一脱敏边界见 D-23③） | `url_credentials_rejected` / `url_query_rejected` |
| `projector`（及各 profile 资产的 `file`） | 必填（两角色硬形状）。单段安全文件名（复用既有路径规则）**且以 `.gguf` 结尾**（D-15）；远程序单 `sha256`/`size_bytes`/`source_url` 必填；本地导入可省略三者（实算回填，D-10） | `asset_missing` / `hash_missing` / `url_not_https` / `asset_format_rejected` |
| `profiles` | 1–4 个；键必须取自 `{compact, balanced, quality, reference}`（D-4）；值规则同上，另加 `quantization` 必填；**JSON 键序无语义**——`auto` 解析按 D-20 固定词表序，等价重排不改写有效清单与 revision（重审 RBLK-2） | `profile_name_invalid` |
| 未知字段 | 拒绝（不允许前向字段，防"带可执行语义"的字段混入） | `manifest_schema` |

### 6.3 内部转换

`model register` 将用户清单展开为 **N 份内部 `ModelManifest` v2**（每 profile 一份；revision 级共享 mmproj 的描述在每份中逐字节一致，与内置 ovisocr2 的既有形状同构——评审非阻断清理，取消原"N+1"表述），`runtime_binding` 由 CLI 按 D-2 强制填充冻结 pin，`source_revision` 使用 D-3 派生 revision。

**DTO 窄扩展（评审 BLOCK-1 修订，取代原"零改动"结论）**：内部 `AssetDescriptor.source_url` 现状无条件要求 HTTPS（`asset.rs` 的 `validate()`）。本需求将其泛化为 `source: AssetSource`——`Https(url)`（远程，校验不变）｜`Local { dir, file }`（本地导入，不做 HTTPS 校验，dir 为注册表记录的来源目录）。安装传输相应增加 `LocalCopyTransport`（同一 staging/哈希/事务管线，仅取数方式不同）。除该字段外 `validate()` 规则全部沿用。

### 6.4 revision 派生（D-3）

**有效规范化清单**（全部资产 pin 落定后键排序、无空白差异——本地模式含实算哈希）→ 完整 SHA-256 → 前 12 hex 为 revision（注册表另存完整哈希作幂等比较，D-3）。缓存布局沿用现状：`<cache_root>/ocrx/models/<model>/<revision>/<profile>/<file>` 与 `<revision>/<mmproj file>`。性质：

- 清单或权重任何变化（哪怕只改 display_name）→ 新 revision → 全量重扫（与 G5 判别一致，宁严勿漏）；
- **JSON 等价重排（含 profiles 键序变化）不改写有效清单与 revision**——顺序不进语义，`auto` 解析用固定词表序（D-20，重审 RBLK-2）；
- 同一有效清单跨机器得到同一路径（可复制的离线部署体验）；同一输入 JSON 指向不同内容文件 = 不同有效清单 = 不同 revision；
- 前 12 hex 与任一既有注册（含其他 id）相同而完整哈希不同 → `revision_collision` 拒绝（概率天文级小；提示修改展示字段改变内容哈希）；
- `--force` 重注册同 id = 新 revision 目录落位；旧 revision 目录成为**显式孤儿**——既有 `model remove` 只解析当前注册的 revision，**不承诺清理孤儿**（评审非阻断清理）；孤儿清理唯一入口 = `unregister --force`（删除该 id 的注册条目与**全部** revision 目录，§7.3）。

## 7. 用户注册表与生命周期

### 7.0 端到端操作流程（用户视角与功能对照）

**路径 A：远程模型**（在 HF 等处找到 Ovis 家族 GGUF 仓库，文件附 sha256）：

```bash
# 0. 自查三信号（§5.4）：GGUF+mmproj 成对？Ovis 家族？能拿到逐文件 sha256？
#    （HF 文件行可复制 sha256；本地文件 sha256sum）

# 1. 写清单：复制模板填空（§6.1；随版本分发示例清单文件）
$ notepad my-ovis2-finetune.json

# 2. 静态预检（零副作用，试错成本为零）
$ ocrx model check my-ovis2-finetune.json
#   → 逐项判定表；违例当场指字段/规则/修法（附录 B）

# 3. 注册（只写注册表，不下载）
$ ocrx model register my-ovis2-finetune.json

# 4. 安装（下载 + 哈希验证 + 同意门）
$ ocrx model install --model my-ovis2-finetune balanced

# 5. 就绪确认
$ ocrx model list                        # model=my-ovis2-finetune origin=custom …
$ ocrx doctor --model my-ovis2-finetune

# 6. 使用（与内置模型完全同构）
$ ocrx scan paper.pdf --model my-ovis2-finetune -o ./out
#   → result.json: model.origin = "custom"

# 7. 不再需要
$ ocrx model remove --model my-ovis2-finetune balanced   # 删文件留注册
$ ocrx model unregister my-ovis2-finetune                # 彻底移除
```

**路径 B：本地权重**（离线/气隙/自转换，三步到位）：

```bash
$ ocrx model check my-model.json --assets ./gguf      # 预检含文件在位
$ ocrx model register my-model.json --assets ./gguf   # 注册 + TOFU 固定 + 复制安装（单事务）
$ ocrx scan sample.pdf --model my-model -o ./smoke    # 首跑自证（P1 后可换 model smoke）
# remove 后重装（本地模型绝不联网兜底）：
$ ocrx model install --model my-model balanced --assets ./gguf
```

**路径 C（P1）：从 HF 仓库半自动生成清单**：`ocrx model register --from-hf <repo> --adapter ovisocr3 --profile quality:<file>` ——文件发现与 sha256 取自 HF API（HTTPS），文件↔档位映射经交互确认后生成草稿清单，再进入 check 流程。列 P1 的原因：映射启发式与交互确认不值得阻塞 v0.1 的手写路径。

**功能支持对照**（现状 = main `223f8da`）：

| 步骤 | 命令/交付物 | 现状 | 本需求 |
|---|---|---|---|
| 自查指引 | README/SKILL 兼容清单 | ✗ | 新增（§5.4） |
| 写清单 | 模板 + 随版本分发的示例清单文件 | ✗ | 新增（§6.1；`--init` 生成器 P2） |
| 静态预检 | `model check` | ✗ | 新增（§5.4） |
| 注册/导入 | `model register [--assets]` | ✗ | 新增（§7.2） |
| 安装 | `model install` | ✓ 仅内置 | 泛化 + 自定义同意门（§7.4/§8） |
| 复验 | `model verify` | ✓ | 泛化（§7.4） |
| 就绪面 | `model list` / `doctor --model` | ✓ | 泛化（§7.4/§10.3） |
| 使用 | `scan --model` | ✓ 白名单拦死 | 解析泛化放行（§10.1） |
| 审计 | `result.json` `origin` 字段 | ✗ | 新增（§9.3） |
| 移除 | `model remove` / `unregister` | ✓ / ✗ | 泛化 / 新增（§7.3） |
| 加载自证 | `model smoke` | ✗ | P1（§14） |
| 清单半自动生成 | `register --from-hf` | ✗ | P1（§14） |

### 7.1 注册表存储（D-5）

```
<cache_root>/ocrx/registry/custom-models/<model-id>.json
```

内容：注册时间、原清单路径、**有效规范化清单全文与其完整 SHA-256**（幂等/冲突比较对象，D-3）、派生 revision、**来源模式（remote|local）与原始 `--assets` 目录**（local 模式的重装提示，D-13）。写入原子（tmp + rename；注册表条目是注册事务的**最后一步**，§7.2），与 install 同族咨询锁（`registry.lock`，PID 记录 + 陈旧持有者回收，复用既有锁语义）。`OCRX_MODEL_CACHE` 经唯一入口解析（D-14），注册表随缓存走。

**损坏降级（评审非阻断清理）**：单条目无法解析/schema 过新时不阻断内置目录——list/scan 跳过该条目并输出 `registry_corrupt` 警告（含文件路径与修复指引：删除该文件或重新注册该模型）；内置模型行为不受影响。

### 7.2 `ocrx model register <manifest.json> [--assets <dir>] [--force]`

注册是**单事务**（评审 BLOCK-2 冻结时序；任一步失败回到操作前状态，不留可见注册条目或可被误用的半套资产）：

1. **静态校验（模式感知）**：schema/字段/后缀/URL 凭据/绑定三元组（§6.2+§5.1 静态项）；按 `--assets` 有无判定远程/本地模式并套用对应字段完备性规则（远程：逐资产 `sha256`/`size_bytes`/`source_url` 必填；本地：三者可省，D-10）→ 失败即拒，零状态。
2. **锁内定位与实算**（本地模式，`--assets`）：注册锁内按 `file` 定位全部源文件（缺失 → `asset_missing`）；**对每个文件始终实算 sha256 与字节数**——已声明 pin 与实算不符 → **复制前**拒绝（`asset_pin_mismatch`，D-10）。
3. **有效清单与 revision**：生成有效规范化清单（全部资产 pin 落定：本地=实算值，远程=声明值）；revision = 其完整 SHA-256 前 12 hex，注册表存完整哈希；前缀碰撞 → `revision_collision` 拒绝（§6.4）。源目录、注册时间、原清单路径**不进哈希输入**。
4. **幂等/冲突**：同 id 且完整哈希一致 → no-op 成功（exit 0，摘要标注 already registered）；同 id 不同 → `model_id_conflict`（需 `--force`）。比较对象是**有效清单**——同一 JSON 指向内容不同的文件 = 不同 revision，绝不错误 no-op。
5. **资产提交**（本地模式）：全部资产 staging（`.part`）→ 逐文件按有效 pin 校验 → 原子改名进缓存布局 → receipt；已存在同名同哈希文件则跳过复制。任一失败 → 回滚已提交文件并清扫 `.part`。
6. **注册表提交（最后一步）**：tmp+rename 写入注册条目（含来源模式与原始目录，D-13）；失败 → 回滚第 5 步资产。远程模式无第 5 步。
7. `--force`：覆盖注册条目（新 revision 落位；旧 revision 成显式孤儿，清理唯一入口 `unregister --force`，§6.4）。

输出注册摘要：id、adapter、profiles、revision、来源模式（remote|local）。

### 7.3 `ocrx model unregister <id> [--force]`

删除注册表条目。仍有已安装文件时拒绝并列出 profile，提示先 `model remove`；`--force` = 删除注册条目 + **该 id 的全部 revision 目录**（含 `--force` 重注册遗留的孤儿 revision，评审非阻断清理）。卸载后 `scan --model <id>` 立即回到"未知模型"错误。

### 7.4 既有命令泛化（对用户模型透明生效）

| 命令 | 行为 |
|---|---|
| `model install --model <id> <profile> [--assets <dir>] [--license-accepted]` | **远程模式**：下载安装，幂等短路、policy 门、磁盘预检、事务锁、staging、哈希校验、回滚、receipt 全部复用，同意门按 D-8/D-18 升级（**逐资产展示实际下载源：remote = `source_url`（声明的初始请求 URL）+ 重定向披露（D-23）**，B-13；非交互需 `--license-accepted`）。**本地模式重装**（评审 BLOCK-1）：显式 `--assets` 优先；未提供时尝试注册表记录的原目录（全部文件命中 pin 才用）；皆不可用 → `asset_source_changed`（指引重新提供 `--assets`），**绝不联网兜底**（D-13）；同意面为实际复制目录 + 零网络声明（B-13b，D-21）。 |
| `model verify --model <id> <profile>` | 内容校验 + 绑定校验（复用 `verify_content` + `BindingVerifier`；绑定身份经 D-16 泛化后对 custom 生效）。 |
| `model remove --model <id> <profile>` | 删除 profile 资产；最后一个 profile 移除时清空 revision 目录；**注册表条目保留**（远程 = 重新下载过同意门即重装；本地 = 按 D-13 提供命中 pin 的源文件重装）。彻底移除用 `unregister`。 |
| `model info --model <id>` | 展示注册元数据 + 安装状态；追加 `origin=custom adapter=<a> revision=<r>` 行。 |
| `model recommend --model <id>` | 列出声明 profile 及字节数；`auto` 解析 = **四词表固定优先序 {compact, balanced, quality, reference} 中首个已声明项**（D-20，与 JSON 键序无关——有效清单键排序后"声明序"不存在，重审 RBLK-2；recommend/prepare/static identity 共用同一解析）；<6 GiB 地板错误不变。**注意**：内存阶梯阈值按 0.8B 档位标定，对体量差异大的用户模型仅供参考，输出中明示"estimates assume the adapter's builtin size class"。 |
| `model list` | 追加行 `model=<id> origin=custom adapter=<a>`（D-11）；无注册时逐字节不变。 |

### 7.5 脚本与自动化（立场：给体验，不给脚本）

**不交付受支持的用户侧脚本**，理由：

1. 脚本的最大价值已被设计吸收——本地导入路径（`--assets`）自动计算并固定哈希（TOFU），用户全程无需手动算 sha256；
2. 剩余价值（远程取哈希、生成清单骨架）与 `--from-hf`（P1）/ `--init`（P2）是同一件事，脚本先行 = 同一启发式两处维护，违反"一处权威定义"纪律（check/register 共用校验的同款原则）；
3. 独立脚本是跨平台维护面（PowerShell/bash 双版本、随 schema 演进同步），收益不抵成本。

**P0 交付"脚本友好"三件套（替代方案）**：

| 交付物 | 内容 |
|---|---|
| 模板清单 ×2 | 远程/本地填空模板（§6.1），字段即文档 |
| README 速查块 | 各 OS 哈希一行命令（Windows `Get-FileHash` / macOS `shasum -a 256` / HF 文件行复制）+ §7.0 两条路径标注为**可复制脚本块**（示例即文档，不承诺维护） |
| 机器可读钩子 | `model check` / `model register` 支持 `--report json`（与 doctor/recommend/install 既有面同款）：check 输出逐项判定数组 + 总体 verdict，register 输出注册摘要——CI 与用户脚本据此自建循环 |

**批量注册示例（进 README，依赖 §7.2 幂等语义）**：

```bash
for m in models/*.json; do ocrx model register "$m"; done   # 幂等，可放心重跑
```

## 8. 安装、校验与同意门

- 安装链路结构改动收敛为两处（评审 BLOCK-1）：`AssetSource`（Https|Local）与 `LocalCopyTransport`；入口仍是 `install_with_report`，staging/哈希/事务/回滚/receipt 管线全部复用。
- **同意门（D-8/D-18）**：用户模型安装时，交互式展示——模型 id、adapter、**逐资产实际下载源（模式感知，D-21）**：remote = `source_url`（**声明的初始请求 URL**，同意文本披露可能经 HTTPS 重定向至最终主机、**脱敏后** effective URL 入 receipt，D-23③）｜local = 实际复制目录与文件名 + 零网络声明（B-13/B-13b）；provenance 仅作 "declared, NOT verified" 自述并列展示（评审 BLOCK-7）；逐文件字节数与总量、license_id（NOT verified）、哈希状态（声明固定/TOFU 固定）、原生解析剩余风险提示（B-13 note）——确认后继续；`--non-interactive` 必须搭配**显式 CLI 接受参数 `--license-accepted`（单次生效，D-18；现状生产 install 硬编码 `license_accepted: true` 的接线对 custom 改为"显式接受位 ‖ 交互确认"，内置不变，附录 A-A7）**，否则 `LicenseRequired`（exit 4）——接受位不经环境变量、不持久化，插件仅在本次同意门通过后追加且恰好一次。receipt 记录同意事实、实际来源（remote：初始 URL + **脱敏后 effective URL**（`scheme://host/path`）｜local：目录）——入口校验拒绝 userinfo/查询/片段（含 `provenance.url`，D-23①），**运行时产生的 effective URL 按统一脱敏边界落盘：原始值仅传输内存态，不进任何输出/日志（D-23③）**。
- 远程下载沿用 `CurlTransport` 冻结参数（HTTPS-only、重试上限、无续传）。

## 9. 执行语义（adapter 键控派生，D-6）

### 9.1 派生表

附录 A 表 A-2 的五处 model-id match 改为 adapter-id 键控：

| 执行语义 | 键控源 | 用户模型效果 |
|---|---|---|
| 协议 adapter 实例 | `adapter_binding.adapter`（`service.rs:297` 现已按此 match，语义不变） | ovisocr2/ovisocr3 adapter 原样复用 |
| prompt pack（含 checkpoint 身份 triplet） | adapter id | 复用 adapter 的冻结 pack；`pack_for` 的 panic 面收敛为"adapter 未注册"（内部接线 bug） |
| 退化阶梯（`state.rs` `ladder_for_model`） | adapter id | ovisocr3 → 采样优先阶梯；ovisocr2 → 冻结阶梯 |
| 批深地板（`service.rs` `batch_depth_floor_for`） | adapter id | ovisocr3 → 串行窗 1；ovisocr2 → 无地板 |
| image tokens 默认（`main.rs` `default_max_image_tokens`） | adapter id | ovisocr3 → 2048；ovisocr2 → 1024 |

生成参数契约（temperature 0、max output 16384、context 20480、DPI/像素预算、贪心、thinking 关闭）维持冻结，用户不可覆盖。

**同族泛化点（评审 BLOCK-3 补入本节；与 D-6 同一"按 adapter id / 与 model id 解耦"原则，证据见附录 A-A6）**：绑定身份解析（`registry.rs` 的 adapter 身份查表及 `prepare`/`static_identity`/`RegistryVerifier` 同源路径）改为按 adapter id 白名单 + 冻结版本解析（D-16）；install/verify/remove 的 revision 展示统一读自已解析 manifest（D-16）；register/check/model/doctor/scan 共用唯一缓存根解析入口（D-14）。这三处不改变任何执行语义取值，但缺任一处，custom 模型就会在 verify/prepare 被拒、管理命令 panic 或在覆盖缓存根下不可见——与上表五处共同构成 §14 P0 的完整泛化清单。

### 9.2 执行身份与 checkpoint

结构化身份已含 model/profile/逐资产 sha/runtime/adapter/代次——用户模型天然获得完整隔离：

- 换用户模型（或用户模型 ↔ 内置）= 全量重扫；
- 同 id 重注册（清单变化 → revision 变化 → 资产身份变化）= 全量重扫；
- 换 profile = 全量重扫；
- display 字段变化不触发重处理（既有 ModelDisplayMeta 排除语义，清单改 display_name 的场景走 revision 变化路径，宁严勿漏——两语义叠加时以"重处理"为准）。

G5 判别测试双向钉死（用户→内置、内置→用户、同权重不同 id）。

### 9.3 `result.json`（D-9/D-17）

模型对象在 origin=custom 时追加字段：`"origin": "custom"`。内置模型扫描的 result.json 逐字节不变。诊断/receipt 侧同规则登记来源，满足审计（§11）。

**序列化安全（评审 BLOCK-6）**：custom 模型对象必须经结构化 JSON 序列化（serde）或对全部用户字符串（display_name/family/quantization）统一 JSON escaping——现状非 ovisocr2 分支用 `format!` 裸拼接（附录 A-A6），双引号/反斜杠/换行/控制字符会产生不可解析 JSON 甚至注入额外键。内置旧分支的输出形态单独冻结（G2）；custom 分支不得裸拼接。

## 10. CLI 命令面变更

### 10.1 解析泛化

- `--model` 的值通过**语法校验**（§6.2 id 规则）后放行，不再以 `SUPPORTED_MODELS` 拒绝；目录解析改为分层目录（内置 ⊕ 用户注册表），未命中时输出可操作错误：`unknown model 'x' — builtin: ovisocr2, ovisocr3; custom: (none registered); see "ocrx model register --help"`。
- `SUPPORTED_MODELS` 常量保留（帮助文本/诊断用），不再是解析门。
- **唯一缓存根解析（D-14）**：register/check/model/doctor/scan 全部经同一入口解析 `OCRX_MODEL_CACHE` 覆盖——修复现状 scan 的 compose 路径不读覆盖值、与 model 管理命令分叉的问题（附录 A-A6），否则"覆盖根注册、默认根扫描"使 custom 模型完全不可见。
- `model` 子命令族新增 `register` / `unregister` / `check`（零副作用静态预检，§5.4）；`install` 增加 `--assets`（本地重装，D-13）与 **`--license-accepted`（custom 非交互安装的显式接受位，D-18**——help/解析/policy 接线/receipt 同步，DSH argv 对应扩展；现状生产 install 硬编码 `license_accepted: true` 的接线对 custom 改为"显式接受位 ‖ 交互确认"，内置不变，附录 A-A7）；`check` / `register` 支持 `--report json`（脚本钩子，§7.5）；`scan --model <用户模型>` 全链路支持，**custom 缺资产绝不自动取数（D-19**——现状 scan 硬编码 `license_accepted: true` 是第二条绕过同意门的路径，附录 A-A7**）**。
- install/verify/remove 的 revision 展示统一读自已解析 manifest 的 `source_revision`，删除 custom 可达的 `unreachable!`（D-16，附录 A-A6）。

### 10.2 默认与推荐（D-7）

- `DEFAULT_MODEL = ovisocr3` 与内存三段表（<6 报错 / 6–8 → ovisocr2 balanced / ≥8 → ovisocr3 quality）不变；隐式默认与 `auto` 永不解析到用户模型。
- 显式 `--model <用户模型>` 在任何内存档冻结不回退（装不上给清晰错误）——D-50 作用域的自然延伸。

### 10.3 doctor

- 无参 `doctor` 输出逐字节不变（缺省模型就绪度语义）。
- `doctor --model <用户模型>` 输出该模型面：installed profiles、origin=custom、adapter、派生 revision、image_token_limit（按 adapter 默认）。无用户模型注册时 `doctor --model` 非内置 id 的错误信息同步分层目录化（§10.1）。

### 10.4 退出码（OQ4）

沿用既有分配：usage=2、输入/输出=3/5、模型族错误（license/lock/hash/transport/绑定/清单校验）=4、remove=9。`register`/`unregister` 失败归入 4 族（清单/绑定/冲突）与 5 族（注册表 IO）。

## 11. 安全与信任模型

### 11.1 威胁与对策

| 威胁 | 对策 |
|---|---|
| 篡改的远端权重 | 逐资产 sha256 强制声明 + 下载后校验（哈希不匹配即拒，事务回滚） |
| 篡改的本地权重 | TOFU 固定后的每次 `verify`/加载路径复检（verify 显式、install 幂等短路复检） |
| 非加密通道下载 | HTTPS-only（清单校验 + transport 双层拒绝） |
| 无哈希的"信任我"下载 | 远程序单缺 sha256 一律拒绝（D-10，无折中） |
| 清单携带可执行语义（脚本/hook/参数覆盖） | 清单语言纯数据（§5.3）+ 未知字段拒绝（§6.2） |
| 需要新代码的模型混入 | 绑定三元组白名单（§5.1）——清单语言无法表达 |
| 恶意 GGUF/mmproj 触发原生解析器缺陷（llama.cpp 进程内加载，v0.1 无沙箱） | **不可消除的剩余风险，如实呈现**（评审 BLOCK-7）：哈希固定只证明字节未被替换，不证明内容无害；同意文案与 README 明示"只安装你信任的来源的权重"（B-13 note）；进程沙箱列为未来边界，不声称风险不存在 |
| URL 携带凭据（userinfo 或查询/片段中的 token/签名）进入展示/receipt——含 `provenance.url` 通道 | 校验期拒绝（`url_credentials_rejected` / `url_query_rejected`，§6.2，D-23①——资产 URL 与 provenance 同规则），展示面无凭据可泄 |
| 重定向目标 URL 携带签名查询（如 `X-Amz-Signature`）进入 receipt/日志 | 统一脱敏边界（D-23③）：原始 effective URL 仅传输内存态，receipt 只留 `scheme://host/path` 脱敏形态，不进 stdout/stderr/plan/日志 |
| 跨主机 HTTPS 重定向使实际取数主机 ≠ 同意时展示主机 | 同意文本披露重定向可能；custom receipt 条件加法留痕**脱敏后** effective URL（D-23③）；传输冻结参数不因 custom 改变（内置 receipt 不变） |
| 未知许可证的责任转嫁 | D-8 显式同意门 + receipt 留痕；文档明示"用户模型的许可证合规、来源与质量责任在用户" |
| 缓存目录名注入/路径逃逸 | 文件名单段安全路径规则（复用既有校验）；revision 为 12 hex 派生值，非用户文本 |

### 11.2 拒绝矩阵（错误族；完整样例消息见附录 B）

| 场景 | 错误 kind | 退出码 | message 骨架（含 suggestion） |
|---|---|---|---|
| adapter 白名单外 | `incompatible_binding` | 4 | 列出合法 adapter 与"新架构接入属产品立项"指引 |
| id 等于内置/保留字、字符集违例 | `model_id_invalid` / `model_id_conflict` | 4 | 给出 id 规则 |
| profile 名词表外 | `profile_name_invalid` | 4 | 列出四词表 |
| 远程资产缺 sha256/size | `hash_missing` | 4 | 指引本地导入路径（--assets）或补齐 pin |
| source_url 非 HTTPS | `url_not_https` | 4 | — |
| 本地资产文件缺失 | `asset_missing` | 4 | 列出缺失文件与 --assets 目录解析结果 |
| 清单 schema/未知字段 | `manifest_schema` | 4 | 指出首个违例字段 |
| 注册表 id 已存在（无 --force） | `model_id_conflict` | 4 | 列出既有条目与 --force 语义 |
| 下载哈希不匹配 | `hash_mismatch`（复用） | 4 | — |
| 本地资产声明 pin 与实算不符 | `asset_pin_mismatch` | 4 | 附录 B-B15（复制前拒绝） |
| model/mmproj 文件非 `.gguf` 后缀 | `asset_format_rejected` | 4 | 附录 B-B03（注册期显式拒绝，D-15） |
| source_url 含 userinfo 凭据 | `url_credentials_rejected` | 4 | — |
| source_url 含查询/片段（签名 token 等） | `url_query_rejected` | 4 | 附录 B-B06b（签名 URL 支持 P2 评估，OQ6） |
| custom scan 缺资产（绝不自动取数） | `model_not_installed` | 4 | 指引 `model install`（同意门所在，D-19）；内置 scan 保持现状自举 |
| 派生 revision 前缀碰撞 | `revision_collision` | 4 | 附录 B-B17 |
| 本地重装源缺失/变化 | `asset_source_changed` | 4 | 附录 B-B16（绝不联网兜底） |
| 非交互未接受许可证 | `license_required`（复用） | 4 | 指引接受位 |
| 角色集不完整（缺 mmproj 等） | `asset_role_missing` | 4 | 附录 B-B02 |
| scan 期未知模型 id | `unknown_model` | 4 | 附录 B-B10 |
| scan 期运行时加载失败 | `runtime_load_failed` | 4 | 附录 B-B12 |
| 注册表 IO 失败 | `registry_io` | 5 | — |
| 注册表单条目损坏（list/scan 降级路径） | `registry_corrupt`（**警告**，跳过该条目，不阻断内置目录） | 正常退出 | §7.1 损坏降级 |

## 12. 测试与验收门

| 门 | 口径 | 证据形式 |
|---|---|---|
| **V1 内置字节不变（一项显式豁免）** | main 现有全部 golden（model list/info/doctor 无参、内置 scan 的 result/checkpoint/文本、退出码、**内置 recommend/install 的 InstallPlan JSON——零新键断言，评审 BLOCK-4**）在零注册环境下逐字节一致；**唯一豁免（D-22，重审 RBLK-4）**：设置 `OCRX_MODEL_CACHE` 且与旧 scan 默认根就绪状态/路径不同时，内置 scan 按统一根执行——该场景不要求与 main 逐字节相同 | 既有测试套件全绿 + 新增"空注册表"判别 + 内置 plan JSON golden + 豁免场景的统一根语义判别 |
| **V2 注册闭环** | 远程（FakeTransport 伪资产）与本地导入两条路径：register → install/verify → scan --model → result.json 含 origin=custom；**本地路径全链路零网络请求**（断言无 transport 调用）；remove 后按 D-13 两条重装路径（显式 `--assets` / 原目录命中 pin）+ 源缺失/变化 → `asset_source_changed`；**非默认 `OCRX_MODEL_CACHE` 下 register → install/verify → scan 全链路**（D-14 判别；同环境内置输出**按 D-22 豁免口径验证**：统一根语义生效、同根同磁盘状态下内置 golden 不变，不要求与 main 双根行为逐字节相同——重审 RBLK-4）；custom 模型展示字段含双引号/反斜杠/控制字符/非 ASCII 时 result.json 可解析、值逐字往返（D-17）；custom install/verify/remove 子进程回归（D-16 的 `unreachable!` 消除） | 单测 + 集成测试 + 子进程 golden；**真实权重冒烟**（`OCRX_E2E_MODEL` 门控）：将内置 ovisocr2 权重以独立 id 本地注册，端到端扫描一页真实 PDF（零新权重即可验证全链路） |
| **V3 拒绝矩阵** | §11.2 每行至少一个判别用例（含错误 kind/退出码/message 关键段）；`model check` 与 `register` 共用同一校验实现与同一矩阵（无第二套判定逻辑）；`check --report json` 的逐项判定 + verdict 形态入 golden；**注册期拒绝类违例（B-03 等）check verdict=fail、退出码 4 且零副作用**——注册表与缓存目录零写入断言（评审 BLOCK-5）；register 幂等/冲突二态判别（§7.2-3） | 表驱动测试 + JSON golden |
| **V4 checkpoint 隔离与注册事务** | 用户↔内置、同 id 改清单、换 profile 三向均触发全量重扫；同清单同 profile 续扫正常复用；**同一输入 JSON 分别指向内容 A/B 文件 → 不同 revision、绝不错误 no-op 或共享缓存**（评审 BLOCK-2）；**已声明错误 pin → 复制前拒绝且缓存零写入**（`asset_pin_mismatch` 的时序判别，§7.2-2，评审 BLOCK-2）；**第二资产失败 → 注册表与第一资产均回到操作前状态**（事务回滚判别，§7.2）；**`--force` A→B 重注册后 `unregister --force` 删除该 id 全部 revision 目录（含孤儿）**（清理判别，§6.4/§7.3，评审非阻断清理） | 判别测试（沿用 ovisocr3 计划 C14 模式）+ 事务回滚用例 |
| **V5 同意与安全** | 非交互未接受 → `LicenseRequired` 且零网络；**同意后带 `--license-accepted` → 安装成功（"已接受后成功"命令契约，D-18，重审 RBLK-1）**；**custom `scan --non-interactive` 缺资产 → `model_not_installed` 且零网络（D-19；内置 scan 现状自举不变）**；http URL → 拒；远程序单缺哈希 → 拒；清单含未知字段 → 拒；**URL 凭据三通道判别（D-23，重审 RBLK-5 + 二轮重审 R2BLK-1）**：① 资产 URL 或 `provenance.url` 带 userinfo/查询/片段 → 拒绝，secret 不出现于 stdout/stderr/plan/receipt/日志（错误面按 B.0 凭据例外只回显字段名 + 文件名 + 脱敏 URL）；② **初始 URL 无查询但跨主机 302 至带签名查询的 CDN URL → 安装成功、receipt `effective_url` 为脱敏形态（host/path）、secret 不出现于任何输出、同意前零下载**；③ local 计划不含伪 URL、安装零网络、复制目录可审计（D-21，重审 RBLK-3）；receipt 含同意与来源留痕；**provenance 主机 ≠ 资产 source_url 主机时，同意文本仍完整暴露逐资产实际源、同意前零下载**（评审 BLOCK-7，§13.4；端到端子进程判别，不以类型检查/fake 单测替代） | 单测 + 子进程判别 |
| **V6 执行语义派生** | adapter=ovisocr3 的用户模型：image tokens 2048、串行窗 1、ovis3 阶梯、prompt pack = ovis3 pack；adapter=ovisocr2 对称断言；身份断言含派生 revision 与逐资产 sha；**逆序/乱序书写 profiles 的清单**：check/register 后 recommend、prepare、static identity 的 `auto` 解析得到同一 profile（D-20 固定词表序，重审 RBLK-2），且等价重排不改写有效清单与 revision | 单测 + golden |
| **V7 doctor/list 面** | 空注册逐字节不变；注册后 list 追加行、doctor --model 新面（创建即冻结 golden）；**注册表单条目损坏时内置目录不受阻断**（跳过 + `registry_corrupt` 警告） | golden + 损坏注入用例 |
| **V8 确定性**（推荐） | 沿用 30 页金集双跑逐字节一致模式，对用户模型面执行一轮 | 双跑 diff |
| **V9 插件数据面** | InstallPlan 条件加法字段（origin/license_id/provenance_url/**逐资产来源 + sha256**——来源为模式感知互斥形状 `source: {kind:"https", url}` ｜ `{kind:"local", dir, file}`，D-21；**`size_bytes` 为既有共用字段、非本次新增**）对 custom 模型必填且入 golden，**内置计划零新键**（与 V1 成对判别，评审 BLOCK-4；重审 RBLK-3：**冻结内置 / custom-remote / custom-local 三形态 golden**）；插件侧漏斗冒烟归属 P1-b 完成判定（§13.6） | plan JSON golden（内置/custom-remote/custom-local 三形态）+ 插件侧测试（P1-b） |

架构检查（`validate-architecture-boundaries.py`）新增断言：用户注册表解析只发生在 `ocrx-models`（目录层），`ocrx-inference`/`ocrx-scan` 对用户模型无感知（它们只看 manifest v2 与 adapter id）。

## 13. DSH 插件用户的支持方案（D-12）

### 13.1 现状约束（插件侧事实）

- 工具/参数 schema 的 `model` 枚举硬编码 `['ovisocr2','ovisocr3']`、`profile` 枚举四词表（`plugins/ocrx-dsh/src/tools/model.ts:28-37`、`argv/model.ts`，scan/doctor/model 族同源）——custom id 无法作为参数传入。
- `ocrx_model_install` 是插件唯一下载入口，自带同意门（体积/目录来自 plan JSON，数据驱动）；`ocrx_scan` 恒禁下载（offline + non-interactive），模型缺失 → 结构化失败 → 就绪度推导 → 安装自举环（dsh 需求 §2.2.3）。
- 插件是独立 npm 发布火车，有自己的门禁与回归面。

### 13.2 DSH 用户目标旅程（对话内闭环，零终端）

```text
用户："帮我接入我微调的模型 my-org/ovis-ft"（或给出本地权重路径）
 ① Agent 经 Skill（清单模板 + 三信号指引 + 本旅程写入 SKILL.md）收集：
    adapter 归属、文件↔档位映射、sha256 来源（HF API/文件行/本地）
  ② Agent 构造清单 → ocrx_model_register 工具（manifest 内容为参数；
    --assets 透传本地目录）——远程注册仅元数据；本地注册执行显式复制安装
    （重审非阻断清理）；二者均零网络下载，不设同意门
  ③ ocrx_model_install（model=my-org-ovis-ft）→ 插件同意门展示：
    **逐资产实际下载源（模式感知）**——remote：source_url（声明的初始请求 URL，
    D-23）｜local：实际复制目录 + 零网络（D-21）；license "declared, NOT verified"、
    provenance 自述（并列、非信任依据）、体积、哈希固定状态（= 附录 B-B13/B-13b 同款事实）
    → 用户同意 → argv 追加 --license-accepted 直通 CLI
    （同意前不含该位、同意后恰好一次，D-18）
 ④ ocrx_scan（model=my-org-ovis-ft）恒禁下载不变；失败走附录 B kind
    → 插件映射为结构化指引 → agent 自修复（改清单 → 重注册 → 重装）
 ⑤ 面向人的可见性（list/doctor）与 CLI 同构
```

### 13.3 agent-in-the-middle 的信任设计

清单由 **agent 构造**——哈希与 URL 是 agent 可任意指定的，这是 CLI 交互流不存在的新威胁面：

1. **同意门是最后防线，人是唯一信任锚**：同意文本必须完整透传 plan 携带的**逐资产实际下载源**（模式感知：remote = `source_url`，**声明的初始请求 URL**，披露可能重定向、**脱敏后** effective URL 入 receipt（D-23③）｜local = 实际复制目录 + 零网络，D-21）、provenance（declared, NOT verified）、license 声明状态与体积——这是终端外用户唯一能审计的时机（与 CLI 侧 B-13/B-13b 同款事实，评审 BLOCK-7/重审 RBLK-3/5）；
2. **注册与安装分离**：注册零下载零同意；一切下载仍只发生在 `ocrx_model_install` 同意门之后——"静默下载在架构上不可能发生"的铁律对 custom 模型原样成立；
3. **自举环天然扩展**：`ocrx_scan` 对 custom 已注册未安装 → `model_not_installed`（零网络，D-19）→ 就绪度推导 → 安装工具 + 同意门；未注册 → `unknown_model`（附 registered 清单）。CLI 侧 custom scan 同款绝不自动取数（D-19），内置模型自举行为不变。

### 13.4 CLI 侧为插件准备的数据面（P0 交付，插件侧零启发式）

- **InstallPlan（schema v1，条件加法，D-9/D-21）**：custom 计划增补 `origin`、`license_id`、`provenance_url` 与**逐资产来源 + `sha256`**——来源为**模式感知互斥形状**：`source: {kind: "https", url}` ｜ `source: {kind: "local", dir, file}`（全部 `skip_serializing_if`，仅 custom 输出；**`size_bytes` 为既有内置/custom 共用字段、原位原序列化，非本次新增**，重审 RBLK-3）——**内置计划零新键、字节不变**（与 G2/V1 成对成立，评审 BLOCK-4）。插件同意文本生成与 license_accepted 旗标决策直接取自 plan 的 `source.kind`（HTTPS 下载 vs 本地复制，零启发式），不解析 `model list` 文本、不猜模型类型；
- **实际下载源进同意面（评审 BLOCK-7）**：CLI 与插件的同意文本**逐资产展示实际下载源（模式感知，D-21）**——remote = `source_url`（**声明的初始请求 URL**；provenance 是 agent 自述字段，不是下载来源，二者主机可以不同）｜local = 实际复制目录 + 零网络声明；判别测试：provenance 主机 ≠ 资产主机时，同意文本仍完整暴露实际源；同意前零下载；
- **凭据与重定向策略（D-23，重审 RBLK-5 + 二轮重审 R2BLK-1）**：含 userinfo 或查询/片段的 URL（**含 `provenance.url`**）在校验期拒绝（§6.2，D-23①）；传输沿用冻结 `--location`（HTTPS 重定向合法场景：HF resolve → CDN），同意文本披露重定向可能；**重定向目标常携带签名查询**——原始 effective URL 仅传输内存态，custom receipt 条件加法留痕**脱敏形态**（`scheme://host/path`，内置 receipt 不变），plan/同意/错误面同规则，凭据不进任何输出/日志（D-23③）；
- **失败对象 kind 扩展**（§11.2）天然机器可读——插件错误映射表按 kind 增补条目即可（incompatible_binding/hash_missing/unknown_model/asset_role_missing/asset_pin_mismatch 等）。

### 13.5 分期（三增量，各自独立发版）

| 增量 | 内容 | 效果 |
|---|---|---|
| CLI P0（本需求） | §13.4 数据面 | 插件后续每个增量都是纯插件侧改动 |
| 插件 P1-a（最小放行，可紧随 CLI P0） | `model` 参数从闭枚举放宽为 pattern（内置枚举保留 + 自由 id；CLI 侧校验兜底，`unknown_model` 带 registered 清单，agent 可自愈） | **已注册模型立即可被 scan/doctor/model 工具选用**（注册仍走 CLI） |
| 插件 P1-b（完整闭环） | `ocrx_model_register` 工具（manifest 内容参数 + `--assets` 透传）、SKILL.md 模板与旅程更新、同意门 custom 增强（实际下载源 local/remote 两形态 + license/provenance 展示 + 原生解析风险，§13.6）、**`--license-accepted` argv 通道（同意前不含、同意后恰好一次，D-18）**、新 kind 错误映射、离线安置指引去硬编码 | 对话内全旅程，零终端 |
| P1-c（加速器，CLI 侧） | `register --from-hf`（§7.0 路径 C） | agent 从"写清单"降为"确认文件↔档位映射" |

明确不做：插件内嵌清单编辑器/Web UI（P2 之外）。

### 13.6 验收（插件侧，归属 P1-b 完成判定）

fake binary 测试链对 custom 模型走通 register → consent → install → scan 全漏斗；同意文本含**逐资产实际下载源（local/remote 两形态）**、provenance URL、license 声明状态与原生解析剩余风险提示（数据来自 plan 增补字段，重审非阻断清理）；**argv 断言：同意前不含 `--license-accepted`、同意后恰好包含一次（D-18，重审 RBLK-1）**；`ocrx_scan` 对 custom 缺失模型保持恒禁下载（负向断言，D-19）；新 kind 错误映射表条目齐全。

## 14. 分期

| 期 | 内容 |
|---|---|
| **P0（本需求主体）** | §5–§12：清单 schema、注册表与单事务 register（含幂等语义与 `--report json` 脚本钩子，§7.5）、`model check`/unregister、分层目录、五处 adapter 键控泛化 + **评审补充四处泛化**（D-13 AssetSource/LocalCopyTransport、D-14 唯一缓存根（G2 显式豁免登记，D-22）、D-16 绑定身份按 adapter id 解析与 `unreachable!` 消除、D-17 custom JSON 结构化序列化）、**重审修订**（D-18 `--license-accepted` 显式接受通道、D-19 custom scan 零自动取数、D-20 auto 固定词表序、D-21 InstallPlan 来源互斥形状、D-23 URL 查询/片段拒绝与重定向披露 + effective URL 留痕）**及二轮重审修订**（D-23 扩充：provenance.url 同规则拒绝、输出面统一脱敏边界、B.0 凭据例外）、同意门（模式感知实际下载源展示）、条件加法 origin 字段（D-9）、GGUF 后缀与 URL 凭据校验（D-15）、检测/提示时序（§5.5）、端到端操作流程文档与示例清单模板（§7.0/§6.1/§7.5）、全部验收门。 |
| **P1** | ① GGUF arch 串结构校验（OQ2）；② `ocrx model smoke <id>`：加载 + 单图解码 + EOS 检查（复用真实 fixture，加载失败类问题前置到注册后立即可见）；③ DSH 插件三增量接入（§13.5：P1-a 参数放行 → P1-b register 工具+同意增强+错误映射 → P1-c `--from-hf` 加速器）；④ `register --from-url <清单 URL>`（清单本身 HTTPS 拉取，哈希入注册表）；⑤ 清单级 `min_memory_gb` 声明（体量差异大的用户模型的推荐精度）。 |
| **P2** | ① 自由 profile 词表（OQ3）；② `model use` 持久默认（独立产品决策）；③ `model register --init` 清单模板生成；④ 注册表独立于缓存的多机/企业分发（OQ1）；⑤ 社区清单库（致谢/评分/质量对照）。 |

## 15. 开放问题

| ID | 问题 | 当前倾向 |
|---|---|---|
| OQ1 | 注册表是否应独立于 `OCRX_MODEL_CACHE`（多机同步、企业只读分发） | v0.1 随缓存（D-5）；企业分发场景 P2 连同只读注册表评估 |
| OQ2 | GGUF arch 白名单的权威值与取值途径（llama-cpp-2 metadata API） | 实现期以两个内置模型的实际 metadata 冻结白名单；校验失败给"文件与声明 adapter 不符"错误 |
| OQ3 | 四词表约束是否过早收紧（用户微调常见自定义档名） | 维持 D-4（CLI/插件/推荐三处词汇耦合）；P2 连同 CLI 解析泛化一起放宽 |
| OQ4 | register 失败退出码是否需要独立码位 | 倾向复用 4/5 族（§10.4），避免码位膨胀破坏退出码冻结面 |
| OQ5 | 同 id 重注册默认拒绝 + `--force` 覆盖是否最优 | 维持（覆盖即新 revision；旧 revision 孤儿显式登记，清理唯一入口 = `unregister --force` 删除全部 revision，§6.4/§7.3）；若实践中高频可加 `--migrate` |
| OQ6 | 带查询凭据的签名 URL（内部镜像/预签名直链）是否支持 | v0.1 一律拒绝（D-23）；P2 连同"传输内存态原 URL + plan/同意/receipt 统一脱敏（隐藏全部查询值）、原 URL 不落盘不进日志"评估 |

## 16. 附录 A：现状代码事实清单（2026-11-28，main `223f8da`）

### A-1 模型目录与注册（编译期冻结点）

| 事实 | 位置 |
|---|---|
| 目录仅编译内置清单，无动态注册/目录扫描/插件装载 | `src/ocrx-models/src/catalog.rs:1-9`（模块注释）；`list()` 硬编码两模型 |
| `manifest(model, profile)` 按 id match，未知 → `UnsupportedModel` | `src/ocrx-models/src/catalog.rs:67-77` |
| 内置冻结表：ovisocr2（rev `8a22290a…`，4 profile）/ ovisocr3（rev `7be644a3…`，quality 单档） | `src/ocrx-models/src/builtin/ovisocr2.rs`、`builtin/ovisocr3.rs` |
| 绑定注册表按 model id match，未知 → `IncompatibleBinding` | `src/ocrx-inference/src/registry.rs:70-84` |
| `SUPPORTED_ASSET_ROLES = ["model", "mmproj"]` | `src/ocrx-inference/src/registry.rs:28` |
| 绑定硬门：runtime id/wrapper/sys/upstream/adapter/version 逐项严格比较 | `src/ocrx-inference/src/binding.rs:19-49` |
| manifest v2 DTO（model id 与 adapter id 分离）与 `validate()`（sha256/HTTPS/路径/角色） | `src/ocrx-inference-api/src/asset.rs` |
| CLI 解析期白名单：`SUPPORTED_MODELS`（`main.rs:43`）、`DEFAULT_MODEL = "ovisocr3"`（`main.rs:39`）、未知 id 解析即拒（`main.rs:228`/`976`/`1036`） | `src/ocrx-cli/src/main.rs` |
| profile 位置参数冻结四词表 | `src/ocrx-cli/src/main.rs`（`parse_model_command` 一带） |
| 隐式默认内存三段表（<6 报错 / 6–8 → ovisocr2 balanced / ≥8 → ovisocr3 quality）；显式 `--model` 冻结不回退 | `src/ocrx-models/src/recommend.rs:58-75`、`ovisocr3-default-switch-plan-2026-11-18.md` D-50 |

### A-2 执行语义按 model id 的 match（本需求泛化点，D-6）

| 语义 | 位置 |
|---|---|
| adapter 实例分发（按 `manifest.adapter_binding.adapter`，已是 adapter 键控） | `src/ocrx-inference/src/service.rs:297-305` |
| prompt pack 分发（按 model id，未知 panic） | `src/ocrx-scan/src/ocr/prompt/mod.rs:41-47` |
| 退化阶梯（ovisocr3 采样优先） | `src/ocrx-scan/src/state.rs:144-149` |
| 批深地板（ovisocr3 → 串行窗 1） | `src/ocrx-inference/src/service.rs:282-287` |
| image tokens 默认（ovisocr3 → 2048 / 其余 1024） | `src/ocrx-cli/src/main.rs`（`default_max_image_tokens`） |

### A-3 安装与信任链（复用面）

| 事实 | 位置 |
|---|---|
| 安装管线：幂等短路 → policy 门 → 磁盘预检 → 同意端口 → 事务（锁/staging/哈希/回滚）→ receipt | `src/ocrx-models/src/install.rs`（`install_with_report`） |
| 同意端口 `InstallInteraction`；CLI 生产实现 `TrustedInstallInteraction` 恒接受（仅对已知 apache-2.0 资产成立） | `src/ocrx-inference-api/src/asset.rs:246-257`、`src/ocrx-cli/src/main.rs:20-29` |
| 传输：curl 外壳、冻结参数、HTTPS-only、无续传 | `src/ocrx-models/src/transport.rs:31-55` |
| 缓存布局 `<cache_root>/ocrx/models/<model>/<revision>/<profile>/`；`OCRX_MODEL_CACHE` 覆盖根 | `src/ocrx-models/src/cache.rs:22-45`、`lib.rs:27-46` |
| verify = 内容校验 + 绑定校验（经 `BindingVerifier` 端口） | `src/ocrx-models/src/verify.rs:66-87` |
| 安装退出码冻结：offline/disk=5，license/lock/hash/transport=4，remove=9 | `src/ocrx-cli/src/main.rs` |

### A-4 磁盘 JSON 清单驱动注册的先例（本需求的形态参照）

| 事实 | 位置 |
|---|---|
| layout 模型：JSON 清单（嵌入编译）+ id/revision 冻结注册 + 自有获取链（下载→sha256→原子改名） | `src/ocrx-models/src/layout.rs:38-41`/`226-291`/`304-331`、`assets/manifests/pp-doclayout-v2/…/layout-paddlex.json` |
| 审计用清单 JSON（schema v1，用户可见的格式先例） | `assets/manifests/ovisocr2/8a22290a…/community-abiray.json` |

### A-5 DSH 插件（枚举硬编码点）

| 事实 | 位置 |
|---|---|
| 工具 schema 枚举 `['ovisocr2','ovisocr3']` × `['compact','balanced','quality','reference']` | `plugins/ocrx-dsh/src/tools/model.ts:28-37`、`argv/model.ts` |
| 安装同意门（体积/目录来自 plan JSON，数据驱动）与离线安置指引（缓存布局硬编码） | `plugins/ocrx-dsh/src/tools/modelInstall.ts:162-169` |

### A-6 评审补充的现状硬门（2026-11-29 评审 BLOCK-3/6 证据；P0 泛化点 D-13/D-14/D-16/D-17）

| 事实 | 位置 | 后果（不修则） |
|---|---|---|
| 绑定校验按 model id 查 adapter 身份（custom id → `IncompatibleBinding`）；`RegistryVerifier`/`prepare`/`static_identity` 同源 | `src/ocrx-inference/src/registry.rs:58-99`、`src/ocrx-inference/src/service.rs:114-121,251-270` | custom 模型在 verify/prepare 被拒（D-16） |
| install/verify/remove 的 revision 展示按内置 id match，custom 可达 `unreachable!` | `src/ocrx-cli/src/main.rs:1403-1408` | 管理命令 panic（D-16） |
| scan 的 compose 路径不读 `OCRX_MODEL_CACHE`（model 管理命令读）→ 双缓存根分叉 | `src/ocrx-cli/src/main.rs:2083-2087`、`src/ocrx-cli/src/compose.rs:28-45`、`src/ocrx-models/src/lib.rs:21-46` | 覆盖根注册、默认根扫描，custom 完全不可见（D-14） |
| 非 ovisocr2 模型对象的 result.json 用 `format!` 裸拼接展示字段（无 JSON 转义） | `src/ocrx-cli/src/main.rs:2564-2588` | 用户字符串破坏 result.json 可解析性（D-17） |
| 内部 `AssetDescriptor.source_url` 无条件 HTTPS；安装器经 transport 按此取数 | `src/ocrx-inference-api/src/asset.rs:24-37,170-181`、`src/ocrx-models/src/install.rs:254-260,402-430` | 本地导入无法走统一校验/事务管线（D-13） |
| InstallPlan 为 `model recommend --report json` 直接序列化输出（schema v1 消费面） | `src/ocrx-models/src/plan.rs:27-43,103-115`、`src/ocrx-cli/tests/cli_subprocess.rs:97-137` | 加字段即破坏内置 JSON 字节（D-9 条件加法） |

### A-7 重审补充的现状硬编码（2026-11-29 重审 RBLK-1 证据；P0 修订点 D-18/D-19）

| 事实 | 位置 | 后果（不修则） |
|---|---|---|
| model 命令解析器无接受位参数；生产 install 调用硬编码 `license_accepted: true` | `src/ocrx-cli/src/main.rs:1017-1077`、`main.rs:1458-1464` | 非交互 custom 安装无"已同意后成功"通道：改 false 则插件/脚本永远失败，保持 true 则绕过同意（D-18） |
| scan 策略硬编码 `license_accepted: true`、`offline` 默认 false；安装器在 `non_interactive && license_accepted` 时跳过 `LicenseRequired` 与交互确认 | `src/ocrx-cli/src/main.rs:198-200,2103-2107`；`src/ocrx-models/src/install.rs:283-322` | `scan --non-interactive --model <custom>` 缺资产时直接下载，未经 D-8 同意门（D-19） |
| DSH 安装 argv 仅 `--non-interactive`，无法表达已同意 | `plugins/ocrx-dsh/src/argv/install.ts:53-58` | 插件同意通过后无法把同意事实传给 CLI（D-18 argv 扩展） |

## 17. 附录 B：错误消息样例目录（自说明规范）

### B.0 消息解剖（统一格式）

- **人类面（stderr）**：`error code=<N> kind=<kind> <message>` 一行 + 缩进两格的三行注解 `rule:`（违反的规则及条目引用）/ `cause:`（为什么）/ `fix:`（至少一条可执行修法）；
- **机器面**：同内容进入失败对象 schema v1 的 `message`/`cause`/`suggestion` 字段（`--report json` 与 DSH 插件错误推导链零适配）；
- **`model check` 面**：判定表中 `✗`/`⚠` 行下展开同一注解内容，不做第二套措辞；
- **措辞铁律**：必须包含违规值**原文**、合法值**清单**、≥1 条可执行 fix；禁止裸 `unsupported`/`failed`；加载类失败（B-12）必须显式区分"哈希没问题，是格式/能力问题"，不把权重格式限制暗示为用户传错文件。**凭据例外（D-23，二轮重审 R2BLK-1）**：URL 含 userinfo/查询/片段的违例**不回显 secret 原文**——只回显字段名、资产文件名与脱敏 URL（`scheme://host/path`）；"违规值原文"对其余非敏感字段继续成立。

### B.1 静态期（`model check` / `model register`）

**B-01 adapter 不在白名单（"不兼容架构"的典型形态）**

```text
error code=4 kind=incompatible_binding adapter 'qwen3-vl' is not a registered protocol adapter
  rule : manifest field "adapter" must be one of: ovisocr2, ovisocr3
  cause: this model speaks a different architecture than ocrx can run
  fix  : if the weights are Ovis-family (OvisOCR2/3 or same-base finetune), set
         "adapter" accordingly and re-run check; otherwise this model cannot be
         registered by manifest — new-architecture support is a product integration
         (docs/requirement/custom-ocr-model-v0.1.md §2.3)
```

**B-02 缺 mmproj（角色集不完整）**

```text
error code=4 kind=asset_role_missing manifest declares role set {model}; required {model, mmproj}
  rule : exactly two required asset roles are supported: model + mmproj
  cause: a vision model without its projector cannot run on the MTMD path
  fix  : obtain the matching mmproj (usually mmproj-*.gguf from the same repo/revision)
         and declare it under "projector"
```

**B-03 非 GGUF 文件（注册期显式拒绝，D-15；check verdict = fail，退出码 4，零副作用）**

```text
error code=4 kind=asset_format_rejected asset file 'minicpm-ocr.awq.safetensors' does not end with .gguf
  rule : model and mmproj files must end with .gguf
  note : the suffix check is not a format proof — a fake .gguf or an unsupported
         quantization still fails at load time (B-12); statically registrable ≠
         runtime compatible (§5.1)
  fix  : convert the weights to GGUF (+mmproj) with a llama.cpp-compatible tool,
         then re-register
```

**B-04 profile 名词表外**

```text
error code=4 kind=profile_name_invalid profile 'q4' is outside the allowed vocabulary
  rule : profile names must be from {compact, balanced, quality, reference}
  fix  : rename the entry, e.g. "compact": {…}
```

**B-05 远程资产缺哈希**

```text
error code=4 kind=hash_missing remote asset 'finetune-Q5_K_M.gguf' has no sha256/size_bytes
  rule : remote (source_url) assets must pin sha256 + size_bytes
  fix  : copy the hash from the source (HF shows it per file) and add it, or register
         from local files: ocrx model register <manifest> --assets <dir>
```

**B-06 非 HTTPS URL**

```text
error code=4 kind=url_not_https asset 'mmproj-F16.gguf' source_url uses plain http
  rule : all remote asset URLs must be https
```

**B-06b URL 携带查询/片段凭据（签名 URL 的 token 在查询参数，D-23；B.0 凭据例外——只回显字段名/文件名/脱敏 URL，不回显 secret 原文，二轮重审 R2BLK-1）**

```text
error code=4 kind=url_query_rejected asset 'finetune-Q5_K_M.gguf' source_url carries a query string or fragment
  url  : https://git.example.com/ml/finetune-2/releases/download/v2/finetune-Q5_K_M.gguf [redacted]
  rule : custom asset URLs must not carry query parameters or fragments — signed
         URLs (e.g. ?token=…) would leak secrets into the consent screen and receipt
  note : the violating URL is echoed in redacted form only (scheme://host/path);
         the secret value is never printed (B.0 credential exception)
  fix  : use the plain direct HTTPS URL of the file; signed-URL support is tracked
         as a future item (P2)
```

**B-07 id 冲突（内置 id / 已注册 id）**

```text
error code=4 kind=model_id_conflict model id 'ovisocr2' collides with a builtin model
  fix  : choose a custom id, e.g. 'ovisocr2-community-q6'

error code=4 kind=model_id_conflict model 'my-ovis2-finetune' is already registered (rev a1b2c3d4e5f6)
  fix  : unregister first, or re-register with --force (new revision; full rescan on next use)
```

**B-08 清单夹带执行语义（未知字段）**

```text
error code=4 kind=manifest_schema unknown field "temperature" in manifest
  rule : user manifests are pure data; generation parameters are frozen per adapter
  fix  : remove the field — the accepted schema is in §6.1
```

**B-09 本地导入文件缺失**

```text
error code=4 kind=asset_missing 1 of 2 asset files not found under --assets './gguf'
  missing: finetune-Q5_K_M.gguf
  found  : mmproj-F16.gguf
  fix    : place the missing file in the directory or correct its "file" name in the manifest
```

### B.2 安装期

**B-11 下载哈希不匹配（事务回滚后报告）**

```text
error code=4 kind=hash_mismatch downloaded 'finetune-Q5_K_M.gguf' does not match pinned sha256
  pinned : 4ae54c66bfe1…
  actual : 9f02c81aa340…
  action : download rolled back; no files were installed
  fix    : verify the hash at the source and correct the manifest, or re-register
           from local files: ocrx model register <m> --assets <dir>
```

### B.3 实跑期（`scan`，每次执行）

**B-10 未知模型 id**

```text
error code=4 kind=unknown_model 'my-typo' is not a builtin or registered custom model
  builtin: ovisocr2, ovisocr3
  custom : my-ovis2-finetune (1 registered)
  fix    : check the spelling, or register it: ocrx model register <manifest>
```

**B-11b 缓存被篡改（scan 前重哈希抓获）**

```text
error code=4 kind=hash_mismatch cached 'model.gguf' (my-ovis2-finetune/balanced) changed on disk
  rule : installed assets are re-hashed before every scan
  fix  : ocrx model verify --model my-ovis2-finetune balanced   # confirm
         ocrx model remove … && ocrx model install …            # or reinstall
```

**B-12 冻结 pin 加载失败（哈希无误的格式/能力问题）**

```text
error code=4 kind=runtime_load_failed pinned llama.cpp (0.1.161) could not load model file: <runtime error>
  cause: file is not a valid GGUF, an unsupported quantization variant, or the mmproj
         does not match this model
  fix  : hashes are fine — this is a weight-format limitation. Re-convert with a
         llama.cpp version compatible with pin 0.1.161, or pick another quantization;
         `ocrx model smoke` (P1) pinpoints the failing load stage
```

### B.4 交互与成功提示（自说明边界）

**B-13 用户模型安装同意门——remote（内置模型无此门——许可证已知；逐资产展示实际下载源，评审 BLOCK-7；URL 为声明的初始请求 URL 并披露重定向，D-23）**

```text
This is a CUSTOM model. ocrx did not vet its weights, license, or source.
  model     : my-ovis2-finetune (adapter=ovisocr2, rev=a1b2c3d4e5f6)
  files     : 2 — 782 MB total
    finetune-Q5_K_M.gguf  https://git.example.com/ml/finetune-2/releases/download/v2/finetune-Q5_K_M.gguf
    mmproj-F16.gguf       https://huggingface.co/Abiray/OvisOCR2-GGUF/resolve/8a22290a/mmproj-F16.gguf
  license   : apache-2.0 (declared, NOT verified)
  provenance: https://git.example.com/ml/finetune-2 (declared, NOT verified)
  integrity : sha256 pinned — verified after download
  note      : URLs above are the initial request URLs; the downloader follows HTTPS
              redirects — the final host may differ and is recorded in the receipt
              as a redacted effective URL (scheme://host/path, credentials stripped).
              weights are parsed by the native llama.cpp runtime in-process.
              only install models from sources you trust.
Download and install? [y/N]
```

**B-13b 用户模型安装同意门——local 重装（模式感知来源，D-21：实际复制目录 + 零网络声明，不要求逐资产 URL 展示，重审 RBLK-3）**

```text
This is a CUSTOM model. ocrx did not vet its weights, license, or source.
  model     : my-ovis2-finetune (adapter=ovisocr2, rev=a1b2c3d4e5f6)
  files     : 2 — 782 MB total
    finetune-Q5_K_M.gguf  local copy from D:\models\my-ft\finetune-Q5_K_M.gguf
    mmproj-F16.gguf       local copy from D:\models\my-ft\mmproj-F16.gguf
  source    : local directory — files are COPIED, no network access occurs
  license   : apache-2.0 (declared, NOT verified)
  provenance: (none — local import)
  integrity : sha256 pinned from these exact files (TOFU) — re-verified after copy
  note      : weights are parsed by the native llama.cpp runtime in-process.
              only install models from sources you trust.
Download and install? [y/N]
```

非交互且未接受许可证：`error code=4 kind=license_required custom model install requires explicit consent` + fix（接受位或交互式运行）。

**B-14 本地导入成功（TOFU 固定 + 明示未检测项）**

```text
registering my-ovis2-finetune (adapter=ovisocr2)
  mmproj-F16.gguf ........ pinned sha256 7e371704… (from file)
  finetune-Q5_K_M.gguf ... pinned sha256 e17744e3… (from file)
hashes are now pinned to these exact files; any later modification will be rejected
installed: 2 files copied to <cache>/ocrx/models/my-ovis2-finetune/a1b2c3d4e5f6/
note: loadability is NOT checked at import — run a scan or `ocrx model smoke` (P1)
```

**B-15 本地资产声明 pin 与实算不符（复制前拒绝，D-10）**

```text
error code=4 kind=asset_pin_mismatch declared pin of 'finetune-Q5_K_M.gguf' does not match the actual file
  declared: 4ae54c66bfe1…   actual: 9f02c81aa340…
  rule : local import always re-hashes every file; a mismatch rejects BEFORE any copy
  fix  : correct the sha256 in the manifest, or drop it and let register pin from the file
```

**B-16 本地重装源缺失/变化（绝不联网兜底，D-13）**

```text
error code=4 kind=asset_source_changed local source for 'my-ovis2-finetune/balanced' is unavailable
  recorded dir: D:\models\my-ft (1 file missing / hash changed)
  rule : local models reinstall from local files only — never fall back to network
  fix  : ocrx model install --model my-ovis2-finetune balanced --assets <dir-with-matching-files>
```

**B-17 revision 前缀碰撞（天文级小概率，显式拒绝）**

```text
error code=4 kind=revision_collision derived revision 'a1b2c3d4e5f6' collides with a different registered manifest
  rule : the 12-hex prefix must be unique across the registry (full hash differs)
  fix  : edit a display field to change the manifest content hash and retry
```

**注册表损坏降级警告（list/scan 路径，不阻断、正常退出）**

```text
warning: skipping corrupt registry entry <cache>/ocrx/registry/custom-models/bad.json (parse error)
  builtin models are unaffected; delete the file or re-register the model
```

### B.5 测试要求

附录 B 全部样例为 P0 验收内容：V3 拒绝矩阵测试断言每个样例的 `code`/`kind`/`message` 首行逐字节命中，`rule/cause/fix` 注解含违规值原文与合法值清单（措辞可在实现期微调，结构与必备要素冻结）；**URL 凭据类样例（B-06b）适用 B.0 凭据例外——断言脱敏回显 + secret 零出现，而非原文回显（二轮重审 R2BLK-1）**。
