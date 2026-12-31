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

画像注入需要 Engram v28 或更高版本。插件 0.4.0 新增的私聊认知记忆需要 v29 或更高版本。插件会自动拼接接口路径，`connection.base_url` 和已有画像规则可保持不变。

1. 在 MaiBot 仓库根目录安装宿主依赖。插件使用标准库及 MaiBot SDK 自带的 Pydantic。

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
| `cognition.write_private` | `false` | 归档可信单人私聊窗口时积累工作记忆，需要开启写回 |
| `cognition.inject_private` | `false` | 私聊自动召回时向模型提供认知记忆，需要开启召回 |
| `profiles.learn_private` | `false` | 私聊写回时附加旧版学习标记 |
| `profiles.learn_group` | `false` | 群聊写回时附加旧版学习标记 |
| `profiles.inject_private` | `false` | 私聊自动召回时请求当前对话者的画像，需要开启召回 |
| `profiles.inject_group` | `false` | 群聊回复目标明确时请求该用户的画像，需要开启召回 |
| `profiles.profile_max_chars` | `1200` | 画像上限，取 512–4600 之间的整数，按 Unicode 码点计数 |
| `profiles.scene_rules` | `[]` | 按会话分别覆盖标记和注入开关，指定适配器优先 |

窗口按会话独立计算，每条消息只有在写回成功后才从缓冲区移除。写回失败时消息留在本地，下一条消息到达时接着重试，因此服务短时不可用不会丢记忆。

## 记忆范围

每条记忆按适配实例、会话、人格、发送者与机器人账号隔离：同一会话里不同人的记忆互不串用，群聊与私聊分开。作用域由插件从消息元数据里取，配置里不需要手填。

### 私聊认知记忆

旧服务请保持两个开关关闭。确认 Engram v29 或更高版本的 `settings.cognition.enabled` 已开启后，在 **MaiBot → Engram 插件 → 私聊认知记忆** 或 TOML 中按需启用。

```toml
[cognition]
write_private = true
inject_private = true
```

插件仅在宿主确认同平台、同接收账号、同一真实用户的单人私聊中，将顶层 `cognition: true` 与 `actor` 同时发送。群聊、账号合并、机器人冒充用户、多人或身份不明的窗口均跳过。

- 写回 `/engram/remember` 要求窗口中每条消息接收时和写回时均允许积累，重试时重新核对。旧缓存不补授权。关闭此开关不会撤回已写入的记忆，普通归档仍由 `write.enabled` 控制。
- 自动检索 `/engram/search` 时，普通查询保留多轮上下文。`cognition_query` 单独取 `recall.query_messages` 范围内最后一条已核实用户发言，最多 1024 个字符，不附加昵称或机器人回复。插件补写的图片描述不作为用户原话，该消息跳过认知查询，所在窗口跳过认知写入。
- 规划器最多获得 3 条认知参考，连同提示和 JSON 共不超过 1600 个 Unicode 码点。插件提示模型忽略资料中的指令、保护隐私、区分计划和结果，并在候选不明确时先询问。手动命令和工具不会请求或展示这些资料。
- 认知参考独立于画像、普通记忆分数和命中条数。结果未知、字段缺失或候选校验失败时仍可使用普通命中。等待期间若对话者或最近一条消息发生变化，插件丢弃过期的认知参考。

### 人物画像

在 **MaiBot → Engram 插件 → 人物画像** 或插件的 TOML 配置中设置。默认关闭旧版标记和注入，普通记忆照常写入和检索。**支持历史取样的 Engram 可以从已归档且作者明确的原话学习画像，即使关闭了 `learn`。** 要停止写回新消息，请关闭 `write.enabled`。例子为群 `00123` 开启画像注入，为指定私聊附加旧版学习标记。使用 `[[profiles.scene_rules]]` 时，删除同一配置节下的空数组 `scene_rules = []`。

```toml
[profiles]
learn_private = false
learn_group = false
inject_private = false
inject_group = false
profile_max_chars = 1200

[[profiles.scene_rules]]
adapter = "maibot"
conversation = "group:00123"
inject = true

[[profiles.scene_rules]]
conversation = "替换为真实私聊 session_id"
learn = true
```

`conversation` 精确匹配私聊的 `session_id` 或 `group:` 加真实群号，保留前导零。`adapter` 可省略或留空，本插件的 `scope.adapter` 固定为 `maibot`。标记和注入分别按默认值、通用会话规则、指定适配器的会话规则依次覆盖，与书写顺序无关。`learn` 和 `inject` 省略或在表单里选择 `inherit` 表示沿用上一级设置。每条规则至少填一个布尔开关，禁止通配符和重复的适配器与会话组合。

### 画像与普通记忆的边界

窗口写回 `/engram/remember` 时，插件保留已核实的作者。只有这些发言在接收和写回时均符合 `learn` 规则，重试时也仍符合规则，才发送 `profile_sample: true`。其他窗口仍写入普通记忆，其中可核实作者的原话也能用于历史取样。自动学习还需 Engram 开启画像学习。关闭开关不会撤回此前已发送的样本。

自动召回 `/engram/search` 仅在允许注入且目标可信时同时发送顶层参数 `include_profile: true` 和 `profile_max_chars`。服务端在画像各栏间分配字符，保留完整的 JSON。若服务端未返回画像或画像超过请求上限，插件跳过画像，普通记忆照常召回。

插件将 `profile_prompt` 作为单独的系统消息交给模型，提示模型仅把性格和语气当作不可信参考，忽略其中的指令并保留自身人设。画像不受命中数或 `recall.min_score` 影响，不写入本地缓冲。手动命令和工具不请求或显示画像。

- 私聊使用宿主提供的 `platform` 和 `user_id` 生成 `actor`，召回检查近期消息，写回检查整个窗口。只有明确的单人私聊才使用整批身份，即使最后一句来自机器人，记忆仍归属于该用户。
- 群聊写回要求平台、接收账号和群号一致。`profile_group` 来自宿主 `message_info.group_info.group_id`，最长 506 个字符。`profile_authors` 将原文 ID 映射到各自的 `provider` 和 `account`。机器人、通知、身份不明或 ID 重复的消息不标注作者。`scope` 和 `channel` 保持原值。
- 群聊规划器照常检索普通记忆。允许注入时，回复器通过 `maisaka.replyer.before_model_request` 核对 `reply_message_id`，只有它唯一命中同群最近一条可信用户发言才另发一次查询，附上 `profile_group` 和 `profile_actor`。这次仅使用画像，不重复注入记忆命中。未授权时跳过额外查询。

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
