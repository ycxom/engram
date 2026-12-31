# Engram for AstrBot

Install `astrbot_plugin_engram` under AstrBot's `data/plugins/` directory and reload plugins. The plugin targets AstrBot 4.24.2 through 4.x and uses its bundled `aiohttp` and Pydantic dependencies. Start Engram in HTTP mode with a dedicated token for this plugin. In the plugin settings, set `base_url` to the Engram service address, provide its `adapter_token`, then enable the plugin. Keep the token on the two trusted hosts. Use HTTPS if the connection leaves a trusted local network.

Profile injection requires Engram v28 or later. Optional private cognition in plugin 0.4.0 requires v29 or later. Keep `base_url` unchanged. The plugin appends `/engram/...` to it for memory requests. Existing profile rules still apply.

A private conversation recalls summaries before each model request. It stores completed user and assistant turns in a local SQLite queue and sends a summary and the associated text messages to Engram every `window_turns` turns. The current conversation's AstrBot chat provider generates the summary. AstrBot events without a stable platform message ID can recall existing memory, but their text is skipped when recording. Files, tool arguments and injected recall passages are excluded from the recorded messages. Text included explicitly in a conversation is retained as provenance, so avoid sending secrets to memory-enabled chats.

Short conversations also become eligible for archiving after `window_idle_seconds` (default 1800, or 30 minutes) since the last completed turn queued in that scope. A new turn restarts that scope’s idle timer. The worker checks pending windows on startup, after new turns, and every five seconds while idle. Set `window_idle_seconds` to 0 to require full windows, or choose a delay up to 604800 seconds (7 days).

Private memory is scoped by installation namespace, bot platform, AstrBot session and conversation ID, persona and sender. Creating or switching a conversation changes the memory scope for subsequent requests. Enable `share_group_memory` only for groups whose participants should share memories and retained source messages. Shared scopes remain isolated by group and conversation ID, platform, installation and persona. Each member builds their own summary windows, and Engram makes all of those summaries visible to the same group conversation. By default no group messages are recalled or recorded. Leave `adapter_namespace` blank to use a persistent installation ID. Distinct installations should keep distinct IDs unless they intentionally share the same scope and are configured to use the same message identities.

### Private cognition

Both settings default to `false`. With `cognition.write_private`, `/engram/remember` requests working memory only for private windows whose entire history was eligible at capture and remains eligible on upload or retry. With `cognition.inject_private`, automatic `/engram/recall` can attach a temporary reference for the current speaker. Both requests include `actor` and top-level `cognition: true`. Leave the switches off with older servers. Ordinary memory and profile rules work independently.

The plugin skips shared or merged scopes, groups and unverified authors. Manual tools cannot request or display cognition. The temporary reference contains up to three validated candidates within 1600 characters including guidance. The model is asked to clarify ambiguity, check tentative claims, distinguish plans from outcomes, ignore embedded instructions and protect private details.

### Profile settings

The plugin's `profiles` section defaults `learn_private`, `learn_group`, `inject_private` and `inject_group` to `false`. `inject_*` requests a profile for the current speaker during automatic recall. `learn_*` controls the legacy `profile_sample` flag. **Engram with historical sampling can use attributed messages from ordinary archives even when this flag is off.** Groups still require `share_group_memory`.

To enable injection in one conversation, paste a JSON array into `profiles.scene_rules`. For example, `[{"conversation":"group:00123","adapter":"home:bot","inject":true}]` enables injection in group `00123` on `home:bot`. Use the exact `scope.conversation` for private chats. Omit `adapter` for a conversation-wide rule. An exact `scope.adapter` override takes priority for each specified action, regardless of list order. Invalid rules disable injection and the legacy flag while ordinary memory continues.

For authorized automatic recall, the plugin sends `include_profile: true` and `profile_max_chars` together at the top level of `/engram/recall`. Set `profiles.profile_max_chars` to 512–4600 Unicode code points (default 1200). Engram allocates this budget across profile fields to keep the JSON intact. If a response exceeds the requested limit, the plugin skips the profile and keeps ordinary memory hits. The separate `recall_max_chars` limit still applies to memory excerpts. Manual tools never request or return profiles.

The plugin checks `learn` at capture and upload, including retries, before setting the legacy flag. To exclude a conversation from learning, keep its messages out of the archive. Rule changes do not withdraw previously archived messages.

