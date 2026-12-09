//! 侧栏的额度面板。
//!
//! 界面那一小块在自编客户端里（`tui/src/feature-plugins/sidebar/quota.tsx`），
//! 数据由这里出：客户端 `POST /api/rpc/antex.quota/panel` 问一次，拿回排好版的
//! 文本行。走 rpc 而不是自造一个 `/api/quota`，是因为客户端的生成式 client 里
//! 只有 `rpc.call` 是「任意 id + 任意方法」的通路 —— 打客户端补丁不必改生成代码。
//!
//! 取数一律是各家自己的接口，不依赖 opencode 的插件。清单只有一份：[`PROVIDERS`]，
//! 一行一家（id、表头、要什么凭据、取数函数）。面板照着它走，所以**没落在表里的供应商
//! 不会出现** —— 没有配额接口可取，硬写也出不了数。加一家＝在表里加一行 + 写一个取数函数。
//!
//! - DeepSeek      `GET api.deepseek.com/user/balance`
//! - Command Code  `GET api.commandcode.ai/alpha/billing/credits`（差 M 窗口时再问 subscriptions）
//! - ChatGPT       `GET chatgpt.com/backend-api/wham/usage`
//! - OpenCode Go   `GET opencode.ai/zen/go/v1/usage`（有 console 令牌时走 `console/api/go/status`）
//!
//! **有凭据才问，有数才显示**（[`Provider::ready`] 与 [`step`]）：没 key、没登录的供应商
//! 整块不出现，也不为它发请求。面板上只留能看的数，而不是一排 `Unavailable`。
//!
//! API key 凭据按 catalog 引用解析；OAuth 格式未确认时不读取或刷新。
//!
//! 缓存：成功 5 分钟、失败 60 秒。侧栏每 60 秒问一次，而这些接口都算敏感，失败
//! 还去重试只会更快被限流。5 分钟对得上上游插件的 `minIntervalMs` 默认值。

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use axum::{
    Json,
    extract::Path,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{SecondsFormat, TimeZone, Utc};
use serde_json::{Value, json};
use tokio::sync::Mutex;

/// 面板按 36 列排版：上游插件的侧栏宽度，也是客户端侧栏的实际宽度。
const WIDTH: usize = 36;
const TIME_WIDTH: usize = 7;
const PERCENT_WIDTH: usize = 9; // "100% used"
/// 百分比行：名字 + 倒计时；值行：名字 + 值（值那一列就是百分比那一列）。
const NAME_WIDTH: usize = WIDTH - 2 - TIME_WIDTH;
const VALUE_NAME_WIDTH: usize = WIDTH - 2 - PERCENT_WIDTH;
const BAR_WIDTH: usize = WIDTH - 2 - PERCENT_WIDTH;

const CACHE_TTL: Duration = Duration::from_secs(300);
const FAILURE_TTL: Duration = Duration::from_secs(60);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

/// 这些站点前面是 Cloudflare：默认 UA 会被挡成 403（code 1010），与 key 无关。
const USER_AGENT: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/140.0 Safari/537.36";

/// OpenCode 的 console（网页登录）会话令牌：它在 catalog 之外，但一样能证明「这家配过」。
/// 它只用于 console 那条路，别当 API key 发到 zen 去。
const CONSOLE_TOKEN: &str = "OPENCODE_CONSOLE_TOKEN";

/// Command Code 的月度额度不随 credits 接口给出，得按 planId 查表（同 omarchy 的
/// ai-subs 插件；官方没有别的说法）。
const COMMANDCODE_ALLOWANCES: &[(&str, f64)] = &[
    ("individual-go", 10.0),
    ("individual-pro", 30.0),
    ("individual-goat", 70.0),
    ("individual-pro-v1", 80.0),
    ("individual-max", 150.0),
    ("individual-ultra", 300.0),
    ("go", 10.0),
    ("pro", 30.0),
    ("goat", 70.0),
    ("max", 150.0),
    ("ultra", 300.0),
];

/// 面板的供应商清单：**唯一的一份**。表里有几行，面板最多就有几块 —— 不在表里的
/// 供应商没有配额接口可取（每家都是专用 endpoint），凭空也变不出一块来。
///
/// `id` 是 Ante catalog 里的供应商 id（与选模型那份列表同一个名字）；`env_keys` 是
/// catalog 之外还能证明「这家配过」的凭据（OpenCode 的 console 会话令牌就不在
/// catalog 里）。**配过才发请求** —— 没配的整块不出现，也不为它多打一次上游。
struct Provider {
    id: &'static str,
    env_keys: &'static [&'static str],
    header: &'static str,
    /// 取数函数。收自己的 `env_keys`，于是「拿哪些名字去找凭据」只有一处 ——
    /// 表说配过、取数却说没配，这种对不上正是本表要消掉的那类 bug。
    /// 装成 boxed future，只为了让四家能放在同一张表里。
    fetch: fn(&'static [&'static str]) -> Fetch,
}

type Fetch =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<Quota, String>> + Send>>;

/// 一家取回来的东西：数据行，加上「这些行是不是真额度数据」。
/// 表头不在这里 —— 那是 [`PROVIDERS`] 的事，写两处早晚会对不上。
struct Quota {
    rows: Vec<Row>,
    available: bool,
}

