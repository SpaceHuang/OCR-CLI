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

## 约束（清单必须通过的四条硬规则）

1. **配置档（profile）只能填四个固定词之一**：`compact`、`balanced`、`quality`、`reference`。这是 CLI 认识的全部档名，写别的名字会在预检时被直接拒绝。
2. **下载地址必须是纯 HTTPS 直链**，形如 `https://主机/路径/model.gguf`。地址里不允许夹带账号密码（`https://user:pass@主机/…`）、不允许带 `?参数`（例如 `?download=true`）、也不允许带 `#片段`。原因：清单会把地址原样固定下来参与校验——地址里带凭证容易把密码泄进清单文件，带可变参数则破坏"同一地址永远下载同一份文件"的可复现性。
3. **文件名必须以 `.gguf` 结尾**。但这只是第一道门：它证明的是扩展名，不是内容。内容格式不对，或者是运行时不认识的量化类型——注册能通过，真正加载模型时仍会失败。
4. **自定义模型永远不会被自动选中**。内存自动选型和 `auto` 只在内置的两个模型里挑；想用自定义模型，每次都必须显式写 `--model 你的模型名`。原因：注册或注销一个自定义模型，不应该悄悄改变"不带参数的扫描"的行为——默认行为必须可预测。
