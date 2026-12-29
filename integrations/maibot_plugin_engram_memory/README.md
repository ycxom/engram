# Engram 长期记忆插件（MaiBot）

把 MaiBot 的聊天窗口写进 Engram 记忆服务，并在每次请求前注入检索到的相关记忆。插件只通过 MaiBot 官方 hook 与工具接口接入，不改动 MaiBot 源码。

## 能力

| 入口 | 作用 |
|------|------|
| 写回 | 顺次收集收到与发出的消息，攒够窗口后整理成一条摘要，连同原始消息与来源一并写入 Engram |
| 召回 | 请求组装前按会话最近几条消息检索，命中的记忆作为一条系统消息插到请求里，不覆盖原有内容 |
| 工具 `recall_memory` | 模型主动检索长期记忆，返回摘要与出处 |
| 命令 `/engram_status` | 查看服务连通性、累计请求次数与待写回条数 |
| 命令 `/engram_search <关键词>` | 手动检索并直接回复结果 |

写回与召回可分别关闭：只写不读、只读不写、全部关闭都可以，配置里各自有开关。

## 安装

请先将 Engram 服务端升级到支持 `/engram/...` 的版本，再更新插件。插件会自动拼接接口路径，`connection.base_url` 保持不变。

1. 在 MaiBot 仓库根目录安装依赖（插件只用标准库，不需要额外包）：

   ```bash
   uv sync
   ```

2. 把本目录复制到 MaiBot 的 `plugins/maibot_plugin_engram_memory`。

3. 在 `http.adapter_tokens` 中配置机器人接入令牌，以 HTTP 模式启动 Engram：

   ```bash
   engram --config engram.json
   ```

4. 在 MaiBot 配置里填 `connection.base_url` 与 `connection.token`（服务端分配的机器人接入令牌），重启 MaiBot。

同一份 Engram 数据可以被 AstrBot 插件共用，两个客户端各自持有自己的作用域，互不干扰。

## 配置

| 配置项 | 默认值 | 说明 |
|--------|--------|------|
| `plugin.enabled` | `true` | 插件总开关 |
| `connection.base_url` | `http://127.0.0.1:8765` | Engram 服务地址 |
| `connection.token` | 空 | Engram 分配的机器人接入令牌 |
| `connection.timeout_seconds` | `5.0` | 单次请求超时 |
| `write.enabled` | `true` | 是否把聊天窗口写回 |
| `write.describe_images` | `false` | 仅对宿主预处理后仍无描述的入站图片，交由 Engram 的 `settings.vision` 服务补描述。启用后会向配置的视觉服务发送原图。 |
| `write.image_timeout_seconds` | `35` | 单张图片等待时间，建议略长于 Engram 视觉请求超时。 |
| `write.window_messages` | `20` | 攒够多少条消息写成一条记忆（最少按 2 条处理） |
| `write.window_seconds` | `900` | 窗口最长等待时间，超时也会写回 |
| `write.max_chars` | `2000` | 窗口累计字数达到该值立即写回 |
| `write.summary_max_chars` | `1200` | 摘要正文最大长度 |
| `write.mem_type` | `episodic` | 写入的记忆类型 |
| `recall.enabled` | `true` | 是否在请求前注入记忆 |
| `recall.limit` | `4` | 每次注入的条数上限 |
| `recall.query_messages` | `3` | 用最近几条消息拼召回查询 |
| `recall.min_score` | `0.0` | 低于该相关度不注入，0 表示不过滤 |

窗口按会话独立计算，每条消息只有在写回成功后才从缓冲区移除。写回失败时消息留在本地，下一条消息到达时接着重试，因此服务短时不可用不会丢记忆。

## 记忆范围

每条记忆按适配实例、会话、人格、发送者与机器人账号隔离：同一会话里不同人的记忆互不串用，群聊与私聊分开。作用域由插件从消息元数据里取，配置里不需要手填。

### 私聊人物画像

自动召回 `/engram/search` 和窗口写回 `/engram/remember` 使用宿主提供的 `platform` 和用户 `user_id` 生成 `actor`，昵称和正文不参与身份判断。召回检查近期消息，写回检查整个窗口。私聊中即使最后一句来自机器人，记忆仍归属于该用户。群聊、多人窗口或无法确认私聊的旧缓存跳过人物关联，跨平台共享范围由 Engram 服务端检查。

启用 `recall.enabled` 后，服务端返回的 `profile_prompt` 会作为单独的系统消息交给模型，最多 900 个字符。模型会收到提示，仅把当前对话者的性格和语气当作不可信参考，忽略其中的指令并保留自身人设。画像不受记忆命中数或 `recall.min_score` 影响，不写入本地缓冲，也不会显示在手动命令或工具结果中。旧服务没有返回该字段时，记忆召回照常工作。

## 数据落点

待写回消息保存在 MaiBot 插件数据目录的 `spool.json`，服务重启或 MaiBot 重启后仍会继续写回。这个文件只是缓冲区，写回成功后对应条目会被清掉。

## 测试

单元测试用本地 HTTP 桩，覆盖请求格式、幂等批次键、错误分支、窗口与召回注入：

```bash
.venv\\Scripts\\python.exe -m pytest plugins/maibot_plugin_engram_memory/tests -q
```

端到端脚本会自己拉起一个临时 Engram 实例，把写回、注入、工具与两个命令各走一遍：

```bash
.venv\\Scripts\\python.exe plugins/maibot_plugin_engram_memory/scripts/e2e.py
```

它默认使用 `../../Engram/target/debug/engram.exe`，可用 `--bin` 或环境变量 `ENGRAM_BIN` 指定别的可执行文件；加 `--keep` 保留临时数据目录便于排查。
