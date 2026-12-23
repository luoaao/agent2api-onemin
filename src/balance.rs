//! 1min.AI 积分余额与当日发放流水（`/teams/{team}/credits`、`/teams/{team}/topups`）。

use agent2api_wasm_sdk::{self as sdk, json, Error, Result, Value};

use super::{account, client::Client, util};

const TOPUP_PAGE_SIZE: u64 = 20;

pub fn today_grant(api: &Client, team: &str, day: &str) -> Result<Option<Value>> {
    let payload = api.get_json(
        &format!("/teams/{team}/topups?page=1&pageSize={TOPUP_PAGE_SIZE}"),
        "积分发放流水查询",
    )?;
    let rows = payload["topupList"]
        .as_array()
        .ok_or_else(|| Error::http(502, "1min.AI 发放流水缺少 topupList"))?;
    for row in rows {
        if row["type"].as_str() != Some("DAILY_FREE_CREDIT") {
            continue;
        }
        let Some(at) = row["createdAt"].as_str().and_then(util::rfc3339_ms) else {
            continue;
        };
        if util::pacific_day(at) == day {
            return Ok(Some(json!({
                "credit": row["credit"].as_f64().or_else(|| row["credit"].as_i64().map(|n| n as f64)),
                "at": row["createdAt"],
                "before": row["beforeTopup"],
                "after": row["afterTopup"]
            })));
        }
    }
    Ok(None)
}

pub fn query() -> Result<Value> {
    let record = sdk::account()?;
    let secret = record["secret"].clone();
    let token = account::token(&secret)?;
    let team = account::team(&secret)?;
    let api = Client::new(token);
    let payload = api.get_json(&format!("/teams/{team}/credits"), "积分余额查询")?;
    let credit = payload["credit"]
        .as_f64()
        .or_else(|| payload["credit"].as_i64().map(|value| value as f64))
        .ok_or_else(|| Error::http(502, "1min.AI 余额响应缺少 credit"))?;
    let day = util::pacific_day(sdk::now());
    let mut credits = vec![json!({
        "key": "balance", "name": "积分余额", "balance": credit, "unit": "积分", "snapshot": true
    })];
    let mut warnings = Vec::new();
    match today_grant(&api, &team, &day) {
        Ok(Some(grant)) => credits.push(json!({
            "key": "daily-visit", "name": "今日每日访问", "amount": grant["credit"],
            "unit": "积分", "record": true, "at": grant["at"]
        })),
        Ok(None) => {}
        Err(error) if error.status == Some(401) => return Err(error),
        Err(error) => warnings.push(error.message),
    }
    Ok(json!({
        "available": credit,
        "unit": "积分",
        "credits": credits,
        "quotaSources": [json!({
            "id": "team", "label": "1min.AI 积分余额", "provider": "onemin",
            "unit": "积分", "remaining": credit, "total": null, "used": null, "unlimited": false
        })],
        "wallets": [json!({
            "type": "credits", "displayName": "积分", "balance": credit,
            "unit": "积分", "snapshot": true
        })],
        "warnings": warnings,
        "raw": payload
    }))
}
