# OCRX 国内网络适配与 GPU 加装（后续版本储备）

状态：部分已排期。2026-12-16 从 `npm-primary-distribution-v0.3.md` 拆出；同日确认 Windows 平台包换成 Vulkan 构建并纳入 0.2.1（见该文档的决策 8），本文档 4.2 里把 Vulkan 做成可选包的方案由此作废。仍未排期的是：国内网络适配（C1 到 C7）、`ocrx gpu install` 与 CUDA 变体。证据截至 2026-12-16。
适用产品：`ocrx`（`ocrx` 主包与启动器上线之后的增量）
说明：v0.3 只解决"能正常访问 GitHub 与 npm 的用户如何方便地安装"。本文保留与国内网络条件和 GPU 加装有关的全部实测证据与建议方案，供后续版本排期时取用。文中的建议均未经过实现验证。

## 1. 为什么单独做

v0.3 的用户前提是能访问 GitHub 和 npm。在这个前提下，下列问题都不会出现。它们只在两种情况下出现：用户在国内且没有代理；或用户使用的镜像没有同步到某个包。

这些问题各自需要专门的机制（镜像回退、断点续传、镜像同步验证、下载源托管），而且验证成本高，需要在国内的多个网络下实测。把它们和"方便地安装"混在一起，会让最基本的问题迟迟得不到解决。

## 2. 问题与实测证据

### 2.1 实测环境

2026-12-15，单机：Windows 11 x64；npm 10.9.2；pnpm 9.15.9；shell 无代理环境变量；registry 为 `https://registry.npmmirror.com`。安装类验证在临时目录中进行，带 `--ignore-scripts`，用后删除，未执行任何包内代码。数值会随时间和网络变化。

### 2.2 下载速度对照

| 源 | 用途 | 采样结果 |
| --- | --- | --- |
| `huggingface.co` | 模型权重 | 连接 15 秒超时（curl 退出码 28） |
| `hf-mirror.com` | Hugging Face 镜像 | 1.0 秒返回 200 |
| GitHub Releases 资产 | 归档 | 5 次采样：2 次约 11 与 16 KB/s，3 次连接失败、0 字节 |
| `raw.githubusercontent.com` | 仓库原始文件 | 30 秒 0 字节 |
| `registry.npmjs.org` 的 tarball | npm 包 | 7.49 MB 用 83.6 秒，约 90 KB/s |
| npmmirror 的 tarball | npm 包 | 采样约 1.4 MB/s |
| `developer.download.nvidia.com` | CUDA 运行库 | 采样约 12 MB/s |

### 2.3 npmmirror 缺 Windows 平台包

- `registry.npmmirror.com/@ocrx/ocrx-win32-x64` 的元数据与 tarball 都返回 404，tarball 的错误是 `NoSuchKey`。`@ocrx/dsh` 与 `@ocrx/ocrx-darwin-arm64` 在镜像上完整。截至 2026-12-15 仍是这个状态，且查不到任何同步任务记录。
- npm 10.9.2 在"registry=npmmirror + 冷缓存"下的行为（两次复现）：元数据回退到官方源取到，tarball 地址被改写到镜像 CDN 后 404，该可选依赖被丢弃，最终只装了 `@ocrx/dsh`，退出码 0，默认日志级别没有任何警告。
- pnpm 9.15.9 同条件下能装上（54 秒，从官方源拉取）。
- 这是国内最常见的 npm 配置，后果是"装了等于没装"。

npmmirror 的同步规则（来自其开源实现 npmcore 的接口文档与默认配置，线上配置未核实）：

