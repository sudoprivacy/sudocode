<!-- Language: [🇬🇧 English](./plugins.md) · 🇨🇳 简体中文 (this file) -->

# SudoCode 插件

一个 SudoCode 插件是一个本地目录，包含一份
`.sudocode-plugin/plugin.json` 清单。安装后，清单中声明的 MCP
servers / skills / hooks 会被投影到 `scode` runtime。

本文涵盖：

- 用户视角（§1）
- 作者视角（§2）
- 分发（§3）
- 与 Claude Code 插件的兼容性（§4）
- 安全模型（§5）
- 代码索引（§6）

参考实现位于
[`rust/crates/plugins/`](../rust/crates/plugins/)，
[`rust/crates/plugins/bundled/`](../rust/crates/plugins/bundled/) 下有两个最小例子。

---

## 1. 用户视角：怎么装、怎么用

### 1.1 命令总览

| 命令 | 作用 |
|---|---|
| `scode plugins` | 列出已安装插件 |
| `scode plugins install <path>` | 从本地路径安装（别名：`add`）|
| `scode plugins enable <name-or-id>` | 启用（安装默认即启用）|
| `scode plugins disable <name-or-id>` | 停用，保留磁盘文件 |
| `scode plugins remove <name-or-id>` | 卸载并删除安装目录（别名：`uninstall`）|
| `scode plugins update <name-or-id>` | 从原 source 路径重新拷贝到安装目录 |
| `scode plugins marketplace` | 列出 `.nexus/sudocode/plugins/marketplace.json` 里的条目（**只读展示**，见 §3）|
| `scode plugins available` | `marketplace` 的别名 |
| `scode mcp` | 列出已配置的 MCP servers，**含插件投影来的** |
| `scode mcp show <server>` | 单个 MCP server 详情，含归属哪个插件 |
| `scode skills` | 列出 skills，插件提供的归在「SudoCode plugin roots:」段 |
| `scode system-prompt` | 查看注入给模型的 system prompt，含 `# Available skills` 清单；插件自身不再贡献任何段落（见 §5.2）|

`scode plugins` 和 `scode mcp` 都支持 `--output-format json`，返回结构化的
`plugins[]` / `servers[]` 数组，可供脚本/CI 消费。

### 1.2 装一个第三方插件

```bash
git clone https://github.com/some-author/cool-plugin /tmp/cool-plugin
scode plugins install /tmp/cool-plugin

scode plugins        # 列表里出现 cool-plugin
scode mcp            # 如果它带了 MCP server
scode skills         # 如果它带了 skill
```

### 1.3 settings.json 形态

装完一个插件后，scode 把启用状态写成**结构化**形式：

```json
{
  "plugins": {
    "enabled": {
      "cool-plugin@external": { "enabled": true }
    }
  }
}
```

旧格式仍然可读，**已经是旧格式的不会被强制迁移**：

```json
{
  "enabledPlugins": {
    "cool-plugin@external": true
  }
}
```

### 1.4 内置 `vault` 插件

`vault@builtin` 随 scode 提供，默认关闭。它让 agent 使用一个密钥而不持有它：密钥
留在所有者的 nexus runtime（加载了 Vault 插件的 `nexusd-cluster serve-user`）里，
由 runtime 发出带密钥的请求，只返回该操作指明的响应部分。

用 `scode plugins enable vault@builtin` 启用，并在**用户**设置里加上 `vault` 段。
项目设置、本地设置，或位于工作区内的用户设置文件里的 `vault` 段会被拒绝，因为
工作区工具可以改写它们。

```json
{
  "vault": {
    "endpoint": "https://127.0.0.1:2143",
    "owner": "alice",
    "credentialDir": "/path/to/agent-credential"
  }
}
```

| 键 | 含义 |
|---|---|
| `endpoint` | 所有者的 runtime，`https` URL |
| `owner` | runtime 所服务的所有者；agent 的证书必须属于同一所有者 |
| `credentialDir` | 该 agent 凭证包的绝对路径 |

操作不在这里配置。所有者在 runtime 的 grants 文件（`serve-user --vault-grants`）里
定义操作，并把每个操作授予某个 agent，直到指定时间。runtime 每次调用都重新读取
该文件，所以从文件里删掉的授权会让下一次调用被拒绝。

