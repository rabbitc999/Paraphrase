# Paraphrase

> 一个用 Rust 写的 **Python → Python AI 编译器**：自己不真正理解 Python 语义，而是把源码的词法、Token 流、名字绑定表和真实运行结果交给 AI，让 AI 重写成行为等价的 Python 程序，再请 Python 解释器当裁判验货。

**名字的由来**：`Paraphrase` 是"释义/改写"——把一段 Python 程序换一种说法重新表达，说的还是 Python，但必须说得一样准。和参考项目 Haresay（Lepus → Rust/Python）是同一套思路：机器擅长的事情交给代码，需要"理解"的事情交给 AI。

## 这项目到底在干什么

传统编译器要写语义分析、类型系统、代码生成。这个项目走了另一条路：

```
Python 源码
   │
   ├─► 前端体检：Rust 词法分析 + CPython ast.parse 文法门禁 + Token 流
   │
   ├─► 名字绑定表：作用域消歧（只记名字，不记类型）
   │
   ├─► 运行源程序：拿到 stdout 当作 ground truth
   │
   ▼
发给 AI：源码 + Token 流 + 绑定表 + 参考输出 + 提示词
   │
   ▼
AI 重写为行为等价的 Python 代码 + 自测 + tests 块
   │
   ▼
语法检查 → --self-test → AI 测试 → 运行并与源程序输出比对
   │
   └─► 不对？把真实诊断发回给 AI，让它重发完整结果（最多 5 次）
```

一句话：**前端把关，AI 重写，解释器验货，错了重来。**

源语言和目标语言都是 Python，所以"权威裁判"就是 Python 解释器本身——直接运行源程序即可得到标准答案。

## 两种玩法

### 玩法一：带 Oracle → 当"翻译器"用

默认 `[target].oracle = true`，先运行源程序拿到 stdout，作为参考段发给 AI。AI 重写时有 ground truth 兜底，输出格式、数值类型、中文字符都更容易对齐。

### 玩法二：关掉 Oracle → 当"纯 AI 编译器"用

`--oracle off` 时不运行源程序，也不给参考答案；AI 仅凭源码、Token 流、绑定表和提示词工作。`direct` 后端在这种模式下没有意义（它本身就是"运行源程序"）。

> 一句话：**有参考输出，它是翻译器；没参考输出，它是 AI 编译器。**

## 两种工作模式

| 模式 | 谁在干活 | 适合什么时候用 |
|---|---|---|
| `python`（默认） | AI 输出 Python 代码，本机 `python` 运行、比对 | 正常使用，含自动纠错 |
| `direct` | **不调用 AI**，直接运行源 Python 程序并输出其 stdout | 取标准答案、做测试基准 |

`python` 后端还支持单文件（`single`）和多文件工程（`project`）两种形态。AI 的回复必须带一个 `--self-test` 自测入口和一个 ` ```tests ` 测试块（2–8 条），任何一步失败都会触发自动纠错。

`project` 模式下，源程序可用 `--dir <目录>` 指定（目录需含 `main.py`），AI 回复中每个代码块都要带相对路径标签，例如 ` ```python helpers.py `。

## 快速开始

### 准备

1. 装好 Rust 工具链（能跑 `cargo`）和 Python 3。
2. 准备一个 OpenAI 兼容的 API（项目默认配的是 DeepSeek），拿到 API key。
3. 用 `cargo build` 编译（也可 `cargo build --release`）。

### 配置

编辑 `config.toml`，最少填这几项：

```toml
[api]
api_key = "你的 key"
model = "deepseek-flash"

[target]
backend = "python"
oracle = true
```

API key 也可以走环境变量 `AI_REPLY_API_KEY` 或 `PARAPHRASE_API_KEY`（旧的 `REPEAT_API_KEY` 仍兼容），不必写进文件。

### 跑第一个程序

```bash
cargo run -- run --text 'total = 0
for i in range(1, 101):
    total += i
print(total)'

cargo run -- run --file examples/sum.py

cargo run -- run --file examples/gcd_stdin.py --stdin '84 36'

# 看看 AI 收到的完整提示词
cargo run -- prompt --file examples/sum.py
```

想换模式：`cargo run -- run --file x.py --backend direct`（不调用 AI，直接运行源程序）。

### 没有 API key 也能跑通全流程

```bash
cargo run -- run --file examples/sum.py --mock
cargo run -- eval --mock --round mock-check
```

`--mock` 是离线测试开关：用源程序自身模拟 AI 回复（带自测壳和测试块），不调用任何 API，用来验证前端、提取、运行、比对和纠错流水线是否完整。

## 常用命令

按你想做的事分类：

**日常使用**

```bash
cargo run -- config                        # 打印有效配置（key 掩码）
cargo run -- cases                         # 列出内置测试用例
cargo run -- run --file x.py               # 重写并验证（含自动纠错）
cargo run -- run --file x.py --show-reasoning  # 完整打印 AI 思维链
cargo run -- prompt --case sum_1_100       # 查看将发给 AI 的完整提示词
cargo run -- render --case sum_1_100 -o prompt.md
```

**批量与验证**

```bash
cargo run -- eval --round r1                          # 批量跑所有用例
cargo run -- eval --round r1 --only sum_1_100,fib_20  # 只跑指定用例
cargo run -- verify --round ext --case sum_1_100 --response reply.txt
cargo run -- check --response reply.txt --expect 5050
```