- 官网表述为"尽量与官方服务实时同步"。
- 手动同步接口是 `PUT /-/package/:name/syncs`，要求已登录用户；任务状态为 waiting、processing、success、error，带日志地址。也可用 `cnpm sync <包名>` 或打开 `https://npmmirror.com/sync/<包名>`。
- 开源版默认关闭全部同步（`syncMode`、`enableChangesStream`、`enableSyncBinary` 均为关闭），变更流来源是 `https://replicate.npmjs.com/registry`。
- 元数据同步与 tarball 同步是两个独立开关；存在包名级与版本级的拦截配置（`syncPackageBlockList`、`enableBlockPackageVersion`）。
- 对解压后超过 256 MiB 的版本设有累计 3 个的拦截阈值（`largePackageVersionUnpackedSize`、`largePackageVersionBlockThreshold`）。
- 客户端的访问请求不会触发同步。

### 2.4 模型权重的主机不可达

三个内置模型的权重地址都硬编码在 `huggingface.co`（`src/ocrx-models/src/builtin/ovisocr2.rs:39,88`、`ovisocr3.rs:73`、`paddleocr_vl.rs:50,79`），源码里没有镜像开关。版面模型已经硬编码在 hf-mirror 上（`src/ocrx-models/src/layout.rs:514`），方案在仓库内已有先例。

### 2.5 下载器不可靠且不透明

- `src/ocrx-models/src/transport.rs:48-72` 的 curl 参数只有 `--retry 2`，没有 `--continue-at`；`.part` 文件每次尝试新建、失败即删（`src/ocrx-models/src/install.rs:378,520`）。约 1 GB 的文件断一次就从头再来。
- curl 的 stderr 被丢弃，用户与 Agent 只能看到 `curl failed with status Some(28)`（`transport.rs:95-102`）。

### 2.6 GitHub 资产与发布物里的 GPU 构建

- 已发布的 v0.2.0 资产：Windows 归档 7,628,143 字节（仅 CPU，CI 产物，未更新过），macOS 归档 8,216,721 字节。
- v0.1.0 的 Windows 归档为 260,798,411 字节，含 CUDA 构建，于发布后约 4 分钟单独上传。这对应 `.github/workflows/release.yml:137-148` 的注释：CI 的托管 runner 编译不了 CUDA，GPU 构建是本地工具链构建后单独附加。
- 本地 `dist/` 另有一个 2026-12-04 打包的 261,668,084 字节的 0.2.0 归档，未上传。
- 250 MB 的 GPU 构建按 11 到 16 KB/s 要四五个小时以上，GitHub 不能作为它的下载源。

### 2.7 未签名

脚本与 CI 中没有任何签名或公证配置。归档路径受影响：macOS 上会被 Gatekeeper 拦下，Windows 双击会出现"已保护你的电脑"。npm 写入的文件不带浏览器下载的隔离标记，预计不触发，需在 macOS 真机验证（与 `dsh-plugin-v0.1.md` §16.3 为同一事项）。

## 3. 建议方案

编号 C 开头。均建立在 v0.3 已交付主包与启动器的基础上。

| # | 方案 | 解决 | 说明 |
| --- | --- | --- | --- |
| C1 | **下载镜像与自动回退。** 每个资产维护主机白名单（`huggingface.co`、`hf-mirror.com`），连接超时即换下一个；环境变量可指定首选主机 | §2.4 | 主机白名单校验保持在 manifest 层（现有校验是 URL 前缀匹配，`src/ocrx-models/src/lib.rs:601-622`）；镜像只替换主机名，路径与 revision 钉版不变；完整性仍由 SHA-256 保证，所以自动回退是安全的 |
| C2 | **断点续传。** 固定 `.part` 路径、curl `--continue-at -`、处理 416 与不支持 Range 的主机 | §2.5 | 对应 `dsh-plugin-v0.1.md` §13 的 C7 |
| C3 | **下载错误透明。** 把 curl 的 stderr 与退出码并入错误的 `cause`，按常见退出码给出 `suggestion` | §2.5 | 国内用户得到的建议应包含镜像与代理两项 |
| C4 | **npmmirror 同步门禁。** 发布后对每个包显式触发同步，确认任务状态为 success，再确认元数据与 tarball 在镜像上都返回 200 | §2.3 | 手动同步需要登录，需由维护者执行或保存凭据；同时验证 tarball 可取，而不只是元数据 |
| C5 | **启动器缺包文案增加镜像分支。** 指出"使用了尚未同步的镜像"，给出换官方源重装的命令 | §2.3 | 是 v0.3 §5.3 缺包文案的扩展 |
| C6 | **GitHub 资产不作为下载源。** 归档仅作支线；GPU 构建若继续在 GitHub 提供，作为单独的资产上传，不并入基础归档 | §2.6 | v0.1.0 那样并在一起会让基础下载从 7.6 MB 变成 261 MB |
| C7 | **大体积包的镜像风险核实。** 确认 npmmirror 线上是否对解压后超过 256 MiB 的版本设拦截 | §2.3、§4 | 影响 CUDA 包能否走 registry |

