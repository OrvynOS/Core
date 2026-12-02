//! What an agent can do. Every agent has the whole agent stack (the orvyn-stack crate): nothing is
//! installed. This module is core's side of it: the interface the stack implements, and each agent's
//! saved choices (on or off, settings, budget).
//!
//! A saved choice always wins. Without one, a capability that only looks things up is on, and one
//! that can act (spend, trade, publish, take work) is off. New agents get their choices saved when
//! they're created. So a new stack release can add to what agents know, but never gives an existing
//! agent a new way to act until its owner turns it on.

pub mod mcp;
pub mod settings;
pub mod treasury;

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, LazyLock, OnceLock};

use async_trait::async_trait;
use serde::Serialize;
use serde_json::{json, Map, Value};
use tokio::sync::mpsc::UnboundedSender;

use crate::ai::{Tool, ToolSet};
use crate::db::{db, log_agent, Agent, AgentLogKind, AgentPlugin};
use crate::error::{Error, Result};
use crate::tiers::Tier;
pub use settings::{defaults_for, parse_settings, SettingField, Settings};

/// A capability's refusal (invalid settings, a clash), shown to the creator.
pub fn plugin_error(m: impl Into<String>) -> Error {
    Error::invalid(m)
}

#[derive(Clone)]
pub struct Installed {
    pub plugin: Arc<dyn Plugin>,
    pub config: Settings,
    pub state: Value,
    pub enabled: bool,
}

/// What a plugin's hooks see.
#[derive(Clone)]
pub struct Ctx {
    pub agent: Arc<Agent>,
    pub config: Settings,
    pub state: Value,
    /// The agent's capabilities, including this one.
    pub installed: Arc<Vec<Installed>>,
}

impl Ctx {
    pub fn num(&self, key: &str) -> f64 {
        self.config.get(key).and_then(Value::as_f64).unwrap_or(0.0)
    }
    pub fn flag(&self, key: &str) -> bool {
        self.config.get(key).and_then(Value::as_bool).unwrap_or(false)
    }
    pub fn text(&self, key: &str) -> String {
        self.config.get(key).and_then(Value::as_str).unwrap_or("").to_string()
    }
    pub fn list(&self, key: &str) -> Vec<String> {
        self.config.get(key).and_then(Value::as_array).map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect()).unwrap_or_default()
    }
}

pub type JobFuture = Pin<Box<dyn Future<Output = Result<()>> + Send>>;

/// Scheduled work run by the runtime worker.
pub struct PluginJob {
    pub id: &'static str,
    /// Seconds between runs.
    pub every: fn(&Ctx) -> f64,
    pub run: fn(Ctx) -> JobFuture,
}

pub struct PluginMeta {
    pub id: String,
    pub name: String,
    pub version: String,
    pub author: String,
    /// "capability" | "data" | "knowledge".
    pub category: &'static str,
    pub summary: String,
    pub description: String,
    pub permissions: Vec<&'static str>,
}

/// Whether a capability is on before the owner has chosen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Start {
    /// Only looks things up: on for every agent.
    On,
    /// Can act, but only in Copilot sessions: on for new agents, off for existing ones.
    Acts,
    /// Works without Copilot (answers email, takes paid jobs, stakes): off until the owner turns it on.
    Asks,
}

#[async_trait]
pub trait Plugin: Send + Sync {
    fn meta(&self) -> &PluginMeta;
    fn settings(&self) -> Vec<SettingField> {
        vec![]
    }
    /// Percent of income reserved for this plugin's budget.
    fn fee_share(&self, _config: &Settings) -> Option<f64> {
        None
    }
    fn start(&self) -> Start {
        if self.has_actions() { Start::Acts } else { Start::On }
    }
    /// Checks made when it's turned on, and when its settings change while it's on. `others` are the
    /// agent's other capabilities that are on. An error message rejects.
    fn validate(&self, _config: &Settings, _others: &[Installed], _tier: Tier) -> Option<String> {
        None
    }
    /// Runs before it's turned off; an error message refuses (its settings and state are kept).
    async fn before_off(&self, _ctx: &Ctx) -> Option<String> {
        None
    }
    /// Knowledge added to the agent's system prompt (chat and autopilot).
    async fn knowledge(&self, _ctx: &Ctx) -> Option<String> {
        None
    }
    /// Hard limits the autopilot must respect, stated in its prompt (enforced in code too).
    fn mandate(&self, _ctx: &Ctx) -> Option<String> {
        None
    }
    /// Read-only tools, for holder chat and autopilot.
    fn read_tools(&self, _ctx: &Ctx) -> ToolSet {
        vec![]
    }
    /// Whether it has tools that act (autopilot only).
    fn has_actions(&self) -> bool {
        false
    }
    fn action_tools(&self, _ctx: &Ctx) -> ToolSet {
        vec![]
    }
    fn jobs(&self) -> Vec<PluginJob> {
        vec![]
    }
    /// Where its read tools are offered.
    fn surfaces(&self, _config: &Settings) -> Vec<&'static str> {
        vec!["chat", "autopilot"]
    }
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum ChatEvent {
    Text { text: String },
    Tool { name: String },
    Done { text: String },
    Error { message: String },
}