`cargo run -- help` 可以看全部参数。

## 几个有意思的设计

### 前端只当"语文老师"，不当"翻译官"

前端用 Rust 自己写的词法分析器切出 Token 流，再用**安装在本机的 Python 解释器**（`ast.parse`）做严格文法门禁。前者给 AI 规整的结构化输入，后者保证源程序确实是合法 Python。前端不理解代码含义，也不生成目标代码。

### 高级认字先生：只记名字，不记类型

`src/symbols.rs` 在词法之后做一遍作用域扫描：建作用域栈、走缩进块、记录函数/参数/局部/导入/内建的绑定关系。函数参数 `x` 遮蔽全局 `x` 时，绑定表会明确写出函数体里的 `x` 指向 `param#module.f:0#x`——AI 不用再猜同名标识符是谁。

刻意**不记类型**：不做类型推断、泛型约束、重载决议。这份绑定表放在提示词的「三、符号与作用域绑定表」段。同一作用域重复声明只作参考提示（Python 本来允许覆盖），未声明使用也只是提示，不阻塞转译。

由 `[symbols].enabled` 控制，关闭则退回纯词法 + 文法门禁。

### 源程序就是权威裁判

Python 是自己语言的权威参考实现。harness 先把源程序写到工作目录跑一遍，把 stdout 作为「源程序参考输出（ground truth）」发给 AI；最终校验时再用同一份输出比对 AI 产物。AI 自己写的 `tests` 块里的 `expected_stdout` 也会被拿去和源程序核对（`[tests].check_against_oracle`），防止 AI 用"自己错了但测试也跟着错"骗过验证。

### 中文乱码：从"删掉中文"到"修好编码"

一个真实踩过的坑：harness 用 UTF-8 解码子进程输出，而 Windows 上的 Python 默认按系统代码页（GBK/cp936）输出中文，结果就是乱码。模型看到乱码，不是去修编码，而是干脆把中文删掉——语言被降级了。

两层办法堵住：

1. 每次请求探测本机 stdout 编码，连同时间、系统、工具链版本一起注入提示词，并明确要求：程序必须输出 UTF-8（Python 用 `sys.stdout.reconfigure(encoding="utf-8")`），**禁止删除、剥离或把中文翻译成英文**——乱码是编码问题，不是文本问题。
2. runner 侧给 Python 子进程设 `PYTHONIOENCODING=utf-8`，从根上让字节正确。

由 `[prompts].runtime_context` 控制，`--runtime-context off` 可关掉。

### 把 AI 的思维链留下来

`[api].thinking = true` 时，请求会带上 `{"thinking":{"type":"enabled"}}`，模型在 `reasoning_content` 字段里返回自然语言思考过程。harness 把这段思维链**全文**写到 `runs/<stamp>/attempt_N/reasoning.txt`；命令行默认只显示前 12 行预览，加 `--show-reasoning` 打印全文。

### 出错会自己改

任何一步失败（语法检查不过、自测不过、测试不符、输出不符），harness 会把上一轮完整回复 + 真实诊断一起发回模型，要求它**重发完整代码**，而不是打补丁。每个用例一共 `1 + max_retries` 次机会，默认 5 次。

## 目录结构

```
src/
  main.rs             命令与流水线（体检 → AI → 校验 → 纠错）
  frontend.rs         Rust 词法分析 + CPython ast 文法门禁 + Token 流
  symbols.rs          符号与作用域：名字绑定 + 绑定表（不记类型）
  oracle.rs           运行源 Python 程序，产出 ground truth
  modules.rs          本地 import 解析 + 可见符号
  runtime_context.rs  运行时上下文（终端编码事实 + UTF-8 硬指令）
  prompt.rs           提示词组装 + 上下文裁剪
  config.rs           配置解析
  client.rs           OpenAI 兼容客户端
  extract.rs          按模式提取代码块 / tests
  runner.rs           运行 Python 产物（超时 + 输出捕获）
  tests.rs            单元测试
prompts/              系统提示词 + Python 标准库速查
tests/cases.json      基准用例
examples/             示例源程序（含多文件工程）
config.toml           配置文件
runs/                 运行产物
results/              批量报告
```

## 测试

```bash
cargo test              # 10 个单元测试：前端、符号、提取、运行器、工具函数
cargo run -- eval --mock --round mock-check   # 端到端流水线（不调用 API）
```

## 常见疑问

**Q：一定要有 API key 吗？**
正常翻译需要；只想验证流水线可以用 `--mock`，完全离线。

**Q：Python → Python 有什么意义？**
这是一次"让 AI 当编译器后端"的实验：源语言和目标语言相同，但 AI 必须真正理解语义并重写，而不是复制源码；因为源程序可直接运行，验证环节有了精确、免费的裁判。

**Q：AI 翻错了怎么办？**
自动纠错：把真实报错发回去让它重写，最多 5 次。批量跑完可以用 `verify` 单独看哪些没过。

**Q：会不会把中文输出翻成英文？**
提示词里有硬指令禁止，runner 侧也会强制 UTF-8 输出；如果输出看起来乱码，正确做法是修编码，不是改文本。