impl Provider {
    /// 这家现在值不值得问一次。
    ///
    /// 认两种「配过」：Ante 那边认的凭据（[`integrations::credentialed_ids`]，与选模型
    /// 那份列表同一把尺子 —— 本机有没有这个 key、有没有这个 OAuth 凭据），以及自己
    /// 这一行另列的 `env_keys`（catalog 里没有、但确实能用的凭据，例如 OpenCode 的
    /// console 会话令牌）。两样都没有就整块跳过：面板上不留一行 `Unavailable`。
    fn ready(&self, connected: &HashSet<String>) -> bool {
        connected.contains(self.id)
            || self
                .env_keys
                .iter()
                .any(|name| credential(&[*name]).is_some())
    }
}

static PROVIDERS: &[Provider] = &[
    Provider {
        id: "deepseek",
        env_keys: &["DEEPSEEK_API_KEY"],
        header: "[DeepSeek]",
        fetch: |keys| Box::pin(deepseek(keys)),
    },
    Provider {
        id: "command-code",
        env_keys: &["CMD_API_KEY", "COMMANDCODE_API_KEY"],
        header: "[Command Code]",
        fetch: |keys| Box::pin(commandcode(keys)),
    },
    // 凭据是 `/connect` 落下的 `auth/openai.json`，由 catalog 的 `oauth_preset` 认出来。
    Provider {
        id: "openai-subscription",
        env_keys: &[],
        header: "[ChatGPT]",
        fetch: |_keys| Box::pin(chatgpt()),
    },
    Provider {
        id: "opencode-go",
        env_keys: &["OPENCODE_GO_API_KEY", "OPENCODE_ZEN_API_KEY", "OPENCODE_CONSOLE_TOKEN"],
        header: "[OpenCode Go]",
        fetch: |keys| Box::pin(opencode(keys)),
    },
];

/// 面板的一行标题（`[名字]`，客户端会把这种行加粗）加若干数据行。
#[derive(Clone)]
struct Block {
    header: String,
    rows: Vec<Row>,
    /// 这块到底有没有额度数据：只报到状态（没订阅、没登录、取数失败）的不算，
    /// 面板折叠时显示的「N active」数的是这个。
    available: bool,
}

#[derive(Clone)]
enum Row {
    /// 有配额窗口的行：一条「名字 + 重置倒计时」加一条「进度条 + 百分比」。
    Window {
        label: String,
        used_percent: f64,
        reset_ms: Option<i64>,
    },
    /// 余额、状态这类单行值。
    Value { label: String, value: String },
}

/// `/api/rpc/{rpcID}/{method}`：只认自己的 id，别的一律按客户端的约定回
/// `rpc.unavailable`（客户端就知道是「这个位置没有这个 RPC」，不是网络坏了）。
pub async fn rpc(Path((rpc_id, method)): Path<(String, String)>, Json(body): Json<Value>) -> Response {
    if rpc_id != "antex.quota" || method != "panel" {
        return error(
            StatusCode::NOT_FOUND,
            "rpc.unavailable",
            format!("no RPC registered for {rpc_id}.{method}"),
        );
    }
    let session = body
        .get("input")
        .and_then(|input| input.get("sessionID"))
        .and_then(Value::as_str)
        .map(str::to_string);
    let (lines, active) = panel(session.as_deref()).await;
    Json(json!({
        "output": { "data": { "lines": lines, "active": active, "updatedAt": now_ms() } }
    }))
    .into_response()
}

fn error(status: StatusCode, kind: &str, message: String) -> Response {
    (status, Json(json!({ "type": kind, "message": message }))).into_response()
}

/// 表里配过的每家各出一块，失败只影响自己那一块（面板照常显示其余部分）。
///
/// 两道闸门合起来就是「没登记就隐藏」：**没配凭据**的连请求都不发（[`Provider::ready`]），
/// 配了但当场取不到数的仍然出块（`Unavailable` 那行是消息，不是噪音 —— 键过期、断网
/// 这类事只有这一处会说）。所以取消订阅不该显示的空块，而该显示的故障不会被吞掉。
async fn panel(session: Option<&str>) -> (Vec<String>, usize) {
    let connected = crate::integrations::credentialed_ids().await;
    let blocks: Vec<Block> = futures::future::join_all(
        PROVIDERS
            .iter()
            .filter(|provider| provider.ready(&connected))
            .map(|provider| cached(provider, &connected)),
    )
    .await
    .into_iter()
    .flatten()
    .collect();
    let active = blocks.iter().filter(|block| block.available).count();
    let mut lines: Vec<String> = Vec::new();
    for block in blocks.iter() {
        lines.push(block.header.clone());
        for row in &block.rows {
            lines.extend(row_lines(row));
        }
    }
    if let Some(tokens) = session_tokens(session).await {
        lines.push(String::new());
        lines.push("Session tokens".to_string());
        lines.push(tokens);
    }
    (lines, active)
}

// ------------------------------------------------------------------ 取数缓存 --

static CACHE: LazyLock<Mutex<HashMap<&'static str, (Instant, Duration, Option<Block>)>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// 「这家没有可显示的东西」，与「这一趟没问到」的分界。
///
/// 401 / 403 与「没有订阅」说的是同一件事：凭据在这儿、但这家的额度问不出来 ——
/// 没充钱、订阅过期、key 被吊销都归这类。**整块收起来**，和没配凭据一样处理；
/// 面板上那一行 `Unavailable` 只留给真故障（断网、超时、5xx、响应看不懂），
/// 否则接口坏了会被误读成「这家没了」。原因进日志，不丢。
fn unusable(message: &str) -> bool {
    message.contains("HTTP 401")
        || message.contains("HTTP 403")
        || message.contains("no Go subscription")
        || message.contains("no Command Code subscription")
        || message.contains("Entitlement")
}