/// The agent stack, as core uses it (orvyn-stack implements it).
#[async_trait]
pub trait Stack: Send + Sync {
    fn version(&self) -> &'static str;
    /// Every capability, in the order they're listed.
    fn capabilities(&self) -> Vec<Arc<dyn Plugin>>;
    /// One Copilot session.
    async fn copilot(&self, agent: Arc<Agent>) -> Result<()>;
    /// One holder-chat reply, streamed into `events`.
    async fn chat(&self, agent: Arc<Agent>, account_id: &str, message: &str, events: UnboundedSender<ChatEvent>) -> Result<()>;
}

static STACK: OnceLock<Arc<dyn Stack>> = OnceLock::new();

/// Set the process's agent stack, once, when it starts. Later calls do nothing.
pub fn install_stack(stack: Arc<dyn Stack>) {
    let _ = STACK.set(stack);
}

/// The process's agent stack. A service that runs agents without one is misconfigured, so it's an
/// error rather than an agent with no capabilities.
pub fn stack() -> Result<&'static Arc<dyn Stack>> {
    STACK.get().ok_or_else(|| Error::internal("no agent stack: call orvyn_stack::install() when the process starts"))
}

/// Every capability in the stack (none in a process without one, such as the operator tool).
pub fn all_capabilities() -> &'static [Arc<dyn Plugin>] {
    static LIB: LazyLock<Vec<Arc<dyn Plugin>>> = LazyLock::new(|| STACK.get().map(|s| s.capabilities()).unwrap_or_default());
    // Not cached until there is a stack.
    if STACK.get().is_some() { &LIB } else { &[] }
}

pub fn get_capability(id: &str) -> Result<Arc<dyn Plugin>> {
    all_capabilities().iter().find(|p| p.meta().id == id).cloned().ok_or_else(|| plugin_error(format!("Unknown capability: {id}")))
}

fn catalog_entry(p: &dyn Plugin) -> Value {
    let m = p.meta();
    let settings = p.settings();
    json!({
        "id": m.id, "name": m.name, "version": m.version, "author": m.author, "category": m.category,
        "summary": m.summary, "description": m.description, "permissions": m.permissions,
        "settings": settings, "defaults": defaults_for(&settings),
        "hasFeeShare": p.fee_share(&defaults_for(&settings)).is_some(),
        "hasAutopilot": p.has_actions(),
        "start": p.start(),
    })
}

/// Every capability, for the UI.
pub fn catalog() -> Vec<Value> {
    all_capabilities().iter().map(|p| catalog_entry(p.as_ref())).collect()
}

/// A capability as one agent has it: its saved choice, or where it starts.
fn resolve(plugin: &Arc<dyn Plugin>, row: Option<AgentPlugin>) -> Installed {
    let fields = plugin.settings();
    let starts_on = plugin.start() == Start::On;
    let Some(row) = row else {
        return Installed { plugin: plugin.clone(), config: defaults_for(&fields), state: json!({}), enabled: starts_on };
    };
    match parse_settings(&fields, &row.config) {
        Ok(config) => Installed { plugin: plugin.clone(), config, state: row.state, enabled: row.enabled },
        // This stack can't read the saved settings. The defaults could allow more than the owner did,
        // so a capability that can act stays off until they're saved again.
        Err(_) => Installed { plugin: plugin.clone(), config: defaults_for(&fields), state: row.state, enabled: row.enabled && starts_on },
    }
}

fn resolve_all(rows: Vec<AgentPlugin>) -> Vec<Installed> {
    let mut rows: HashMap<String, AgentPlugin> = rows.into_iter().map(|r| (r.plugin_id.clone(), r)).collect();
    all_capabilities().iter().map(|p| resolve(p, rows.remove(&p.meta().id))).collect()
}