哪些东西会被国内镜像自动带上（决定每一类产物该放在哪）：

| 类型 | 例子 | 条件 |
| --- | --- | --- |
| 包仓库镜像 | npmmirror、各高校的 PyPI 镜像 | 发布到上游的公开包，跟上游同步；不需要申请，但可能漏 |
| 按需反向代理 | hf-mirror.com、GitHub 加速站 | 上游文件公开即可，访问即代理；可用性不受项目控制 |
| 项目自建镜像 | 国内 Git 托管平台 | 由项目作者手动导入，没有查到自动收录的规则 |
| 人工审核的镜像站 | 清华 TUNA 等 | 提交申请、维护者审核；TUNA 在 `tuna/issues` 用"镜像请求"模板提交 |

GitHub Release 的附件不在任何自动镜像的范围内。

## 4. GPU 加装（R17）

目标用户的硬件不可假设，产品对三种情况都要有交代：Apple 芯片走 Metal，CPU 是保底，Windows 上的显卡需要一条加装路径。前两者现在已经成立，缺的是第三条。

2026-12-16 更新：第三条改由 0.2.1 的默认构建解决。Windows 平台包直接换成 Vulkan 构建并保留 CPU 后端，不再需要加装路径（`npm-primary-distribution-v0.3.md` 决策 8）。本节保留探测数据；4.2 的方案里仍然有效的只剩 CUDA 变体与 `ocrx gpu install`。

### 4.1 现状与约束

- **Apple 芯片的 Mac 已经用上 GPU。** `@ocrx/ocrx-darwin-arm64` 本身是 Metal 构建。
- **Windows 的平台包只有 CPU 构建。** `@ocrx/ocrx-win32-x64` 只含 CPU 二进制（`plugins/npm/build-platform-packages.mjs:86-96`）。通过 npm 安装的 Windows 用户即使有 NVIDIA 显卡也只能跑 CPU。（0.2.1 起改为 Vulkan 构建，见 `npm-primary-distribution-v0.3.md` 决策 8。）

两种 GPU 变体的成熟度不同：

| 变体 | 运行条件 | 仓库内实测 | 构建与分发状态 |
| --- | --- | --- | --- |
| Vulkan | 只装显卡驱动的机器即可运行（`README.zh-CN.md:262`） | OvisOCR3 全量集 90.87；约为 CPU 的 9.6 倍（30 页，RTX 4090 D，OvisOCR2） | 构建需要 VULKAN_SDK 与 glslc（`scripts/package-windows-x64.ps1:132`）；未进入任何发布物 |
| CUDA | 需要 CUDA Toolkit 的运行库，只装驱动的机器会回落 CPU（`README.zh-CN.md:263-264,268`） | 全量集 90.10；比 Vulkan 快 11–15% | 打包尚未完成；CI 托管 runner 编译不了，目前是本地工具链构建（`.github/workflows/release.yml:137-148`） |

CUDA 变体的运行库：