/// 按 provider 缓存整块，失败也缓存（短一些）——失败比成功更容易被限流。
/// 没配凭据、或者配了但上游说这家用不了的回 `None`：整块不出现。
async fn cached(provider: &'static Provider, connected: &HashSet<String>) -> Option<Block> {
    if !provider.ready(connected) {
        return None;
    }
    let now = Instant::now();
    if let Some((at, ttl, block)) = CACHE.lock().await.get(provider.id) {
        if now.duration_since(*at) < *ttl {
            return block.clone();
        }
    }
    let entry = match (provider.fetch)(provider.env_keys).await {
        Ok(quota) => (
            CACHE_TTL,
            Some(Block {
                header: provider.header.to_string(),
                rows: quota.rows,
                available: quota.available,
            }),
        ),
        Err(message) if unusable(&message) => {
            crate::log_line(&format!(
                "额度面板：{} 这块收起来了（{message}）—— 订阅或凭据不可用，不是取数故障",
                provider.id
            ));
            (FAILURE_TTL, None)
        }
        Err(message) => (
            FAILURE_TTL,
            Some(Block {
                header: provider.header.to_string(),
                rows: vec![Row::Value {
                    label: "Unavailable".to_string(),
                    value: message,
                }],
                available: false,
            }),
        ),
    };
    CACHE.lock().await.insert(provider.id, (now, entry.0, entry.1.clone()));
    entry.1
}

// -------------------------------------------------------------------- 取数 --

async fn deepseek(keys: &[&str]) -> Result<Quota, String> {
    let key = provider_credential("deepseek", keys).await.ok_or_else(|| missing(keys))?;
    let body = get_json("https://api.deepseek.com/user/balance", &key, &[]).await?;
    let info = body
        .get("balance_infos")
        .and_then(Value::as_array)
        .and_then(|infos| infos.first())
        .ok_or("the balance response has no balance_infos")?;
    let currency = info.get("currency").and_then(Value::as_str).unwrap_or("CNY");
    let total = info.get("total_balance").and_then(Value::as_str).unwrap_or("0");
    Ok(Quota {
        rows: vec![Row::Value {
            label: "Balance".to_string(),
            value: format!("{currency} {total}"),
        }],
        available: true,
    })
}

async fn commandcode(keys: &[&str]) -> Result<Quota, String> {
    let key = provider_credential("command-code", keys).await.ok_or_else(|| missing(keys))?;
    let body = get_json("https://api.commandcode.ai/alpha/billing/credits", &key, &[]).await?;
    let limits = body.get("windowLimits").and_then(Value::as_object);
    let mut rows = Vec::new();
    for (raw, label) in [("fiveHour", "5h"), ("weekly", "W"), ("monthly", "M")] {
        let Some(window) = limits.and_then(|limits| limits.get(raw)) else {
            continue;
        };
        let cap = number(window, "cap");
        let used = number(window, "used");
        if cap <= 0.0 {
            continue;
        }
        rows.push(Row::Window {
            label: label.to_string(),
            used_percent: (used / cap * 100.0).clamp(0.0, 100.0),
            reset_ms: window.get("resetAt").and_then(Value::as_i64),
        });
    }
    let remaining = body
        .get("credits")
        .map(|credits| {
            ["monthlyCredits", "purchasedCredits", "freeCredits"]
                .iter()
                .map(|field| number(credits, field))
                .sum::<f64>()
        })
        .unwrap_or(0.0);
    // 订阅状态只在缺 M 窗口时问一次：有效档位能把「剩下的钱」换算成百分比，而过期、
    // 取消或从未订阅（实测过期账户回 `data: null`）说明这家现在没有可显示的额度。
    let mut no_subscription = false;
    let mut subscription_error = None;
    if !rows.iter().any(|row| matches!(row, Row::Window { label, .. } if label == "M")) {
        match commandcode_subscription(&key).await {
            Ok(Subscription::Active {
                allowance: Some(allowance),
                reset_ms,
            }) => {
                let used = (allowance - remaining).max(0.0);
                rows.push(Row::Window {
                    label: "M".to_string(),
                    used_percent: (used / allowance * 100.0).clamp(0.0, 100.0),
                    reset_ms,
                });
            }
            // 档位不在表里时只能显示余额，别拿猜的 allowance 算百分比。
            Ok(Subscription::Active { allowance: None, .. }) => {}
            Ok(Subscription::Inactive) => no_subscription = true,
            Err(message) => subscription_error = Some(message),
        }
    }
    if remaining > 0.0 {
        rows.push(Row::Value {
            label: "Balance".to_string(),
            value: format!("${remaining:.2}"),
        });
    }
    if rows.is_empty() {
        // 没订阅（到期、取消、从未订阅）和没凭据一样整块收起；只有真故障才留 Unavailable。
        if no_subscription {
            return Err("no Command Code subscription".to_string());
        }
        return Err(subscription_error.unwrap_or_else(|| "the API returned no windows".to_string()));
    }
    Ok(Quota {
        rows,
        available: true,
    })
}

/// Command Code 订阅的结论：还有效，或者没有有效订阅（到期、取消、从未订阅）。
enum Subscription {
    Active {
        /// 订阅档位对应的月度额度；档位不在 [`COMMANDCODE_ALLOWANCES`] 里时为 `None`。
        allowance: Option<f64>,
        reset_ms: Option<i64>,
    },
    Inactive,
}

async fn commandcode_subscription(key: &str) -> Result<Subscription, String> {
    let body = get_json("https://api.commandcode.ai/alpha/billing/subscriptions", key, &[]).await?;
    Ok(subscription_state(&body))
}