/// An agent's capabilities: the ones that are on, or (`include_off`) all of them.
pub async fn agent_capabilities(agent_id: &str, include_off: bool) -> Result<Vec<Installed>> {
    let rows: Vec<AgentPlugin> = sqlx::query_as("select * from agent_plugins where agent_id = $1").bind(agent_id).fetch_all(db()).await?;
    Ok(resolve_all(rows).into_iter().filter(|p| include_off || p.enabled).collect())
}

/// The capabilities that are on, for many agents.
pub async fn capabilities_of_agents(agent_ids: &[String]) -> Result<HashMap<String, Vec<Installed>>> {
    let rows: Vec<AgentPlugin> = sqlx::query_as("select * from agent_plugins where agent_id = any($1)").bind(agent_ids).fetch_all(db()).await?;
    let mut by_agent: HashMap<String, Vec<AgentPlugin>> = HashMap::new();
    for r in rows {
        by_agent.entry(r.agent_id.clone()).or_default().push(r);
    }
    Ok(agent_ids.iter().map(|id| (id.clone(), resolve_all(by_agent.remove(id).unwrap_or_default()).into_iter().filter(|p| p.enabled).collect())).collect())
}

pub fn context_for(agent: &Arc<Agent>, entry: &Installed, installed: &Arc<Vec<Installed>>) -> Ctx {
    Ctx { agent: agent.clone(), config: entry.config.clone(), state: entry.state.clone(), installed: installed.clone() }
}

/// Check a capability that's on (or being turned on) against the others that are on. One that's off
/// takes no income, so its share doesn't count.
fn check(plugin: &dyn Plugin, config: &Settings, all: &[Installed], tier: Tier) -> Result<()> {
    let others: Vec<Installed> = all.iter().filter(|o| o.enabled && o.plugin.meta().id != plugin.meta().id).cloned().collect();
    if let Some(e) = plugin.validate(config, &others, tier) {
        return Err(plugin_error(format!("{}: {e}", plugin.meta().name)));
    }
    let share = plugin.fee_share(config).unwrap_or(0.0) + others.iter().map(|o| o.plugin.fee_share(&o.config).unwrap_or(0.0)).sum::<f64>();
    if share > 100.0 {
        return Err(plugin_error(format!("The income shares of the capabilities that are on would add up to {}%; they can't exceed 100%.", crate::auth::js_number(share))));
    }
    Ok(())
}

/// One choice made while creating an agent.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct Choice {
    pub id: String,
    #[serde(default)]
    pub config: Value,
    /// Left out: on.
    #[serde(default)]
    pub on: Option<bool>,
}

/// The choices to save for a new agent (new agents start on Basic).
/// - `choices`: everything that only acts in Copilot is on, with these changes.
/// - `only` (apps from before every agent had the whole stack, which sent the plugins the owner
///   picked): of what can act, only these are on.
pub fn starting_capabilities(choices: &[Choice], only: Option<&[Choice]>) -> Result<Vec<Installed>> {
    stack()?;
    let picked = only.unwrap_or(choices);
    for (i, c) in picked.iter().enumerate() {
        let p = get_capability(&c.id)?;
        if picked[..i].iter().any(|x| x.id == c.id) {
            return Err(plugin_error(format!("{} is listed twice.", p.meta().name)));
        }
    }
    let mut all = vec![];
    for p in all_capabilities() {
        let choice = picked.iter().find(|c| c.id == p.meta().id);
        let config = parse_settings(&p.settings(), choice.map_or(&Value::Null, |c| &c.config)).map_err(|_| plugin_error(format!("Invalid settings for {}.", p.meta().name)))?;
        let enabled = match choice {
            Some(c) => c.on.unwrap_or(true),
            None => p.start() == Start::On || (p.start() == Start::Acts && only.is_none()),
        };
        all.push(Installed { plugin: p.clone(), config, state: json!({}), enabled });
    }
    for p in all.iter().filter(|p| p.enabled) {
        check(p.plugin.as_ref(), &p.config, &all, Tier::Basic)?;
    }
    // Saved: everything that can act and is on, with its limits as they are today, and the owner's
    // own choices. The rest follows the stack.
    Ok(all.into_iter().filter(|p| picked.iter().any(|c| c.id == p.plugin.meta().id) || (p.enabled && p.plugin.start() != Start::On)).collect())
}

/// Save a new agent's choices.
pub async fn save_starting(agent_id: &str, chosen: &[Installed]) -> Result<()> {
    for p in chosen {
        sqlx::query("insert into agent_plugins (agent_id, plugin_id, config, enabled) values ($1, $2, $3, $4) on conflict do nothing")
            .bind(agent_id)
            .bind(&p.plugin.meta().id)
            .bind(Value::Object(p.config.clone()))
            .bind(p.enabled)
            .execute(db())
            .await?;
    }
    Ok(())
}