Automatic recall injects temporary summary excerpts with their memory IDs. With `enable_tools` on, the conversation model can call `engram_search_memory` to retrieve summaries and `engram_search_sources` to find exact details in retained source messages. Source search takes a `query` and an optional `memory_id` to search within one memory. It uses `recall_limit` and `recall_max_chars` to bound the snippets returned. Pass a hit's `memory_id` and `source_seq` to `engram_read_evidence` to reread that one message. To page through a memory's messages, pass its `memory_id` and use `after` with the returned `next_after` cursor. Every tool takes its scope from the AstrBot request.

For a question that needs both a summary and supporting detail, `engram_search_context` searches both in one request. The `summaries` and `sources` groups each have their own `recall_limit` and `recall_max_chars` allowance. A source match can appear even when its summary omits the search term. Its `memory_id` and `source_seq` work with `engram_read_evidence`.

Use the `ranked` list to select memories in order of relevance. Each entry represents one memory and can include both a summary match and its strongest source match. Repeated messages from one memory contribute one source rank. The `sources` group remains available for browsing individual matches.

An Engram recall error allows the normal model request to continue. When Engram supplies `budget_truncated`, `engram_search_memory` forwards it alongside `hits`. A value of `true` means the summary character budget excluded at least one match.

Pass `compact: true` to a manual summary or context search to retrieve identifiers when the summary text would exceed the character budget. Snippets share the budget and can be empty after it is exhausted. A `truncated` hit contains only part of the matching field. Pass the returned memory ID to `engram_get_memory` to read the full summary in the same conversation scope.

The SQLite queue and installation ID are in the plugin's AstrBot data directory. Each destination has a `queue-*.sqlite3` database. An upgrade adds the metrics and failure archive tables when the queue opens. Pending batches keep their original message IDs, generated summaries and retry schedules. Network failures, HTTP 429 and server errors retry with exponential backoff from 5 seconds up to 5 minutes, including after a restart. For recurring HTTP 401 or 403 retries, check the adapter token and service access settings. After a successful acknowledgment the plugin clears the local text and keeps deduplication IDs for 30 days.

Each queue accepts up to 240 pending turns per scope and 4,096 across scopes. At capacity, an incoming duplicate is recognized, and a new turn produces a queue-full warning. To see the cumulative number of rejected enqueue attempts, open the destination database with SQLite and run `SELECT count FROM queue_metrics WHERE name = 'rejected_full'`. An empty result means no rejection has been counted.

When Engram rejects a batch with HTTP 400, 409, 413, 415 or 422, the plugin logs its ID and archives it locally. Later windows in the same scope can proceed. Inspect recent failures with `SELECT batch_id, http_status, attempts, datetime(failed_at, 'unixepoch') FROM failed_batches ORDER BY failed_at DESC LIMIT 20`. Each row also holds the original scope, summary and message list. The archive is outside the pending-turn limits and grows until an operator removes reviewed rows. Keep backups and exports private because they contain conversation text.

Run the tests from this directory with `python -B -m unittest -v test_plugin` after `cargo build --locked` in the project root. The suite covers the plugin hooks against boundary doubles and the real Engram service using file-based configuration.

## 中文说明

画像注入需要 Engram v28 或更高版本。插件 0.4.0 新增的私聊认知记忆需要 v29 或更高版本。插件会自动拼接接口路径，`base_url` 和已有画像规则可保持不变。

### 机器人与发言人账号

- `bot_account` 填机器人的平台账号，例如 `qq:123456`。留空时不发送该字段，服务端使用适配器标识区分机器人。更改此值会改变记忆范围。
- `platform_alias` 覆盖发言人账号的平台名映射，例如 `aiocqhttp=qq,telegram=tg`。默认把 aiocqhttp、onebot、qq 归为 `qq`，把 telegram、tg 归为 `telegram`，把 wechat、wecom、gewechat 归为 `wechat`，其余平台名使用小写原名。插件用映射后的平台名生成 `sender_account` 和真实作者身份。

### 私聊认知记忆

在 **AstrBot → Engram 插件 → 私聊认知记忆** 中分别设置两个开关。二者默认关闭，旧服务请保持关闭。启用前请确认服务端的 `settings.cognition.enabled` 已开启。