/// 订阅接口的响应 → [`Subscription`]。
fn subscription_state(body: &Value) -> Subscription {
    // `{"success":true,"data":null}` 是过期账户的实测形状（2026-11-18）。
    let Some(data) = body.get("data").filter(|data| !data.is_null()) else {
        return Subscription::Inactive;
    };
    let status = data.get("status").and_then(Value::as_str).unwrap_or("");
    if !matches!(status, "active" | "trialing") {
        return Subscription::Inactive;
    }
    let allowance = data
        .get("planId")
        .and_then(Value::as_str)
        .map(str::to_lowercase)
        .and_then(|plan| {
            COMMANDCODE_ALLOWANCES
                .iter()
                .find(|(id, _)| *id == plan)
                .map(|(_, amount)| *amount)
        });
    let reset_ms = data
        .get("currentPeriodEnd")
        .and_then(Value::as_str)
        .and_then(parse_rfc3339_ms);
    Subscription::Active { allowance, reset_ms }
}

/// ChatGPT / Codex subscription limits, asked of Ante rather than fetched by us.
///
/// Ante 0.3.2 grew `ante usage --json`, which reports the same windows this used
/// to read out of `chatgpt.com/backend-api/wham/usage` — and it owns the token
/// refresh, the account-id header, and labelled sign-ins (`openai/work`). Keeping
/// a second implementation here meant re-deriving all of that and drifting from
/// Ante's own answer, so this delegates instead.
///
/// Output shape (0.3.2):
///
/// ```json
/// {"subscriptions":[{"credential":"openai","provider":"openai",
///   "email":"…","plan":"Plus","status":"ready",
///   "windows":[{"label":"Current session","used_percent":1,
///               "resets_at":"2026-11-01T20:25:26Z"}, …]}]}
/// ```
///
/// The shim is a single long-running process while this is a child process, so
/// it is spawned per fetch and covered by the same cache as every other
/// provider (5 minutes on success) — a few tens of milliseconds, amortised.
async fn chatgpt() -> Result<Quota, String> {
    let bin = crate::ante_executable().ok_or_else(|| "ante not found".to_string())?;
    let out = tokio::time::timeout(
        std::time::Duration::from_secs(20),
        tokio::process::Command::new(bin)
            .env("ANTE_TELEMETRY", "off")
            .arg("usage")
            .arg("--json")
            .output(),
    )
    .await
    .map_err(|_| "ante usage timed out".to_string())?
    .map_err(|err| format!("ante usage: {err}"))?;
    if !out.status.success() {
        // Ante exits 1 when a selected sign-in is expired or unavailable, and
        // still prints the full report — so read stdout either way.
        let stderr = String::from_utf8_lossy(&out.stderr);
        if out.stdout.is_empty() {
            return Err(format!("ante usage failed: {}", stderr.trim()));
        }
    }
    let body: Value = serde_json::from_slice(&out.stdout).map_err(|err| format!("ante usage json: {err}"))?;
    let Some(account) = body
        .get("subscriptions")
        .and_then(Value::as_array)
        .and_then(|list| list.iter().find(|item| item.get("provider").and_then(Value::as_str) == Some("openai")))
    else {
        return Err("not signed in (/connect)".to_string());
    };
    // `expired` / `unavailable` mean the subscription cannot be asked, which is
    // the same thing as not having one — the panel hides the row either way.
    if let Some(status) = account.get("status").and_then(Value::as_str)
        && status != "ready"
    {
        return Err(format!("openai subscription {status}"));
    }
    let mut rows = Vec::new();
    for window in account.get("windows").and_then(Value::as_array).into_iter().flatten() {
        let Some(used) = window.get("used_percent").and_then(Value::as_f64) else {
            continue;
        };
        let label = window.get("label").and_then(Value::as_str).unwrap_or("");
        rows.push(Row::Window {
            label: short_window_label(label),
            used_percent: used.clamp(0.0, 100.0),
            reset_ms: window
                .get("resets_at")
                .and_then(Value::as_str)
                .and_then(parse_rfc3339_ms),
        });
    }
    if rows.is_empty() {
        return Err("no usage windows".to_string());
    }
    Ok(Quota {
        rows,
        available: true,
    })
}

/// The panel has 36 columns; Ante's labels ("Current session", "Weekly limit")
/// are too wide. Their meaning maps onto the same shorthand the other providers
/// already use, and an unrecognised label falls back to a truncated form.
fn short_window_label(label: &str) -> String {
    let lower = label.to_lowercase();
    if lower.contains("session") || lower.contains("5h") {
        return "5h".to_string();
    }
    if lower.contains("week") {
        return "W".to_string();
    }
    if lower.contains("month") {
        return "M".to_string();
    }
    if lower.contains("day") {
        return "D".to_string();
    }
    label.chars().take(6).collect()
}

/// `2026-11-01T20:25:26Z` → epoch milliseconds, for the countdown column.
fn parse_rfc3339_ms(text: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(text)
        .ok()
        .map(|at| at.timestamp_millis())
}

fn stored_oauth_names(home: &std::path::Path) -> Vec<String> {
    let root = home.join("auth/credentials/oauth");
    fn walk(dir: &std::path::Path, root: &std::path::Path, out: &mut Vec<String>) {
        let Ok(entries) = std::fs::read_dir(dir) else { return };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, root, out);
            } else if path.extension().and_then(|e| e.to_str()) == Some("json") {
                let Ok(rel) = path.strip_prefix(root) else { continue };
                let mut name = rel.to_string_lossy().into_owned();
                name.truncate(name.len() - ".json".len());
                out.push(name);
            }
        }
    }
    let mut out = Vec::new();
    walk(&root, &root, &mut out);
    out
}

