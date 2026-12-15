# OCRX 国内网络适配与 GPU 加装（后续版本储备）

状态：储备（未排期）。2026-12-16 从 `npm-primary-distribution-v0.3.md` 拆出；证据截至 2026-12-15。  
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

### 4.1 现状与约束

- **Apple 芯片的 Mac 已经用上 GPU。** `@ocrx/ocrx-darwin-arm64` 本身是 Metal 构建。
- **Windows 的平台包只有 CPU 构建。** `@ocrx/ocrx-win32-x64` 只含 CPU 二进制（`plugins/npm/build-platform-packages.mjs:86-96`）。通过 npm 安装的 Windows 用户即使有 NVIDIA 显卡也只能跑 CPU。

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

建议用 B 的交互配 A 的托管：GPU 构建发布为 npm 上的独立包，不被任何包自动依赖；`ocrx gpu install` 在用户同意后按需拉取。默认装 Vulkan 变体，CUDA 变体作为 `--backend cuda` 的可选项，理由是它的下载量是 Vulkan 的几十倍（Vulkan 构建的体积待测），而 README 实测它只快 11–15%。

下载源按用户网络区分：能访问 GitHub 的用户可以直接从 GitHub Release 的单独资产下载；国内用户以 registry 为主，前提是 C4 的同步验证通过。

`ocrx gpu install` 的流程：

1. 检测硬件：显卡型号、显存、驱动是否提供 `vulkan-1.dll` 或 `nvcuda.dll`。
2. 给出建议与同意文案：变体、下载量、来源、目标目录。CUDA 变体注明运行库来自 NVIDIA 官方服务器。
3. 下载并校验：GPU 构建对照 SHA256SUMS，NVIDIA 运行库对照官方清单里的 SHA-256。
4. 启动验证：运行 `version` 且退出码为 0，再做一次真实后端探测；失败则清理并回落 CPU，说明原因。
5. 记录激活状态：启动器随后优先使用它（在 v0.3 §5.2 的启动器规格里增加一步探测）。
6. 升级后失效处理：GPU 构建与 CLI 的版本必须一致，npm 升级后提示重新执行 `ocrx gpu install`。

在 GPU 加装落地之前，README 与 npm 页面必须写明 npm 安装的 Windows 版是 CPU 构建。

## 5. 未验证事项

- GitHub 下载速度只在本机一个网络下采样，共 5 次。
- npmmirror 线上是否沿用开源版的默认配置，包括大体积版本的阈值。
- 高校与云厂商镜像站的新增镜像条款，以及国内 Git 托管平台发行版附件的大小限制和实名认证要求，本次没有取到原文。
- EULA 再分发条款读的是页面摘要，正式采用前需核对原文。
- GitHub runner 上能否构建 Vulkan 变体；NVIDIA 之外的显卡在 Vulkan 后端下是否可用（llama.cpp 的 Vulkan 后端不绑定 NVIDIA）；双显卡笔记本上 Vulkan 会不会选到集成显卡；显存较小的显卡能否装下默认模型；Vulkan 构建的包体积。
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
