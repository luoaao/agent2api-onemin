//! 声明式令牌导入表单；1min.AI 网页登录带腾讯点选验证码，无法在插件里自动登录。
//! 「获取方式」里直接附带一段控制台脚本：在已登录的 app.1min.ai 页面粘一句就能取出令牌。

use agent2api_wasm_sdk::{json, Value};

/// 在 app.1min.ai 的控制台里粘贴执行：读 IndexedDB 的 persist:root → authentication → 找到 eyJ 令牌，
/// 尝试写入剪贴板，并弹出一个全屏文本框方便 Ctrl+C 复制。
const CONSOLE_SCRIPT: &str = r#"(async function(){var db=await new Promise(function(ok,no){var r=indexedDB.open('ai');r.onsuccess=function(){ok(r.result)};r.onerror=function(){no(r.error)}});var os=db.transaction('keyvaluepairs').objectStore('keyvaluepairs');var v=await new Promise(function(ok){var r=os.get('persist:root');r.onsuccess=function(){ok(r.result)}});var a=JSON.parse(JSON.parse(v).authentication);var t='';JSON.stringify(a,function(k,val){if(typeof val==='string'&&val.indexOf('eyJ')===0&&val.split('.').length===3&&!t)t=val;return val});if(!t){alert('没找到令牌，请确认已在 app.1min.ai 登录');return}try{if(typeof copy==='function')copy(t);else await navigator.clipboard.writeText(t)}catch(e){}var el=document.createElement('textarea');el.value=t;el.style='position:fixed;left:5%;top:5%;width:90%;height:80%;z-index:999999;font-size:12px';document.body.appendChild(el);el.focus();el.select();console.log('令牌已复制/显示，按 Ctrl+C 确认')})()"#;

pub fn methods(locale: &str) -> Value {
    let (label, placeholder, instructions) = match locale {
        "en" => (
            "Web token (console one-click copy)",
            "Paste the eyJ... web login token",
            format!(
                "1) Sign in at app.1min.ai. 2) Press F12 to open the console (if pasting is blocked, type `allow pasting` and press Enter first). 3) Paste and run the snippet below; a token box pops up (it also tries to copy the token to clipboard). 4) Press Ctrl+C in the box and paste the token here.\n{}",
                CONSOLE_SCRIPT
            ),
        ),
        _ => (
            "粘贴网页登录令牌（控制台一键复制）",
            "粘贴 eyJ 开头的网页登录令牌",
            format!(
                "① 先打开 app.1min.ai 并登录；② 按 F12 打开控制台（第一次粘贴被拦就先手打 allow pasting 回车）；③ 粘贴并回车下面这行，会弹出令牌文本框（同时也尝试复制到剪贴板）；④ 点文本框里 Ctrl+C，把令牌粘到这里：\n{}",
                CONSOLE_SCRIPT
            ),
        ),
    };
    json!({
        "methods": [
            {
                "methodIndex": 0, "type": "api", "label": label,
                "prompts": [
                    { "key": "accessToken", "type": "text", "label": "Web Token", "secret": true, "placeholder": placeholder }
                ],
                "instructions": instructions
            },
            {
                "methodIndex": 1, "type": "api", "label": "导入凭证文本",
                "prompts": [
                    { "key": "credentialText", "type": "text", "label": "凭证 JSON 或令牌", "secret": true }
                ],
                "instructions": "粘贴包含 token 的 JSON 文本或网页登录令牌即可导入账号。"
            }
        ]
    })
}