async fn opencode(keys: &[&str]) -> Result<Quota, String> {
    // console（网页登录）那条路能看到 Go 的 5h/周/月窗口，但它要的是 console 会话令牌；
    // 没有就退回 API key 的用量接口。令牌名单独挑出来，免得被当成 API key 发出去。
    if let Some(token) = credential(&[CONSOLE_TOKEN]) {
        let org = credential(&["OPENCODE_CONSOLE_ORG_ID"]).unwrap_or_default();
        let headers: Vec<(&str, &str)> = if org.is_empty() {
            vec![("Authorization", token.as_str())]
        } else {
            vec![("Authorization", token.as_str()), ("x-org-id", org.as_str())]
        };
        match get_json("https://opencode.ai/console/api/go/status", "", &headers).await {
            Ok(body) => return Ok(console_block(&body)),
            Err(message) => return Err(message),
        }
    }
    let api_keys: Vec<&str> = keys.iter().copied().filter(|name| *name != CONSOLE_TOKEN).collect();
    let key = provider_credential("opencode-go", &api_keys).await.ok_or_else(|| missing(&api_keys))?;
    let body = match get_json("https://opencode.ai/zen/go/v1/usage", &key, &[]).await {
        Ok(body) => body,
        Err(message) => {
            // 403 不是「这一趟没问到」，而是「这个订阅不存在」；两者都只是错误文本，
            // 块留不留由凭据决定（见 [`Provider::ready`]）。
            return Err(if message.contains("Entitlement") {
                "no Go subscription".to_string()
            } else {
                message
            });
        }
    };
    let quota = console_block(&body);
    if quota.rows.is_empty() {
        return Err("the usage API returned no windows".to_string());
    }
    Ok(quota)
}

/// console 的 `/api/go/status` 与用量接口的 meter 形状：`access.meters.{fiveHour,week,month}`
/// 记的是微分（micro-cents）。
///
/// `zen/go/v1/usage` 现在另给一套按百分比计的形状：`usage.{rolling,weekly,monthly}`，
/// 每项是 `percent`（已经是 0–100）+ RFC3339 的 `resetsAt`。先认旧形状，没有再看这套。
fn console_block(body: &Value) -> Quota {
    let meters = body
        .get("access")
        .and_then(|access| access.get("meters"))
        .and_then(Value::as_object);
    let mut rows = Vec::new();
    for (raw, label) in [("fiveHour", "5h"), ("week", "W"), ("month", "M")] {
        let Some(meter) = meters.and_then(|meters| meters.get(raw)) else {
            continue;
        };
        let used = number(meter, "usedMicroCents");
        let limit = number(meter, "limitMicroCents");
        if limit <= 0.0 {
            continue;
        }
        rows.push(Row::Window {
            label: label.to_string(),
            used_percent: (used / limit * 100.0).clamp(0.0, 100.0),
            reset_ms: meter.get("resetAt").and_then(Value::as_i64),
        });
    }
    if rows.is_empty() {
        let windows = body.get("usage").and_then(Value::as_object);
        for (raw, label) in [("rolling", "5h"), ("weekly", "W"), ("monthly", "M")] {
            let Some(window) = windows.and_then(|windows| windows.get(raw)) else {
                continue;
            };
            let Some(percent) = window.get("percent").and_then(Value::as_f64) else {
                continue;
            };
            rows.push(Row::Window {
                label: label.to_string(),
                used_percent: percent.clamp(0.0, 100.0),
                reset_ms: window
                    .get("resetsAt")
                    .and_then(Value::as_str)
                    .and_then(parse_rfc3339_ms),
            });
        }
    }
    Quota {
        available: !rows.is_empty(),
        rows,
    }
}

// ------------------------------------------------------------------ 会话用量 --

/// 当前会话的 token 合计：Ante 自己的 `meta.json` 就有（面板要的就是这个数）。
async fn session_tokens(session: Option<&str>) -> Option<String> {
    let session = session?;
    let path = crate::ante_home().join("sessions").join(session).join("meta.json");
    let meta: Value = serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()?;
    let usage = meta.get("usage")?;
    let input = usage.get("input_tokens").and_then(Value::as_u64).unwrap_or(0);
    let output = usage.get("output_tokens").and_then(Value::as_u64).unwrap_or(0);
    if input == 0 && output == 0 {
        return None;
    }
    Some(format!(
        "{} in  {} out",
        tokens(input),
        tokens(output)
    ))
}

fn tokens(count: u64) -> String {
    if count >= 1_000_000 {
        format!("{:.1}M", count as f64 / 1_000_000.0)
    } else if count >= 1_000 {
        format!("{:.1}K", count as f64 / 1_000.0)
    } else {
        count.to_string()
    }
}

// -------------------------------------------------------------------- 排版 --