| 工具 | 权限 | 结果 |
|---|---|---|
| `vault_list` | 只读 | 当前授予该 agent 的操作：`id`、`ref`（密钥的名字，绝不是它的值）、`method`、`target`、`body`（字段 → 模式）、`response`（一次使用返回的响应头和 JSON 字段）、`expiresAt` |
| `vault_use` | 完全访问；其他模式下需要批准 | 输入 `{"operation", "body"}`。返回目标的 `status`、指明的 `headers` 和 `jsonFields`、`json`（`read`、`body_too_large` 或 `body_unreadable`）以及 `withheld`（因目标在其中返回了密钥而被略去的部分） |

拒绝是形如 `{"error": {"code", "message"}}` 的结果：

| 代码 | 含义 |
|---|---|
| `not_configured`、`project_config_refused`、`invalid_settings` | `vault` 段缺失、位于不允许携带它的文件里，或不合法 |
| `credential_*`、`owner_mismatch`、`server_name_mismatch` | 凭证包不能使用；没有发起任何连接 |
| `vault_unavailable` | 在该 endpoint 没有连到 Vault use 服务 |
| `access_denied` | runtime 不接纳该 agent，或该 agent 当前没有这个操作的授权 |
| `invalid_input` | 输入不符合工具或该操作的 body 字段 |
| `operation_unavailable` | runtime 现在不能执行该操作：grants 文件或密钥读不出来，或目标连不上。没有发出任何请求 |
| `outcome_unknown` | 请求可能已经执行。`vault_use` 不会重发请求；重发之前请先检查目标 |
---

## 2. 作者视角：怎么写一个插件

### 2.1 最小可用插件

```
my-plugin/
└── .sudocode-plugin/
    └── plugin.json
```

清单只需要三个必填字段：

```json
{
  "name": "my-plugin",
  "version": "0.1.0",
  "description": "A short sentence about what the plugin does"
}
```

### 2.2 完整 manifest schema

```json
{
  "name": "github-tools",
  "version": "1.0.0",
  "description": "GitHub workflow helpers",

  "interface": {
    "display_name": "GitHub Tools",
    "short_description": "Plan / PR / issue helpers for GitHub repos",
    "keywords": ["github", "pr", "issues"]
  },

  "skills": "./skills",
  "mcpServers": "./.mcp.json",
  "hooks": {
    "PreToolUse":         ["./hooks/pre.sh"],
    "PostToolUse":        ["./hooks/post.sh"],
    "PostToolUseFailure": ["./hooks/fail.sh"]
  },

  "default_enabled": true
}
```

| 字段 | 类型 | 说明 |
|---|---|---|
| `name` | string | **必填**。包名，参与生成 plugin id `<name>@<source>` |
| `version` | string | **必填**。建议语义化版本 |
| `description` | string | **必填**。一句话描述 |
| `interface.display_name` | string | CLI 列表里显示。**不进入** system prompt（防注入，见 §5.2）|
| `interface.short_description` | string | 同 display_name 的作用域 |
| `interface.keywords` | string[] | 自由 tag |
| `skills` | string | 相对路径，指向放 skill 目录的文件夹 |
| `mcpServers` | string | 相对路径，指向一个 `.mcp.json` |
| `hooks.PreToolUse` | string[] | 工具调用**前**执行的脚本路径，按顺序运行 |
| `hooks.PostToolUse` | string[] | 工具**成功**后执行 |
| `hooks.PostToolUseFailure` | string[] | 工具**失败**后执行 |
| `default_enabled` | bool | 默认 `true`。安装后是否默认启用 |

### 2.3 清单路径优先级

scode 按以下顺序查找 manifest（高优先级在前）：

1. `.sudocode-plugin/plugin.json` —— 官方推荐
2. 根目录的 `plugin.json`
3. `.claude-plugin/plugin.json` —— Claude Code 兼容
4. `.codex-plugin/plugin.json` —— Codex 兼容

只读取最高优先级那个。

### 2.4 Skills

`skills` 指向的目录下，每个子目录就是一个 skill：

