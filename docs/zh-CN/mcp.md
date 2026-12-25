# MCP 服务器

`dup-detector` 可通过 stdio 作为常驻的 [MCP](https://modelcontextprotocol.io) 服务器运行：

```bash
dup-detector mcp
```

在 MCP 客户端中注册 release 产物。配置示例：

```json
{
  "mcpServers": {
    "dup-detector": {
      "command": "/absolute/path/to/dup-detector",
      "args": ["mcp"]
    }
  }
}
```

服务器按 `(workspace, scope)` 维护受内存预算与空闲 TTL 约束的内存索引（空闲后自动
回收，避免后台常驻占用大量内存），并依据文件 mtime/大小进行增量刷新。所有工具都**必须**
传入 `workspace` 参数，且必须为当前 agent 工作目录的绝对路径，**不能传子目录**；`$HOME`、
`/` 及系统/daemon 目录会被拒绝作为 `workspace`，且对 `$HOME`、`/`、隐藏点目录及系统/daemon
目录永不创建任何缓存文件。每次查询会从 `scope`/`workspace` 向上查找 `dup-detector.toml`
并与用户级配置合并。`scope` 可选且只允许为 `workspace` 本身或其子目录（支持相对 `workspace`
或绝对路径），越界路径会被拒绝，且不会在子目录中创建 `.dup-detector/`。解析后的 token 流
按相对 `workspace` 路径的哈希缓存到 `workspace` 下（通过 mtime、大小和文本哈希校验），
不同 `scope` 扫描同一工作区时复用同一份缓存条目。缓存始终锚定在 `workspace`——默认为
`<workspace>/.dup-detector/`；设置 `cache_location = "user-cache"` 可改放到平台用户缓存目录
（见[配置文件](configuration.md)）。可用 `reindex` 清空指定工作区的缓存。若保留默认位置且
不希望它被纳入版本控制，请将 `.dup-detector/` 加入 `.gitignore`。所有日志都写入 stderr，
以保持 stdio 协议干净。

## 工具

| 工具                     | 用途                           | 参数                                                                                                       |
| ------------------------ | ------------------------------ | ---------------------------------------------------------------------------------------------------------- |
| `find_clones`            | 全项目范围的重复代码           | `workspace`、`scope?`、`min_lines?`、`min_occurrences?`、`max_groups?`、`types?`、`parameterize_literals?` |
| `find_clones_in_file`    | 涉及指定文件的克隆             | `workspace`、`file`、`scope?`、`min_lines?`、`min_occurrences?`、`max_groups?`、`types?`、`parameterize_literals?` |
| `find_clones_for_region` | “我正在写的这段代码是否重复？” | `workspace`、`file`、`start_line`、`end_line`、`scope?`、`min_lines?`、`max_groups?`、`types?`、`parameterize_literals?` |
| `reindex`                | 丢弃指定 `workspace` 的全部内存索引并清空其磁盘缓存（下次扫描时重建） | `workspace` |

- `workspace` 为**必填参数**，必须是当前 agent 工作目录的绝对路径，不能是子目录。
- `scope` 默认为 `workspace`；可传相对 `workspace` 的路径或绝对路径，且必须位于 `workspace` 内。
- `types` 接受 `"type-1"`、`"type-2"`。
- `parameterize_literals` 默认为 `true`；传 `false` 可要求字面量精确匹配。
- `find_clones_for_region` 的 `min_lines` 默认为 `min(config.min_lines, 查询区间的行数)`；若文件尚未被索引，则即时解析。`file` 可相对 `scope` 或 `workspace`（或绝对路径），且必须解析到 `scope` 内，通过 `..` 等逃逸的路径会被拒绝。

## 响应结构

```json
{
  "files_scanned": 42,
  "groups": [
    {
      "token_count": 124,
      "clone_type": "type-2",
      "occurrences": [
        { "path": "src/a.rs", "start_line": 10, "end_line": 32 },
        { "path": "src/b.rs", "start_line": 4, "end_line": 26 }
      ]
    }
  ]
}
```

响应保持精简：仅路径、行号范围、大小与克隆类型，不返回源码片段。

## 给 coding agent 的全局指令示例

agent 只有在被明确要求时才会用到这些工具。把下面这段加入 agent 的
全局指令文件（如 `AGENTS.md` 或 `CLAUDE.md`），让它在合适的时机主动调用
dup-detector：

```markdown
## 重复代码检测（dup-detector MCP）

已配置 `dup-detector` MCP 服务器（工具：`find_clones`、
`find_clones_in_file`、`find_clones_for_region`、`reindex`）。请主动调用，
不要等用户点名：

- 新增或重构了较大一段代码后，用 `find_clones_for_region` 检查改动区域，
  发现重复时告知用户并给出抽取建议。
- 用户要求查找重复代码、评估重构机会或清理冗余时，先用 `find_clones`
  扫描项目。
- 准备抽取公共函数/模块前，用 `find_clones` 找出全部相同或近似的实现位置。
- 大批量改动后结果疑似过期时，先调用 `reindex`。

每次调用都必须把当前工作目录（工作区根目录，不能是子目录）传给 `workspace`；
需要缩小扫描范围到子目录时传 `scope`，缓存仍保留在 `workspace` 下。

响应只包含路径与行号范围（不含源码片段），需要源码时请自行打开文件。
```
