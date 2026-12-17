# 自定义模型（用户清单，v0.1）

> 本文从 README 移入（npm-primary-distribution v0.3 §5.8）。

**同架构、不同权重**的模型（社区量化档、Ovis 底座微调、离线转换产物）以纯数据方式注册——无需重新编译，且清单语言在结构上无法表达任何需要新代码才能运行的东西：

```bash
# 1. 复制模板并填入你的文件。
#    assets/manifests/custom-model-template/{remote,local}-manifest.example.json

# 2. 零副作用静态预检（逐项判定表）。
ocrx model check my-model.json                  # 远程 pin
ocrx model check my-model.json --assets ./gguf  # 本地文件

# 3a. 远程注册（下载发生在安装时，经同意门之后）。
ocrx model register my-model.json
# 3b. 本地导入（单事务：从文件实算哈希并固定（TOFU）、资产复制、零网络）。
ocrx model register my-model.json --assets ./gguf

# 4. 安装 + 使用（自定义安装永远要求同意：交互确认，或本次调用显式
#    --non-interactive --license-accepted）。
ocrx model install --model my-model balanced
ocrx scan paper.pdf --model my-model -o ./out
```

哈希一行命令：Windows `Get-FileHash -Algorithm SHA256 <file>` / macOS·Linux `shasum -a 256 <file>` / HuggingFace 文件行直接显示 sha256。`ocrx model list` 会在末尾追加已注册的自定义模型；`ocrx model unregister <id> [--force]` 移除注册（`--force` 连同所有 revision 目录一起删除）。批量注册是幂等的：`for m in models/*.json; do ocrx model register "$m"; done`。

约束：配置档来自冻结词表 {compact, balanced, quality, reference}；资产 URL 必须是纯 HTTPS（不允许 userinfo、查询串或片段）；必须 `.gguf` 后缀（后缀不等于格式证明——不支持的量化在加载时仍会失败）。自定义模型永远不会被解析为隐式默认或 `auto`——必须用 `--model` 显式选择。