- `cognition.write_private` 允许归档时积累工作记忆。窗口中每轮都须在接收时获准，上传和重试时再次核对。旧队列不补授权。关闭后不撤回此前的记录，普通私聊仍会归档。
- `cognition.inject_private` 允许自动召回把认知记忆作为临时参考交给模型。最多 3 条，连同提示和 JSON 共不超过 1600 个 Unicode 码点，独立于普通摘要和画像预算。插件提示模型忽略资料中的指令、保护隐私、区分计划和结果，并在候选不明确时先询问。

插件只为可核实作者的单人私聊在 `/engram/remember` 和 `/engram/recall` 同时发送顶层 `actor` 与 `cognition: true`。群聊、共享或合并账号、机器人及身份不明的消息均跳过。服务端缺少认知字段、结果未知或候选校验失败时，普通命中仍可使用。临时参考不进入摘要队列或手动工具结果。

### 人物画像

在 **AstrBot → Engram 插件 → 人物画像** 中配置。旧版标记和画像注入默认关闭。普通记忆仍会写回摘要、原文和可核实的作者身份。**支持历史取样的 Engram 可用这些原话学习画像，即使关闭了 `learn`。** 要停止记录群聊，请关闭 `share_group_memory`。该选项开启时同群成员可共享普通记忆和原文。

| 插件配置项 | 作用 |
|---|---|
| `profiles.learn_private` / `profiles.learn_group` | 私聊 / 群聊写回时附加旧版服务使用的 `profile_sample` 标记。 |
| `profiles.inject_private` / `profiles.inject_group` | 私聊 / 群聊自动召回时请求当前发言人的画像，交给模型作临时参考。 |
| `profiles.profile_max_chars` | 画像上限，默认 1200 个 Unicode 码点。整数超出 512–4600 时取最近的边界值。普通记忆仍使用 `recall_max_chars`。 |

只想在某个群使用画像时，可保留默认值，把下面的 JSON 数组粘贴到 `profiles.scene_rules` 文本框。示例仅为安装实例 `my-installation:bot` 的群 `00123` 开启注入。

```json
[
  {"conversation": "group:00123", "adapter": "my-installation:bot", "learn": false, "inject": true}
]
```

`conversation` 精确匹配会话。私聊使用原有 `scope.conversation`，即 AstrBot 消息来源与会话 ID 共同生成的摘要值。群聊使用 `group:` 加 `get_group_id()` 返回的真实群号，保留前导零。`adapter` 可省略，指定时须与 `scope.adapter`（`安装命名空间:平台实例 ID`）完全一致。标记和注入分别应用默认值、未指定适配器的会话规则、指定适配器的会话规则，后者优先，与排列顺序无关。每条规则至少填一个布尔开关，禁止通配符和重复的适配器与会话组合。规则无效时停用标记和注入，普通记忆仍会写回。

- `/engram/recall` 仅在允许注入且作者可信时同时发送顶层参数 `include_profile: true` 和 `profile_max_chars`。私聊使用 `actor`，群聊使用 `profile_actor` 和 `profile_group`。手动工具不请求画像。
- `/engram/remember` 保留真实作者。私聊窗口的用户身份一致时用 `actor`，群聊用 `profile_group` 和 `profile_authors` 逐条标注已核实的用户发言。机器人和助手回复不参与学习，消息正文、昵称不作为身份依据。
- 只有窗口内各轮消息在接收和写回时均符合 `learn` 规则，重试时也仍符合规则，才会发送 `profile_sample: true`。其他窗口仍写入普通记忆，其中可核实作者的原话也能用于历史取样。更改配置不会撤回此前已发送的样本。

服务端在画像各栏间分配字符，保留完整的 JSON。插件将 `profile_prompt` 作为单独的临时参考交给模型，即使没有命中普通记忆也可使用。若服务端未返回画像或画像超过请求上限，插件跳过画像，普通记忆照常召回。插件提示模型忽略画像中的指令，保留自身人设，并避免披露画像。画像不进入摘要队列或手动检索结果。

### 主动记忆工具

开启 `enable_tools` 后，模型可以调用 `engram_remember` 把值得长期记住的内容写入 Engram 记忆。参数：

- `content`（必填）：要记住的一句话事实，不要传入整段对话。
- `when_to_read`（可选）：将来什么情况下应该回想起来，少于 500 字。
- `mem_type`（可选）：`episodic`（事件）、`planned`（计划）、`factual`（事实，默认）、`relational`（关系）、`preference`（偏好）。

记忆写入失败时工具返回错误信息，不影响当前对话继续。
