# 1min.AI Agent2API 插件（agent2api-wasm-onemin）

把 [1min.AI](https://app.1min.ai) 接入 Agent2API：网页登录令牌导入并自动续期，支持流式对话（含推理）、模型目录、积分余额查询与每日访问签到。

## 功能

- **登录**：粘贴 1min.AI 网页登录令牌（`eyJ...` JWT），有效期 7 天，插件自动通过 `/auth/refresh` 续期。登录方式说明里内嵌了控制台一键取令牌脚本。
- **模型目录**：从公开的 `/models?feature=ALL` 筛出支持 `UNIFY_CHAT_WITH_AI` 的聊天模型（104 个），每 10 分钟缓存一次。
- **对话**：
  - 58 个模型走官方 OpenAI 兼容接口 `/openai/v1/chat/completions`（标准 SSE、支持 function tools、推理内容）；
  - 其余 46 个网页专属模型（claude / gemini / grok / gpt-5.x-pro 等）走网页通道 `/teams/{team}/features/v2/unified-chat`，把 reasoning / content / result / done 事件翻译成 OpenAI 流式块。**网页通道不支持 function tools**，带 tools 调用会明确返回错误。
- **用量**：读取 `/teams/{team}/credits` 积分余额，并附带当日 `DAILY_FREE_CREDIT` 发放流水。
- **签到**：1min.AI 的每日 15000 积分是当天首次带登录态访问自动发放（太平洋时间 0 点重置）；`checkin.claim` 会触发一次带登录态的访问，再用 `/teams/{team}/topups` 的当日流水确认。

## 账号与登录

1. 打开 <https://app.1min.ai> 并登录。
2. 按 F12 打开浏览器控制台，粘贴登录方式说明中的脚本（会读出 IndexedDB 里的令牌并弹出文本框，同时尝试写入剪贴板），复制 `eyJ...` 令牌。
3. 在 Agent2API「账号 → 添加 1min.AI 账号」里粘贴该令牌。

> 1min.AI 网页登录带腾讯点选验证码，且登录令牌不在 Cookie 中（存 IndexedDB），所以无法在插件内自动完成网页登录。

## 构建

```bash
cargo build --release --target wasm32-unknown-unknown
# 将 target/wasm32-unknown-unknown/release/agent2api_wasm_onemin.wasm 重命名为 onemin.wasm
# 与 pack.json、wasm.json、assets/ 一起打平压缩为：
#   agent2api-wasm-onemin-<version>-wasm32-unknown-unknown.zip
```

## 安装

- Agent2API 面板：**插件 → 更多操作 → 从文件安装**，选择上面的 zip；
- 命令行：`curl -X POST http://<网关>/api/plugins/install -H "Authorization: Bearer <网关 API Key>" -H 'Content-Type: application/zip' --data-binary @<zip>`；
- 或在社区插件目录里搜索 1min.AI。

## 说明与限制

- 账号所在套餐若为免费版，模型倍率可能更高（实测免费号 3 倍积分倍率），请留意余额；
- 网页通道模型不支持工具调用；
- 仅供个人自用，请遵守 1min.AI 的服务条款，凭证不要公开分享。