- 本地保存的 v0.1.0 时期 CUDA 构建的导入表只有 `cudart64_12.dll` 与 `cublas64_12.dll`（驱动自带的 `nvcuda.dll` 除外），而 `cublas64_12.dll` 硬依赖 `cublasLt64_12.dll`。三个文件合计约 548 MB（0.5、95、452 MB）。
- NVIDIA 以可再分发归档的形式单独发布这两个组件并附带 SHA-256：CUDA 12.4.1 的 `cuda_cudart` 归档 2.4 MB，`libcublas` 归档 373 MB。
- EULA 附件 A 把 CUDA Runtime 与 cuBLAS（含 cublasLt）列为可再分发组件；若安装时直接从 NVIDIA 下载，项目不经手这些文件。
- 体积对比：CUDA 路径的下载量约为 GPU 构建 250 MB（按 v0.1.0 与 v0.2.0 归档的体积差推算）加运行库 375 MB，落盘约 1.1 GB；Vulkan 路径只有一个可执行文件，没有额外运行库。
- GPU 构建不能进入 `ocrx` 的 `optionalDependencies`，否则所有 Windows 用户都会被迫下载；也超过 DSH 插件平台包的 64 MiB 上限。

### 4.2 可选方案

| 方案 | 做法 | 优点 | 代价 |
| --- | --- | --- | --- |
| A. 独立可选包 | 发布独立的 GPU 变体包（如 `@ocrx/ocrx-win32-x64-vulkan`），不列入任何自动依赖，用户显式安装；启动器启动验证通过后优先使用，失败回落 CPU | 与平台包机制同构，SHA-256SUMS 随包；启动器统一负责选择与回落 | 包体积大；CUDA 仍受运行库与 CI 构建问题约束 |
| B. 命令行加装 | `ocrx gpu install` 征得同意后把 GPU 构建下载到缓存目录；CUDA 变体另外从 NVIDIA 官方服务器拉取运行库。复用 C1 到 C3 的下载器改进 | 按本机硬件只下载需要的变体；不依赖 npm 全局目录的布局；运行库不经项目再分发 | GPU 构建本身需要下载源；多一条下载通道 |
| C. 暂不提供 | 维持现状 | 没有成本 | 有显卡的 Windows 用户只能跑 CPU |

建议用 B 的交互配 A 的托管：GPU 构建发布为 npm 上的独立包，不被任何包自动依赖；`ocrx gpu install` 在用户同意后按需拉取。

2026-12-16 修订：Vulkan 变体不按此做成可选包。探测显示整个 Windows 平台包只从 7.5 MB 涨到约 30 MB（2026-12-17 更正口径，见 4.3），所以直接作为 Windows 的默认构建（`npm-primary-distribution-v0.3.md` 决策 8）。下面的流程此后只适用于 CUDA 变体；原文中"默认装 Vulkan 变体"一句作废。

下载源按用户网络区分：能访问 GitHub 的用户可以直接从 GitHub Release 的单独资产下载；国内用户以 registry 为主，前提是 C4 的同步验证通过。

`ocrx gpu install` 的流程：

1. 检测硬件：显卡型号、显存、驱动是否提供 `vulkan-1.dll` 或 `nvcuda.dll`。
2. 给出建议与同意文案：变体、下载量、来源、目标目录。CUDA 变体注明运行库来自 NVIDIA 官方服务器。
3. 下载并校验：GPU 构建对照 SHA256SUMS，NVIDIA 运行库对照官方清单里的 SHA-256。
4. 启动验证：运行 `version` 且退出码为 0，再做一次真实后端探测；失败则清理并回落 CPU，说明原因。
5. 记录激活状态：启动器随后优先使用它（在 v0.3 §5.2 的启动器规格里增加一步探测）。
6. 升级后失效处理：GPU 构建与 CLI 的版本必须一致，npm 升级后提示重新执行 `ocrx gpu install`。

~~在 GPU 加装落地之前，README 与 npm 页面必须写明 npm 安装的 Windows 版是 CPU 构建。~~（2026-12-16 作废：0.2.1 的 Windows 平台包就是 Vulkan 构建，README 与 npm 页面改为写明显卡条件与回落行为。）

