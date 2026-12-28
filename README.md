# Engram

Engram 最初是为 **VPetLLM 桌宠**开发的跨平台长期记忆服务，基于 VPetLLM 的长上下文记忆机制。它想解决一个具体问题：在桌面上和桌宠聊过的事，换到另一个聊天平台后，怎样才能接着聊？

VPetLLM 会把超出上下文窗口的对话整理成摘要。Engram 将这些摘要保存在独立的记忆库里，让客户端在需要时找回相关内容。后来，项目陆续加入了 **MaiBot、AstrBot** 插件，也通过 **MCP 和 REST API** 向其他应用开放记忆读写能力。

多个客户端可以连接同一个 Engram 服务。**各端的会话默认隔离**，你可以绑定同一人的不同账号，再按需授权共享。例如，你在桌宠端记下周六的出行计划，授权后，另一个支持共享记忆的客户端就能在你问起周末安排时找到这条记录。

## 记忆如何工作

- **保存与回查**　用 SQLite 在本地保存记忆。机器人插件可以同时归档摘要和原始消息，摘要漏掉的日期、编号等细节也能从原文中查找。
- **检索与更新**　支持中英文全文检索，可选向量检索和重排。偏好变了可以更新并保留历史版本，临时计划可以设置有效期。
- **大量记忆与并发**　[向量索引](docs/使用指南.md#向量索引与并发)按本次有权读取的记忆数量选择精确扫描或 HNSW。查询模型较慢时，其他客户端仍能保存记忆和快速查找原文。
- **人物画像**　分别填写对方的交流偏好和希望机器人采用的语气。可以让 AI 草拟，也可以为单个身份开启自动学习。授权后，私聊插件或 MCP 客户端可在对话时使用[人物画像](docs/使用指南.md#人物画像与对话语气)。
- **记忆反思**　在记忆库中检查可能重复、互相矛盾的说法，按时间回看同一人物或主题的事件。检查在本地完成，原文保持不变。
- **人物与关系**　管理跨平台账号关联，或打开记忆星云图，观察一次检索点亮了哪些记忆。
- **机器人接入**　按发言时间查原话，带着证据更新人物事实、共同经历和关系状态。客户端可以先在本地快速检索，再按需读取全文或查找相关线索。详见[机器人记忆接口](docs/机器人记忆接口.md)。

## 启动 Engram

准备 Rust 1.89 或更高版本、Cargo 和 C 编译工具链。在项目根目录将 [示例配置](examples/engram.json) 复制为 `engram.json`，把 `http.adapter_tokens` 中的占位令牌换成随机生成的私密令牌。接入多个客户端时，为每个客户端分配独立令牌。

```sh
cargo run --locked -- --config ./engram.json
```

访问 [健康检查](http://127.0.0.1:8765/health)，返回 `ok` 即可接入。需要 Web 后台时，先配置 [管理页登录](docs/使用指南.md#管理页)。下文以同机部署为例，容器或其他设备请填写它们能够访问的服务地址。

## 接入客户端

### VPetLLM 桌宠

1. 在 VPetLLM 中安装与宿主版本匹配的 `EngramMemoryPlugin`，重启桌宠并启用 `engram_memory`。该插件随 VPetLLM 插件项目单独提供。
2. 打开 **VPetLLM 设置 → 插件面板 → Engram**，填写服务根地址 `http://127.0.0.1:8765` 和分配给桌宠的接入令牌，测试连接后保存。

插件会将有效的历史摘要和新摘要从 VPetLLM 单向同步到 Engram，并在对话时检索相关记忆。Engram 离线时，桌宠仍可使用本地记忆，恢复连接后继续补传。

### MaiBot

1. 将 [MaiBot 插件目录](integrations/maibot_plugin_engram_memory) 复制到 MaiBot 的 `plugins/maibot_plugin_engram_memory`。
2. 在插件配置中将 `connection.base_url` 设为 `http://127.0.0.1:8765`，将 `connection.token` 设为分配给 MaiBot 的接入令牌，重启 MaiBot。
3. 发送 `/engram_status` 检查连接。插件积累足够的消息后会自动归档，之后可发送 `/engram_search 关键词` 验证检索结果。

插件在模型请求前自动补充相关记忆。写入窗口、召回条数等设置见 [MaiBot 插件说明](integrations/maibot_plugin_engram_memory/README.md)。

### AstrBot

如果希望 AstrBot 自动记住私聊内容，使用 [AstrBot 插件](integrations/astrbot_plugin_engram)，支持 AstrBot 4.24.2 至 4.x。

1. 将插件目录复制到 AstrBot 的 `data/plugins/astrbot_plugin_engram`，重新加载插件。
2. 将 `base_url` 设为 `http://127.0.0.1:8765`，在 `adapter_token` 中填入分配给 AstrBot 的接入令牌，打开 `enabled` 并保存。
3. 在同一私聊中保持相同的对话和人格。默认每 6 轮对话生成一次摘要，归档后可以问起之前提到的细节，验证自动召回。

如果只需要模型按需读写记忆，也可以使用 **AstrBot 原生 MCP**。在 WebUI 的 **插件 → MCP** 中添加 Streamable HTTP 服务，填写 `http://127.0.0.1:8765/mcp`。鉴权使用独立的 `http.mcp_token`。详见 [MCP 配置示例](examples/astrbot-mcp.json) 和 [接入步骤](docs/使用指南.md#astrbot-原生-mcp-接入)。

## 更多文档

[完整使用指南](docs/使用指南.md) · [跨平台共享授权](docs/使用指南.md#社交共享) · [REST API](docs/使用指南.md#rest-api-与-fastapi-接入) · [备份与恢复](docs/使用指南.md#在线备份与恢复)

## 许可证

Engram 及本仓库内的配套插件采用 [PolyForm Noncommercial 1.0.0](LICENSE) 源码可用许可证。欢迎出于非商业目的使用、修改、二次开发和再分发。**商业用途须另行取得授权。**

再分发时请附上许可证全文或协议原文链接，并保留协议要求的声明。第三方依赖遵循各自的许可证。
