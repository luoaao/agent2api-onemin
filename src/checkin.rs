//! 1min.AI 每日签到：没有独立签到按钮，当天首次带登录态的访问会自动发放
//! 15000 积分（DAILY_FREE_CREDIT，太平洋时间 0 点重置）。这里触发一次带登录态的
//! 读取，再用 `/teams/{team}/topups` 的当日流水确认是否到账，不凭余额差猜。

use agent2api_wasm_sdk::{self as sdk, json, AccountLock, Result, Value};

use super::{account, balance, client::Client, util};

fn confirmed(outcome: &str, grant: &Value, day: &str) -> Value {
    let amount = grant["credit"]
        .as_f64()
        .map(|value| format!("+{}", value as i64))
        .unwrap_or_else(|| "+15000".to_string());
    json!({
        "outcome": outcome,
        "message": format!("{day} 每日访问积分已到账 {amount} 积分"),
        "credit": format!("{amount} 积分"),
        "streak": null
    })
}

fn unknown(message: String) -> Value {
    json!({
        "outcome": "inactive",
        "message": message,
        "credit": null,
        "streak": null,
        "retryAt": sdk::now().saturating_add(600_000)
    })
}

pub fn claim() -> Result<Value> {
    let _lock = AccountLock::acquire()?;
    let record = sdk::account()?;
    let secret = record["secret"].clone();
    let token = account::token(&secret)?;
    let team = account::team(&secret)?;
    let api = Client::new(token);
    let day = util::pacific_day(sdk::now());
    if let Ok(Some(grant)) = balance::today_grant(&api, &team, &day) {
        return Ok(confirmed("done", &grant, &day));
    }
    // 触发当天首次带登录态的访问（多个只读端点各打一次，尽量贴近网页打开的行为）。
    let _ = api.get_json(&format!("/teams/{team}/credits"), "每日访问触发");
    let _ = api.get_json(
        &format!("/teams/{team}/referrals/statistics"),
        "每日访问触发",
    );
    for attempt in 0..3 {
        if attempt > 0 {
            sdk::sleep(2000)?;
        }
        match balance::today_grant(&api, &team, &day) {
            Ok(Some(grant)) => return Ok(confirmed("claimed", &grant, &day)),
            Ok(None) => continue,
            Err(error) => {
                return Ok(unknown(format!(
                    "已触发每日访问但读取发放流水失败：{}",
                    error.message
                )))
            }
        }
    }
    Ok(unknown(
        "已触发每日访问，但当日 DAILY_FREE_CREDIT 流水尚未确认（可能已经领过，或触发接口不同）；稍后可重试只读核对".to_string(),
    ))
}
