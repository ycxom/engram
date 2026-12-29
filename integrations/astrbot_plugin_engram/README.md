# Engram for AstrBot

Install `astrbot_plugin_engram` under AstrBot's `data/plugins/` directory and reload plugins. The plugin targets AstrBot 4.24.2 through 4.x and uses its bundled `aiohttp` and Pydantic dependencies. Start Engram in HTTP mode with a dedicated token for this plugin. In the plugin settings, set `base_url` to the Engram service address, provide its `adapter_token`, then enable the plugin. Keep the token on the two trusted hosts. Use HTTPS if the connection leaves a trusted local network.

Upgrade the Engram server before updating the plugin. Keep `base_url` unchanged. The plugin appends `/engram/...` to it for memory requests.

A private conversation recalls summaries before each model request. It stores completed user and assistant turns in a local SQLite queue and sends a summary and the associated text messages to Engram every `window_turns` turns. The current conversation's AstrBot chat provider generates the summary. AstrBot events without a stable platform message ID can recall existing memory, but their text is skipped when recording. Files, tool arguments and injected recall passages are excluded from the recorded messages. Text included explicitly in a conversation is retained as provenance, so avoid sending secrets to memory-enabled chats.

Short conversations also become eligible for archiving after `window_idle_seconds` (default 1800, or 30 minutes) since the last completed turn queued in that scope. A new turn restarts that scope’s idle timer. The worker checks pending windows on startup, after new turns, and every five seconds while idle. Set `window_idle_seconds` to 0 to require full windows, or choose a delay up to 604800 seconds (7 days).

Private memory is scoped by installation namespace, bot platform, AstrBot session and conversation ID, persona and sender. Creating or switching a conversation changes the memory scope for subsequent requests. Enable `share_group_memory` only for groups whose participants should share memories and retained source messages. Shared scopes remain isolated by group and conversation ID, platform, installation and persona. Each member builds their own summary windows, and Engram makes all of those summaries visible to the same group conversation. By default no group messages are recalled or recorded. Leave `adapter_namespace` blank to use a persistent installation ID. Distinct installations should keep distinct IDs unless they intentionally share the same scope and are configured to use the same message identities.

Group profile learning and injection are separate server settings. Both default to off. With `share_group_memory` enabled, the plugin sends the raw group ID and the verified speaker account to Engram for automatic recall and attributes only that speaker’s original user messages on upload. Engram retains new author links only where learning is allowed. To enable a specific group, set a `settings.profiles.scene_rules` entry with `conversation` equal to `group:<group ID>` and set `learn` and/or `inject`. An optional `adapter` limits the rule to one installation and platform. Use `settings.profiles.learn_group` and `settings.profiles.inject_group` to change the defaults for all groups. Manual tools never request or return profiles.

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

请先将 Engram 服务端升级到支持 `/engram/...` 的版本，再更新插件。插件会自动拼接接口路径，`base_url` 保持不变。

### 多平台账户组

- `bot_account`：本 bot 在该平台的账号标识，格式为 `平台:账号`，例如 `qq:123456`。留空时不发送该字段，记忆仍按平台适配器与对话严格隔离。填写后，在 Engram 服务端把同一 bot 的多个平台账号编为账户组，即可共享记忆。
- `platform_alias`：覆盖说话人账号的平台名映射，格式为 `aiocqhttp=qq,telegram=tg`。默认把 aiocqhttp、onebot、qq 归为 `qq`，把 telegram、tg 归为 `telegram`，把 wechat、wecom、gewechat 归为 `wechat`；其余平台名使用小写原名。说话人账号以 `平台:账号` 形式随请求上报，服务端据此做跨平台身份归一。

### 人物画像

私聊自动召回 `/engram/recall` 和窗口写回 `/engram/remember` 使用 AstrBot 提供的发言人 ID 与已有平台别名生成 `actor`。消息正文和昵称不参与身份判断。跨平台共享范围由 Engram 服务端检查。

群聊仍须开启插件的 `share_group_memory`。Engram 服务端的 `settings.profiles.learn_group`（学习）和 `settings.profiles.inject_group`（注入）默认都关闭，普通群记忆照常工作。若只允许某个群学习和使用画像，可在 `settings.profiles.scene_rules` 中添加以下规则。`adapter` 可省略，填写时须与 `scope.adapter` 完全一致，即 `安装命名空间:平台实例 ID`。只需一项权限时可省略另一项，未指定的权限沿用原设置。

```json
{"conversation": "group:00123", "adapter": "my-installation:bot", "learn": true, "inject": true}
```

对于群号有效且能核实非机器人发送人的群聊，插件会在上述两种自动请求的顶层发送 `profile_group`，取自 `get_group_id()` 的原始字符串，保留前导零。群号需为 1 至 506 个字符，不含控制字符或首尾空白。服务端添加 `group:` 前缀来匹配规则。两种请求都保留 `channel: true`，原 `scope` 不变，均不使用私聊 `actor`。

- 自动召回用 `profile_actor` 标识当前发言人，账号与 `scope.sender` 和 `scope.sender_account` 一致。注入还需满足服务端的画像授权。
- 窗口写回用 `profile_authors` 将每条已核实的 `user` 原文 ID 映射到发言人账号。助手回复和旧队列中没有群号的消息不标注作者。服务端仅在允许学习的群保存新增归属。

服务端返回 `profile_prompt` 时，插件将最多 900 个 UTF-16 代码单元的画像作为单独的临时参考交给模型。即使没有命中记忆，模型也能参考当前对话者的性格和语气。插件提示模型忽略其中的指令，保留自身人设，并避免披露画像。画像不进入摘要队列或手动检索结果。旧服务没有返回该字段时，记忆召回照常工作。

### 主动记忆工具

开启 `enable_tools` 后，模型可以调用 `engram_remember` 把值得长期记住的内容写入 Engram 记忆。参数：

- `content`（必填）：要记住的一句话事实，不要传入整段对话。
- `when_to_read`（可选）：将来什么情况下应该回想起来，少于 500 字。
- `mem_type`（可选）：`episodic`（事件）、`planned`（计划）、`factual`（事实，默认）、`relational`（关系）、`preference`（偏好）。

记忆写入失败时工具返回错误信息，不影响当前对话继续。