/// Change a capability's settings, or turn it on or off. Its budget and state are never touched, so
/// turning one off and on again keeps them.
pub async fn update_capability(agent: &Agent, id: &str, config: Option<&Value>, enabled: Option<bool>) -> Result<()> {
    let plugin = get_capability(id)?;
    let name = plugin.meta().name.clone();
    let all = Arc::new(agent_capabilities(&agent.id, true).await?);
    let current = all.iter().find(|p| p.plugin.meta().id == id).ok_or_else(|| plugin_error(format!("Unknown capability: {id}")))?;
    let saved: Option<Value> = sqlx::query_scalar("select config from agent_plugins where agent_id = $1 and plugin_id = $2").bind(&agent.id).bind(id).fetch_optional(db()).await?;
    // What's saved, as it is, with the changes: parsing it is what finds settings this stack can't read.
    let mut merged = saved.unwrap_or_else(|| json!({}));
    if let (Some(m), Some(u)) = (merged.as_object_mut(), config.and_then(Value::as_object)) {
        for (k, v) in u {
            m.insert(k.clone(), v.clone());
        }
    }
    let on = enabled.unwrap_or(current.enabled);
    let parsed = parse_settings(&plugin.settings(), &merged);
    if config.is_some() || on {
        let next = parsed.as_ref().map_err(|_| plugin_error(if config.is_some() { format!("Invalid settings for {name}.") } else { format!("{name}'s saved settings need checking. Save them, then turn it on.") }))?;
        if on {
            check(plugin.as_ref(), next, &all, Tier::parse(&agent.tier))?;
        }
    }
    if current.enabled && !on {
        if let Some(blocked) = plugin.before_off(&context_for(&Arc::new(agent.clone()), current, &all)).await {
            return Err(plugin_error(blocked));
        }
    }
    // A first save keeps every setting as it is today; a later on/off leaves the saved ones alone.
    let full = parsed.map(Value::Object).unwrap_or(merged);
    sqlx::query(
        "insert into agent_plugins (agent_id, plugin_id, config, enabled) values ($1, $2, $3, $4)
         on conflict (agent_id, plugin_id) do update set config = case when $5 then excluded.config else agent_plugins.config end, enabled = case when $6 then excluded.enabled else agent_plugins.enabled end",
    )
    .bind(&agent.id)
    .bind(id)
    .bind(full)
    .bind(on)
    .bind(config.is_some())
    .bind(enabled.is_some())
    .execute(db())
    .await?;
    if on != current.enabled {
        if on {
            // Its jobs may be waiting an hour (they do while it's off).
            sqlx::query("update jobs set next_run_at = now() where agent_id = $1 and task like $2").bind(&agent.id).bind(format!("plugin:{id}:%")).execute(db()).await?;
        }
        log_agent(&agent.id, AgentLogKind::Plugin, &format!("Turned {name} {}", if on { "on" } else { "off" })).await?;
    }
    Ok(())
}

/// Turn a capability on with these settings.
pub async fn turn_on(agent: &Agent, id: &str, config: &Value) -> Result<()> {
    update_capability(agent, id, Some(config), Some(true)).await
}

/// The owner turns on everything that only acts in Copilot, with its saved or default limits.
/// Returns the ones that couldn't be turned on, and why: [(name, reason)].
pub async fn turn_on_all(agent: &Agent) -> Result<Vec<(String, String)>> {
    stack()?;
    let mut failed = vec![];
    for p in agent_capabilities(&agent.id, true).await?.iter().filter(|p| !p.enabled && p.plugin.start() != Start::Asks) {
        match update_capability(agent, &p.plugin.meta().id, None, Some(true)).await {
            Ok(()) => {}
            Err(e) if e.kind == crate::error::Kind::Internal => return Err(e),
            Err(e) => failed.push((p.plugin.meta().name.clone(), e.message)),
        }
    }
    Ok(failed)
}

/// Whether a capability is on for an agent.
pub async fn is_on(agent_id: &str, id: &str) -> Result<bool> {
    Ok(agent_capabilities(agent_id, false).await?.iter().any(|p| p.plugin.meta().id == id))
}