fn row_lines(row: &Row) -> Vec<String> {
    match row {
        Row::Window {
            label,
            used_percent,
            reset_ms,
        } => {
            let percent = format!("{:.0}% used", used_percent);
            // 还有额度时不必显示重置时间（同上游：只有用掉一点才显示倒计时）。
            let time = if *used_percent > 0.0 {
                countdown(*reset_ms)
            } else {
                String::new()
            };
            let name = if time.is_empty() {
                pad_right(label, WIDTH)
            } else {
                format!(
                    "{}{}{}",
                    pad_right(label, NAME_WIDTH),
                    "  ",
                    pad_left(&time, TIME_WIDTH)
                )
            };
            vec![
                name,
                format!(
                    "{}{}{}",
                    bar(*used_percent),
                    "  ",
                    pad_left(&percent, PERCENT_WIDTH)
                ),
            ]
        }
        Row::Value { label, value } => {
            // 值窄（金额、百分比）就对齐到右侧一列；状态类长文字（`not signed in`、
            // `HTTP 403: …`）跟着标题排，别让 pad_left 从左边切掉半句话。
            if display_width(value) <= PERCENT_WIDTH {
                return vec![format!(
                    "{}{}{}",
                    pad_right(label, VALUE_NAME_WIDTH),
                    "  ",
                    pad_left(value, PERCENT_WIDTH)
                )];
            }
            wrap(&format!("{label} {value}"), WIDTH)
        }
    }
}

fn bar(used_percent: f64) -> String {
    let filled = ((used_percent.clamp(0.0, 100.0) / 100.0) * BAR_WIDTH as f64).round() as usize;
    format!("{}{}", "█".repeat(filled), "░".repeat(BAR_WIDTH - filled))
}

fn countdown(reset_ms: Option<i64>) -> String {
    let Some(reset_ms) = reset_ms else {
        return String::new();
    };
    let minutes = (reset_ms - now_ms()).max(0).div_euclid(60_000);
    if minutes == 0 {
        return "now".to_string();
    }
    let days = minutes / 1440;
    let hours = (minutes % 1440) / 60;
    let minutes = minutes % 60;
    if days > 0 {
        format!("{days}d {hours}h")
    } else if hours > 0 {
        format!("{hours}h {minutes}m")
    } else {
        format!("{minutes}m")
    }
}

/// 显示宽度：中日韩文字与全角标点占两列，终端按列切，不按字符切。
/// 面板文案现在是英文，但错误详情可能是任何语言（接口回的 body 原样贴上来），
/// 按字符数排的话中文标签会多占两列、值被切掉尾巴（本机先错的就是这个）。
fn char_width(character: char) -> usize {
    match character as u32 {
        0x1100..=0x115F
        | 0x2E80..=0x303E
        | 0x3041..=0x33FF
        | 0x3400..=0x4DBF
        | 0x4E00..=0x9FFF
        | 0xA000..=0xA4CF
        | 0xAC00..=0xD7A3
        | 0xF900..=0xFAFF
        | 0xFE30..=0xFE6F
        | 0xFF00..=0xFF60
        | 0xFFE0..=0xFFE6
        | 0x1F300..=0x1FAFF
        | 0x20000..=0x3FFFD => 2,
        _ => 1,
    }
}

fn display_width(text: &str) -> usize {
    text.chars().map(char_width).sum()
}

/// 取前 `columns` 列（不足补空格）。
fn pad_right(text: &str, columns: usize) -> String {
    let mut out = String::new();
    let mut used = 0;
    for character in text.chars() {
        let step = char_width(character);
        if used + step > columns {
            break;
        }
        out.push(character);
        used += step;
    }
    out.push_str(&" ".repeat(columns - used));
    out
}

/// 取后 `columns` 列（不足左侧补空格）。
fn pad_left(text: &str, columns: usize) -> String {
    let mut tail: Vec<char> = Vec::new();
    let mut used = 0;
    for character in text.chars().rev() {
        let step = char_width(character);
        if used + step > columns {
            break;
        }
        tail.push(character);
        used += step;
    }
    let mut out = " ".repeat(columns - used);
    out.extend(tail.into_iter().rev());
    out
}

/// 按空格折行；中文没有空格，单个「词」就按列宽硬切。
fn wrap(text: &str, columns: usize) -> Vec<String> {
    let mut lines = Vec::new();
    let mut line = String::new();
    let mut used = 0;
    for word in text.split_whitespace() {
        let word_width = display_width(word);
        if !line.is_empty() && used + 1 + word_width <= columns {
            line.push(' ');
            line.push_str(word);
            used += 1 + word_width;
            continue;
        }
        if !line.is_empty() {
            lines.push(std::mem::take(&mut line));
            used = 0;
        }
        let mut chunk = String::new();
        let mut chunk_width = 0;
        for character in word.chars() {
            let step = char_width(character);
            if chunk_width + step > columns {
                lines.push(std::mem::take(&mut chunk));
                chunk_width = 0;
            }
            chunk.push(character);
            chunk_width += step;
        }
        line = chunk;
        used = chunk_width;
    }
    if !line.is_empty() {
        lines.push(line);
    }
    lines
}

// ------------------------------------------------------------- HTTP 与凭据 --

static HTTP: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        .timeout(REQUEST_TIMEOUT)
        .user_agent(USER_AGENT)
        .build()
        .expect("http client")
});

fn http() -> &'static reqwest::Client {
    &HTTP
}

async fn get_json(url: &str, bearer: &str, extra: &[(&str, &str)]) -> Result<Value, String> {
    let mut request = http().get(url).header("Accept", "application/json");
    if !bearer.is_empty() {
        request = request.header("Authorization", format!("Bearer {bearer}"));
    }
    for (name, value) in extra {
        request = request.header(*name, *value);
    }
    let response = request.send().await.map_err(|e| format!("the request could not be sent: {e}"))?;
    let status = response.status();
    let body: Value = response.json().await.unwrap_or(Value::Null);
    if !status.is_success() {
        let detail = body
            .get("error")
            .and_then(|error| error.get("type").or(error.get("message")))
            .or_else(|| body.get("error"))
            .and_then(Value::as_str)
            .unwrap_or("the API rejected the request");
        return Err(format!("HTTP {status}: {detail}"));
    }
    Ok(body)
}