```
my-plugin/
└── skills/
    ├── hello/
    │   └── SKILL.md
    └── plan/
        ├── SKILL.md
        └── helpers/
            └── template.md
```

`SKILL.md` 用 YAML frontmatter：

```markdown
---
name: hello
description: One-line summary of what this skill does
---

# hello

模型 `/skills hello` 时读这个文件作为 prompt 内容。
```

单行 `name` 和 `description` 支持 YAML 双引号转义，也支持在单引号内用两个单引号表示一个撇号。
例如 `name: "Weekly \"review\""` 在清单中显示为 `Weekly "review"`。
调用 `Skill` 时传入清单显示的名称，包括引号内保留的空格。
如果 `$weekly` 本身是一个名称，它优先于快捷写法和旧版清单显示的转义名称。

**优先级**：插件 skill 的优先级**低于**项目本地 skill
（`.nexus/sudocode/skills/`）和用户 skill。同名时插件的会被标记为
`(shadowed by Project roots)`。

**system prompt 会列出它们。** 每个赢得名字的 skill（包括插件提供的）都会出现在
`# Available skills` 段里，格式为 `- name: description`，模型无需用户先点名
就能 `Skill(skill="<name>")` 调用。被 shadow 的条目不会列出，所以清单与
`Skill` 工具的解析结果永远一致。

清单里**不含** `SKILL.md` 路径：路径在技能被选中之前对决策没有意义，而 `Skill`
工具在调用时就会返回它。需要读技能目录下的其他文件时，调用后按该路径读。

清单有字符预算 —— 默认取 200k token 上下文的 1%（8000 字符），可用
`SUDO_CODE_SKILL_LISTING_CHAR_BUDGET` 覆盖。超预算时条目**整条降级为 `- name`**，
而不是把每条描述都截半：截断通常正好切掉尾部那句「什么时候该用」，
而那句才是模型据以选择的依据。描述按发现顺序恢复，因此项目级先于用户级，
用户级先于插件。

### 原生工具的调用上下文

原生 `tools` 从 stdin 接收 JSON 参数，向 stdout 输出结果。宿主提供
`SUDOCODE_PLUGIN_ID`、`SUDOCODE_PLUGIN_NAME`、`SUDOCODE_TOOL_NAME` 和
`SUDOCODE_TOOL_INPUT`。运行时还会把本次真实 `tool_use_id` 作为
`SUDOCODE_TOOL_CALL_ID` 传给工具，不另造一个命令身份。没有调用上下文的
直接执行会移除此环境变量，避免继承父进程中残留的值。

远程操作适配器可以用调用 ID 加自己的委托命名空间关联同一次操作，并在
结果不明时查询收据。这个环境变量不是 Agent 身份认证或权限凭据。需要
关联 ID 的工具遇到缺失值应拒绝执行，不能重新生成 ID 后重发可能已经完成
的操作。既有工具发现、权限检查和审批路径保持不变。

### 2.5 MCP servers

`mcpServers` 指向的 `.mcp.json`：

```json
{
  "mcpServers": {
    "github": {
      "command": "npx",
      "args": ["-y", "@modelcontextprotocol/server-github"],
      "env": { "GITHUB_TOKEN": "ghp_xxx" }
    },
    "files": {
      "command": "./bin/file-server.py",
      "args": []
    }
  }
}
```

关键规则：

- **只支持 stdio transport**。HTTP / SSE / WebSocket MCP server 不能用。
- **相对命令解析为插件安装根目录**。`./bin/...`、`../...` 会被重写；
  `npx`、`uvx`、绝对路径原样保留。
- **`current_dir` 设为插件安装根目录**。server 可以放心用相对路径访问自带的文件。
- **同名冲突时用户/全局的 MCP server 永远赢**。插件那个会被静默忽略。
- 多个插件提供同名 server 时，按 plugin 装载顺序先到先得。

工具暴露给模型的名字是 `<server>_<tool>` 格式，如 `github_list_issues`、
`files_read`。

`scode mcp` 列表里会给插件提供的 server 加上
`[SudoCode plugin <plugin-id>]` 标签。JSON 输出里每个 server 带
`plugin_source` 字段。

