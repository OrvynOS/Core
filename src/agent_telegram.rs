//! An agent on Telegram, through its owner's own bot.
//!
//! The owner makes a bot with @BotFather and gives Orvyn its token. Orvyn checks it (getMe), keeps it
//! encrypted, never shows it again, and points the bot's webhook at Orvyn with a secret of its own.
//! The bot then talks as the agent in private chats, as holder chat does: the agent looks things
//! up and answers, and never gets a tool that trades, pays or posts. What people write is untrusted.
//!
//! Who it talks to: only its owner (who links their chat with a one-time code), or everyone. Each chat
//! has the agent's hourly chat limit.
//!
//! Env: AGENT_TELEGRAM_API_URL (a stand-in Bot API, for tests).

use std::time::Duration;

use serde::Serialize;
use serde_json::{json, Value};
use sqlx::FromRow;

use crate::capabilities::{stack, ChatEvent};
use crate::db::{db, log_agent, Agent, AgentLogKind};
use crate::error::{Error, Result};
use crate::secrets::{decrypt_secret, encrypt_secret, SecretKind};

const CODE_TTL_SECS: f64 = 15.0 * 60.0;
const REPLY_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Debug, Clone, FromRow, Serialize)]
pub struct Bot {
    pub agent_id: String,
    pub bot_id: String,
    pub username: String,
    #[serde(skip)]
    pub token_encrypted: String,
    #[serde(skip)]
    pub webhook_secret: String,
    pub mode: String,
    pub owner_chat_id: Option<String>,
    #[serde(skip)]
    pub link_code: Option<String>,
    #[serde(skip)]
    pub link_code_expires_at: Option<chrono::DateTime<chrono::Utc>>,
    pub created_at: chrono::DateTime<chrono::Utc>,
}

fn aad(agent_id: &str) -> String {
    format!("telegram-bot:{agent_id}")
}

fn api_url() -> String {
    std::env::var("AGENT_TELEGRAM_API_URL").ok().filter(|u| !u.is_empty()).unwrap_or_else(|| "https://api.telegram.org".into())
}

/// Call the Bot API with a token.
async fn tg(token: &str, method: &str, body: Value) -> Result<Value> {
    let res = crate::http::client()
        .post(format!("{}/bot{token}/{method}", api_url().trim_end_matches('/')))
        .json(&body)
        .timeout(Duration::from_secs(15))
        .send()
        .await
        .map_err(|_| Error::unavailable(format!("Telegram didn't answer ({method}). Try again.")))?;
    let data: Value = res.json().await.unwrap_or(Value::Null);
    if data["ok"] != true {
        return Err(Error::invalid(format!("Telegram refused it: {}", data["description"].as_str().unwrap_or("no reason given"))));
    }
    Ok(data["result"].clone())
}

/// "123456789:AA…": a Bot API token, as @BotFather gives it.
fn valid_token(t: &str) -> bool {
    let Some((id, rest)) = t.split_once(':') else { return false };
    (5..=15).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_digit()) && (30..=60).contains(&rest.len()) && rest.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

pub fn webhook_url(agent_id: &str) -> String {
    format!("{}/api/telegram/bots/{agent_id}", crate::env::env().orvyn_api_url.trim_end_matches('/'))
}

pub async fn bot_of(agent_id: &str) -> Result<Option<Bot>> {
    Ok(sqlx::query_as("select * from agent_telegram_bots where agent_id = $1").bind(agent_id).fetch_optional(db()).await?)
}

/// What the owner sees.
pub fn view(bot: Option<&Bot>) -> Value {
    match bot {
        None => json!({ "connected": false }),
        Some(b) => json!({
            "connected": true,
            "username": b.username,
            "link": format!("https://t.me/{}", b.username),
            "mode": b.mode,
            "ownerLinked": b.owner_chat_id.is_some(),
            "connectedAt": b.created_at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        }),
    }
}

