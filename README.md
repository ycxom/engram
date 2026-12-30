# Engram

Engram 最初是为 **VPetLLM 桌宠**开发的跨平台长期记忆服务，基于 VPetLLM 的长上下文记忆机制。它想解决一个具体问题：在桌面上和桌宠聊过的事，换到另一个聊天平台后，怎样才能接着聊？

VPetLLM 会把超出上下文窗口的对话整理成摘要。Engram 将这些摘要保存在独立的记忆库里，让客户端在需要时找回相关内容。后来，项目陆续加入了 **MaiBot、AstrBot** 插件，也通过 **MCP 和 REST API** 向其他应用开放记忆读写能力。

Engram 负责记住、关联和找回信息。比如你在桌宠端记下周六的出行计划，换到聊天软件后，机器人可以在你问起周末安排时，按你同意的范围查找这条记录。

**一个 Engram 实例是一个信任域。** 机器人接口默认按会话保存和检索，MCP 和 REST 使用固定的记忆库。接入模块负责核实发言人、检查用户权限、选择可读取的来源，并决定哪些内容能发给模型或对话中的其他人。只把令牌交给可信模块，不要交给终端用户或大语言模型。详见[身份和授权](docs/机器人记忆接口.md#身份和授权)。

## 记忆如何工作

- **数据看板**　登录后台即可查看近 14 天新增记忆、类型分布、图谱关系和向量覆盖率。[画像学习进度](docs/使用指南.md#数据看板与画像学习进度)会显示待学习数量、上轮结果和下次检查时间，也可以手动运行一轮。
- **保存与回查**　用 SQLite 在本地保存记忆。机器人插件可以同时归档摘要和原始消息，摘要漏掉的日期、编号等细节也能从原文中查找。
- **检索与更新**　支持中英文全文检索，可选向量检索和重排。偏好变了可以更新并保留历史版本，临时计划可以设置有效期。
- **大量记忆与并发**　[向量索引](docs/使用指南.md#向量索引与并发)按本次检索范围内的向量数选择精确扫描或 HNSW。查询模型较慢时，其他客户端仍能保存记忆和快速查找原文。
- **人物画像**　可以手写交流偏好和建议语气，也可让 Engram 根据接入方标记的本人发言学习。在 [AstrBot 和 MaiBot 插件中设置学习与注入场景](docs/使用指南.md#按场景学习和注入)，两者默认都关闭。
- **全局功能**　在[服务配置](docs/使用指南.md#全局功能开关)统一启停身份识别、个人记录、时间线、图谱搜索和反馈等功能。
- **记忆反思**　在记忆库中检查可能重复、互相矛盾的说法，按时间回看同一人物或主题的事件。检查在本地完成，原文保持不变。
- **人物与关系**　管理跨平台账号关联，或打开记忆星云图，观察一次检索点亮了哪些记忆。
- **机器人接入**　按发言时间查原话，带着证据更新人物事实、共同经历和关系状态。客户端可以先在本地快速检索，再按需读取全文或查找相关线索。详见[机器人记忆接口](docs/机器人记忆接口.md)。
- **接着上次聊**　机器人可在用户回来时查询[到期话题](docs/对话与跟进.md)，结合免打扰时间和个人意愿决定是否提起。群内用语只在原频道使用。
- **关系与偏好**　按天查看[互动情绪和关系变化](docs/关系状态.md#查询关系趋势)，用[个人反馈](docs/反馈强化.md)调整检索顺序。角色的临时心情和兴趣可以设置过期时间。

## 启动 Engram

已有部署请先[备份数据库并按原版本升级到 v23](docs/使用指南.md#升级到-v23)。v22 的会话配置仍可直接读取。从 v21 或更早版本升级时，还须将账号分组、场景规则和授权迁到接入模块。

### 下载编译好的程序

登录 GitHub，打开 [Build Engram](https://github.com/ycxom/engram/actions/workflows/build.yml)，选择一次成功的推送或手动构建，在 **Artifacts** 下载对应平台的压缩包。Windows 提供 x86_64 版，Linux 和 macOS 各提供 x86_64 和 ARM64 版。Linux 包在 Ubuntu 24.04 上构建，使用 glibc。

解压后进入程序所在目录，将 `engram.example.json` 复制为 `engram.json`。把 `http.adapter_tokens` 中的占位令牌换成随机生成的私密令牌，每个客户端使用独立令牌。Windows 运行 `./engram.exe --config ./engram.json`，Linux 和 macOS 运行 `./engram --config ./engram.json`。

推送到 `main`、推送 `v` 开头的标签或点击 **Run workflow** 都会运行测试并编译五个平台的发布包。压缩包保留 30 天，构建摘要提供下载链接和 SHA-256 校验值。面向 `main` 的拉取请求只运行测试。

### 从源码运行

准备 Rust 1.89 或更高版本、Cargo 和 C 编译工具链。在项目根目录将 [示例配置](examples/engram.json) 复制为 `engram.json`，按上文设置接入令牌后运行以下命令。

```sh
cargo run --locked -- --config ./engram.json
```

访问 [健康检查](http://127.0.0.1:8765/health)，返回 `ok` 即可接入。需要 Web 后台时，先配置 [管理页登录](docs/使用指南.md#管理页)。下文以同机部署为例，容器或其他设备请填写它们能够访问的服务地址。

## 接入客户端

Engram 为各客户端提供 `/engram/` 下的[机器人记忆接口](docs/机器人记忆接口.md)。插件中只填服务根地址，例如 `http://127.0.0.1:8765`。已有部署请先阅读[接口路径升级说明](docs/机器人记忆接口.md#接口路径升级)。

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

如果所有启用工具的会话都可以读写同一份记忆，也可以使用 **AstrBot 原生 MCP**。在 WebUI 的 **插件 → MCP** 中添加 Streamable HTTP 服务，填写 `http://127.0.0.1:8765/mcp`。由宿主保管独立的 `http.mcp_token`。详见 [MCP 配置示例](examples/astrbot-mcp.json) 和 [接入步骤](docs/使用指南.md#astrbot-原生-mcp-接入)。

## 更多文档

[完整使用指南](docs/使用指南.md) · [社交记忆](docs/社交记忆.md) · [REST API](docs/使用指南.md#rest-api-与-fastapi-接入) · [备份与恢复](docs/使用指南.md#在线备份与恢复)

## 许可证

Engram 及本仓库内的配套插件采用 [PolyForm Noncommercial 1.0.0](LICENSE) 源码可用许可证。欢迎出于非商业目的使用、修改、二次开发和再分发。**商业用途须另行取得授权。**

再分发时请附上许可证全文或协议原文链接，并保留协议要求的声明。第三方依赖遵循各自的许可证。