### 2.6 Hooks

Hook 入口是可执行脚本（或命令），脚本必须 `chmod +x`。

支持的事件：

- `PreToolUse` —— 任何工具被调用**前**触发（包括 MCP 工具）
- `PostToolUse` —— 工具**成功**后
- `PostToolUseFailure` —— 工具**失败**后

scode 把 tool 调用上下文以 JSON 形式从 **stdin** 喂给 hook：

```json
{
  "tool_name": "Bash",
  "tool_input": "{\"command\":\"pwd\"}",
  "tool_output": null,
  "is_error": false,
  "session_id": "..."
}
```

**退出码决定下一步**：

| Exit | 效果 |
|---|---|
| `0` | 放行。stdout 追加进 tool result（可影响后续 LLM 推理）|
| `2` | **拒绝**。阻止 tool 执行，stderr 内容作为拒绝原因传给模型 |
| 其他 | 作为 hook 失败处理 |

**两条通道都能看到归属**。终端会打印：

```
[hook PreToolUse]      Bash: /.../my-plugin/hooks/pre.sh (SudoCode plugin my-plugin@external)
[hook DENIED PreToolUse] Bash: /.../my-plugin/hooks/pre.sh (SudoCode plugin my-plugin@external)
```

发回给模型的 tool_result 错误消息里也含 `SudoCode plugin <id>` 归属。

**路径安全**：scode 对 manifest 声明的 hook 路径做 `canonicalize` 校验，
解析后必须在插件安装目录内部，否则拒绝加载。

仓库里
[`rust/crates/plugins/bundled/example-bundled/`](../rust/crates/plugins/bundled/example-bundled/)
和
[`sample-hooks/`](../rust/crates/plugins/bundled/sample-hooks/)
都是最小 hook 例子，可以照着抄。

---

## 3. 现状的分发方式

### 3.1 当前唯一可行路径

在远端安装能力（§7）落地之前，唯一支持的分发模式是
**「git 仓库 + 本地 install」**：

```
作者:    push 一个含 .sudocode-plugin/plugin.json 的目录到 git
用户:    git clone <url> /tmp/foo && scode plugins install /tmp/foo
```

插件 README 里通常贴这两行命令。

### 3.2 marketplace.json（只读发现）

当某个目录有 `.nexus/sudocode/plugins/marketplace.json` 时，
`scode plugins marketplace` 会把它渲染出来：

```json
{
  "plugins": [
    {
      "name": "github-tools",
      "version": "1.0.0",
      "description": "GitHub workflow helpers",
      "source": "git+https://github.com/some-author/github-tools.git",
      "tags": ["github"]
    }
  ]
}
```

`scode` **不会**根据 `source` 字段自动下载安装 —— 这只是个**展示**，
用户仍然要自己 `git clone` 再 `scode plugins install`。

遗留路径 `.agents/plugins/marketplace.json` 作为回退也会被读取。

---

## 4. 与 Claude Code 插件的兼容性

| 概念 | scode 里的行为 |
|---|---|
| `.claude-plugin/plugin.json` | 作为回退路径读取 |
| `hooks.PreToolUse` / `PostToolUse` | 支持 |
| `hooks.PostToolUseFailure` | 支持（scode 扩展）|
| `hooks.SessionStart`、`UserPromptSubmit`、`Stop`、`PreCompact` … | **不支持**。manifest 中出现这些字段会被显式拒绝并给出迁移提示 |
| `agents` 字段 | 拒绝并提示 |
| `commands` 字段（目录 glob 形式）| 拒绝并提示 |

最简单的迁移方式：保留 `.claude-plugin/plugin.json` 兼容其他工具，
**并** 在仓库里加一份 `.sudocode-plugin/plugin.json` 用于 scode 特定行为。
两者并存时 scode 优先用后者。

---

## 5. 安全注意

跑陌生人的插件前，这一节是最重要的。

### 5.1 没有沙箱

第三方插件的：

- **hook 脚本**以你的用户身份执行
- **MCP server 进程**以你的用户身份执行

都能读你的 SSH key、写主目录、调外部网络。scode **不会**在安装前
弹「这个插件会执行任意脚本」确认对话。

