use agent2api_wasm_sdk::{self as sdk, json, Result, Value};

/// Magpie/cursor-agent calendar build (no `cli-` prefix). Prefer a version that
/// exists under `~/.local/share/cursor-agent/versions`. Bumped at release time
/// to track the current mainstream CLI; users can still override in settings.
pub const DEFAULT_CLIENT_VERSION: &str = "2026.11.22-e9042b2";
pub const REASONING_AUTO: &str = "auto";
/// Default continuation budget for recognized RunSSE transport and host idle
/// failures. Explicit settings can lower the budget or disable it entirely.
pub const DEFAULT_MAX_STREAM_CONTINUES: u32 = 5;
/// Hard ceiling for `maxStreamContinues`.
pub const MAX_STREAM_CONTINUES_LIMIT: u32 = 5;
/// Whether the plugin may retry a request with Max Mode after Cursor rejects it.
/// Requirement 8 forbids switching the billing tier on silently, so this is an
/// explicit, default-off setting.
pub const DEFAULT_AUTO_MAX_MODE: bool = false;
/// Whether the plugin may read the website-only Grok Bot allowance.
/// Requirement 9.2: that endpoint needs the access token inside a cookie and
/// lives on a different origin than the API, so it stays off unless asked for.
pub const DEFAULT_SAND_USAGE_LOOKUP: bool = false;

pub fn schema() -> Value {
    json!({
        "version": 1,
        "title": "Halo Cursor 设置",
        "description": "控制客户端身份、Team、默认推理强度与断流续写上限；模型列表在登录后从 Cursor 目录读取。",
        "runtime_overrides": false,
        "fields": [
            {
                "key": "clientVersion",
                "label": "Cursor 客户端版本",
                "type": "string",
                "default": DEFAULT_CLIENT_VERSION,
                "trim": true,
                "empty_is_default": true,
                "max_length": 64,
                "description": "上报给 Cursor 的 x-cursor-client-version（自动补 cli- 前缀），建议与本机 cursor-agent 一致。"
            },
            {
                "key": "teamId",
                "label": "Team ID",
                "type": "string",
                "default": "",
                "trim": true,
                "max_length": 128,
                "description": "可选。对应 x-cursor-team-id；Teams 账号预算限制时可填。"
            },
            {
                "key": "reasoningEffort",
                "label": "默认推理强度",
                "type": "select",
                "default": REASONING_AUTO,
                "description": "请求未带 reasoning_effort 时使用；auto 表示不强制覆盖。",
                "options": [
                    { "value": REASONING_AUTO, "label": "跟随请求（auto）" },
                    { "value": "low", "label": "low" },
                    { "value": "medium", "label": "medium" },
                    { "value": "high", "label": "high" },
                    { "value": "xhigh", "label": "xhigh" },
                    { "value": "max", "label": "max" }
                ]
            },
            {
                "key": "maxStreamContinues",
                "label": "断流续写上限",
                "type": "number",
                "default": DEFAULT_MAX_STREAM_CONTINUES,
                "minimum": 0,
                "maximum": MAX_STREAM_CONTINUES_LIMIT,
                "description": "RunSSE 遇到可识别的传输中断或宿主流空闲超时后，最多重新生成几次；这是生成级续接，不是从服务端断点恢复。0 表示不续写，默认 5，上限 5。"
            },
            {
                "key": "sandUsageLookup",
                "label": "查询 Grok Bot 试用额度",
                "type": "boolean",
                "default": DEFAULT_SAND_USAGE_LOOKUP,
                "description": "Cursor 网页版的 Grok Bot 试用额度只能通过 cursor.com 的网页接口读取，该接口要求把访问令牌放进 Cookie。默认关闭，以遵守最小权限；开启后用量页会额外显示这一段，关闭时该项标记为“未查询”而不是“查询失败”。"
            },
            {
                "key": "autoMaxMode",
                "label": "自动重试 Max Mode",
                "type": "boolean",
                "default": DEFAULT_AUTO_MAX_MODE,
                "description": "Cursor 因额度要求 Max Mode 时，是否自动以 Max Mode 重试一次。默认关闭；开启后会按更高计费档位请求，并在诊断信息中注明。"
            }
        ]
    })
}

/// User-tunable budget for soft-continue; falls back to the compiled default
/// when the setting is missing, blank, non-numeric or out of range.
pub fn max_stream_continues() -> u32 {
    let Ok(value) = sdk::settings::get("maxStreamContinues") else {
        return DEFAULT_MAX_STREAM_CONTINUES;
    };
    value
        .as_u64()
        .or_else(|| value.as_str().and_then(|text| text.trim().parse().ok()))
        .filter(|count| *count <= MAX_STREAM_CONTINUES_LIMIT as u64)
        .map(|count| count as u32)
        .unwrap_or(DEFAULT_MAX_STREAM_CONTINUES)
}

/// Whether a Max Mode retry is permitted. Absent or unparsable settings mean
/// "no": the billing tier is never raised by default.
pub fn auto_max_mode() -> bool {
    sdk::settings::get("autoMaxMode")
        .ok()
        .and_then(|value| value.as_bool())
        .unwrap_or(DEFAULT_AUTO_MAX_MODE)
}

/// Whether the website-only sand allowance may be queried. Absent or
/// unparsable settings mean "no".
pub fn sand_usage_lookup() -> bool {
    sdk::settings::get("sandUsageLookup")
        .ok()
        .and_then(|value| value.as_bool())
        .unwrap_or(DEFAULT_SAND_USAGE_LOOKUP)
}

/// Header value Cursor expects: `cli-<yyyy.mm.dd-hash>` (Magpie/`cursor-agent`).
pub fn client_version() -> Result<String> {
    let value = sdk::settings::get("clientVersion")?;
    let trimmed = value.as_str().map(str::trim).unwrap_or("");
    let raw = if trimmed.is_empty() {
        DEFAULT_CLIENT_VERSION
    } else {
        trimmed
    };
    let bare = raw
        .strip_prefix("cli-")
        .unwrap_or(raw)
        .chars()
        .take(48)
        .collect::<String>();
    Ok(format!("cli-{bare}"))
}

pub fn team_id() -> Result<Option<String>> {
    let value = sdk::settings::get("teamId")?;
    let trimmed = value.as_str().map(str::trim).unwrap_or("");
    if trimmed.is_empty() {
        Ok(None)
    } else {
        Ok(Some(trimmed.chars().take(128).collect()))
    }
}

pub fn reasoning_effort() -> Result<Option<String>> {
    let value = sdk::settings::get("reasoningEffort")?;
    Ok(match value.as_str().map(str::trim).unwrap_or("") {
        "" | REASONING_AUTO => None,
        other => Some(other.to_string()),
    })
}
