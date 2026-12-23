//! 通用小工具：随机 ID 与太平洋时区的「今天」换算（1min.AI 每日额度在当地 0 点重置）。

use agent2api_wasm_sdk::{self as sdk, json, Error, Result};
use base64::Engine;
use chrono::{DateTime, Datelike, FixedOffset, NaiveDate};

pub fn random_hex(length: usize) -> Result<String> {
    let value = sdk::host("random.bytes", json!({ "length": length }))?;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(value.as_str().unwrap_or(""))
        .map_err(|_| Error::new("随机数回应无效"))?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

fn nth_sunday(year: i32, month: u32, n: u32) -> Option<NaiveDate> {
    let first = NaiveDate::from_ymd_opt(year, month, 1)?;
    let weekday = first.weekday().num_days_from_sunday();
    let day = 1 + (if weekday == 0 { 0 } else { 7 - weekday }) + (n - 1) * 7;
    NaiveDate::from_ymd_opt(year, month, day)
}

fn pacific_offset(now_ms: i64) -> FixedOffset {
    if let Some(utc) = DateTime::from_timestamp_millis(now_ms) {
        let year = utc.year();
        if let (Some(start_day), Some(end_day)) = (nth_sunday(year, 3, 2), nth_sunday(year, 11, 1)) {
            let start = start_day.and_hms_opt(10, 0, 0).map(|date| date.and_utc());
            let end = end_day.and_hms_opt(9, 0, 0).map(|date| date.and_utc());
            if let (Some(start), Some(end)) = (start, end) {
                if utc >= start && utc < end {
                    return FixedOffset::west_opt(7 * 3600).expect("固定时区");
                }
            }
        }
    }
    FixedOffset::west_opt(8 * 3600).expect("固定时区")
}

/// 太平洋时间（PST/PDT）的日期字符串 YYYY-MM-DD。
pub fn pacific_day(now_ms: i64) -> String {
    let Some(utc) = DateTime::from_timestamp_millis(now_ms) else {
        return String::new();
    };
    utc.with_timezone(&pacific_offset(now_ms))
        .format("%Y-%m-%d")
        .to_string()
}

pub fn next_day_boundary(now_ms: i64) -> i64 {
    let offset = pacific_offset(now_ms);
    let Some(local) = DateTime::from_timestamp_millis(now_ms).map(|utc| utc.with_timezone(&offset))
    else {
        return now_ms.saturating_add(86_400_000);
    };
    let Some(next_date) = local.date_naive().succ_opt() else {
        return now_ms.saturating_add(86_400_000);
    };
    next_date
        .and_hms_opt(0, 0, 0)
        .and_then(|date| date.and_local_timezone(offset).single())
        .map(|date| date.timestamp_millis())
        .unwrap_or_else(|| now_ms.saturating_add(86_400_000))
}

pub fn rfc3339_ms(raw: &str) -> Option<i64> {
    DateTime::parse_from_rfc3339(raw)
        .ok()
        .map(|date| date.timestamp_millis())
}