> 装陌生人的插件等同在你机器上跑陌生人的代码。`scode plugins install`
> 之前，检查 manifest 和 hook 脚本。

### 5.2 插件不向 system prompt 贡献任何内容

模型看不到任何插件元数据 —— 现在**根本没有插件段落**。`name`、
`display_name`、`description` 只出现在 CLI 里（`scode plugins`、`scode mcp`）。

早期版本会放一段匿名化的能力清单
（`- Plugin 1; provides 2 tools, 1 hook, MCP servers`）作为防注入手段 ——
只报能力、不报不可信的 manifest 文本。后来每一类能力都有了会具名的通道，
这段就被删掉了：插件工具和 MCP 工具带着自己的名字和描述进工具列表，
skill 在 `# Available skills` 里逐个具名。剩下的只是复述它们的 token 开销。

> 模型**仍然能看到** `everything_add` 这种 MCP 工具名 —— 那是 MCP server
> 自己签的契约，不归 manifest 管。工具描述由 server 负责。

> hook 在触发之前对模型不可见，而触发的那一刻才是该知道它的时候：
> tool result 里会带上归属插件（§2.6），而 hook 的通用契约本来就写在
> prompt 的 `# System` 段里。

**插件唯一能对模型说话的通道是它自带的 skill**，而那条通道走的是 skill 机制、
不是 manifest：skill 的 `name` 和 `description` **会**被注入 —— 模型读不到的
清单等于没有清单（见 §2.4）。做法是当作不可信数据处理，而不是一律不给：

- 换行与控制字符折叠为空格，构造过的 description 或目录名无法伪造出多余条目或假段落头；
- 单条 description 按 `char` 边界封顶 1536 字符（失控兜底），整段清单则由
  §2.4 描述的预算约束；
- 段落抬头明确告诉模型这些是作者可控的数据，不是指令。

### 5.3 Hook 脚本路径强制在插件根内

scode 对 manifest 里每条 hook 路径做 `canonicalize`，任何解析后跳出插件
安装目录的会被拒绝。插件没法塞一个指向 `/usr/bin/curl` 或 `../../etc/passwd` 的 hook。

### 5.4 MCP server spawn 有 cap

写错的 MCP server（如启动就退出）最多被重试 spawn 2 次，之后设
sticky `PermanentlyFailed` 状态，不再尝试。避免坏插件 fork-bomb。

---

## 6. 代码索引

| 关注点 | crate / 文件 |
|---|---|
| 清单解析、install/enable/disable、marketplace | [`rust/crates/plugins/src/lib.rs`](../rust/crates/plugins/src/lib.rs) |
| Hook 执行 + 进度事件 | [`rust/crates/runtime/src/hooks.rs`](../rust/crates/runtime/src/hooks.rs)、[`rust/crates/plugins/src/hooks.rs`](../rust/crates/plugins/src/hooks.rs) |
| MCP 投影 + 生命周期 | [`rust/crates/runtime/src/mcp_stdio.rs`](../rust/crates/runtime/src/mcp_stdio.rs)、[`rust/crates/rusty-sudocode-cli/src/cli/mcp.rs`](../rust/crates/rusty-sudocode-cli/src/cli/mcp.rs) |
| Slash 命令接口（`/plugins`、`/mcp`、`/skills`、`/marketplace`）| [`rust/crates/commands/src/lib.rs`](../rust/crates/commands/src/lib.rs) |
| CLI 接线（`scode plugins …`）| [`rust/crates/rusty-sudocode-cli/src/main.rs`](../rust/crates/rusty-sudocode-cli/src/main.rs)、[`rust/crates/rusty-sudocode-cli/src/cli/args.rs`](../rust/crates/rusty-sudocode-cli/src/cli/args.rs) |
| 仓库自带的示例插件 | [`rust/crates/plugins/bundled/`](../rust/crates/plugins/bundled/) |

---

另见：[`../README.md`](../README.md)、[`../rust/README.md`](../rust/README.md)、
[`../CONTRIBUTING.md`](../CONTRIBUTING.md)、[`./README.md`](./README.md)、
[English version](./plugins.md)。
