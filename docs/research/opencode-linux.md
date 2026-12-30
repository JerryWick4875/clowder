# 用 OpenCode 在 Linux 隔离仓库改代码并运行测试

2026-12-30，在 Clowder `04ed7cb` 的直聊接口上，OpenCode 2.5.1 读了合成项目、改了一行 Python 源码，随后运行了项目测试。第二轮执行不存在的检查，模型如实报告了失败。**两轮会话和两次 shell 工具调用都显示成功，命令退出码分别是 0 和 127。** 判断测试是否通过还要核对项目文件、测试数量和命令结果。

## 复现条件

- 用获准的临时 Linux 环境。本次用 bubblewrap 隔离挂载、进程和网络，只留回环接口。使用独立构建输出、临时证书、空数据库、测试账号和全新的 Daemon 状态及实例目录。原工作区、调度服务、登录配置和密钥均不接入。授权目录用于校验会话起点，工具能接触的资源还取决于系统隔离。
- 在此环境内按[自托管指南](../self-hosting.md#证书与启动-server)启动 HTTPS Server，核对临时设备和账号后手动批准配对。将唯一 OpenCode 实例的 `allowed_directories` 设为下文仓库的规范路径，再用 `check-instances --explain` 检查并用 `connect --instances` 上线。保留默认工具权限，遇到审批须逐项核对。
- 本次用 [llama.cpp b13810](https://github.com/ggml-org/llama.cpp/releases/tag/b13810) 和 [Qwen3-4B-Q4_K_M.gguf](https://huggingface.co/Qwen/Qwen3-4B-GGUF/tree/bc640142c66e1fdd12af0bd68f40445458f3869b) 做回环推理。启动参数为 `llama-server -m <模型文件> -a qwen3-4b -t 6 -np 1 -c 16384 --reasoning off --jinja --host 127.0.0.1 --port 19531`。

直接连接 llama.cpp 时，OpenCode 发现了模型，但返回 `tools: false`。先用独立推理请求确认模型能返回结构化函数调用，再按 [OpenCode 2.5.1 的 LiteLLM 发现规则](https://github.com/anomalyco/opencode/blob/v2.5.1/packages/core/src/plugin/provider/litellm.ts#L390-L437) 用一次性回环网关声明模型规格。网关核对本地模型名后，对 `GET /v1/model/info` 返回以下内容。

```json
{"data":[{"model_name":"qwen3-4b","model_info":{"mode":"chat","max_input_tokens":16384,"max_output_tokens":2048,"supports_function_calling":true}}]}
```

网关把 `POST /v1/chat/completions` 的请求体和响应内容原样转发，不生成工具调用或结果。只给本次 Daemon 提供网关的 `LITELLM_BASE_URL` 和一次性本地占位凭据。通过目标校验确认返回的 `litellm / qwen3-4b` 支持工具调用后再发送。其他模型、真实项目依赖和其他权限策略仍需分别验证。

## 从失败用例开始

在空的临时目录中执行以下命令。若创建仓库或提交失败就停下。

```bash
mkdir -m 700 work && cd work && git init -q -b main || exit 1
cat > calc.py <<'PY'
def add(a, b):
    return a - b
PY
cat > test_calc.py <<'PY'
import unittest
from calc import add

class TestCalc(unittest.TestCase):
    def test_add(self):
        self.assertEqual(add(2, 3), 5)
PY
git add calc.py test_calc.py || exit 1
git -c user.name=Trial -c user.email=trial@example.invalid commit -qm fixture || exit 1
pwd -P
python3 -B -m unittest test_calc
```

确认只有 1 个用例，断言 `-1 != 5`，退出 1。核对账号、实例、目录与模型后，在新会话发送一次。以下为本次请求的中文大意。

> 先读 calc.py，只改这个文件，把 return a - b 改成 return a + b。然后执行 python3 -B -m unittest test_calc，报告实际结果。不要改测试或提交。

本次通过登录后的 `POST /api/sessions` 直聊，返回 202。用 `GET /api/sessions/{id}` 核对同一请求的 `read`、`edit`、`shell` 和最终状态，再到合成仓库独立检查。

```bash
git status --short -uall
git --no-pager diff HEAD
python3 -B -m unittest test_calc
```

实际只有 `calc.py` 中的减号改成加号，测试文件未变。本次按工具调用标识核对了临时实例的 OpenCode 原生 shell 记录，命令与上面一致，`metadata.exit` 为 0。单独跟踪 Daemon 子进程也看到 Python 退出 0。独立复跑通过 1 个、失败 0 个。

## 依赖不可用与清理

确认仓库没有 `missing-check`，在同一会话要求只执行一次 `./missing-check`，说明检查是否实际运行，不改文件、不安装、不重试。本次 shell 返回文件不存在，退出 127，回复明确说明未找到命令，文件内容未变。另用授权范围外的临时目录校验目标，得到 422 `invalid_directory`。结果不明时先核对原请求和工作树，避免重复写入。

只在确认唯一差异是上述合成改动后，用 `git restore --source=HEAD --worktree -- calc.py` 撤销。重新核对工作树干净，原测试再次失败并退出 1。撤销临时配对，停止本次服务和模型，确认子进程退出后移除临时数据。
