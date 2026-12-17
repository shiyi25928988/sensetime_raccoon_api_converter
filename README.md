# xhx2api-rs —— 商汤小浣熊 OpenAI 兼容反代（Rust 实现）

把商汤「小浣熊」（`xiaohuanxiong.com`）的网页端/桌面端所依赖的 LLM 网关，逆向成本地一个
**OpenAI 兼容**的 HTTP 反代：客户端用 OpenAI SDK / `curl` 指向本服务，请求会被转发到小浣熊上游
（含 OpenAI 多模态 `content` 数组，也就是可以直接带图片），响应（含流式、思维链、function calling、usage）原样回传。

Rust 实现，参考 Go 版 [haoxinyu1/xiaohuanxiong2api](https://github.com/haoxinyu1/xiaohuanxiong2api) 的接口契约。

**与参考项目的主要差异：多账号导入（认证 JSON / JSONL），按 `X-Session-Id` 做会话粘性分配，token 失效用手机号 + 密码重登，每日签到由 Python 脚本过滑块领取。**

> **免责声明**：本项目为个人学习与自用工具，与商汤科技（SenseTime）没有任何关系，非官方、未获授权。
> 请自行确保使用方式符合上游服务条款与当地法律法规。

---

## 快速开始

### 1. 准备配置

```powershell
Copy-Item config.example.json config.json
# 编辑 config.json（监听地址、api_key 等；不需要密钥时保持默认即可）
```

`config.json` 支持 JSONC（`//`、`/* */` 注释与尾逗号）。**写错键名会启动失败**（未知键会报错）。

### 2. 准备账号（认证配置 JSON）

把商汤小浣熊导出的认证 JSON 放进 `data/accounts/` 目录，**放几份就会导入几个账号**：

```
data/
├── accounts/
│   ├── account_13800000000.json
│   └── account_13900000000.json
└── accounts.json        # 运行后自动生成（账号池状态）
```

单份认证 JSON 的格式（也可直接用面板粘贴/上传）：

```json
{
  "phone": "+8613800000000",
  "authorization": {
    "access_token": "eyJhbGciOi...(从认证 JSON 里原样复制)"
  },
  "points": {
    "available_points": 10500,
    "available": 10500,
    "tasks": { "register_pack": "completed", "desktop_login": "completed" },
    "tasks_done": 3,
    "tasks_total": 3,
    "checked_at": "2026-12-11T05:36:55.268019+00:00",
    "daily": 0,
    "signed_today": false
  }
}
```

支持的形态：

| 形态 | 说明 |
|---|---|
| `{"phone": "...", "authorization": {"access_token": "..."}}` | 标准认证配置（推荐） |
| `{"access_token": "...", ...}` | 顶层 access_token |
| `{"accounts": [ {...}, {...} ]}` | 一个文件里放多个账号 |
| JSONL：每行一个 `{"nickname":"…","credential":{"phone":"…","password":"…","access_token":"…"}}` | 账号列表；id 按行号为 `n0, n1, …`（与 Linux 账号池命名一致，`pool_exclude_ids` 默认排除 `n0`、`n1`） |

解析规则：

- `authorization.access_token` → 聊天请求的 `Authorization: Bearer`
- `phone` + `password` → token 为空 / 临期 / 被拒时自动用密码重登（上游没有可用的 refresh）。**只有 `phone` + `password` 也能导入**，token 由首次重登获得
- `authorization.refresh_token`（可选）→ 原样保留（签到脚本写入 cookie），不再用于续期
- `password` → **明文保存在 `data/accounts.json`**（已被 `.gitignore` 忽略），接口与日志都不回显；请收紧 `data/` 目录权限
- `phone` → 账号 id（`acct-<数字>`）与显示名；日志里手机号脱敏为 `前 3 位****后 4 位`
- `points` → 面板里展示的积分快照
- 其余未知字段 → 原样保留，回写账号池时不丢
- `expires_at` / `user_id` → 缺省时从 JWT 的 `exp` / `sub` 解析

### 3. 启动

```powershell
cargo run --release -- --config config.json
# 或直接跑预编译产物（仓库 bin/ 目录已附带，exe 与两个运行时 DLL 必须同目录）：
bin\xhx2api-rs.exe --config config.json
```

启动日志里看到「生效配置：监听=… 账号=…/… 可用=… 冷却=… 目录扫描=…」即启动成功。

### 4. 验证

```powershell
# 健康检查
Invoke-RestMethod http://127.0.0.1:3066/healthz

# 模型列表
Invoke-RestMethod http://127.0.0.1:3066/v1/models

# 一条流式 chat
curl.exe -N -H "Content-Type: application/json" -d '{"model":"sn-glm-5-3-flash","messages":[{"role":"user","content":"你好"}],"stream":true}' http://127.0.0.1:3066/v1/chat/completions

# 浏览器打开管理面板
start http://127.0.0.1:3066/admin
```

> 若 `config.json` 设置了 `api_key`，`/v1` 请求要加 `-H "Authorization: Bearer <api_key>"`；
> 若设置了 `admin.api_key`，面板地址要带 `?key=<admin_api_key>`。

---

## 多账号导入与会话粘性分配

账号以「一份认证 JSON = 一个账号」为单位管理；JSONL 则是「一行 = 一个账号」。

### 导入方式（三选一）

1. **目录导入**：把多份 `*.json`（或一个 `.json` / `.jsonl` 账号列表）放进 `data/accounts/`，启动时自动扫描；面板点「扫描目录」可随时重扫。
2. **面板上传**：面板顶部「选择 JSON 文件（可多选）」→ 一次导入多份。
3. **粘贴导入**：把 JSON / JSONL 文本粘到输入框 → 导入。

导入后每个账号会被**逐个验证**：用它的 token 只读打一次上游模型目录，返回上游状态码与模型条数。
（`accounts.verify_on_import=false` 可关闭。）

### 选号规则（hub 语义）

- 请求带 **`X-Session-Id`** 请求头，或 OpenAI 请求体带 **`user`** 字段（`/v1/messages` 只认请求头）时，
  同一 session id **恒拿同一账号**，直到映射自首次绑定起满 `accounts.session_ttl_seconds`（默认 7 天）过期。
- 新 session 分给**池内绑定数最少**的可用账号（并列取池顺序靠前的）。映射保存在 `data/sessions.json`。
- 不带 session id 的请求在池内可用账号间**纯轮询**，不建映射、不计入绑定数。
- 账号不可用（禁用、冷却、重登退避）时该 session 下次请求改绑；401（重登后仍 401）、429、重登失败会解除绑定；
  5xx / 网络错误只换号重试，不解绑。
- 「池内」= 启用 + `in_pool` + 不在 `accounts.pool_exclude_ids` 里。面板「账号池」的「移出池 / 加入池」按钮切换 `in_pool`
  （`PATCH /admin/api/accounts/{id} {"in_pool": false}`）。
- session id 由客户端自报、不做鉴权，只是路由提示。

面板「账号池」表格的**操作**列：

| 按钮 | 作用 |
|---|---|
| **移出池 / 加入池** | 该账号是否参与轮转（`PATCH /admin/api/accounts/{id}` 的 `in_pool`） |
| **测试** | 用该账号 token 只读打一次上游目录 |
| **禁用 / 启用** | 临时下线该账号 |
| **删除** | 移除该账号 |

---

## 配置项说明

### 顶层

| 键 | 默认值 | 含义 |
|---|---|---|
| `listen` | `"0.0.0.0:3066"` | 监听地址与端口；非法（无法解析或端口越界）会报错退出。 |
| `api_key` | `""` | `/v1/*` 的 Bearer 鉴权密钥；空 = 不鉴权。 |
| `max_body_mb` | `64` | 聊天请求体上限（MB）。 |
| `shutdown_timeout_seconds` | `10` | 收到 SIGINT/SIGTERM 后优雅退出的超时（秒）。 |

### `upstream`

| 键 | 默认值 | 含义 |
|---|---|---|
| `llm_base` | `"https://xiaohuanxiong.com/api/web/llm/v2"` | LLM 网关基址（chat、模型目录）。 |
| `auth_base` | `"https://xiaohuanxiong.com/api/web/auth/v1"` | 鉴权基址（密码重登、订阅信息）。 |
| `points_base` | `"https://xiaohuanxiong.com/api/web/points/v1"` | 积分基址（余额、账单）。 |
| `origin` | `"https://xiaohuanxiong.com"` | 主站 origin（签到与账单接口挂在这里）。 |
| `connect_timeout_seconds` | `30` | TCP 建连超时（秒）。 |
| `response_header_timeout_seconds` | `120` | 等待响应头超时（秒）。 |
| `login_timeout_seconds` | `20` | 密码重登超时（秒）。 |
| `refresh_timeout_seconds` | — | **已废弃**，仅为兼容旧配置保留，不再生效。 |
| `catalog_timeout_seconds` | `10` | 拉取模型目录超时（秒）。 |
| `balance_timeout_seconds` | `20` | 查询积分/余额超时（秒）。 |
| `bills_timeout_seconds` | `25` | 账单核对超时（秒，签到用）。 |
| `insecure_skip_verify` | `false` | 是否跳过上游 TLS 证书校验（仅排障用）。 |
| `user_agent` | `"xhx2api-rs/0.1.0"` | 发往上游的 `User-Agent`。 |
| `extra_headers` | `{}` | 附加到所有上游请求的头（键值均为字符串）。 |

### `accounts`

| 键 | 默认值 | 含义 |
|---|---|---|
| `file` | `"./data/accounts.json"` | 账号池状态文件（token、密码、运行期状态）。 |
| `dir` | `"./data/accounts"` | 认证 JSON 配置目录（启动时扫描 `*.json`）。 |
| `sessions_file` | `"./data/sessions.json"` | 会话 → 账号映射文件。 |
| `session_ttl_seconds` | `604800` | 会话映射有效期（秒），自首次绑定起算。 |
| `pool_exclude_ids` | `["n0","n1"]` | 不进轮转池的账号 id。 |
| `relogin_margin_seconds` | `3600` | token 剩余不足这么久时，使用前先密码重登（秒）。 |
| `nightly_relogin_margin_seconds` | `604800` | 维护任务：token 剩余不足这么久就重登（秒，含池外账号）。 |
| `maintenance_seconds` | `21600` | 维护任务间隔（秒）：清理过期会话 + 临期重登；`0` = 关闭。 |
| `login_backoff_seconds` | `1800` | 密码登录被拒后的退避时长（秒）。 |
| `active_file` / `strategy` / `refresh_margin_seconds` / `refresh_on_401` | — | **已废弃**，仅为兼容旧配置保留（启动时有一条 warn），不再生效。 |
| `cooldown_seconds` | `600` | 上游 429 后该账号的冷却时长（秒）。 |
| `max_attempts` | `3` | 一次客户端请求最多尝试几个不同账号。 |
| `verify_on_import` | `true` | 导入后自动打一次上游目录验证 token。 |
| `points_refresh_seconds` | `300` | 积分自动刷新间隔（秒）；`0` = 不自动刷新，只在面板手动刷新。 |

### `models`

| 键 | 默认值 | 含义 |
|---|---|---|
| `default` | `"sn-glm-5-3-flash"` | 请求未给 `model` 时使用的模型 id。 |
| `validate` | `"catalog"` | 模型校验：`none`（原样透传）或 `catalog`（不在目录里则 400；目录为空时跳过校验）。 |
| `catalog_cache_seconds` | `600` | 目录内存缓存有效期（秒）。 |
| `catalog_cache_file` | `"./data/model_catalog.json"` | 目录持久化缓存文件。 |

> 模型名一律用**上游 id**（`sn-glm-5-3-flash`、`sn-glm-5-3`、`sn-kimi-k3` 等），没有别名映射。

### `log`

| 键 | 默认值 | 含义 |
|---|---|---|
| `level` | `"info"` | 日志级别：`debug` / `info` / `warn` / `error`。 |
| `access_log` | `true` | 是否向 stdout 打印 `[access] …` 访问日志。 |
| `buffer_size` | `500` | 面板「最近请求」保留的条数。 |
| `file` | `""` | 额外日志文件路径；空 = 只写 stdout。 |

### `admin`

| 键 | 默认值 | 含义 |
|---|---|---|
| `enabled` | `true` | 是否启用 `/admin` 与 `/admin/api/*`；`false` 时一律 404。 |
| `api_key` | `""` | 面板与 `/admin/api` 的鉴权密钥；空 = 不鉴权（仅内网）。支持 `Authorization: Bearer` 与 `?key=`。 |
| `title` | `"小浣熊反代"` | 面板顶部标题。 |

### `checkin`

| 键 | 默认值 | 含义 |
|---|---|---|
| `enabled` | `true` | 是否启用每日签到后台任务。 |
| `time` | `"00:01"` | 每日触发时刻（本地时间 `HH:MM`）。 |
| `on_start` | `true` | 启动时若「今天还没成功」立即补签一次。 |
| `python` | `"python"` | 运行签到脚本的解释器（Windows 上可写 `py` 或 python.exe 的完整路径）。 |
| `script` | `"./scripts/claim_daily.py"` | 签到脚本路径。 |
| `chrome_path` | `""` | Chrome 可执行文件；空 = 自动探测（也支持环境变量 `XHX_CHROME_PATH`）。 |
| `user_agent` | `""` | 签到浏览器 UA；空 = 按平台取真实桌面 Chrome。 |
| `timeout_seconds` | `2400` | 签到脚本整体超时（秒），超时杀掉子进程。 |
| `workdir` | `""` | 签到脚本工作目录；空 = 服务当前目录。 |
| `bills_limit` | `20` | 「上游积分消费」账单查询条数。 |
| `verify_bills` / `spacing_ms` | — | **已废弃**，仅为兼容旧配置保留，不再生效。 |
| `retry_interval_minutes` | `30` | 当天失败后的重试间隔（分钟）。 |
| `max_attempts_per_day` | `5` | 当天最多尝试次数（含首次）。 |
| `history_file` | `"./data/checkin.json"` | 签到历史文件。 |
| `history_days` | `30` | 历史保留天数。 |
| `spacing_ms` | `0` | 账号之间的串行间隔（毫秒）。 |

---

## HTTP 端点

| 方法 | 路径 | 鉴权 | 说明 |
|---|---|---|---|
| GET | `/healthz` | 无 | 健康检查。 |
| GET | `/favicon.ico` | 无 | 返回 204（在鉴权前短路）。 |
| GET | `/v1/models` | `api_key` | OpenAI 模型列表：`id`（`name` 同值）是请求用的模型 ID，`display_name` 是模型名（如 `Raccoon-Work`），`description` 是一句话说明。 |
| POST | `/v1/chat/completions` | `api_key` | 聊天补全（OpenAI 形状），支持流式/非流式、思维链、function calling、图片输入。 |
| POST | `/v1/messages` | `api_key` | **Anthropic Messages API 兼容端点**，支持流式/非流式、图片、工具调用。鉴权同时接受 `Authorization: Bearer` 与 `x-api-key`。 |
| GET | `/admin`、`/admin/` | `admin.api_key` | 内嵌管理面板 HTML。 |
| GET | `/admin/api/status` | `admin.api_key` | 版本、运行时长、账号/模型统计。 |
| GET | `/admin/api/accounts` | `admin.api_key` | 账号池快照（不含完整 token，只有尾 4 位）。 |
| POST | `/admin/api/accounts/import` | `admin.api_key` | **multipart** 上传一份或多份认证 JSON。 |
| POST | `/admin/api/accounts/import_json` | `admin.api_key` | 粘贴 JSON 导入：`{"content":"…"}` 或 `{"files":[{"name":…,"content":…}]}`。 |
| POST | `/admin/api/accounts/scan` | `admin.api_key` | 重新扫描 `accounts.dir`。 |
| GET | `/admin/api/accounts/balance` | `admin.api_key` | 实时拉取每账号积分与钱包明细，并回写账号池（面板「刷新积分」按钮即调它）。 |
| POST | `/admin/api/accounts/{id}/test` | `admin.api_key` | 用该账号 token 只读打一次上游目录。 |
| PATCH | `/admin/api/accounts/{id}` | `admin.api_key` | 更新 `name`/`phone`/`priority`/`enabled`/`access_token`/`refresh_token`/`in_pool`。 |
| DELETE | `/admin/api/accounts/{id}` | `admin.api_key` | 删除账号。 |
| GET | `/admin/api/models` | `admin.api_key` | 模型目录条目。 |
| GET | `/admin/api/requests?limit=N` | `admin.api_key` | 最近 N 条请求日志。 |
| GET | `/admin/api/stats` | `admin.api_key` | 用量统计：总量、按模型、按账号、近 24 小时分桶（口径=进程内请求日志缓冲）。 |
| GET | `/admin/api/usage/bills?limit=N` | `admin.api_key` | 各账号最近的上游积分账单（真实扣费记录），默认条数取 `checkin.bills_limit`。 |
| GET | `/admin/api/checkin` | `admin.api_key` | 每账号的签到状态与历史。 |
| POST | `/admin/api/checkin/run` | `admin.api_key` | 立即触发一次签到；已有一轮在运行时返回 **409**。 |
| GET | `/admin/api/apiconf` | `admin.api_key` | 对外接入信息：Base URL、token、模型列表、端点清单（面板「API 配置」页签的数据源）。 |
| POST | `/admin/api/apikey` | `admin.api_key` | `{"action":"generate"｜"set"｜"disable"}`，生成/设置/关闭客户端 token，立即生效并写回 `config.json`。 |

---

## Anthropic 兼容端点（`/v1/messages`）

除了 OpenAI 形状的 `/v1/chat/completions`，本服务同时提供 **Anthropic Messages API** 形状的
`/v1/messages`，Claude Code / Anthropic SDK 之类客户端可以直接指向它：

```bash
curl http://127.0.0.1:3066/v1/messages \
  -H "x-api-key: <api_key>" \
  -H "anthropic-version: 2023-06-01" \
  -H "content-type: application/json" \
  -d '{"model":"sn-glm-5-3-flash","max_tokens":256,
       "system":"你是一个助手",
       "messages":[{"role":"user","content":"你好"}]}'
```

上游小浣熊网关本身是 OpenAI 形状，所以这个端点内部做一层双向翻译：

| 方向 | 翻译内容 |
|---|---|
| 请求 | `system`（字符串或块数组）→ 一条 system 消息；`messages[].content` 的 text / image / tool_use / tool_result / document 块 → OpenAI content、`tool_calls` 与 `role=tool` 消息；`max_tokens`、`temperature`、`top_p` 透传；`stop_sequences` → `stop`；`tools[].input_schema` → `parameters`；`tool_choice` 的 auto/any/tool → auto/required/function |
| 非流式响应 | → `{"type":"message","role":"assistant","content":[{"type":"text",…}],"stop_reason":"end_turn|max_tokens|tool_use","usage":{"input_tokens":N,"output_tokens":M}}`；tool_calls 转成 `tool_use` 内容块 |
| 流式响应 | → Anthropic 事件流：`message_start` → `content_block_start` → `content_block_delta`（`text_delta` / `input_json_delta`）→ `content_block_stop` → `message_delta`（stop_reason + usage）→ `message_stop` |
| 错误 | → Anthropic 信封 `{"type":"error","error":{"type":"…","message":"…"}}`；鉴权失败为 `authentication_error`，限流为 `rate_limit_error`（并带 `retry-after`），其余为 `api_error` |

选号、token 刷新、429 冷却、错误重试等行为与 `/v1/chat/completions` **完全一致**
（两种协议共用同一段转发逻辑），请求也会记进面板的「最近请求」。

---

## Windows 托盘图标（右下角状态栏）

Windows 下运行会在**右下角通知区域**放一个浣熊图标，同时提供可见入口：

| 操作 | 效果 |
|---|---|
| 左键单击图标 | 用系统默认浏览器打开管理面板（`/admin`）；500 毫秒内的双击只开一次 |
| 右键图标 | 弹出菜单：打开管理面板 / 服务地址（灰显项，显示端口）/ 打开日志目录 / 退出服务；菜单被取消（ESC 或点别处）时同样自动打开管理面板 |
| 悬停图标 | 提示栏显示「商汤小浣熊反代 · 127.0.0.1:3066」，后台服务的端口一眼可见 |
| 启动瞬间 | 通知区弹出气泡「商汤小浣熊反代已启动」，正文写明服务地址与管理面板 URL（图标被折叠到「^」里也能看到） |
| 「退出服务」 | 触发优雅关闭（与 Ctrl+C 等价：先停收新请求，再等在途请求结束） |

配置项（`config.json` 的 `tray` 段）：

```jsonc
"tray": {
  "enabled": true,                // 是否创建托盘图标
  "open_browser_on_start": true,  // 启动后自动用浏览器打开管理面板
  "tip": "商汤小浣熊反代"          // 托盘图标悬停提示
}
```

- 托盘图标是内嵌在可执行文件里的 32×32 ICO（`assets/tray.ico`），不依赖外部文件；启动时把它落成临时文件交给 Windows 自己解析，保证右下角拿到的是真实图标句柄（直接把整个 .ico 当资源塞进去会得到空句柄，图标就看不见）。
- 托盘图标走 `NOTIFYICON_VERSION_4` 回调：`Shell_NotifyIconW(NIM_ADD)` 成功即代表系统已接受图标；Explorer 重启会广播 `TaskbarCreated`，程序会自动重新登记图标。
- `open_browser_on_start=false` 可以关掉「启动即弹浏览器」；只想要托盘图标时把它关掉即可。
- 非 Windows 平台这段逻辑自动跳过（编译期 `cfg(windows)` 隔离）。
- 启动失败（例如配置写错）会弹一个错误提示框，而不是只在控制台里一闪而过。

---

## 管理面板的「用量统计」页签

面板第三个页签，用来看用量：

| 区块 | 内容 |
|---|---|
| 统计栏 | 请求数、错误数、输入/输出/推理 token、总 token、平均耗时、统计窗口 |
| 按模型 | 各模型的请求数、token 拆分、平均耗时、计费倍率（来自上游目录） |
| 按账号 | 各账号的请求数、token、错误数、平均耗时 |
| 近 24 小时请求量 | 按小时分桶的请求量柱状图（无请求的小时也占位） |
| 上游积分消费 | 「拉取上游账单」按账号查上游积分账单：负数是消耗，正数是发放 |

> 本地统计口径 = 进程内请求日志缓冲（`log.buffer_size`，默认 500 条），服务重启后重新计数；
> 积分消费来自上游账单，是真实扣费，两者口径不同。

## 管理面板的「API 配置」页签

面板顶部分成两个页签：「账号与状态」（账号池、模型目录、签到、请求日志）和「API 配置」。

> 上游的模型目录字段命名比较绕：`description` 其实是**模型名称**（如 `Raccoon-Work`），
> `display_description` 才是**一句话说明**（如「适合复杂办公任务、代码开发、调试和图像识别等任务」）。
> 本实现按实际含义取值，所以第三方客户端（Cherry Studio / NextChat 等）列出来的是模型名而不是说明。
后者把这份代理对外暴露的接入信息集中在一页，直接复制到客户端即可：

| 卡片 | 内容 |
|---|---|
| Base URL（OpenAI 兼容） | `http://127.0.0.1:3066/v1`，填进 OpenAI SDK / Cherry Studio / NextChat |
| Base URL（Anthropic 兼容） | `http://127.0.0.1:3066`，Claude Code 的 `ANTHROPIC_BASE_URL` |
| Messages 完整地址 | `http://127.0.0.1:3066/v1/messages` |
| API Key（Token） | 客户端要带的 token，默认掩码显示，可「显示」「复制」，也能一键生成或关闭鉴权 |
| 管理面板地址 / 管理密钥 | 面板自身地址，以及 `admin.api_key`（管理端密钥，与客户端 token 是两回事） |
| 可用模型 | 上游模型目录（显示模型名），点一下复制模型 ID |
| 接入示例 | 按当前地址和 key 现场生成的 curl（OpenAI / Anthropic）、Claude Code 环境变量、OpenAI SDK 片段 |
| 接口清单 | 所有对外端点一览 |

- **token 一键管理**：点「生成 API Key」随机生成 32 位十六进制 token，**立即生效**并写回 `config.json`（注释与其它字段原样保留，重启依然有效）；点「关闭鉴权」把 `api_key` 清空，恢复成不校验的状态。
- 两种鉴权头都收：`Authorization: Bearer <token>` 与 `x-api-key: <token>`。
- 没启用鉴权时 `/v1/*` 不需要 token（面板会显示「未启用」），适合只在本机使用的场景。
- 页签数据来自 `GET /admin/api/apiconf`；生成/关闭 token 走 `POST /admin/api/apikey`。

---

## 图片输入（多模态）

`messages[].content` 支持 OpenAI 的多模态数组写法，图片会随请求一起转发给上游模型：

```bash
IMG=$(base64 -w0 photo.jpg)
curl -s -H "Content-Type: application/json" -H "Authorization: Bearer <api_key>" \
  -d "{\"model\":\"sn-glm-5-3-flash\",\"messages\":[{\"role\":\"user\",\"content\":[
      {\"type\":\"text\",\"text\":\"这张图里是什么？\"},
      {\"type\":\"image_url\",\"image_url\":{\"url\":\"data:image/jpeg;base64,$IMG\"}}]}]}" \
  http://127.0.0.1:3066/v1/chat/completions
```

- 优先用 `data:` URL：传远程 `http(s)` 地址时是**上游服务器去下载**那个地址，墙外地址会超时。
- 图片随请求体一起转发，大小上限同 `max_body_mb`。

---

## 每日签到

小浣熊每天会给账号发放一次「每日积分」，但要在网页上点「领取积分」并通过**阿里云滑块**。
本服务只负责调度，领取动作交给 `scripts/claim_daily.py`（Playwright + 有头 Chrome）：

- 触发时机：进程启动时若「今天还没成功」立即补签 → 每天 `checkin.time` → 当天失败后按 `retry_interval_minutes` 重试。
- 每个账号**每天最多成功一次**（靠 `data/checkin.json` 幂等判定）；调度与面板「立即签到」不会同时跑两轮。
- 运行时 Rust 先确保各账号 token 可用（临期自动重登），再把账号清单（id、手机号、access_token、refresh_token）
  **经 stdin** 传给 `python scripts/claim_daily.py --stdin`（不落临时文件、不进命令行）。
- 脚本先对所有账号查 `setting_info`：已领取的记 `already`；**全部已领则不启动浏览器**。
  有可领账号才打开 Chrome，每账号一个独立 context，注入 `raccoon_token` cookie，点「领取积分」→ 拖滑块，
  失败整页刷新重来，最多 8 次。
- 每账号一行 `XHX_RESULT {"id","status","granted","detail"}`；`claimed` / `already` 记成功，其余记失败等重试。
  跑完自动刷新积分，面板立即更新。
- 结果写入日志（`[Checkin] 账号 <id> 今日积分 +300`），面板「每日签到」表可查看。

**Windows 前置条件**

1. 安装 Python 3，并 `pip install playwright`（脚本只用 `sync_api`，不需要 `playwright install` 下载浏览器）。
2. 本机要有 Chrome（默认自动探测；装在别处时设 `checkin.chrome_path` 或环境变量 `XHX_CHROME_PATH`）。
3. `python` 不在 `PATH` 时，把 `checkin.python` 设为解释器完整路径。
4. 服务必须跑在**已登录用户的桌面会话**里：有头 Chrome 要显示滑块页面，不能以「不管用户是否登录」的计划任务运行。

单独试跑脚本（stdin 传账号清单）：

```powershell
'[{"id":"n2","phone":"...","access_token":"...","refresh_token":""}]' | python scripts\claim_daily.py --stdin
```

---

## 限制与排障

### 常见问题

**401 反复出现**
说明 `access_token` 失效且密码重登没成功。看面板账号池的「最近错误」：
- 「没有手机号 + 密码无法重登」→ 重新导入一份带 `phone` + `password` 的配置；
- 「密码重登被拒」→ 密码错误或账号被封，账号会退避 `login_backoff_seconds`（默认 30 分钟）后再试；
- 「密码重登暂时失败」→ 网络 / 上游故障，不改账号状态，下次请求自动重试。

**签到一直失败**
看日志里 `[Checkin] 脚本：` 开头的行。常见：没装 Playwright（`pip install playwright`）、找不到 Chrome
（设 `checkin.chrome_path`）、服务不在交互式桌面会话里（滑块页面起不来）、滑块连续 8 次没过（等下一次重试或次日再签）。

**429（限流）**
上游对该账号限流，服务会把账号冷却 `accounts.cooldown_seconds` 秒并自动换下一个账号。

**目录拉不到**
不影响转发：目录来源会退回**持久化缓存文件** → **空**（面板显示 `empty`），此时 `/v1/models` 返回空列表。

**面板显示「接口不可用」**
多半是 `admin.api_key` 不一致（地址栏的 `?key=` 与请求头 `Authorization` 需一致）。

### 已知限制

- 支持**文本**聊天、function calling 与**图片输入**；上游网页端的「上传文件」入口（先把文件传到小浣熊侧再引用）未做逆向。
- 不支持注册机、新手任务等；账号以认证 JSON 导入。
- 上游模型行为、额度、风控策略随时可能变化。

---

## 构建与目录

```powershell
cargo build --release        # 产物：target\release\xhx2api-rs.exe
cargo run -- --config config.json
```

`bin/` 目录里是本机已验证的预编译产物：`xhx2api-rs.exe` + `libgcc_s_seh-1.dll` +
`libwinpthread-1.dll`（GNU 工具链的运行时，**必须与 exe 同目录**）。
Windows 本机构建注意事项见文末《本机构建与验证记录》。

## 一键构建脚本（带环境体检）

`scripts\build.ps1` 会**先体检当前编译环境，再编译、部署、打包、可选重启**：

```powershell
# 只体检，不编译
powershell -ExecutionPolicy Bypass -File scripts\build.ps1 -CheckOnly

# 体检 + 编译 + 部署到 bin\ + 打包 + 重启服务并检查 /healthz
powershell -ExecutionPolicy Bypass -File scripts\build.ps1 -Restart
```

也可以直接双击 `scripts\build.cmd`（参数原样透传，双击时暂停看结果）。

体检项与它对应的「坑」：

| 检查项 | 对应的坑 |
|---|---|
| 目标工具链 `stable-x86_64-pc-windows-gnu` | rustup 默认是 MSVC 工具链，而 `windows-sys`/`schannel` 这类 raw-dylib crate 必须用 GNU 工具链 |
| `as.exe` / `dlltool.exe` | rustup 官方 GNU 工具链**不含** GNU 汇编器，缺了它链接期会报 `dlltool could not create import library … CreateProcess` |
| 构建目录是否纯 ASCII | GNU `ld` 不支持中文路径，产物目录含中文会报 `cannot open output file` |
| `libgcc_s_seh-1.dll` / `libwinpthread-1.dll` | 运行时 DLL 必须与 exe 同目录，否则双击就闪退 |
| 是否有实例正在运行 | 运行中的 exe 被占用，链接期报「拒绝访问 (os error 5)」 |
| cargo 镜像源 | 没配 rsproxy 的话 crates.io 直连很慢 |
| 配置文件与监听端口 | 重启后按配置里的端口做 `/healthz` 探活 |

常用参数：

| 参数 | 作用 |
|---|---|
| `-CheckOnly` | 只做环境体检 |
| `-Restart` | 编译后停旧实例、启新实例并探活 |
| （无需参数） | 若构建前服务在跑，脚本会在**部署那一步自动停掉旧实例**（exe 被占用无法覆盖），构建完再把新程序拉起来并探活，服务不会长时间不可用 |
| `-SkipPackage` | 不打包 zip |
| `-IncludeData` | 打包时带上 `data/`（**含账号凭据**，默认不带） |
| `-Toolchain <名字>` | 指定工具链，默认 `stable-x86_64-pc-windows-gnu` |
| `-TargetDir <路径>` | 指定构建目录，默认 `C:\xhx2api-target\main`（必须是纯 ASCII） |
| `-MinGwBin <路径>` | 指定 mingw binutils 目录（就是有 `as.exe`/`dlltool.exe` 的那个） |
| `-Force` | 体检出现 FAIL 项也继续编译 |

体检输出形如：

```
=== 环境体检 ===
  [OK  ] cargo                    cargo 1.100.1 (3acc79c0c 2026-11-05)
  [OK  ] 工具链 stable-x86_64-pc-windows-gnu 已安装
  [OK  ] GNU 汇编器 as.exe         C:\xhx2api-target\mingw64\mingw64\bin\as.exe
  [OK  ] 构建目录(ASCII)            C:\xhx2api-target\main
  [FAIL] GNU 汇编器 as.exe         未找到  → 安装 mingw-w64 binutils（或用 -MinGwBin 指定）
```

> 脚本按 **UTF-8 with BOM** 保存：PowerShell 5.1 读到没有 BOM 的 .ps1 会按 GBK 解码，
> 中文注释会直接把语法搞乱。改动脚本后请保留 BOM。

---

源码结构：

```
src/
├── main.rs          # 启动、装配依赖、托盘图标、优雅退出
├── config.rs        # 配置解析（含 JSONC 去注释）+ 校验
├── account.rs       # 认证 JSON 解析、账号结构、未知字段保留
├── pool.rs          # 账号池：导入/会话粘性选号/密码重登单飞/冷却
├── sessions.rs      # 会话 → 账号映射（data/sessions.json，原子写）
├── crypto.rs        # 登录字段加密（AES-128-CFB）
├── upstream.rs      # 上游 HTTP：chat / model_catalog / login_with_password / balance / bills
├── catalog.rs       # 模型目录缓存（内存 TTL + 持久化文件）
├── checkin.rs       # 每日签到（调度 + 子进程调 Python 脚本 + 历史落盘）
├── jwt.rs           # JWT 解析（exp / user_id，不验签）
├── logx.rs          # 日志
├── logbuf.rs        # 最近请求环形缓冲
├── app.rs           # 共享状态
├── tray.rs          # Windows 托盘图标（右下角通知区域 + 右键菜单）
├── panel.html       # 内嵌管理面板（单文件、零外部依赖）
└── server/
    ├── mod.rs       # 路由与鉴权
    ├── chat.rs      # /v1/chat/completions（SSE 透传 + model 改写）+ 公共转发逻辑
    ├── anthropic.rs # /v1/messages（Anthropic 形状：请求/响应/SSE 双向翻译）
    ├── models.rs    # /v1/models
    ├── admin.rs     # /admin/api/*
    └── panel.rs     # /admin
scripts/
├── claim_daily.py   # 签到脚本（Playwright + 有头 Chrome，过阿里云滑块领每日积分）
├── build.ps1        # 构建脚本（环境体检 + 编译 + 部署 + 打包 + 重启）
└── build.cmd        # 双击入口
```

---

## 本机构建与验证记录（2026-12-12，Windows 10 x64）

### 构建环境（含两个坑）

Rust 官方工具链的 `x86_64-pc-windows-gnu` 从 1.87 起不再附带 GNU 汇编器 `as.exe`；
而 `windows-sys` / `schannel` 这类 `raw-dylib` crate 必须由 `dlltool` 现场合成导入库，
缺 `as.exe` 会在链接阶段直接报：

```
error: dlltool could not create import library with ...\dlltool.exe: CreateProcess
```

本机采用的解法（实测可编译出可执行文件）：

1. 安装 rustup 与 `stable-x86_64-pc-windows-gnu` 工具链；
2. 从 MSYS2 镜像取 `mingw-w64-x86_64-binutils`（含 `as.exe`/`ar.exe`/`dlltool.exe`）及其运行时
   `gettext-runtime`、`libiconv`、`zlib`、`zstd`、`libwinpthread`，把 `mingw64\bin` 放进 `PATH`；
3. **把构建产物目录放在纯 ASCII 路径**——GNU `ld` 不支持中文路径，会报
   `ld: cannot open output file ...`：

```powershell
$env:Path = "$env:USERPROFILE\.cargo\bin;C:\tools\mingw64\bin;$env:Path"
$env:CARGO_TARGET_DIR = "C:\xhx2api-target"
cargo +stable-x86_64-pc-windows-gnu build --release
# 产物：C:\xhx2api-target\release\xhx2api-rs.exe
```

> MSVC 路线需要完整 Windows SDK（`kernel32.lib` 等导入库）；本机未装 Windows SDK 10，故走 GNU 路线。

### 冒烟测试结果（服务监听 `127.0.0.1:3066`）

| 用例 | 结果 |
|---|---|
| `GET /healthz` | 200，返回版本/账号数/策略 |
| `GET /admin` | 200，面板 HTML 约 14 KB，含「切换 / 测试 / 禁用 / 删除」按钮 |
| `GET /admin/api/status` | 200 |
| `POST /admin/api/accounts/import_json`（一次传 2 份 JSON） | `added:2`，账号 id 由手机号派生，积分等字段原样保留 |
| `POST /admin/api/accounts/select`、`POST /admin/api/accounts/{id}/activate` | 200，选中写入 `data/active.json`；**重启后 `selected` 仍在** |
| `POST /admin/api/accounts/select {"id":null}` | 取消手动切换，回到自动选号 |
| `PATCH /admin/api/accounts/{id}`（禁用 / 启用） | 200，`enabled` 计数随之增减 |
| `DELETE /admin/api/accounts/{id}` | 200；删掉当前选中账号时自动清空选中 |
| `GET /v1/models` | 200，OpenAI 形状列表，含 `credits` 倍率；`id`=`raccoon-090dd3`、`display_name`=`Raccoon-Work`、`description`=`适合复杂办公任务…` |
| 未知模型 → `POST /v1/chat/completions` | 400 `model_not_found` |
| `GET /admin/api/checkin`、`POST /admin/api/checkin/run` | 200，签到历史落盘 `data/checkin.json` |
| `GET /admin/api/requests` | 200，记录模型/账号/状态/耗时/token |
| `POST /v1/messages`（Anthropic 非流式） | 200，返回 Anthropic message：`type=message`、`content[].type=text`、`stop_reason=end_turn`、`usage.input_tokens/output_tokens` |
| `POST /v1/messages`（Anthropic 流式） | 200，SSE 事件序列完整：`message_start` → `content_block_start` → `content_block_delta`×2 → `content_block_stop` → `message_delta` → `message_stop` |
| `POST /v1/messages`（上游 401 / 未知模型） | 返回 Anthropic 错误信封 `{"type":"error","error":{…}}`，状态码保持语义（502 / 400） |
| `x-api-key` 鉴权 | 正确 → 200；错误或缺失 → 401 + `authentication_error` |
| Windows 托盘图标 | 日志出现「托盘图标已就绪（图标句柄 0x…，服务 127.0.0.1:3066，面板 http://127.0.0.1:3066/admin）」，图标句柄非空（`Shell_NotifyIconW(NIM_ADD)` 返回非 0）；`FindWindowW("XHX2ApiTrayWnd")` 返回有效句柄（隐藏窗口） |
| 托盘提示与菜单里的端口 | 提示栏 = 「商汤小浣熊反代 · 127.0.0.1:3066」，右键菜单第二项灰显显示「服务地址：127.0.0.1:3066」 |
| 托盘左键打开页面 | `PostMessageW(WM_TRAY, lParam=WM_LBUTTONUP)` → 系统默认浏览器被拉起并打开 `/admin` |
| 托盘右键菜单 | `PostMessageW(WM_TRAY, lParam=WM_RBUTTONUP)` → 日志「右键菜单已弹出（服务地址：127.0.0.1:3066）」；菜单取消后自动打开管理面板 |
| 托盘菜单项 | `PostMessageW(WM_COMMAND, 1001)` → 日志「菜单选择：1001」并打开管理面板；`PostMessageW(WM_COMMAND, 1004)` → 日志「菜单选择：1004」→「收到退出指令」→「收到退出信号」→「服务已退出」，进程正常退出 |
| 面板「API 配置」页签 | 页签可切换；`GET /admin/api/apiconf` 返回 base_url / root_url / messages_url / api_key / 模型 11 条 / 端点清单 6 条；浏览器实测渲染出地址、掩码 token、11 个模型 chip 与 4 段接入示例 |
| 面板生成/关闭 API Key | `POST /admin/api/apikey {"action":"generate"}` → 200 + 32 位 token，`config.json` 的 `api_key` 同步更新，带 token 调 `/v1/models` → 200、不带 → 401；`{"action":"disable"}` → 恢复不鉴权（`/v1/models` 不带 token 仍 200） |

面板界面不放截图进仓库（截图里会带出账号手机号等个人信息），字段说明见《管理面板的「API 配置」页签》一节。

### 仓库里不包含任何账号凭据

认证 JSON 与 `data/accounts.json` 里含有 `access_token` / `refresh_token` / 登录密码（明文），属于个人凭据，**不会随代码入库**。
建议收紧 `data/` 的 NTFS 权限；管理接口与日志都不回显密码，日志里的手机号已脱敏。
仓库里只有 `config.example.json` 这份配置模板；`data/`（账号 JSON 与账号池状态）、
`logs/`、`config.json`、`bin/` 都在 `.gitignore` 里。

使用时请自行准备：

1. 在小浣熊网页端/桌面端重新登录，导出认证 JSON；
2. 放进 `data/accounts/` 目录，或直接在管理面板里上传/粘贴导入；
3. 面板「账号与状态」页签里导入成功后即可使用；需要固定会话账号时给客户端加 `X-Session-Id` 请求头。

如果导入的 `access_token` 已被上游拒绝，会看到：

```
HTTP 401  {"biz_code":"AUTH_AUTHORIZATION_VERIFY_FAILED","code":200003,
           "message":"authorization_verify_error"}
```

这是**令牌本身失效**（带与不带 `X-Client-*` 请求头都一样），不是本实现的请求格式问题；
账号带 `phone` + `password` 时会自动密码重登换新 token，否则需要重新导出一份认证 JSON。
在此之前，`/v1/chat/completions` 会把上游 401 正确包装成 502 + OpenAI 错误信封返回，
并在面板「最近错误」里记下原因。