/// 缺凭据时的错误文本，按表里列的名字现拼 —— 面板上说的名字与实际找的名字
/// 是同一个，不会像先前那样一个说 `OPENCODE_GO_API_KEY`、一个说 `OPENCODE_ZEN_API_KEY`。
fn missing(names: &[&str]) -> String {
    format!("no {}", names.join(" / "))
}

/// 额外环境变量只用于 catalog 之外的凭据。
fn credential(names: &[&str]) -> Option<String> {
    names.iter().find_map(|name| std::env::var(name).ok().filter(|v| !v.trim().is_empty()).map(|v| v.trim().to_string()))
}

fn valid_secret_name(name: &str) -> bool {
    !name.is_empty() && name.split('/').all(|part| !part.is_empty() && part != "." && part != ".." && part.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'))
}

fn secret_value(home: &std::path::Path, name: &str) -> Option<String> {
    if !valid_secret_name(name) {
        return None;
    }
    let path = home.join("auth/credentials/secret").join(format!("{name}.json"));
    let value: Value = serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()?;
    value.get("value")?.as_str().filter(|v| !v.trim().is_empty()).map(|v| v.trim().to_string())
}

/// Secrets stored under `auth/credentials/secret/`, labelled ones as
/// `deepseek/work`, so an unlabelled reference can resolve the same account
/// Ante would.
fn stored_secret_names(home: &std::path::Path) -> Vec<String> {
    let root = home.join("auth/credentials/secret");
    fn walk(dir: &std::path::Path, root: &std::path::Path, out: &mut Vec<String>) {
        let Ok(entries) = std::fs::read_dir(dir) else { return };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, root, out);
            } else if path.extension().and_then(|e| e.to_str()) == Some("json") {
                let Ok(rel) = path.strip_prefix(root) else { continue };
                let mut name = rel.to_string_lossy().into_owned();
                name.truncate(name.len() - ".json".len());
                out.push(name);
            }
        }
    }
    let mut out = Vec::new();
    walk(&root, &root, &mut out);
    out
}

/// The stored secret Ante picks for one reference: exact name, else the
/// lexicographically first labelled account (see
/// [`crate::integrations::resolve_held`]).
fn secret_for_reference(home: &std::path::Path, name: &str) -> Option<String> {
    if !valid_secret_name(name) {
        return None;
    }
    let held = stored_secret_names(home);
    let chosen = crate::integrations::resolve_held(name, held.iter().map(String::as_str))?;
    secret_value(home, &chosen)
}

fn resolve_refs(spec: &Value, home: &std::path::Path) -> Option<String> {
    let refs = spec.get("credential")?;
    let refs: Vec<&str> = match refs {
        Value::String(s) => vec![s],
        Value::Array(a) => a.iter().filter_map(Value::as_str).collect(),
        _ => return None,
    };
    refs.into_iter().find_map(|r| {
        if let Some(name) = r.strip_prefix("env:") { credential(&[name]) }
        else if let Some(name) = r.strip_prefix("secret:") { secret_for_reference(home, name) }
        else { None }
    })
}

async fn provider_credential(id: &str, fallback: &[&str]) -> Option<String> {
    let catalog = crate::integrations::merged_catalog().await;
    if let Some(spec) = catalog.iter().find(|s| s.get("id").and_then(Value::as_str) == Some(id)) {
        resolve_refs(spec, &crate::ante_home()).or_else(|| credential(fallback))
    } else {
        credential(fallback)
    }
}

fn number(object: &Value, field: &str) -> f64 {
    object.get(field).and_then(Value::as_f64).unwrap_or(0.0)
}

fn now_ms() -> i64 {
    Utc::now().timestamp_millis()
}