### 4.3 限时探测结果（2026-12-16）

环境：Windows 11，RTX 4090 D 24 GB（驱动 610.88，Vulkan 1.4.341），i5-13600KF，63 GB 内存。二进制从 `feat/paddleocr-vl` 工作树构建，不是 release 基线。SDK 组件取自 MSYS2 的清华镜像并核对了 SHA-256，不是官方 SDK，拼装时试了五次才对。所以这份二进制只用于探测，不是发布产物。

| 项目 | 结果 |
| --- | --- |
| 体积 | `ocrx.exe` 78,254,592 字节，`gzip -9` 后 25,183,121 字节（zip 压缩是 23,894,114 字节；npm 包用 gzip，按前者算）。已发布的 CPU 平台包是 7,487,138 字节，其中 CPU 版 `ocrx.exe` 压缩后约 3.5 MB。按同口径估算，换成 Vulkan 构建并加入随包的 loader（压缩后约 0.5 MB）后，Windows 平台包约 30 MB，比现在多约 22 MB。2026-12-17 更正：此前写的"压缩后多约 16 MB"口径不一致 |
| 速度（OvisOCR3 `quality`，同一分支的三个后端） | 单页：CPU 120 秒，CUDA 8.6 秒，Vulkan 8.9 秒。10 页：CUDA 34.9 秒，Vulkan 39.0 秒，约 3.3 秒/页。Vulkan 比 CUDA 慢 10–15%，比 CPU 快约 13 倍 |
| 首次运行 | 第一次 Vulkan 运行 20.6 秒，比之后多约 12 秒，是着色器管线的一次性开销 |
| 显存 | 一个进程扫描期间比空闲多约 3.3 GB，30 页全程持平；同分支的 CUDA 构建是 3.6 GB。构成见下文"显存追查" |
| 显存不足 | 另开 7 个独立的 `ocrx` 进程把显存占到只剩 927 MB 并把它们挂起，再单独扫描一页：仍然走 Vulkan，9.5 秒完成，无报错（空闲时 8.9 秒）。驱动 610.88 把放不下的部分溢出到系统内存。11 个进程同时挤在 24.6 GB 里也无一报错。只在这块 NVIDIA 显卡上测过，其他厂商可能在分配时直接失败 |
| 输出 | 与同一构建的 CPU 运行逐字节相同；与同分支的 CUDA 构建相比，约 5% 的行有差异 |
| 自动选择 | 有 Vulkan 设备时 `--device auto` 选 Vulkan。隐藏设备后（`VK_ICD_FILENAMES` 指向不存在的文件）`doctor` 报 `Cpu`，`auto` 改用 CPU 并正常完成。`GGML_VK_VISIBLE_DEVICES` 只影响 llama.cpp，不影响 ocrx 自己的设备探测 |
| 显式要求 | 没有 Vulkan 设备时 `--device vulkan` 在 0.5 秒内退出，退出码 6，`requested device is unavailable` |

CI：`windows-latest`（Windows Server 2025 镜像）没有预装 Vulkan SDK，有 CMake 3.31.6 与 Ninja 1.13.2。`jakoch/install-vulkan-sdk-action@v1` 可以安装官方 SDK 并设置 `VULKAN_SDK`，官方安装包约 265 MB。没有真跑过 CI。

显存追查（2026-12-16 至 17）。起因是上表"7 个进程占满显存"被怀疑是并发缺陷。结论：是测试方式所致，产品没有泄漏；同时查清了单进程占用的构成。

- 进程内不复制模型：一份语言模型、一份视觉编码器。推理按页串行，走同一个上下文（日志里 `n_seq_max = 1`；扫描管线没有调用窗口批处理）。一条命令扫两份文档，显存只升到一个平台：多占 3,254 MiB，峰值 3,255。
- 不随页数增长：Vulkan 构建扫 30 页，加载后多占 3,311 MiB，在 25%、50%、75% 处分别是 3,303、3,283、3,301，峰值 3,333。CUDA 构建多占 3,634，峰值 3,655。
- 占满显存的是 7 到 11 个独立进程，每个进程各占一份。

