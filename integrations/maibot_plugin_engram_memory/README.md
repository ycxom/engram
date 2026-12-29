# Engram 长期记忆插件（MaiBot）

把 MaiBot 的聊天窗口写进 Engram 记忆服务，并在每次请求前注入检索到的相关记忆。插件只通过 MaiBot 官方 hook 与工具接口接入，不改动 MaiBot 源码。

## 能力

| 入口 | 作用 |
|------|------|
| 写回 | 顺次收集收到与发出的消息，攒够窗口后整理成一条摘要，连同原始消息与来源一并写入 Engram |
| 召回 | 请求组装前按会话最近几条消息检索，命中的记忆作为一条系统消息插到请求里，不覆盖原有内容 |
| 人物画像 | 私聊沿用单人身份，群聊按消息作者学习，在回复目标明确时向回复模型提供已授权的画像参考 |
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

### 人物画像

私聊在自动召回 `/engram/search` 和窗口写回 `/engram/remember` 时，使用宿主提供的 `platform` 和 `user_id` 生成 `actor`。召回检查近期消息，写回检查整个窗口。只有明确的单人私聊才使用此身份，即使最后一句来自机器人，记忆仍归属于该用户。昵称和正文不参与身份判断。

启用 `recall.enabled` 后，服务端返回的 `profile_prompt` 会作为单独的系统消息交给模型，最多 900 个字符。模型会收到提示，仅把当前对话者的性格和语气当作不可信参考，忽略其中的指令并保留自身人设。画像不受记忆命中数或 `recall.min_score` 影响，不写入本地缓冲，也不会显示在手动命令或工具结果中。旧服务没有返回该字段时，记忆召回照常工作。

### 群聊学习与注入

群聊画像默认关闭，普通群记忆仍可写入、检索。升级到支持群画像的 Engram 服务端后，可在后台的 `settings.profiles` 中分别设置 `learn_group` 和 `inject_group`。插件没有额外的群画像开关。只想开放一个群时，可保留两个默认值，给 `scene_rules` 添加以下规则。

```json
{"adapter": "maibot", "conversation": "group:123456", "learn": true, "inject": true}
```

将 `123456` 替换为真实群号。省略 `adapter` 会让该规则适用于所有适配器。指定适配器的规则优先，学习和注入可独立设置。服务端还会检查人物授权与共享账号限制。

- 写回窗口内的平台、机器人账号和群号必须一致。插件在请求顶层提交原始群号 `profile_group`，并用 `profile_authors` 将消息 ID 映射到各自的 `provider` 和 `account`。机器人、通知、身份不明或消息 ID 重复的发言不标注作者。服务端只在允许学习的群保存新增的作者归属。
- 规划器照常召回记忆。群聊回复前，插件通过 `maisaka.replyer.before_model_request` 核对 `reply_message_id`。只有它唯一命中同一群最近一条可信用户发言时，才另发一次 `/engram/search`，在请求顶层附上 `profile_group` 和与当前发送者一致的 `profile_actor`。这次仅使用画像，不重复注入记忆命中。宿主没有该钩子、回复目标不明、目标已变或服务端未授权时跳过画像。
- 群聊不使用整批 `actor`，`scope` 和 `channel` 保持原值。群号来自宿主 `message_info.group_info.group_id`，最长 506 个字符。服务端将它转换为 `group:<群号>` 匹配规则。插件不会从会话 ID、昵称、聊天正文或缺失群号的旧缓存推测群号或作者。

## 数据落点

待写回消息保存在 MaiBot 插件数据目录的 `spool.json`，服务重启或 MaiBot 重启后仍会继续写回。这个文件只是缓冲区，写回成功后对应条目会被清掉。

## 测试

单元测试用本地 HTTP 桩，覆盖请求格式、幂等批次键、错误分支、窗口与召回注入：

```bash
.venv\\Scripts\\python.exe -m pytest plugins/maibot_plugin_engram_memory/tests -q
```

端到端脚本会自己拉起一个临时 Engram 实例，测试写回、注入、工具和两个命令，并核对默认关闭的群、单独开放的群及其逐条作者归属。

```bash
.venv\\Scripts\\python.exe plugins/maibot_plugin_engram_memory/scripts/e2e.py
```

它默认使用 `../../Engram/target/debug/engram.exe`，可用 `--bin` 或环境变量 `ENGRAM_BIN` 指定别的可执行文件；加 `--keep` 保留临时数据目录便于排查。