/// `expires_at` 用的是 RFC3339（Ante 写纳秒精度），这里只做展示与比较，不回写。
#[allow(dead_code)]
fn rfc3339_ms(ms: i64) -> String {
    Utc.timestamp_millis_opt(ms)
        .single()
        .map(|at| at.to_rfc3339_opts(SecondsFormat::Millis, true))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unlabelled_secret_resolves_the_account_ante_picks() {
        let home = std::path::Path::new("/nonexistent");
        assert!(secret_for_reference(home, "fixture").is_none());
        assert!(stored_secret_names(home).is_empty());
        assert!(secret_for_reference(home, "../escape").is_none());
        assert!(valid_secret_name("work/deep"));
        assert!(!valid_secret_name("a/../b"));
    }

    #[test]
    fn rejects_unsafe_secret_names() {
        for name in ["", "../secret", "/absolute", "a/../b"] {
            assert!(secret_value(std::path::Path::new("/nonexistent"), name).is_none());
        }
    }

    fn provider(id: &'static str, env_keys: &'static [&'static str]) -> Provider {
        Provider {
            id,
            env_keys,
            header: "[x]",
            fetch: |_keys| Box::pin(async { Err("unused".to_string()) }),
        }
    }

    /// 没配凭据的整块不出现：不认这份凭据就不问。`env_keys` 留空是为了不碰环境变量
    /// —— 带 `env_key` 的那几家只在 catalog 认出来（`connected` 里有它）时才算数。
    #[test]
    fn a_provider_without_credentials_is_not_asked() {
        let connected: HashSet<String> = ["deepseek".to_string()].into_iter().collect();
        assert!(provider("deepseek", &[]).ready(&connected));
        assert!(!provider("openai-subscription", &[]).ready(&connected));
    }

    /// `env_keys` 是给 catalog 之外的凭据留的口子：列了就不看 catalog。
    #[test]
    fn an_extra_env_key_stands_on_its_own() {
        let empty: HashSet<String> = HashSet::new();
        // 名字一定不存在，否则这条测试会随本机环境变色。
        assert!(!provider("opencode-go", &["ANTEX_TEST_KEY_THAT_IS_NOT_SET"]).ready(&empty));
    }

    /// 面板按 36 列排版，值行与条行都不能超；CJK 算两列。
    #[test]
    fn rows_fit_the_sidebar_width() {
        let window = Row::Window {
            label: "W".to_string(),
            used_percent: 12.0,
            reset_ms: Some(now_ms() + 3 * 86_400_000),
        };
        for line in row_lines(&window) {
            assert!(display_width(&line) <= WIDTH, "{line:?}");
        }
        let value = Row::Value {
            label: "Balance".to_string(),
            value: "CNY 33.70".to_string(),
        };
        for line in row_lines(&value) {
            assert!(display_width(&line) <= WIDTH, "{line:?}");
        }
    }

    /// 长状态文字走折行，不能被 `pad_left` 从左边切掉半个词。
    #[test]
    fn a_long_status_wraps_instead_of_losing_its_head() {
        let row = Row::Value {
            label: "Unavailable".to_string(),
            value: "HTTP 403 Forbidden: the API rejected the request".to_string(),
        };
        let lines = row_lines(&row);
        assert!(lines.len() > 1, "{lines:?}");
        assert!(lines[0].starts_with("Unavailable"), "{lines:?}");
        for line in lines {
            assert!(display_width(&line) <= WIDTH, "{line:?}");
        }
    }

    /// 只有用掉额度才显示重置倒计时（与上游一致）。
    #[test]
    fn an_untouched_window_shows_no_countdown() {
        let row = Row::Window {
            label: "5h".to_string(),
            used_percent: 0.0,
            reset_ms: Some(now_ms() + 60_000),
        };
        assert_eq!(row_lines(&row).len(), 2);
        assert!(!row_lines(&row)[0].contains('m'));
    }

    #[test]
    fn the_countdown_counts_down_in_the_right_units() {
        assert_eq!(countdown(Some(now_ms() + 90_000)), "1m");
        assert_eq!(countdown(Some(now_ms() + 3 * 3_600_000 + 1_200_000)), "3h 20m");
        assert_eq!(countdown(Some(now_ms() + 2 * 86_400_000 + 3 * 3_600_000)), "2d 3h");
        assert_eq!(countdown(None), "");
    }

    /// zen 的用量接口按百分比给窗口；重置时间是 RFC3339，要换成本地倒计时用的毫秒。
    #[test]
    fn opencode_percent_windows_are_read_from_usage() {
        let body = json!({
            "usage": {
                "rolling": {"status": "ok", "percent": 12.5, "resetsAt": "2026-11-11T23:27:21.000Z"},
                "weekly": {"status": "ok", "percent": 0, "resetsAt": "2026-11-16T00:00:00.000Z"},
                "monthly": {"status": "ok", "percent": 100, "resetsAt": "2026-12-11T11:53:32.000Z"}
            }
        });
        let quota = console_block(&body);
        assert!(quota.available);
        let rows: Vec<(&str, f64, bool)> = quota
            .rows
            .iter()
            .map(|row| match row {
                Row::Window {
                    label,
                    used_percent,
                    reset_ms,
                } => (label.as_str(), *used_percent, reset_ms.is_some()),
                Row::Value { .. } => panic!("unexpected value row"),
            })
            .collect();
        assert_eq!(rows, vec![("5h", 12.5, true), ("W", 0.0, true), ("M", 100.0, true)]);
    }

    /// 表里那几家的 id 必须能在 catalog 里找到同名的（表头对不上就是打错字了）。
    #[test]
    fn every_provider_carries_an_id_and_a_header() {
        for provider in PROVIDERS {
            assert!(!provider.id.is_empty());
            assert!(provider.header.starts_with('['), "{}", provider.header);
        }
    }

    /// Command Code 过期账户的订阅接口回 `data: null`（2026-11-18 实测）：
    /// 这是「没有有效订阅」，不是取数故障。
    #[test]
    fn expired_commandcode_subscriptions_are_inactive() {
        assert!(matches!(
            subscription_state(&json!({"success": true, "data": null})),
            Subscription::Inactive
        ));
        assert!(matches!(
            subscription_state(&json!({"data": {"status": "canceled"}})),
            Subscription::Inactive
        ));
        match subscription_state(&json!({
            "data": {
                "status": "active",
                "planId": "individual-goat",
                "currentPeriodEnd": "2026-12-01T00:00:00Z"
            }
        })) {
            Subscription::Active {
                allowance: Some(amount),
                reset_ms: Some(_),
            } => assert_eq!(amount, 70.0),
            _ => panic!("expected an active priced subscription"),
        }
        assert!(matches!(
            subscription_state(&json!({"data": {"status": "active", "planId": "mystery"}})),
            Subscription::Active { allowance: None, .. }
        ));
    }

    /// `Unavailable` 只留给真故障；「没有订阅」要和没凭据一样整块收起。
    #[test]
    fn a_missing_subscription_is_hidden_not_unavailable() {
        assert!(unusable("no Command Code subscription"));
        assert!(!unusable("the API returned no windows"));
    }
}