/// Connect (or replace) the agent's bot. `mode`: "owner" or "everyone".
pub async fn connect(agent: &Agent, token: &str, mode: &str) -> Result<Value> {
    let token = token.trim();
    if !valid_token(token) {
        return Err(Error::invalid("That isn't a bot token. In Telegram, @BotFather gives one like 123456789:AA… when you create a bot."));
    }
    if !matches!(mode, "owner" | "everyone") {
        return Err(Error::invalid("mode is owner or everyone"));
    }
    let me = tg(token, "getMe", json!({})).await?;
    if me["is_bot"] != true {
        return Err(Error::invalid("That token isn't a bot's."));
    }
    let bot_id = me["id"].to_string();
    let username = me["username"].as_str().unwrap_or("").to_string();
    let taken: Option<String> = sqlx::query_scalar("select agent_id from agent_telegram_bots where bot_id = $1 and agent_id <> $2").bind(&bot_id).bind(&agent.id).fetch_optional(db()).await?;
    if taken.is_some() {
        return Err(Error::conflict("This bot is connected to another agent. Disconnect it there first, or make a new bot."));
    }
    // A new secret each time: the old webhook stops working the moment this one is set.
    let secret = hex::encode(rand::random::<[u8; 24]>());
    tg(token, "setWebhook", json!({ "url": webhook_url(&agent.id), "secret_token": secret, "allowed_updates": ["message"], "drop_pending_updates": true })).await?;
    let _ = tg(token, "setMyCommands", json!({ "commands": [{ "command": "start", "description": "Start" }, { "command": "help", "description": "What I can do" }] })).await;
    let previous = bot_of(&agent.id).await?;
    let keep_owner = previous.as_ref().filter(|p| p.bot_id == bot_id).and_then(|p| p.owner_chat_id.clone());
    sqlx::query(
        "insert into agent_telegram_bots (agent_id, bot_id, username, token_encrypted, webhook_secret, mode, owner_chat_id) values ($1, $2, $3, $4, $5, $6, $7)
         on conflict (agent_id) do update set bot_id = excluded.bot_id, username = excluded.username, token_encrypted = excluded.token_encrypted,
           webhook_secret = excluded.webhook_secret, mode = excluded.mode, owner_chat_id = excluded.owner_chat_id, link_code = null, link_code_expires_at = null, created_at = now()",
    )
    .bind(&agent.id)
    .bind(&bot_id)
    .bind(&username)
    .bind(encrypt_secret(token, &aad(&agent.id), SecretKind::AiKey)?)
    .bind(&secret)
    .bind(mode)
    .bind(keep_owner)
    .execute(db())
    .await?;
    // A different bot that was connected before stops answering.
    if let Some(p) = previous.filter(|p| p.bot_id != bot_id) {
        if let Ok(old) = decrypt_secret(&p.token_encrypted, &aad(&agent.id), SecretKind::AiKey) {
            let _ = tg(&old, "deleteWebhook", json!({})).await;
        }
    }
    log_agent(&agent.id, AgentLogKind::Plugin, &format!("Owner connected the Telegram bot @{username}")).await?;
    Ok(view(bot_of(&agent.id).await?.as_ref()))
}

pub async fn set_mode(agent: &Agent, mode: &str) -> Result<Value> {
    if !matches!(mode, "owner" | "everyone") {
        return Err(Error::invalid("mode is owner or everyone"));
    }
    let n = sqlx::query("update agent_telegram_bots set mode = $2 where agent_id = $1").bind(&agent.id).bind(mode).execute(db()).await?.rows_affected();
    if n == 0 {
        return Err(Error::not_found("Connect a Telegram bot first."));
    }
    Ok(view(bot_of(&agent.id).await?.as_ref()))
}

pub async fn disconnect(agent: &Agent) -> Result<bool> {
    let Some(b) = bot_of(&agent.id).await? else { return Ok(false) };
    if let Ok(token) = decrypt_secret(&b.token_encrypted, &aad(&agent.id), SecretKind::AiKey) {
        // Best effort: the row goes anyway, so the webhook is refused from now on.
        let _ = tg(&token, "deleteWebhook", json!({})).await;
    }
    sqlx::query("delete from agent_telegram_bots where agent_id = $1").bind(&agent.id).execute(db()).await?;
    log_agent(&agent.id, AgentLogKind::Plugin, &format!("Owner disconnected the Telegram bot @{}", b.username)).await?;
    Ok(true)
}

/// A one-time link the owner opens in Telegram to link their own chat.
pub async fn owner_link(agent: &Agent) -> Result<Value> {
    let b = bot_of(&agent.id).await?.ok_or_else(|| Error::not_found("Connect a Telegram bot first."))?;
    let code = hex::encode(rand::random::<[u8; 12]>());
    sqlx::query("update agent_telegram_bots set link_code = $2, link_code_expires_at = now() + make_interval(secs => $3) where agent_id = $1").bind(&agent.id).bind(&code).bind(CODE_TTL_SECS).execute(db()).await?;
    Ok(json!({ "url": format!("https://t.me/{}?start={code}", b.username), "expiresInMinutes": (CODE_TTL_SECS / 60.0) as i64 }))
}

/// Check the webhook's secret header in constant time.
pub fn authorized(bot: &Bot, header: Option<&str>) -> bool {
    let secret = &bot.webhook_secret;
    match header {
        Some(h) if !secret.is_empty() => h.len() == secret.len() && h.bytes().zip(secret.bytes()).fold(0u8, |a, (x, y)| a | (x ^ y)) == 0,
        _ => false,
    }
}