| 项 | MiB | 日志依据 |
| --- | --- | --- |
| 语言模型权重（显卡上） | 763.78 | `model buffer size` |
| 视觉编码器权重 | 195.48 | `load_hparams: model size` |
| 主上下文：KV 缓存、循环状态、计算缓冲区 | 240.00、19.27、513.02 | `KV buffer size`、`RS buffer size`、`sched_reserve` |
| 重试专用上下文：同样三项 | 240.00、19.27、998.97 | 同上 |
| 日志合计 | 2,989.79 | |
| 实测，Vulkan 与 CUDA | 3,311、3,634 | `nvidia-smi` 每 250 毫秒采样 |
| 差额，驱动与运行时 | 约 321、约 644 | |

KV 缓存按上下文长度 20480 分配。另有 258 MiB 权重留在系统内存（日志里的 `CPU_Mapped`），不占显存。

两个值得知道的点，都不是缺陷：

- 重试专用上下文（`src/ocrx-runtime/src/llama_mtmd.rs:597-636`）在第一次退化重试时才创建，之后保留到进程结束，占 1,258 MiB，约为单进程占用的 38%。这份文档的前几页触发了重试，所以两个上下文同时存在。没有重试的文档按日志推算约 2.0 GB，这一点没有实测。重试结束后释放它是可选的优化。
- 重试上下文的计算缓冲区是主上下文的近两倍（999 对 513 MiB），而两个上下文的设置完全相同，原因没有查明。

处理决定（2026-12-17）：以"单进程占用可控"为标准，约 3.3 GB 可以接受，不做显存优化，重试上下文保持现状。上面两点只作记录，不排期。

源码层面的显卡选择（`llama.cpp` 的 `ggml-vulkan.cpp`、`ggml-backend-reg.cpp`，以及 `src/ocrx-inference/src/probe.rs`、`device.rs`）：

- llama.cpp 默认选用所有受支持的独显与集显，独显优先；可用 `GGML_VK_VISIBLE_DEVICES` 指定设备。
- ocrx 的 `vulkan_available` 只要求存在至少一个 Vulkan 物理设备，集显也算。没有"只有集显就留在 CPU"的规则，`auto` 会把模型卸载到集显上。
- 显存探测取所有设备里最大的那一个。

硬链接 loader（2026-12-17）：Vulkan 构建的 `ocrx.exe` 在导入表里列出 `vulkan-1.dll`，导入 4 个函数，全部来自 llama.cpp 的原生后端；Rust 侧的设备探测是运行时加载。Windows 本体不带这个文件，所以没有 loader 的机器上它进不了 `main`，退出码 `0xC0000135`。本期按 `npm-primary-distribution-v0.3.md` 的决策 9 随包提供 loader，在探测构建的副本上已验证可行。把原生后端改成运行时加载是更彻底的做法（改 llama.cpp 源码，或设置 `GGML_BACKEND_DL=ON`，后者可以经环境变量传给 CMake），留作后续改进，没有验证过。

仍然未知：非 NVIDIA 显卡、只有集显的机器、双显卡笔记本上的实际表现（2026-12-17 定为不限制：llama.cpp 默认把层摊到所有 Vulkan 卡上，按现状发布，未实测——模型小到摊分买不来容量，而"摊分拖速/集显分配失败"都只是推测）；Vulkan 构建在 GitHub runner 上能否成功；CI 里 loader 文件从哪里取（SDK 所带的 Vulkan Runtime 安装包，或从 `KhronosGroup/Vulkan-Loader` 源码构建）；`GGML_BACKEND_DL` 在不改 crate 的前提下能否工作；重试上下文的计算缓冲区为什么比主上下文大近一倍。

