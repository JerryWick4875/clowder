set shell := ["bash", "-euo", "pipefail", "-c"]

default: check

# 安装依赖 + 安装 git hooks
setup:
    ./scripts/setup.sh

# 安装缺失的二进制工具（just / lefthook / gitleaks / gh -> ~/.local/bin）
bootstrap:
    ./scripts/bootstrap.sh

# 环境自检（工具、hooks、登录态、占位符）
doctor:
    ./scripts/doctor.sh

# 替换模板占位符（项目名 + 作者）
init name author="":
    ./scripts/init.sh {{quote(name)}} {{quote(author)}}

# lint + typecheck + test（可跟单元路径：just check apps/web）
check target="":
    ./scripts/check.sh all {{quote(target)}}

# 只跑 lint
lint target="":
    ./scripts/check.sh lint {{quote(target)}}

# 只跑类型检查
typecheck target="":
    ./scripts/check.sh typecheck {{quote(target)}}

# 只跑测试
test target="":
    ./scripts/check.sh test {{quote(target)}}

# 格式化
fmt target="":
    ./scripts/check.sh fmt {{quote(target)}}

# 起开发环境（可跟单元路径：just dev apps/web）
dev target="":
    ./scripts/check.sh dev {{quote(target)}}

# 密钥扫描（gitleaks；未安装会失败）
secrets:
    ./scripts/secrets.sh full

# 模板脚本自测
template-test:
    ./tests/template/test.sh

# 创建 GitHub 标签（需要 gh 已登录）
labels:
    ./scripts/setup-github.sh

# 建立本地代码图索引（.codegraph/ 不入库）
graph-init:
    ./scripts/codegraph.sh init

# 增量同步代码图
graph-sync:
    ./scripts/codegraph.sh sync

# 查看代码图状态
graph-status:
    ./scripts/codegraph.sh status

# 查询代码图：just graph-explore "问题或符号"
graph-explore query:
    ./scripts/codegraph.sh explore {{quote(query)}}

# 透传任意 codegraph 子命令：just graph impact foo
graph *args:
    ./scripts/codegraph.sh {{args}}