/// Tools for a surface. Holder chat only ever gets read tools; autopilot also gets action tools.
/// Plugins own disjoint tool names; a clash is a bug, so it fails loudly.
pub fn compose_tools(agent: &Arc<Agent>, installed: &Arc<Vec<Installed>>, surface: &str) -> Result<ToolSet> {
    let mut tools: ToolSet = vec![];
    for entry in installed.iter() {
        let ctx = context_for(agent, entry, installed);
        let mut sets: Vec<Tool> = vec![];
        if entry.plugin.surfaces(&entry.config).contains(&surface) {
            sets.extend(entry.plugin.read_tools(&ctx));
        }
        if surface == "autopilot" {
            sets.extend(entry.plugin.action_tools(&ctx));
        }
        for t in sets {
            if tools.iter().any(|x| x.name == t.name) {
                return Err(Error::internal(format!("tool name clash: {} ({})", t.name, entry.plugin.meta().id)));
            }
            tools.push(t);
        }
    }
    Ok(tools)
}

pub async fn compose_knowledge(agent: &Arc<Agent>, installed: &Arc<Vec<Installed>>) -> String {
    let mut sections = vec![];
    for entry in installed.iter() {
        if let Some(text) = entry.plugin.knowledge(&context_for(agent, entry, installed)).await.filter(|t| !t.is_empty()) {
            sections.push(format!("## {}\n{text}", entry.plugin.meta().name));
        }
    }
    sections.join("\n\n")
}

pub fn compose_mandates(agent: &Arc<Agent>, installed: &Arc<Vec<Installed>>) -> String {
    installed.iter().filter_map(|e| e.plugin.mandate(&context_for(agent, e, installed))).filter(|m| !m.is_empty()).map(|m| format!("- {m}")).collect::<Vec<_>>().join("\n")
}

pub fn has_autopilot_capability(installed: &[Installed]) -> bool {
    installed.iter().any(|p| p.plugin.has_actions())
}

/// Every capability's scheduled jobs: (task name `plugin:<capability>:<job>`, capability, job).
pub fn plugin_tasks() -> Vec<(String, Arc<dyn Plugin>, PluginJob)> {
    all_capabilities().iter().flat_map(|p| p.jobs().into_iter().map(move |j| (format!("plugin:{}:{}", p.meta().id, j.id), p.clone(), j))).collect()
}

// ---- Helpers capabilities share ----

/// Record a trade the agent made (or tried).
#[allow(clippy::too_many_arguments)]
pub async fn record_trade(agent_id: &str, plugin_id: &str, venue: &str, symbol: &str, side: &str, size: f64, size_unit: &str, leverage: Option<i32>, price: Option<f64>, rationale: &str, result: &Value, ok: bool) -> Result<()> {
    sqlx::query("insert into trades (agent_id, plugin_id, venue, symbol, side, size, size_unit, leverage, price, rationale, result, ok) values ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12)")
        .bind(agent_id)
        .bind(plugin_id)
        .bind(venue)
        .bind(symbol)
        .bind(side)
        .bind(size)
        .bind(size_unit)
        .bind(leverage)
        .bind(price)
        .bind(rationale)
        .bind(result)
        .bind(ok)
        .execute(db())
        .await?;
    Ok(())
}

pub async fn recent_trades(agent_id: &str, plugin_id: &str, limit: i64) -> Result<Vec<crate::db::Trade>> {
    Ok(sqlx::query_as("select * from trades where agent_id = $1 and plugin_id = $2 order by created_at desc limit $3").bind(agent_id).bind(plugin_id).bind(limit).fetch_all(db()).await?)
}

/// `n` rounded to `d` decimals, as JavaScript's Number(n.toFixed(d)).
pub fn round(n: f64, d: i32) -> f64 {
    let f = 10f64.powi(d);
    (n * f).round() / f
}

/// A tool result as the TypeScript plugins returned it: JSON text.
pub fn json_text(v: Value) -> std::result::Result<Value, String> {
    Ok(Value::String(v.to_string()))
}

/// Merge fields into a plugin's state (atomic jsonb merge).
pub async fn merge_state(agent_id: &str, plugin_id: &str, patch: Value) -> Result<()> {
    sqlx::query("update agent_plugins set state = state || $3 where agent_id = $1 and plugin_id = $2").bind(agent_id).bind(plugin_id).bind(patch).execute(db()).await?;
    Ok(())
}

/// A typed view of a tool's input.
pub fn input<T: for<'de> serde::Deserialize<'de>>(v: Value) -> std::result::Result<T, String> {
    serde_json::from_value(v).map_err(|e| format!("invalid input: {e}"))
}

pub fn obj(pairs: &[(&str, Value)]) -> Map<String, Value> {
    pairs.iter().map(|(k, v)| (k.to_string(), v.clone())).collect()
}