附带观察：同一页上，本分支的 CPU 路径是 116–120 秒，npm 上的 v0.2.0 CPU 构建是 49 秒。两者的代码版本与构建 feature 都不同，原因没有分离。

## 5. 未验证事项

- GitHub 下载速度只在本机一个网络下采样，共 5 次。
- npmmirror 线上是否沿用开源版的默认配置，包括大体积版本的阈值。
- 高校与云厂商镜像站的新增镜像条款，以及国内 Git 托管平台发行版附件的大小限制和实名认证要求，本次没有取到原文。
- EULA 再分发条款读的是页面摘要，正式采用前需核对原文。
- GPU 仍未验证的三项（2026-12-16 探测后的剩余部分，见 4.3）：GitHub runner 上能否构建 Vulkan 变体；NVIDIA 之外的显卡在 Vulkan 后端下是否可用（llama.cpp 的 Vulkan 后端不绑定 NVIDIA）；双显卡笔记本与只有集显的机器上实际选用哪块显卡、速度如何。另：默认模型单进程实测占约 3.3 GB 显存，显存更小的显卡能否装下没有测；显存不足时驱动溢出到系统内存的行为只在 NVIDIA 上测过。
- 未在 macOS 上验证 npm 安装的二进制与 `libpdfium.dylib` 是否被 Gatekeeper 拦截。

## 6. 参考依据

**速度与体积的原始数据**

- `huggingface.co`：`/api/models/michalland/OvisOCR3-GGUF`，连接超时 15 秒，curl 退出码 28；`hf-mirror.com` 同路径 1.03 秒返回 200。
- GitHub Releases：直接访问资产地址，一次 20.4 秒收到 229,376 字节，三次 15 到 20 秒内连接失败；经 `api.github.com`，一次 20.0 秒收到 327,511 字节。
- `@ocrx/ocrx-win32-x64` 的 tarball 7,487,138 字节；`@ocrx/ocrx-darwin-arm64` 在 npmmirror 上为 8,198,760 字节，1 MB 采样 1.44 MB/s。
- NVIDIA 可再分发清单 `https://developer.download.nvidia.com/compute/cuda/redist/redistrib_12.4.1.json`：`cuda_cudart` 12.4.127 归档 2,474,721 字节，`libcublas` 12.4.5.8 归档 391,538,487 字节。本机采样：2.4 MB 用时 1.04 秒，20 MB 用时 1.74 秒。
- CUDA 运行库依赖由导入表核实：`dist/ocrx/bin/ocrx-cuda.exe`（v0.1.0 时期的本地构建，2026-11-14）引用 `cudart64_12.dll`、`cublas64_12.dll`；`cublas64_12.dll` 的导入表含 `cublasLt64_12.dll`。

**npmmirror 与 npmcore**

- `https://npmmirror.com/`：同步方式说明与手动同步入口。
- `https://github.com/cnpm/npmcore`；接口文档 `docs/internal-api.md`；默认配置 `config/config.default.ts`。

**ocrx 源码与文档**

- 下载：`src/ocrx-models/src/transport.rs:48-72`、`95-102`；`src/ocrx-models/src/install.rs:378,520`；`src/ocrx-models/src/lib.rs:601-622`。
- GPU 变体：`README.zh-CN.md:253-268`、`scripts/package-windows-x64.ps1:128-193`、`scripts/install.ps1:167-192`。
- 速度：`README.zh-CN.md:80`（RTX 4090 D 3.5 秒/页）、`docs/analyze/gpu-underutilization-analysis-2026-10-31.md:42`（CPU 30 页 562.6 秒）、`docs/develop/p0-validation-macos-2026-08-02.md:84`（单页冒烟，Metal 总进程 9.12 秒，同机 CPU 125.46 秒，含模型加载）。Apple 芯片与当前默认模型在 CPU 上的稳态每页耗时，仓库内没有实测记录。