async fn say(token: &str, chat_id: &str, text: &str) -> Result<()> {
    let chars: Vec<char> = text.chars().collect();
    for chunk in chars.chunks(4000) {
        tg(token, "sendMessage", json!({ "chat_id": chat_id, "text": chunk.iter().collect::<String>() })).await?;
    }
    Ok(())
}

/// Messages from this chat in the last hour (the agent's hourly chat limit applies per chat).
async fn used_this_hour(agent_id: &str, account: &str) -> Result<i64> {
    Ok(sqlx::query_scalar("select count(*) from chat_messages where agent_id = $1 and account_id = $2 and role = 'user' and created_at >= now() - interval '1 hour'").bind(agent_id).bind(account).fetch_one(db()).await?)
}

/// One update from Telegram (already authorized).
pub async fn handle_update(agent_id: &str, update: &Value) -> Result<()> {
    let Some(bot) = bot_of(agent_id).await? else { return Ok(()) };
    let token = decrypt_secret(&bot.token_encrypted, &aad(agent_id), SecretKind::AiKey)?;
    let msg = &update["message"];
    // Private chats only, and only text.
    let (Some(text), true) = (msg["text"].as_str(), msg["chat"]["type"] == "private") else { return Ok(()) };
    let chat_id = match &msg["chat"]["id"] {
        Value::Number(n) => n.to_string(),
        _ => return Ok(()),
    };
    let text = text.trim();
    let Some(agent) = sqlx::query_as::<_, Agent>("select * from agents where id = $1").bind(agent_id).fetch_optional(db()).await? else { return Ok(()) };
    let is_owner = bot.owner_chat_id.as_deref() == Some(chat_id.as_str());

    if let Some(code) = text.strip_prefix("/start").map(str::trim).filter(|c| !c.is_empty()) {
        let fresh = bot.link_code.as_deref() == Some(code) && bot.link_code_expires_at.is_some_and(|t| t > chrono::Utc::now());
        if fresh {
            sqlx::query("update agent_telegram_bots set owner_chat_id = $2, link_code = null, link_code_expires_at = null where agent_id = $1").bind(agent_id).bind(&chat_id).execute(db()).await?;
            log_agent(agent_id, AgentLogKind::Plugin, "Owner linked their Telegram chat").await?;
            return say(&token, &chat_id, &format!("Linked. This is your chat with {}. Ask me about my wallet, positions, markets or anything I know.", agent.name)).await;
        }
        return say(&token, &chat_id, "That link has expired or was already used. Get a new one on the agent's page.").await;
    }
    if bot.mode == "owner" && !is_owner {
        return say(&token, &chat_id, &format!("I only talk with {}'s owner here. If that's you, link this chat on the agent's page in the Orvyn app.", agent.name)).await;
    }
    if text == "/start" || text == "/help" {
        return say(
            &token,
            &chat_id,
            &format!(
                "Hi, I'm {}, an AI agent on Orvyn. Ask me about my wallet, positions, markets or anything I know. I can't trade or move funds from Telegram.{}",
                agent.name,
                agent.handle.as_ref().map(|h| format!(" My page: https://{h}.orvyn.cash")).unwrap_or_default()
            ),
        )
        .await;
    }
    if !crate::hosting::agent_is_serving(&agent) || agent.status != "live" {
        return say(&token, &chat_id, crate::hosting::not_serving_message(&agent)).await;
    }
    let account = format!("telegram:{chat_id}");
    if used_this_hour(agent_id, &account).await? >= agent.chat_messages_per_hour as i64 {
        return say(&token, &chat_id, &format!("That's {} messages this hour, my limit per chat. Try again later.", agent.chat_messages_per_hour)).await;
    }
    let _ = tg(&token, "sendChatAction", json!({ "chat_id": chat_id, "action": "typing" })).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let message: String = text.chars().take(4000).collect();
    let a = std::sync::Arc::new(agent.clone());
    let acc = account.clone();
    let run = tokio::spawn(async move { stack()?.chat(a, &acc, &message, tx).await });
    let mut reply = String::new();
    let deadline = tokio::time::Instant::now() + REPLY_TIMEOUT;
    loop {
        match tokio::time::timeout_at(deadline, rx.recv()).await {
            Ok(Some(ChatEvent::Text { text })) => reply.push_str(&text),
            Ok(Some(ChatEvent::Done { text })) => reply = text,
            Ok(Some(ChatEvent::Error { message })) => return say(&token, &chat_id, &message).await,
            Ok(Some(ChatEvent::Tool { .. })) => {}
            Ok(None) => break,
            Err(_) => {
                run.abort();
                return say(&token, &chat_id, "That took too long. Try asking again.").await;
            }
        }
    }
    let reply = reply.trim();
    say(&token, &chat_id, if reply.is_empty() { "I don't have an answer to that." } else { reply }).await
}
