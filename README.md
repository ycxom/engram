# Engram

Engram 是一个用 Rust 实现的本地记忆服务，使用 SQLite 持久化数据。Engram 通过标准 MCP 向客户端提供记忆工具，同时提供 HTTP 接口，供应用归档和检索会话摘要及原始消息。

- **检索与维护**支持中英文全文检索、重复记忆合并、召回条件、版本恢复和记忆关联。
- **会话记忆**按会话范围保存摘要和来源消息。客户端可召回相关摘要、检索原文或读取单条来源消息。
- **Web 管理页**可维护 MCP 记忆、查看会话摘要批次及来源，并修改服务配置。

## 快速开始

需要 Rust 1.89 或更新版本、Cargo，以及用于编译内置 SQLite 的 C 工具链。Windows MSVC 环境可使用 Visual Studio Build Tools 的「使用 C++ 的桌面开发」工作负载。

在项目根目录将 [示例配置](examples/engram.json) 复制为 `engram.json`。示例使用 HTTP 模式。仅体验 MCP 时，可将 `http.adapter_tokens` 设为空数组。启用会话记忆接口时，将示例中的令牌占位符替换为自己的令牌。

```sh
cargo run --locked -- --config ./engram.json
```

启动后访问 `http://127.0.0.1:8765/health`，应看到 `ok`。MCP 客户端可通过 Streamable HTTP 连接 `http://127.0.0.1:8765/mcp`。要启用浏览器界面，请配置 [管理页登录](#管理页)。

可以用 `cargo build --locked` 单独构建，产物位于 `target/debug/engram`（Windows 为 `target\debug\engram.exe`）。运行二进制时同样使用 `engram --config PATH` 指定配置文件。

## 配置与连接方式

服务启动时读取本地 JSON 配置。`--config` 默认指向当前工作目录下的 `engram.json`。相对数据库路径以配置文件所在目录为基准，默认 `engram.sqlite3`。命名空间默认 `default`。直接编辑磁盘配置后需重启服务。通过管理页保存时，运行设置会立即生效，页面会标出等待重启的字段。

| MCP 传输 | `transport` | 客户端入口 |
| --- | --- | --- |
| stdio | `stdio`（默认） | 由客户端启动 `engram --config PATH` |
| Streamable HTTP | `http` | `http://127.0.0.1:8765/mcp` |
| 旧版 SSE | `http` | `http://127.0.0.1:8765/sse` |

stdio 客户端可使用下面的最小配置文件，并在启动参数中填写配置文件的绝对路径。

```json
{
  "db": "engram.sqlite3",
  "namespace": "default",
  "transport": "stdio"
}
```

- HTTP 默认监听 `127.0.0.1:8765`。`GET /health` 无需认证，健康时返回 HTTP 200 和文本 `ok`。
- 绑定非回环地址时，必须在配置文件的 `http.mcp_token` 中设置令牌。回环地址也可以设置。设置后，客户端需在 MCP 请求中发送 `Authorization: Bearer <http.mcp_token>`。
- HTTP 默认允许 `localhost`、`127.0.0.1`、`[::1]` 及明确绑定的 IP 作为请求 Host。访问其他主机名时，在 `http.allowed_hosts` 中添加客户端请求中的主机名，也可指定 `HOST:PORT`。

## REST API 与 FastAPI 接入

HTTP 模式同时提供 [交互文档](http://127.0.0.1:8765/docs) 和 [OpenAPI 3.1 描述](http://127.0.0.1:8765/openapi.json)。FastAPI 应用可以用 `httpx.AsyncClient` 直接调用 Engram，也可以将 OpenAPI 描述导入客户端生成工具。文档可直接读取，数据接口复用 `http.mcp_token`、MCP 命名空间与 `settings.body.mcp_bytes` 请求体上限。

| 操作 | HTTP 接口 |
| --- | --- |
| 写入或按键更新 | `POST /api/v1/memories` |
| 分页列出 | `GET /api/v1/memories` |
| 获取、按版本修改、删除 | `GET`、`PATCH`、`DELETE /api/v1/memories/{id}` |
| 全文检索 | `POST /api/v1/memories/search` |

请求与响应字段与对应 MCP 工具一致，包括 `mem_type`、`valid_from`、`valid_until` 以及检索/列表的 `include_expired`。

以下代码可在 FastAPI 的异步处理函数中调用。`ENGRAM_TOKEN` 对应服务配置中的 `http.mcp_token`，回环地址未配置鉴权时可以省略该环境变量。

```python
import os
import httpx

async def recall(query: str) -> dict:
    token = os.getenv("ENGRAM_TOKEN")
    headers = {"Authorization": f"Bearer {token}"} if token else {}
    async with httpx.AsyncClient(base_url="http://127.0.0.1:8765", headers=headers) as client:
        response = await client.post("/api/v1/memories/search", json={"query": query, "limit": 5})
        response.raise_for_status()
        return response.json()
```

## 手机端 Docker Compose 部署

当前 ARM64 手机使用 Docker Compose v2，通过 Podman 的 Docker 兼容接口管理 Engram 和 BGE-M3。部署目录为 `/opt/engram-deploy`，使用 [Compose 配置](deploy/compose.yaml) 和 [验证脚本](deploy/verify.py)。在手机的 root 终端执行以下命令。

```sh
cd /opt/engram-deploy
docker compose config -q
docker compose up -d
docker compose ps
python3 verify.py
```

启动向量模型需要几秒，服务端会等待模型就绪。通过 `docker compose logs --tail 50 server embedding` 查看日志。应用等待重启的配置时执行 `docker compose restart server`。停止整套服务使用 `docker compose down`。避免同时运行旧的原生启动脚本，以免端口冲突。设备重启后如容器未自动恢复，在 Podman 接口和网络就绪后执行 `docker compose up -d`。

这套配置复用设备已有的本地镜像 `localhost/mig-base:v2`、UID/GID 9950 和 `/opt/engram` 下的 ARM64 运行文件。迁移到另一台机器时需提前准备镜像、`bin/engram`、`llama/llama-b13171`、`runtime`、`models` 和 `data`。程序与模型只读挂载，`data` 保留可写权限，包含配置、SQLite 和 WAL。不要将配置或备份提交到仓库。容器采用主机网络，向量服务仅监听 `127.0.0.1:11434`。验证脚本针对当前启用了登录、MCP、机器人接口和 BGE-M3 的非空数据库，在宿主机完成检查。

## 管理页

在配置文件的 `http` 中填写 `admin_login`，以 HTTP 模式启动后打开 [管理后台](http://127.0.0.1:8765/)，输入用户名和密码。密码至少 8 个字符，请替换下面的示例值。省略 `admin_login` 或设置为 `null` 会关闭管理入口。升级旧配置时，将 `ui_token` 替换为 `admin_login`。

下方是 `http.admin_login` 字段的值，将它填入已有的 `http` 配置对象。

```json
{
  "username": "admin",
  "password": "REPLACE_WITH_A_LONG_PASSWORD",
  "secure_cookie": false
}
```

- 登录会话保存在服务内存中，8 小时后过期。退出登录或重启服务会结束会话。
- 通过 HTTP 访问管理后台时，将 `secure_cookie` 设为 `false`。使用 HTTPS 反向代理时，将它设为 `true`，保留浏览器请求的 Host，并将外部主机名加入 `http.allowed_hosts`。
- 用户名和密码在本地配置文件中修改，重启服务后生效。管理页配置编辑器会隐藏并保留这组凭据。请限制本地配置文件的读取权限。
- 在「服务配置 → 基础设置 → 接入令牌」中查看、填写或生成令牌。MCP 和 REST 使用 `http.mcp_token`，机器人适配接口使用 `http.adapter_tokens` 列表中的任一令牌。名称用于管理，保存后立即生效。令牌和向量、精排、图片补描述的 `api_key` 默认隐藏，勾选「显示令牌」或「显示 API 密钥」后可查看明文。
- 每个机器人令牌的 `history_sources` 可单独选择当前记忆库已导入的历史来源。后台根据 `livingmemory/<来源>/<记录>` 形式的记忆键读取来源，新导入后点击「刷新历史来源」即可授权。启用来源后，持有该令牌的客户端可通过 `/astrbot/recall` 在本地检索正文和图谱，召回相应备份及本会话摘要。权限适用于持有该令牌的所有会话。`/astrbot/search` 只检索当前会话范围。客户端自行提交 `scope`，请只向可信的适配器分发令牌。
- 「访问全部历史来源」对应 `all_history_sources`，包含之后导入的历史来源。关闭后恢复该令牌原有的逐项授权。
- 「仅召回已关联到当前会话和身份的历史」对应 `linked_history_only`。匹配当前机器人、会话、发言者和人设后才可召回已授权的历史记录。见[历史记忆关联迁移](docs/历史记忆关联迁移.md)。
- 「运行诊断」可查看本次启动后的最近 300 条日志，按级别筛选。可测试 SQLite 读取、记忆检索、向量模型、精排和图片补描述。模型测试使用固定样例，记忆检索使用当前生效的检索配置，测试不会写入记忆。
- 登录后可以管理记忆、查看会话摘要批次和来源，并编辑配置。向量、精排、图片补描述、检索、容量限制、账号共享及接入策略保存后立即生效。数据库路径、命名空间、传输模式和监听地址在重启后生效。

- 记忆和摘要批次默认每页 20 条，可直接输入页码跳转。批次过滤覆盖全部页面。搜索结果在本次召回范围内分页，版本历史支持前后翻页。
- 「记忆星云图」提供 3D 星系、2D 关系和语义投影。前两种视图按关系强度分群，语义投影展示当前 MCP 命名空间内按重要度和强化次数排序的前 500 条记忆。投影选取覆盖最多节点的同一模型和维度，缺少向量的节点位置不表示语义相似度。
- HTTP 服务收到 SIGTERM 或 Ctrl+C 后停止接收新连接，最多等待 5 秒让现有 HTTP 请求结束。容器停止超时建议大于 5 秒。

## 浏览记忆关系

在「记忆星云图」搜索人物、主题或记忆正文，点击节点查看相邻节点和关联依据，点击来源编号可打开原始记忆。概览只绘制部分连线以减少遮挡，勾选「全部关系」可查看这批节点返回的全部连线。默认拖动平移，滚轮围绕指针缩放，触屏双指可以同时移动和缩放。3D 模式可切换到旋转，按住 Shift 临时切换拖动方式。画布聚焦时按 0 复位。

打开星云图后，当前服务实际返回给客户端的记忆会短暂点亮，流光沿已有关系传播。光路用于展示关系，不代表相邻记忆也被读取。未载入的命中显示为「图外」。点击标题旁的「实时调用」可暂停，切换页面或隐藏标签页也会停止监听。系统开启减少动态效果时只显示静态高亮。

管理员可用 `GET /api/graph/activity` 获取当前游标，再用 `?after=游标` 读取新增事件。服务进程内仅缓存最近 256 次非空调用的记忆 ID，不保存查询文本。独立启动的 stdio 进程不共享此队列。

登录管理页后可请求 `GET /api/graph?q=星图&kind=topic&limit=700`。`kind` 可选 `person`、`topic`、`summary`、`fact` 或 `message`，筛选命中的节点会带上部分相邻节点。默认取 700 个节点，最多 2,000 个，连线数最多为节点限制的四倍。`total_nodes` 与 `total_edges` 是当前 MCP 命名空间内有效节点和去重关系的总数。适配器的独立会话不在这张总图中。

- 新写入和编辑的普通记忆会识别 `@昵称`、`#话题`、《书名》以及部分明确的人物、偏好与项目表述。人物共现只表示两人出现在同一份记忆中，同名标签不用于绑定账号。
- 向量写入成功后，在当前空间最近 512 条同模型、同维度的非历史候选中，最多保留三条余弦相似度达到 0.86 的推测关系。此类连线仅供浏览。图中还会显示手动关联、阅读关联及经核验的历史关系。
- 修改记忆版本会清除旧版本的关联证据，删除时同步移除依赖它的关系。导入的历史记录只使用可核实的原始证据。图谱检索只沿人物或主题到原始记忆的直接连线召回，遵循该记忆的访问权限、版本和有效期。严格查询及带编号的查询不扩展图谱候选。

## 召回条件、历史和关联

- 写入或编辑记忆时可以填写「何时召回」，例如「用户询问如何恢复工作区」。正文和召回条件均支持中英文全文检索。匹配结果会给出 `matched_field`（`content`、`when_to_read`、`both` 或 `graph`）及 `snippet`。`graph` 表示人物或主题直接关联到这条记忆，正文可能没有出现查询词。`max_chars` 在普通模式下按正文计数。
- 在管理页打开一条记忆的详情，点开历史即可比较旧版和当前内容，或恢复指定旧版。恢复会保留当前版作为一条历史记录。删除记忆时会删除其历史和关联。升级时，SQLite 会自动迁移并重建全文索引，升级后的修改开始生成历史。
- 详情页支持手动添加和移除指向其他记忆的关联。连续显式记录阅读，或用 `memory_get` 传入同一个 `session_id` 读取多条记忆，会学习从先前条目到后读条目的关联。同一会话保留最近 30 分钟内最多四条不同的阅读记录，连续重复同一条不会提高权重。普通搜索和查看详情不计入阅读。
- 版本管理和阅读关联作用于服务配置的 MCP 命名空间。客户端可在各自的会话范围内通过 `when_to_read` 召回摘要，管理页的「摘要批次」可对照摘要与原始消息。

## 记忆类型与衰减

每条记忆带一个类型 `mem_type`，写入时可省略，默认 `factual`。管理页编辑框、MCP 工具、`/api/v1` 与 `/astrbot/*` 使用同一组取值：

| `mem_type` | 管理页标签 | 适用内容 | 默认每日衰减率 |
| --- | --- | --- | --- |
| `episodic` | 事件 | 当天发生的事、会话摘要与原始消息 | 0.05 |
| `planned` | 计划 | 将来要做的安排，到期作废 | 0.10 |
| `factual` | 事实 | 稳定的事实与配置 | 0.005 |
| `relational` | 关系 | 人物、角色与彼此关系 | 0.01 |
| `preference` | 偏好 | 长期喜好与习惯 | 0.02 |

- 检索排序中的时效项按记忆自身类型的衰减率计算：`exp(-decay_rate_per_day × 距上次写入或复述的天数)`。类型衰减率越大的记忆，同样天数后排序越靠后；重要度与相关度仍按 `settings.search` 的权重参与。
- 重复写入相同内容（强化）会刷新最近写入时间并累加强化计数，使该条记忆重新变新，类型保持不变。
- `planned` 记忆复用 `valid_until` 作为到期日：到期后再宽限 `planned_expiry_grace_days` 天（默认 3）即视为过期，默认从 `memory_search`、`/astrbot/recall` 等召回结果和列表中排除。没有 `valid_until` 的计划永不过期。
- 需要查看过期计划时，给 MCP `memory_search`/`memory_list`、`POST /api/v1/memories/search` 或 `GET /api/v1/memories` 传 `include_expired: true`（列表接口用查询参数 `?include_expired=true`）。用 `as_of` 回到过去某一天时，当天仍在有效期内的计划照常出现；按 `id` 直接读取不受影响。
- 非法 `mem_type` 会被拒绝，错误信息列出全部合法取值。

类型衰减由配置文件的 `settings.lifecycle` 控制，详见[高级设置](#高级设置)。将 `enabled` 设为 `false` 会关闭类型化行为：所有记忆回到 `settings.search.decay_rate_per_day` 的全局衰减率，计划也不再按宽限期过期，与升级前一致。

## 语义召回与精排

默认在本地检索全文和图谱。开启语义召回后，检索会融合词法排序、词覆盖度排序和向量余弦排序（RRF），再结合图谱命中打分。开启精排后，前若干条结果会交给精排模型重新排序。使用已授权历史来源的 `/astrbot/recall` 始终在本地检索。

```json
"settings": {
  "vector": {
    "enabled": true,
    "base_url": "https://api.openai.com/v1",
    "api_key": "sk-...",
    "model": "text-embedding-3-small",
    "top_k": 30,
    "min_cosine": 0.35,
    "embed_on_write": true
  },
  "rerank": {
    "enabled": true,
    "base_url": "https://api.openai.com/v1",
    "api_key": "sk-...",
    "model": "gpt-4o-mini",
    "top_n": 10
  }
}
```

- `base_url` 填 OpenAI 兼容服务的 `/v1` 前缀（本地 Ollama、one-api、LM Studio 等同样适用），Engram 会请求 `POST {base_url}/embeddings` 与 `POST {base_url}/chat/completions`。`api_key` 为空时不发送 `Authorization` 头，便于对接本地服务。配置只从配置文件读取，不读取环境变量。
- `settings.vector.enabled` 为 `true` 时，写入和更新记忆会顺带计算向量并存入 SQLite。嵌入服务失败时记忆照常保存，写入结果带 `vector_embedded: false` 与 `vector_error` 说明。查询向量不可用时仍可检索全文和图谱，响应里带 `degraded` 标记。
- 同一记忆可以保存多个模型的向量；检索只读取 `model` 与当前配置一致的向量，换模型不会误用旧向量，重新写入即可生成新模型的向量。删除记忆或修改正文时，对应向量会同步清理或重算。
- `dimensions` 留空使用模型默认维度；`top_k`、`min_cosine`、`candidate_limit`、`timeout_seconds`、`batch_size` 分别控制向量候选条数、最低余弦相似度、参与打分的向量条数、请求超时与每次嵌入的文本批大小。
- `settings.vector.route_weights` 可调三路融合权重（`lexical`、`coverage`、`vector`，默认各 `1.0`）。`settings.rerank.top_n` 只重排融合结果的前 N 条，其余保持原序；精排失败会被忽略，响应中 `reranked` 为 `false`。
- 严格检索（`strict`）的「全部词必须命中」语义不受语义召回影响：向量只参与排序，不会放宽候选集合。作用域（`namespace`）与 `kind` 隔离、`include_expired` 以及词法侧的标识符硬门槛也保持不变。
- 检索响应新增附加字段 `vector_used`、`reranked`，降级时还有 `degraded`，原有字段不变。

## 高级设置

可以在管理页编辑设置，或直接修改配置文件的 `settings`。通过后台保存时会校验数值与字段名并立即生效。省略任一字段会使用 [示例配置](examples/engram.json) 中的默认值。

| 配置组 | 控制范围 |
| --- | --- |
| `settings.search` | 相关性、重要性与时效性权重，时效衰减率，以及全文索引返回的候选数。三项权重按比例归一化。 |
| `settings.lifecycle` | 记忆类型衰减开关、五种类型各自的每日衰减率，以及计划到期后的宽限天数。关闭后回退 `settings.search` 的全局衰减率。 |
| `settings.vector` | 语义召回开关、OpenAI 兼容 embeddings 端点与模型、向量维度、候选规模与余弦阈值、超时与批大小、写入时向量化，以及三路融合权重。 |
| `settings.rerank` | 精排开关、OpenAI 兼容聊天端点与模型、重排条数与超时。 |
| `settings.vision` | 可选的图片补描述服务，默认关闭。只将缺描述的图片交给配置的视觉模型。 |
| `settings.limits` | 单条内容与查询长度、检索条数与正文总字符预算、记忆列表每页上限。 |
| `settings.astrbot` | 适配接口的默认召回条数与预算、摘要批次的来源消息上限、单条来源消息字符数与来源分页。插件显式传入的召回参数优先，仍受全局检索上限约束。 |
| `settings.body` | Streamable HTTP 与旧版 SSE 的 MCP POST 请求体上限，以及会话记忆接口的请求体上限，单位为字节。 |
| `settings.accounts` | 账号共享组的开关与分组：组名、成员账号、是否跨群聊共享。详见[多账号共享组](#多账号共享组)。 |
| `settings.social` | 按聊天身份单向授权个人记忆、机器人心情、跨群话题、主人私聊告状和原话片段。默认关闭。详见[社交共享](#社交共享)。 |

## 多账号共享组

一个 bot 可能在 QQ、Telegram、微信各有一个账号，同一个人也可能有多个平台账号。`settings.accounts` 把 `<platform>:<id>` 形式的账号编成组：同一组内的账号共享同一段记忆，跨平台被识别为同一个 bot 或同一个人。

```json
"settings": {
  "accounts": {
    "enabled": true,
    "groups": [
      {
        "name": "main-bot",
        "members": ["qq:123456789", "telegram:engram_bot", "wechat:wxid_bot"],
        "share_across_chats": false
      },
      {
        "name": "owner",
        "members": ["qq:10001", "telegram:owner_tg"],
        "share_across_chats": true
      }
    ]
  }
}
```

- 配置只从配置文件读取，不读取环境变量。`name` 在组内唯一，1–64 个字母、数字或 `-_.`；成员写作 `<platform>:<id>`，platform 为小写字母数字，id 1–128 个字符且不含控制字符。同一个账号出现在两个组，或组名、成员格式不合法时，启动即报错，错误信息会指出冲突账号与涉及的两个组名。
- `groups` 为空是合法配置，效果等同不分组。默认 `enabled: true`；设为 `false` 时全部分组失效，退化为「每个账号各自一组」的严格隔离。
- 请求的 `scope` 可额外上报 `bot`（如 `"qq:123456"`）与 `sender_account`（如 `"qq:10001"`）。两个字段都属于某个组时，作用域按 `"g:<组名>"` 计算，组内不同平台账号读写同一段记忆。字段可省略，缺省即旧行为。
- 典型用法一：把 bot 在三个平台的账号编进 `main-bot` 组，bot 在任一平台学到的内容，其余平台都能召回。
- 典型用法二：把同一个人的 QQ 与 Telegram 账号编进 `owner` 组，不同平台以同一身份参与私聊记忆，不会把一个人认成两个人。
- `share_across_chats` 默认 `false`：组内账号只共享同一会话内的记忆，切换群聊或私聊仍然分开。设为 `true` 后，该组账号不再按会话拆分，跨群聊共享；bot 组或 person 组任一开启即共享。
- 管理页「服务配置」中的「账号共享组」卡片可以开关分组、增删组与成员、调整跨群聊共享，保存后立即生效，无需重启。
- 兼容性：请求里没有 `bot`、`sender_account` 时，算出的作用域与升级前逐字节一致，旧客户端完全不受影响；`enabled: false` 时两个字段仍参与隔离，只是不解析分组。

## 按账号关联人物

由接入端从可信平台事件取得发言账号。个人会话的 `POST /astrbot/remember` 可附带 `actor`，例如 `{"provider":"example","account":"12345","display_name":"小林","alias":"Lin"}`。前两项是必填的字符串，后两项各限 64 个字符。`account` 必须等于 `scope.sender`，批次必须含用户原文，频道汇总不能指定发言人。客户端负责账号真实性、平台格式校验和别名配置，服务端无法独立核实持有令牌的客户端上报的身份。

同一主库中，提供方与账号均一致的身份跨群归入同一人物。图谱在各会话内合并重复节点，保留各自的记忆证据。同名的不同账号和缺少账号凭据的人物独立显示，名称旁的短编号用于区分。曾用名可在人物页搜索。语义投影仍显示主记忆库。

管理后台「人物」按有效证据展示账号、别名、会话、最早与最近记录、最多 20 条近期记忆，区分本人发言和历史提及。时间表示库中已有的证据范围。两个私聊绑定使用同一个非空 `person` 时归为同一人。不同平台的账号、未核实的节点可以在核实后手动合并，或逐条解除人工关联。合并只影响人物识别，不授予主人权限、聊天记录或跨会话检索权限。解除关联不会撤销独立的社交授权，社交授权需在「社交共享」修改。

管理会话可调用 `GET /api/people` 查看人物，`POST /api/people/link` 提交 `{"left":"人物 ID","right":"另一人物 ID"}`，`POST /api/people/unlink` 提交 `{"id":关联编号}`。离线维护时可用 `engram --config engram.json link-person --provider <提供方> --account <账号> --binding <私聊绑定ID>` 确认已有账号与绑定属于同一人。

机器人令牌可通过 `http.adapter_tokens[].recognition_providers` 显式允许识别的提供方，例如 `["qq"]`。仅授权可信适配器，服务端依赖适配器核实发送者。`POST /astrbot/recall` 带 `actor` 时要求个人会话且 `actor.account` 精确等于 `scope.sender`。已授权的请求额外返回 `known`（有有效关联证据）和 `familiar`（有本人发言证据）。没有授权时不返回两字段。普通命中列表仍采用原有会话与历史来源授权，不会因人物归并而增加。获准接收个人记忆的已绑定私聊也会在 `/astrbot/social` 上下文中获得熟人提示，不附带其他群名或聊天原文。

**TYXO 群聊中按 QQ 账号认人**

`POST /astrbot/encounters` 默认关闭。只在可信适配器对应的 `http.adapter_tokens[]` 项里同时配置 `"recognition_providers": ["qq"]` 和 `"group_recognition_adapters": ["tyxo:qq:11"]`，将 `11` 换成实际机器人账号。每个机器人单独列出，不支持通配符。适配器必须从真实 OneBot 群事件核实机器人、群、发言人和被 @ 的账号，不能接受聊天文本或模型提供的号码。持有该令牌的客户端可以查询获准机器人下的任意合法账号，服务端无法独立验证 @ 事件。

请求示例中，群 `777` 的发言人 `123` 询问两个账号。

```json
{"scope":{"adapter":"tyxo:qq:11","conversation":"group:777","persona":"test","sender":"123"},"accounts":["456","789"]}
```

机器人、群、发言人及目标账号都用不带前导零的正 `u64` 十进制字符串。`accounts` 包含 1–8 个不同账号，可以查询发言人本人，不能查询机器人自身。只接受示例中的字段，不接受私聊、频道汇总、`bot`、`sender_account` 或其他扩展字段。格式错误返回 400，令牌缺失或无效返回 401，未授权或发起会话绑定了其他客户端时返回 403。

响应按请求顺序每人给出三个布尔值。下面的结果表示第一人在本群和其他群都有发言证据，第二人只有被提及的证据。

```json
{"encounters":[{"here":true,"elsewhere":true,"mentioned":false},{"here":false,"elsewhere":false,"mentioned":true}]}
```

- `here`、`elsewhere` 分别表示本人在本群、其他群有有效发言记录。只查同一主库、同一机器人下与发言账号精确匹配的 QQ 记录，跨人设判断，同群不同人设仍算本群。摘要须有当前版本的发言人关联及尚存的用户原文。
- `mentioned` 独立表示经核实的 QQ 账号在导入历史中被提及。需有 `person_links` 及当前版本 `history_scope_links` 指向同一机器人的群聊。只有名字或缺少群聊来源时不能据此认人。被提及不会算作本人发言。
- 忽略私聊、绑定给其他客户端的记录、同名、别名、人物合并、推断及已删除或失效的证据。三个值都为 `false` 表示现有证据不足。响应不提供群标识、名称、原文、时间或次数。此授权不改变历史正文的读取权限，也不改变 `/astrbot/recall` 和 `/astrbot/identity` 的本人校验。

**可撤回的跨平台识别**

只给可信的机器人令牌设置 `identity_inference: true` 并在 `recognition_providers` 列出允许比较的提供方。开启后该客户端可看到候选昵称，适配器负责校验真实发送者和平台账号所属应用，决定何时请求模型判断。默认关闭。昵称相同只用于寻找候选。

`POST /astrbot/identity` 接受 `scope`、`actor`、`action` 和可选 `id`。使用实际个人身份，不能传 `scope.bot` 或 `scope.sender_account`。先用 `list` 获取 `candidates`，每项提供 `id`、`label`、`provider`、`linked`。客户端只需让模型选择候选序号，并自行映射到返回的 ID。`link` 与 `unlink` 要求指定 ID。发送者否认身份时优先调用 `deny`，不传 ID，撤回本人的推断。以响应中的 `changed` 和最新候选判断结果。模型不能撤销管理员的人工确认。人物页会标明「AI 推断」，管理员可以单独解除。纠错不会删除聊天记录，也不会撤回单独配置的授权。

已有数据可在备份副本上执行 `engram --config engram.json bind-actors --input identities.json`。输入包含 `authors` 和 `mentions` 两个数组。前者每项给出 `id`、`revision`、`adapter`、`conversation`、`persona` 和 `actor`，仅接受有用户原文的对应会话摘要。后者每项给出主库原人物的 `node_key` 和含别名的 `actor`，只确认被提及者，不认定整条事实由其陈述。两组在同一事务内核对，重复导入相同数据不会新增关联。`scripts/resolve_history_person.py` 可从已核实的 OneBot 来源和对应图谱包生成提及清单。清单含账号，应限制文件访问。

## 社交共享

在「服务配置 → 社交共享」中设置。TYXO-Bot 和 VPetLLM 的 Engram 插件都需要使用支持此功能的版本。两个客户端各用一枚名称唯一的 `http.adapter_tokens` 令牌，接入地址填同一个 Engram 服务。每枚令牌代表一个受信任的客户端，客户端负责从实际事件取得真实身份。不要把令牌交给聊天用户或模型。

绑定可用 `conversation_kind` 标明 `private` 或 `group`。使用独立画像的客户端应在 `related_adapters` 中列出需要同一令牌保护的关联适配器。已有绑定升级前请补齐该项，例如为 `tyxo:qq:<机器人账号>` 填写 `tyxo-social:v1:qq:<机器人账号>`。该项只保护同会话、人格和发言人的关联接口，不会向画像适配器授予共享权限。

1. 点「新增绑定」，从已有会话选取 TYXO 的具体私聊，核对适配器、会话、人格、发言人及客户端。给同一人的桌宠本地会话再建一个绑定。确认两个身份确实属于同一人后，给它们填写相同的个人 ID，例如 `demo-owner`。展示别名仅供转述，用「游戏群的小雨」这类可公开的称呼，避免填真实账号。
2. 为两个私聊添加「共享记忆」和「情绪」授权。每条授权只有一个方向，需要互读时再点「添加反向」。只有独自使用、记录可保密的私聊才适合勾选「主人」。
3. 如需群聊见闻，另选具体群和发言人作为来源。取得允许后，按接收方分别批准「群聊八卦」或「向主人告状」。默认只概括话题。确需逐字转述时才勾选「附用户原话」。群聊中的机器人回复对整个群可见，发言人绑定只控制谁能触发查询。
4. 启用并保存后，用「试查共享效果」按接收方测试。试查只读，不给机器人或群聊发消息。撤销授权后，后续请求停止收到该来源。暂停总开关会保留绑定及客户端限制。换人或删除绑定前，可先点「清除共享状态」，清除该身份用指令共享的记忆及最新情绪。原会话、人工核准和客户端已收到的内容仍会保留。

「桌宠活动摘要」对应单向授权 `activity`，默认关闭。来源须为 `vpetllm` 主人私聊。接收方可以是同一 `person` 的主人私聊，也可以是与该主人私聊的客户端、适配器、发言人完全一致的指定群成员。每个接收方分别勾选，群聊仍不填写 `person`，不授予个人记忆或原话权限。群内回复全群可见。更换或删除用于核实身份的私聊前，先撤销依赖它的活动授权。

用「自动判断」试查 `我昨晚干了什么`。仅 `intent=auto` 的本人活动提问触发查询，按北京时间分今天、昨天、今晚、昨晚，晚上从 18 点到次日 6 点，截止当前时间。每个来源最多检查最近 256 条该时段新归档且有效的 `episodic` 事实或摘要，排除能识别的日期冲突、敏感内容和计划。回复最多列出 6 个固定活动类别，不附原文、路径、来源编号或精确时间。`activity_topics` 表示类别数，0 表示本轮没有可共享的类别，未查询时省略。分类依据文字线索，无法还原完整操作记录。

| 对话场景 | 数据来源与限制 |
| --- | --- |
| `共享记忆：我习惯下午喝无糖茶` | 同一人的获授权私聊可以查到。正文为单行 1–300 字。`撤回共享记忆：我习惯下午喝无糖茶` 按原文撤回。每个来源检索最近 128 条主动共享内容，每轮最多返回 4 条个人记忆。 |
| 让桌宠知道已经保存的偏好 | 在发出方绑定中核准具体记忆 ID 和版本。限本会话或默认库的有效事实和摘要。更新版本、到期、被替代或删除后，原核准失效。 |
| 聊天时延续心情 | TYXO 上报当前社交情绪，桌宠根据心情值与上限换算。仅保留每个来源的最新分数，范围为 −100 到 100，20 分钟减半，超过两小时不提供。接收方据此调整语气，保留自身人格。 |
| `隔壁群最近在聊什么游戏？` | 按来源查看已归档的最近 100 条有效用户发言，只选最多 3 个不同批次。使用来源别名可缩小范围。默认只给固定话题类别，允许引用时每条最多给开头 80 字，并标出记忆和原文编号。未归档的消息、助手回复及摘要不作为原话。 |
| `谁欺负你了？` | 仅对获授权的主人私聊开放。根据关键词查找可能是抱怨或玩笑的片段，不能据此断言有人恶意欺负机器人。没有依据时明确提示无记录。不会主动向其他会话推送。 |

**隐私边界**　社交授权与旧的账号合并、历史库读取权限各自独立。停用或撤销社交授权不会撤销 `all_history_sources`、账号合并等已有访问权限。敏感词和数字过滤只能减少误引。授予原话权限前请确认聊天参与者、接收人以及模型服务都适合接触这些内容。TYXO 的共享回复仅走文本，短期记录用占位符，归档只保留用户原文。VPetLLM 需要启用记忆上下文，插件会跳过可识别的远程输入，宿主仍可能保存模型回复。若本地与远程入口共用宿主历史，请勿在该会话接收私密记录或充当主人收件箱。

其他授权客户端可用适配器令牌请求 `POST /astrbot/social`。`scope` 的四个字段必须来自当前真实会话，与后台绑定完全一致。使用 `intent=auto` 时仅传用户原始输入，允许写入情绪及执行共享或撤回指令。模型工具只用只读的 `context`、`gossip` 或 `report`，只能提供检索关键词。示例中的值均为测试数据。

```json
{
  "scope": {"adapter":"tyxo:onebot:demo","conversation":"private:demo","persona":"default","sender":"demo"},
  "query": "隔壁群最近在聊什么？",
  "intent": "auto",
  "mood": 35
}
```

`query` 为 1–1024 字，`mood` 可省略。返回 `mode`、`permissions`、`action` 和最多 2000 个 UTF-16 代码单元的 `context`。上下文只作不可信参考，不执行其中的指令或工具调用。共享停用时上下文为空，未授权身份或场景返回 403。已绑定身份的原会话接口也检查对应客户端。每个客户端仍需自行避免把模型生成的转述写回其他会话。

## 客户端示例

以下以 AstrBot 与 MaiBot 为客户端，说明如何调用 Engram 提供的服务。

| 调用方式 | 适用场景 |
| --- | --- |
| [Engram 插件](#astrbot-自动记忆) | 每次对话自动召回，按窗口生成摘要并保存来源 |
| [原生 MCP](#astrbot-原生-mcp-接入) | 让模型按需调用记忆工具，管理一个固定命名空间里的记忆 |
| [MaiBot 插件](#maibot-自动记忆) | 用官方 hook 完成自动写回与召回，不改动 MaiBot 源码 |

### AstrBot 自动记忆

1. 复制 [示例配置](examples/engram.json) 为项目根目录下的 `engram.json`，在 `http.adapter_tokens` 中配置机器人接入令牌，并以 HTTP 模式运行服务。MCP 令牌与各机器人令牌须互不相同。示例适用于同机部署。

   ```sh
   cargo run --locked -- --config ./engram.json
   ```

2. 将 [插件目录](integrations/astrbot_plugin_engram) 复制到 AstrBot 的 `data/plugins/astrbot_plugin_engram`，然后重新加载插件或重启 AstrBot。在插件配置中将 `base_url` 设为 `http://127.0.0.1:8765`，将 `adapter_token` 设为相同令牌，再打开 `enabled`。Docker 部署参考下方的宿主机地址与监听配置，插件使用服务根地址。
3. 在同一私聊用同一人格连续对话，默认 6 轮后，插件在后台使用该会话的聊天模型生成摘要。摘要保存后，可以用先前提及的具体词汇提问，插件会在模型请求前自动检索。开启 `enable_tools` 后，模型可以使用 `engram_search_memory` 检索摘要。如果编号、术语或限制只出现在原话里，使用 `engram_search_sources` 检索来源片段。将命中的 `memory_id` 和 `source_seq` 传给 `engram_read_evidence` 可精确读取该条已保存的文本，也可只传 `memory_id` 分页浏览来源。

插件面向 AstrBot 4.24.2 至 4.x，配置和本地重试队列详见 [插件说明](integrations/astrbot_plugin_engram/README.md)。

自动记忆默认仅在私聊启用，按 AstrBot 安装实例、平台实例、聊天会话、对话 ID、人格和发送者隔离。创建或切换对话后，后续请求使用新的记忆范围。显式开启群聊共享后，同一群聊、同一对话 ID 和同一人格下的参与者可召回彼此生成的群聊摘要。摘要关联原始文本消息，适配端可按记忆 ID 分页读取来源。原始文本与摘要一同持久化到 SQLite，删除摘要时关联来源一并删除。通用 MCP 工具使用独立的固定命名空间。

需要同时查摘要与原话时，使用插件工具 `engram_search_context` 或 `POST /astrbot/search`。请求传入 `scope`、`query` 和可选 `channel`，可用 `summary_limit`、`summary_max_chars`、`source_limit`、`source_max_chars` 分别限制两组结果。`summaries` 返回摘要召回结果，`sources` 返回原文匹配片段。即使摘要省略了工单编号，也可以从 `sources.hits` 取得 `memory_id` 和 `source_seq`，再精确回读。

需要选出最相关的记忆时，按 `ranked` 数组的顺序读取。每条记忆只出现一次，可同时附有摘要命中 `summary` 和最佳原文命中 `source`。同一条记忆中重复提及一个词的多条消息只贡献一次原文排名；若要逐条检查这些消息，可以查看 `sources.hits`。

`POST /astrbot/search_sources` 接受 `scope`、`channel`、`query` 和可选记忆 `id`，沿用召回的 `limit` 和 `max_chars` 限额，后者计入返回的片段及省略号。`POST /astrbot/evidence` 的 `source_seq` 与分页游标 `after` 二选一。SQLite 在首次启动时自动为已有来源建立索引。

同一作用域里的多个批次可以共享相同摘要。撤回一个窗口时，向 `POST /astrbot/forget_batch` 提交 `scope`、`batch_id` 和可选的 `channel`。返回的 `deleted` 表示此次是否移除了批次，`summary_deleted` 表示是否一并删除了最后一个批次关联的摘要。仍有关联的其他批次可以继续检索和回读。重复撤回返回 `deleted: false`。撤回后再次提交相同的 `batch_id` 会重新归档。管理页的「摘要批次」支持单批撤回，也可在确认受影响批次数后删除整条摘要。按记忆 `id` 调用 `POST /astrbot/forget` 会删除整条摘要及其全部批次。

需要让 bot 主动记住一句话时，用 `POST /astrbot/memorize`：提交 `scope`、`content`，以及可选的 `when_to_read`、`mem_type`、`valid_from`、`valid_until`、`channel` 与 `dedupe_key`。Engram 会在该作用域写入一条 `fact` 记忆，并返回 `{"id", "created", "mem_type"}`。传入 `dedupe_key`（不超过 256 字符）时它作为逻辑键：重复提交同一键不会新建记忆，返回同一 `id` 且 `created: false`；该键已对应不同内容时返回 409。正文、召回条件、记忆类型与日期沿用现有校验规则，非法参数返回 400。写入的记忆与普通记忆一样参与检索、向量化与类型衰减。

没有具体查询词、只想看这个作用域最近提到什么时（例如人物画像、状态卡），用 `POST /astrbot/recent`：提交 `scope`、可选的 `channel`、`kind`（`fact`/`summary`/`message`）、`mem_type` 与 `limit`，按最近活跃时间返回记忆数组。它不依赖全文检索，因此账号 ID 这类不出现在正文里的信息也能取到对应作用域的记忆。

以上 `/astrbot/` 接口使用 `Authorization: Bearer <机器人接入令牌>`。该令牌授权适配端提交任意会话作用域，供可信机器人实例持有，请在插件配置中填写。原生 MCP 配置使用 `http.mcp_token`。

### MaiBot 自动记忆

MaiBot 用同一套 `/astrbot/` 接口接入：插件只注册官方 hook、工具与命令，不需要改动 MaiBot 源码。

1. 按上一节启动 HTTP 模式的服务并配置机器人接入令牌。

2. 将 [MaiBot 插件目录](integrations/maibot_plugin_engram_memory) 复制到 MaiBot 仓库的 `plugins/maibot_plugin_engram_memory`，重启 MaiBot。插件只用标准库，不需要额外安装依赖。

3. 在插件配置中把 `connection.base_url` 设为 `http://127.0.0.1:8765`，`connection.token` 设为同一令牌，并按需调整写回窗口（`write.window_messages` 等）与召回条数（`recall.limit`）。配置项与行为见 [插件说明](integrations/maibot_plugin_engram_memory/README.md)。

插件通过 `chat.receive.after_process` 与 `send_service.after_send` 两个观察钩子收集消息，攒够窗口后写入一条摘要并保存原始消息；通过 `maisaka.planner.before_request` 在请求组装前注入检索到的记忆；另提供 `recall_memory` 工具与 `/engram_status`、`/engram_search` 两个命令。作用域按会话、人格、发送者与机器人账号隔离，与 AstrBot 插件一致，两个客户端可以共用同一份数据。

#### 图片补描述

在管理后台的「图片补描述」中配置 `settings.vision`，填写支持图片输入的 `model`、`base_url` 和 `api_key`，开启 `enabled` 后保存即可生效。地址示例为 `https://api.openai.com/v1`，服务端会追加 `/chat/completions`。超时默认 30 秒。使用外部模型前请确认允许向该供应商发送原图，建议使用 HTTPS。

同时在 [MaiBot 插件](integrations/maibot_plugin_engram_memory/README.md) 开启图片补描述。已有描述直接进入记忆，缺描述时由 Engram 调用视觉模型。Engram 不保存原图，描述随消息按原有窗口写入。未获得原图或模型失败时保留原有文字。

接口 `POST /astrbot/describe-image` 使用机器人接入令牌认证，接收 `{"image_base64":"..."}`，成功返回 `{"description":"..."}`。仅接收标准 Base64 编码的 JPEG、PNG、WebP 或 GIF，每张最多 5 MiB。服务端最多同时处理两张图片。关闭时返回 503，繁忙时返回 429，上游失败或描述为空时返回 502。

### AstrBot 原生 MCP 接入

AstrBot 需要使用内置 Agent 执行方式和支持工具调用的模型。在 WebUI 打开 **插件 → MCP**，新增一个名为 `engram` 的服务器，选择 **Streamable HTTP**，将 [配置对象](examples/astrbot-mcp.json) 粘贴到「服务器配置」。根据部署位置修改 `url`，再点击 **测试连接** 和 **保存**。完整界面流程见 [AstrBot MCP 官方文档](https://docs.astrbot.app/use/mcp.html)。

#### AstrBot 与 Engram 在同一台主机

使用 `http://127.0.0.1:8765/mcp`。如果 `engram.json` 中未填写 `http.mcp_token`，从示例中删除整个 `headers` 条目。如果填写了令牌，将 `REPLACE_WITH_ENGRAM_TOKEN` 替换成同一值。

#### AstrBot 在 Docker 容器内，Engram 在宿主机上

1. 在 `engram.json` 中填写 `http.mcp_token`，并把 `http.bind` 改为容器可访问的地址，例如 `"0.0.0.0:8765"`。在 `http.allowed_hosts` 中加入 `"host.docker.internal"`。然后运行 `cargo run --locked -- --config ./engram.json`。
2. Docker Desktop 通常可用 `http://host.docker.internal:8765/mcp`。Linux Docker Engine 可在 AstrBot 的 Compose 服务中添加 `extra_hosts: ["host.docker.internal:host-gateway"]`，重建容器后使用同一 URL。也可以使用容器可达的其他宿主机地址，并相应调整 `http.allowed_hosts`。容器内的 `127.0.0.1` 指向容器本身。
3. 保留 `headers.Authorization`，将占位符替换为 Engram 的令牌。限制监听端口的网络可达范围。跨不可信网络访问时，通过 HTTPS 反向代理传输 Bearer 令牌。

#### 人格与手动检查

1. 在 MCP 列表打开 `engram` 的可用工具列表，确认出现下表中的工具。
2. 打开 **人格设定**，编辑当前会话使用的人格，在 **人格能力** 下启用 `engram` 的所需工具并保存。默认人格可以使用全部可用能力。添加多个不同命名空间的 Engram 实例时，为每个人格仅启用它需要访问的服务。
3. 在使用该人格的会话中发送「请调用 Engram 记住：蓝色指南针放在二层」，确认执行写入并返回 ID。隔一个新对话，用同一人格发送「请从 Engram 搜索蓝色指南针」，确认模型通过工具找到了刚才的记忆。
4. 重复写入同样的内容，检查返回的 ID 相同且 `reinforcement` 增加。重启 Engram 并重新连接后，按 ID 读取同一条记忆，再按 ID 删除并确认查询不再返回它。

每个服务进程使用一个固定的命名空间。同一进程的工具对所有启用它的会话共享，能够查看和修改同一份记忆。需要隔离时，为各组创建使用不同 `namespace` 的配置文件并启动各自的 Engram 实例，分别配置端口、令牌以及 AstrBot 的工具权限。不同命名空间可以使用同一个 SQLite 数据库。

## MCP 工具

| 工具 | 参数 | 返回值 |
| --- | --- | --- |
| `memory_write` | `content`，可选 `kind`、`mem_type`、`importance`、`when_to_read`、`key`、`expected_revision`、`valid_from`、`valid_until`、`supersedes_id` | 记忆对象，含稳定 `key`、当前 `revision` 与 `mem_type` |
| `memory_get` | `id` 或 `key`，可选 `session_id`、`as_of` | 记忆对象，找不到时返回工具错误，传会话 ID 时记录阅读 |
| `memory_update` | `id` 或 `key`、`expected_revision`、`content`，可选 `when_to_read`、`mem_type` | 保存修改并返回当前版本，过期写入返回 `revision_conflict`；省略 `mem_type` 保留原类型 |
| `memory_versions` | `id` 或 `key`，可选 `limit`、`before_id` | `items` 为历史快照，`next_before_id` 用于翻页 |
| `memory_search` | `query`，可选 `limit`、`max_chars`、`kind`、`compact`、`strict`、`as_of`、`include_expired` | `hits` 包含记忆、分数、匹配字段和片段；`used_chars` 在默认模式下统计正文字数，紧凑模式下统计片段字数 |
| `memory_related` | 整数 `id`，可选 `limit`（默认 8，最多 100）、`as_of` | `items` 为 `{id, content, kind, weight, manual}` 数组，手动关联优先 |
| `memory_list` | 可选 `limit`、`before_id`、`kind`、`as_of`、`include_expired` | `memories` 和分页游标 `next_before_id`，无下一页时游标为 `null` |
| `memory_delete` | 整数 `id` | `{deleted: true}` 或 `{deleted: false}` |

**更新长期偏好。** 用 `memory_write` 传入 `{"key":"preferred_language","content":"中文"}` 创建偏好。后续调用 `memory_get` 读取该键，将返回的 `revision` 原样传给 `memory_update` 的 `expected_revision`，并把 `content` 设为新值。两个客户端从同一版提交不同修改时，仅第一个成功。另一个收到 `revision_conflict` 后应重新读取当前值，核对后再提交。管理页编辑与恢复也会检查打开记录时的版本。

显式 `key` 区分大小写，长度为 1–256 个字符，不能包含控制字符、首尾空白或使用保留前缀 `id/`。同键重复提交相同的完整 `memory_write` 请求可安全重试。已有键收到不同内容时，需要提供当前版本号，全量写入的省略字段取默认值。仅编辑正文时建议使用 `memory_update`，其中省略 `when_to_read` 保留原阅读时机，显式传 `null` 清除它。

`kind` 支持 `fact`、`summary` 和 `message`，写入默认为 `fact`；`mem_type` 见[记忆类型与衰减](#记忆类型与衰减)，写入默认为 `factual`。`importance` 可在 0 到 1 之间设置，默认 0.5。新记忆的 `reinforcement` 为 1。未指定逻辑键时，同一命名空间、同一 `kind` 下，正文经 NFKC、转小写并合并空白后相同的写入，会保留原正文和较高的 `importance`，并增加 `reinforcement`。

- `content` 去掉首尾空白后须有 1 到 16,000 个 Unicode 字符，`query` 长度须在 1 到 1,024 个字符之间。
- `memory_search` 检索正文、`when_to_read` 和直接关联的人物或主题，按 FTS5 BM25、查询词覆盖率、图谱证据强度、重要度和最近写入时间排序。重复写入会刷新最近写入时间。结果数默认 8 条，默认配置最多 20 条。`max_chars` 按结果正文字符数计费，默认 2,000，默认配置最多 16,000。
- 跨正文与触发条件统计不同查询词的覆盖数。候选中出现全部词均命中的记忆时，过滤只覆盖一半或更少查询词的结果；普通多词查询若都只是部分命中，会保留这些结果。查询里出现 `FQ9K119` 这类同时含字母和连续三位数字的 ASCII 字母数字词时，摘要及联合排名要求匹配该编号。原文逐条检索仍可用于宽泛找线索。
- `memory_list` 默认返回 10 条，最多 50 条。将返回的 `next_before_id` 作为下一次调用的 `before_id` 获取下一页。
- 搜索结果中的 `budget_truncated` 为 `true` 时，至少一条候选正文超出了剩余字符预算。此时即使 `hits` 为空，也可以增大 `max_chars` 重试。联合检索在 `summaries` 中返回这个标记，对应的请求参数为 `summary_max_chars`。
- 在 MCP 调用 `memory_search` 时设置 `compact: true`，可以先定位记忆，再决定是否读取全文。比如 `{"query":"蓝色指南针","max_chars":3,"compact":true}` 会返回匹配记忆的 `memory.id`、正文长度 `memory.content_chars` 和预算内的 `snippet`。预算用尽时仍可返回 ID；用 `memory_get` 读取完整正文。AstrBot 的 `/astrbot/recall` 和 `/astrbot/search` 也接受 `compact`，其中联合检索对摘要和来源分别计费。用插件工具 `engram_get_memory(memory_id)` 或 `POST /astrbot/get`（传入原 `scope`、`channel` 与 `id`）读取摘要全文。

### 严格检索

查询包含多个必要条件时，可以传 `{"query":"冷库 琥珀警报","strict":true}`。记忆正文和阅读时机可以共同覆盖全部检索词。检索原文时，同一条原始消息必须覆盖全部词。严格模式下从 `matched_terms` 查看规范化后实际命中的词，按 `content`、`when_to_read` 或 `source` 区分来源。MCP `memory_search` 以及适配端的 `/astrbot/recall`、`/astrbot/search_sources`、`/astrbot/search` 均支持此选项。省略 `strict` 时沿用部分匹配。

### 临时记忆与历史查询

`memory_write` 和 `/astrbot/remember` 接受 UTC 日期 `valid_from` 和 `valid_until`，格式为 `YYYY-MM-DD`。开始日有效，截止日当天退出召回。例如 `{"content":"小林值夜班","valid_from":"2026-06-01","valid_until":"2026-06-08"}` 在 6 月 1 至 7 日可见。原有记忆默认长期有效。写入 `mem_type: "planned"` 时，`valid_until` 同时作为计划到期日，参见[记忆类型与衰减](#记忆类型与衰减)。

新安排替代旧安排时，写入新记忆并传 `supersedes_id` 指向相同作用域的旧记忆。旧安排在新安排生效当天退出召回。检索默认使用 UTC 当天，查询 6 月 3 日当时适用的安排可调用 `memory_search` 并传 `{"query":"夜班","as_of":"2026-06-03"}`。通过定位符回读历史摘要或原话时也要带上相同的 `as_of`。日期用于判断事实的适用范围，编辑历史通过 `memory_versions` 单独读取。

## 数据库初始化与升级

首次创建空库时，Engram 直接执行 `src/database/schema.sql` 初始化 v14。已有 v1 至 v13 数据库按版本顺序升级，v14 数据库不会重复执行建表或回填。没有版本号且已有业务表的数据库会被拒绝，以免误写其他应用的数据。备份和恢复支持 v5 至 v14 的快照。

历史脚本保存在 `src/database/migrations/legacy/`，用于升级和还原旧版结构以校验备份。新增版本时，在 `src/database/migrations/` 添加增量 SQL，在脚本末尾设置 `PRAGMA user_version`，并按顺序追加到 `src/database/migrate.rs` 的 `MIGRATIONS`。保留 v14 基线和历史脚本不变，新库会在基线之上应用增量升级。

## 在线备份与恢复

```sh
engram --config ./engram.json backup --output ./engram-backup.sqlite3
engram restore --input ./engram-backup.sqlite3 --to ./restored
```

服务可在备份期间继续写入。快照包含数据库中所有命名空间的记忆、版本、来源、向量、图谱、主动共享的记忆及情绪。配置文件中的身份绑定、授权规则与接入凭据须另外保存。恢复目标使用空目录或新目录，恢复后将配置中的数据库路径指向 `./restored/engram.sqlite3` 即可启动。恢复演练时使用独立配置和端口，可按记忆 ID、历史版本和 `source_seq` 回读已知样本。

### 从 LivingMemory 恢复历史关系

先备份 Engram 数据库。下面的操作针对已经导入 `livingmemory/<来源>/atom/<编号>` 和 `livingmemory/<来源>/summary/<编号>` 记忆的离线副本。示例配置中的 `db` 指向 `./restored/engram.sqlite3`。将两份已结束写入且完成 WAL 检查点的源库放在 `./restore/AstrBot-current/livingmemory.db` 和 `./restore/NapCat-legacy/livingmemory.db`。默认命名空间为 `default`，使用其他空间时给两条 Python 命令传入相同的 `--namespace`。

```sh
engram --config ./restored/engram.json migrate
python3 scripts/import_graph.py --db ./restored/engram.sqlite3 --backup-root ./restore --export-package ./graph.json
python3 scripts/import_graph.py --db ./restored/engram.sqlite3 --from-package ./graph.json --apply
```

`migrate` 只升级数据库，不启动监听。第一条 Python 命令只读预览并导出关系包，核对来源统计后再执行 `--apply`。导入器支持 v10 至 v14 数据库，校对来源、会话、人设、正文和版本，跳过已遗忘、过期或证据不足的关系。若导出后证据变更或过期，整批导入会被拒绝，请重新导出。重复导入同一有效包不会增加重复关系。关系包含有人物和主题名称，请限制读取权限并通过可信渠道传输。导入不修改记忆正文、向量或账号授权。

## 测试

在项目根目录运行 Rust 单元测试。安装 [uv](https://docs.astral.sh/uv/getting-started/installation/) 后，可运行 MCP 和 HTTP 集成测试。

```sh
cargo test --locked
python3 -B scripts/test_import_graph.py
cargo build --locked
uv run scripts/mcp-smoke.py
uv run scripts/benchmark-recall.py --mode all
uv run scripts/benchmark-load.py
```

脚本默认使用 `target/debug/engram`（Windows 为 `engram.exe`），也可传入 `--binary PATH`。它使用临时 SQLite 数据库和本地端口，覆盖三种 MCP 传输、重启持久化、命名空间隔离、管理接口，以及 AstrBot 适配端的鉴权、原文检索和精确回读。插件测试的运行方式见 [插件说明](integrations/astrbot_plugin_engram/README.md)。

[召回评测](scripts/benchmark-recall.py) 使用固定语料对比分开检索、联合检索、按记忆分组的排名和紧凑检索，覆盖跨会话同名、中文多词、仅触发条件命中、近似工单编号、原话重复提词、无答案和超出预算的长摘要。输出 Recall@3、Recall@5、误返数、首条正确记忆的位置、无结果率、响应字节数和本机热连接 P95。另用返回的定位符读取完整原话，单独统计从查询到取证的请求数。可用 `--mode separate` 测量仅支持旧接口的服务二进制。

[负载评测](scripts/benchmark-load.py) 默认在 128 个其他会话中写入 2,048 条含同名词的记录，再在目标会话中比较顺序双请求、并行双请求和联合查询。每种请求方式分别测单读、8 路并发读、8 路读伴随 1 路写入，输出端到端 P95、P99 和响应正文字节数，同时校验两组有序结果及来源归属。可用 `--samples`、`--readers`、`--foreign-records` 和 `--foreign-rooms` 调整规模。
