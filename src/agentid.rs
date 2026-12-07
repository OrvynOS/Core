//! Binance Agent ID (`<name>.ai`) on BNB Smart Chain: an ERC-721 whose token id is
//! `uint256(keccak256(name))`. It's a person's identity: Binance gives one per user, in their Agentic
//! Wallet. A person links theirs, and either uses it as their Orvyn ID (every agent they own shows it
//! as verified, "by alice.ai") or sets it for one of their agents, which then shows it as its own while
//! the person goes by their .eth or .bnb name. `agents.agent_id_name` is kept in step here. Agents
//! don't link Agent IDs themselves, and nothing on Orvyn is gated on one. Binance keeps Agent IDs in people's Agentic Wallets, which
//! sign EIP-712 data only, so the wallet that holds one proves it that way (`agent_id_proof`).

use alloy::primitives::{keccak256, Address, U256};
use alloy::sol;

use crate::db::{db, log_agent, Agent, AgentLogKind};
use crate::error::{Error, Result};
use crate::{agent_id_proof as proof, ens, evm};

sol! {
    #[sol(rpc)]
    interface AgentIdRegistry {
        function ownerOf(uint256 tokenId) view returns (address);
        function balanceOf(address owner) view returns (uint256);
    }
}

pub const ORVYN_AGENT_ID: &str = "orvyn.ai";

pub fn registry() -> Address {
    crate::x402::agent_id_registry().parse().expect("Agent ID registry")
}

/// "alice", "Alice.ai" or " alice.AI " → "alice"; None if it isn't a plausible label.
pub fn agent_id_label(input: &str) -> Option<String> {
    let l = input.trim().to_lowercase();
    let label = l.strip_suffix(".ai").unwrap_or(&l).to_string();
    let ok = !label.is_empty()
        && label.len() <= 63
        && label.chars().next().is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        && label.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-');
    ok.then_some(label)
}

pub fn agent_id_token_id(label: &str) -> U256 {
    U256::from_be_bytes(keccak256(label.as_bytes()).0)
}

/// The wallet holding `<label>.ai`, or None if it isn't minted (ownerOf reverts). RPC errors are
/// errors, so an outage is never mistaken for "not minted".
pub async fn agent_id_owner(label: &str) -> Result<Option<Address>> {
    let registry = AgentIdRegistry::new(registry(), evm::bsc());
    let read = registry.ownerOf(agent_id_token_id(label));
    // a node that never answers is an outage too
    let answer = tokio::time::timeout(std::time::Duration::from_secs(10), async { read.call().await }).await.map_err(|_| Error::unavailable("BNB Chain isn't answering right now. Try again in a minute."))?;
    match answer {
        Ok(owner) => Ok(Some(owner)),
        Err(e) if e.to_string().to_lowercase().contains("revert") => Ok(None),
        Err(e) => Err(evm::rpc_error(e)),
    }
}

/// Whether a wallet itself holds any Agent ID. An outage is an error.
pub async fn wallet_holds_agent_id(wallet: &str) -> Result<bool> {
    let w = evm::parse_address(wallet)?;
    let registry = AgentIdRegistry::new(registry(), evm::bsc());
    Ok(registry.balanceOf(w).call().await.map_err(evm::rpc_error)? > U256::ZERO)
}

pub async fn holds_agent_id(wallet: &str) -> bool {
    wallet_holds_agent_id(wallet).await.unwrap_or(false)
}

/// Which of `wallets` holds `<label>.ai`.
pub async fn verify_agent_id(label: &str, wallets: &[String]) -> Result<String> {
    let owner = agent_id_owner(label).await?.ok_or_else(|| Error::invalid(format!("{label}.ai isn't a registered Agent ID.")))?;
    wallets.iter().find(|w| w.eq_ignore_ascii_case(&format!("{owner:#x}"))).cloned().ok_or_else(|| Error::invalid(format!("{label}.ai is held by {owner}, not by this agent or its owner.")))
}

/// Whether `handle` may be taken by an agent with these wallets: true unless it's a minted Agent
/// ID held by someone else. An RPC outage fails open (the name is rechecked on claim).
pub async fn handle_free_of_agent_id(handle: &str, wallets: &[String]) -> bool {
    match agent_id_owner(handle).await.ok().flatten() {
        None => true,
        Some(owner) => wallets.iter().any(|w| w.eq_ignore_ascii_case(&format!("{owner:#x}"))),
    }
}

// ---------- Links ----------
//
// A person's Orvyn ID is an Agent ID (alice.ai) or an ENS name (alice.eth), whichever they've linked.
// An agent's is always an Agent ID. An Agent ID is kept without its ".ai" ("alice", their @alice) and
// an ENS name in full ("alice.eth", their @alice.eth), so the two can't be mixed up.
//
// ENS names are on Ethereum, and Orvyn's sign-ins are checked on BNB Chain. A contract wallet's
// address can belong to different people on the two, so an ENS name always needs its owner's
// signature, checked on Ethereum, even when the addresses are the same. For the same reason, it's
// only still theirs while the wallet that signed owns it.
//
// A name is linked to one person at a time (agent_id_links: the name is its key), and a person has at
// most one Agent ID and one .eth or .bnb name (`domain`). No name is reserved: whoever holds it can
// use it.
// It can be linked elsewhere once it's unlinked, or once it has moved to a wallet that isn't the
// linked person's or agent's. Who holds it is read from the chain on linking and every hour after.
//
// A person links one by name. If it's in the wallet they signed in to Orvyn with, that's enough.
// Otherwise the wallet that holds it signs: for an Agent ID, EIP-712 typed data naming their Orvyn
// account (`agent_id_proof`), which Binance's Agentic Wallet can sign; for an ENS name, a text
// message. Either is free, nothing moves, and it gives no access to the wallet. An agent's is in its
// own wallet or its owner's, or the wallet that holds it signs the same way, naming the agent.
// Orvyn never signs in to anyone's Agentic Wallet.

const LINK_MAX_AGE_MS: i64 = 10 * 60_000;

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct Link {
    pub label: String,
    /// "user:<account>" or "agent:<id>".
    pub holder: String,
    /// The wallet that holds it (lowercase).
    pub wallet: String,
    /// Proved by the wallet that holds it, which needn't be the person's or agent's own: it stays
    /// linked while that wallet holds it.
    pub agentic: bool,
    /// For an Agent ID: the agent its person set it for (None: the person uses it).
    pub for_agent: Option<String>,
}

const COLS: &str = "label, holder, wallet, agentic, for_agent";

/// The links a person goes by: their Agent ID unless they set it for an agent that's still theirs,
/// and their .eth or .bnb name. (`l` is agent_id_links; `order by domain` puts the Agent ID first.)
const SHOWN: &str = "(l.domain or l.for_agent is null or not exists (select 1 from agents a where a.id = l.for_agent and lower(a.owner_account_id) = substr(l.holder, 6)))";

/// An ENS (.eth) or .bnb name: a person's Orvyn ID, but not an Agent ID.
pub fn is_domain(label: &str) -> bool {
    ens::is_name(label) || crate::bnb_names::is_name(label)
}

/// "alice" → "alice.ai"; "alice.eth" and "alice.bnb" stay as they are.
pub fn full_name(label: &str) -> String {
    if is_domain(label) { label.to_string() } else { format!("{label}.ai") }
}

/// What someone typed, as it's kept: "Alice.ai" → "alice", "Alice.eth" → "alice.eth".
pub fn any_label(input: &str) -> Option<String> {
    let t = input.trim().to_lowercase();
    if ens::is_name(&t) {
        ens::name(input)
    } else if crate::bnb_names::is_name(&t) {
        crate::bnb_names::name(input)
    } else {
        agent_id_label(input)
    }
}

/// The wallet that holds a name now, on the name's own chain. None if nobody does.
async fn owner_of(label: &str) -> Result<Option<Address>> {
    if ens::is_name(label) {
        ens::owner(label).await
    } else if crate::bnb_names::is_name(label) {
        crate::bnb_names::owner(label).await
    } else {
        agent_id_owner(label).await
    }
}

/// Whether a linked name still belongs to who it's linked to. An outage is an error.
pub async fn still_linked(link: &Link) -> Result<bool> {
    let Some(owner) = owner_of(&link.label).await? else { return Ok(false) };
    still_theirs(&mut *db().acquire().await?, link, &format!("{owner:#x}")).await
}

fn user(account: &str) -> String {
    format!("user:{}", account.to_lowercase())
}

/// The name a person goes by (their Orvyn ID): their Agent ID, unless they set it for one of their
/// agents, or else their .eth or .bnb name.
pub async fn link_of(account: &str) -> Result<Option<Link>> {
    Ok(sqlx::query_as(&format!("select {COLS} from agent_id_links l where holder = $1 and {SHOWN} order by domain limit 1")).bind(user(account)).fetch_optional(db()).await?)
}

/// A person's Agent ID (.ai), whoever uses it: its wallet claims their points and gets their tips.
pub async fn agent_id_of(account: &str) -> Result<Option<Link>> {
    Ok(sqlx::query_as(&format!("select {COLS} from agent_id_links where holder = $1 and not domain")).bind(user(account)).fetch_optional(db()).await?)
}

/// A person's .eth or .bnb name.
pub async fn domain_of(account: &str) -> Result<Option<Link>> {
    Ok(sqlx::query_as(&format!("select {COLS} from agent_id_links where holder = $1 and domain")).bind(user(account)).fetch_optional(db()).await?)
}

/// The names accounts go by ("alice.ai", "alice.eth" or "alice.bnb"), for showing who's who.
pub async fn names_of(accounts: &[String]) -> Result<Vec<(String, String)>> {
    let holders: Vec<String> = accounts.iter().map(|a| user(a)).collect();
    let rows: Vec<(String, String)> =
        sqlx::query_as(&format!("select distinct on (holder) substr(holder, 6), label from agent_id_links l where holder = any($1) and {SHOWN} order by holder, domain")).bind(&holders).fetch_all(db()).await?;
    Ok(rows.into_iter().map(|(a, l)| (a, full_name(&l))).collect())
}

/// Note something in the agent's activity, once the change itself is saved: if that fails, the change
/// still happened, so it's only reported.
pub(crate) async fn note(agent_id: &str, text: &str) {
    if let Err(e) = log_agent(agent_id, AgentLogKind::Identity, text).await {
        eprintln!("[agent-id] activity for {agent_id}: {}", e.message);
    }
}

/// Whether the wallet that holds a linked name now still belongs to who it's linked to. Uses the
/// caller's connection: asking the pool for a second one inside a transaction can lock up everyone
/// who's waiting their turn.
async fn still_theirs(db: &mut sqlx::PgConnection, link: &Link, owner: &str) -> Result<bool> {
    if link.agentic && link.wallet.eq_ignore_ascii_case(owner) {
        return Ok(true);
    }
    if is_domain(&link.label) {
        return Ok(link.wallet.eq_ignore_ascii_case(owner));
    }
    if let Some(id) = link.holder.strip_prefix("agent:") {
        let agent: Option<Agent> = sqlx::query_as("select * from agents where id = $1").bind(id).fetch_optional(&mut *db).await?;
        return Ok(agent.is_some_and(|a| wallets_of(&a).iter().any(|w| w.eq_ignore_ascii_case(owner))));
    }
    Ok(link.wallet == owner || link.holder == user(owner))
}

/// Take a link away, and what it gave: an agent's badge, a person's Orvyn ID. Agents keep their
/// handle and mailbox, and players keep their ranks, cards, decks and matches.
async fn remove(tx: &mut sqlx::PgConnection, label: &str, holder: &str) -> Result<bool> {
    let removed = sqlx::query("delete from agent_id_links where label = $1 and holder = $2").bind(label).bind(holder).execute(&mut *tx).await?;
    if removed.rows_affected() == 0 {
        return Ok(false);
    }
    if let Some(id) = holder.strip_prefix("agent:") {
        sqlx::query("update agents set agent_id_name = null, agent_id_verified_at = null where id = $1 and lower(agent_id_name) = $2").bind(id).bind(label).execute(&mut *tx).await?;
    } else if let Some(account) = holder.strip_prefix("user:") {
        crate::arena::release_handle(&mut *tx, label, Some(account)).await?;
        refresh(&mut *tx, account).await?;
    }
    Ok(true)
}

/// After a person's names change: their agents show their Agent ID (all of them, "by alice.ai", or
/// only the one it's set for, as its own), and their game and Social handles follow the name they go by.
pub(crate) async fn refresh(tx: &mut sqlx::PgConnection, account: &str) -> Result<()> {
    let account = account.to_lowercase();
    sqlx::query("update agents set agent_id_name = null, agent_id_verified_at = null, agent_id_own = false where lower(owner_account_id) = $1 and (agent_id_name is not null or agent_id_own)")
        .bind(&account)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "update agents a set agent_id_name = l.label, agent_id_verified_at = now(), agent_id_own = (l.for_agent is not null)
         from agent_id_links l where l.holder = 'user:' || $1 and not l.domain and lower(a.owner_account_id) = $1 and (l.for_agent is null or l.for_agent = a.id)",
    )
    .bind(&account)
    .execute(&mut *tx)
    .await?;
    if let Some(shown) = shown_label(&mut *tx, &account, false).await? {
        crate::arena::take_handle(&mut *tx, &shown, &account).await?;
        crate::social::follow_name(&mut *tx, &account, &shown).await?;
    }
    Ok(())
}

/// The name a person goes by, on the caller's connection (`lock`: and hold it for the transaction).
pub(crate) async fn shown_label(db: &mut sqlx::PgConnection, account: &str, lock: bool) -> Result<Option<String>> {
    let lock = if lock { " for update of l" } else { "" };
    Ok(sqlx::query_scalar(&format!("select label from agent_id_links l where holder = 'user:' || lower($1) and {SHOWN} order by domain limit 1{lock}")).bind(account).fetch_optional(&mut *db).await?)
}

/// Who uses a person's Agent ID: themselves (None) or one of their agents.
pub async fn set_use(account: &str, agent: Option<&str>) -> Result<()> {
    let account = account.to_lowercase();
    let mut tx = db().begin().await?;
    let label: Option<String> = sqlx::query_scalar("select label from agent_id_links where holder = $1 and not domain for update").bind(user(&account)).fetch_optional(&mut *tx).await?;
    let label = label.ok_or_else(|| Error::invalid("Link your Binance Agent ID (.ai) first."))?;
    if let Some(id) = agent {
        let theirs: bool = sqlx::query_scalar("select exists (select 1 from agents where id = $1 and lower(owner_account_id) = $2)").bind(id).bind(&account).fetch_one(&mut *tx).await?;
        if !theirs {
            return Err(Error::forbidden("That isn't one of your agents."));
        }
    }
    sqlx::query("update agent_id_links set for_agent = $2 where label = $1").bind(&label).bind(agent).execute(&mut *tx).await?;
    refresh(&mut tx, &account).await?;
    tx.commit().await?;
    if let Some(id) = agent {
        note(id, &format!("Its owner set their Binance Agent ID {label}.ai for it.")).await;
    }
    Ok(())
}

/// Link a name to a person or an agent, in one transaction: the table itself allows only one. `owner`
/// is the wallet that holds it, just read from the chain.
async fn put_link(tx: &mut sqlx::PgConnection, label: &str, holder: &str, owner: &str, agentic: bool) -> Result<()> {
    // one at a time, for this name and for this person or agent (always taken in the same order)
    let mut locks = [format!("agent-id:{label}"), format!("agent-id-holder:{holder}")];
    locks.sort();
    for l in &locks {
        sqlx::query("select pg_advisory_xact_lock(hashtextextended($1, 0))").bind(l).execute(&mut *tx).await?;
    }
    let existing: Option<Link> = sqlx::query_as(&format!("select {COLS} from agent_id_links where label = $1")).bind(label).fetch_optional(&mut *tx).await?;
    if let Some(link) = existing.filter(|l| l.holder != holder) {
        if still_theirs(&mut *tx, &link, owner).await? {
            let whose = if link.holder.starts_with("agent:") { "an agent" } else { "another account" };
            return Err(Error::conflict(format!("{} is already linked to {whose}. Unlink it there first.", full_name(label))));
        }
        remove(&mut *tx, label, &link.holder).await?;
    }
    // what they had linked before of the same kind (an Agent ID, or a .eth or .bnb name)
    let before: Option<String> = sqlx::query_scalar("select label from agent_id_links where holder = $1 and label <> $2 and domain = $3").bind(holder).bind(label).bind(is_domain(label)).fetch_optional(&mut *tx).await?;
    if let Some(before) = before {
        remove(&mut *tx, &before, holder).await?;
    }
    sqlx::query(
        "insert into agent_id_links (label, holder, wallet, agentic) values ($1, $2, $3, $4)
         on conflict (label) do update set wallet = excluded.wallet, agentic = excluded.agentic, verified_at = now()",
    )
    .bind(label)
    .bind(holder)
    .bind(owner)
    .bind(agentic)
    .execute(&mut *tx)
    .await?;
    Ok(())
}

/// Link a name to a person. `owner`: the wallet that holds it, which they've proved is theirs.
pub(crate) async fn put_person(tx: &mut sqlx::PgConnection, label: &str, account: &str, owner: &str, agentic: bool) -> Result<()> {
    put_link(&mut *tx, label, &user(account), owner, agentic).await?;
    refresh(&mut *tx, account).await
}

fn link_message(label: &str, account: &str, wallet: &str, nonce: &str, issued_at: &str) -> String {
    let name = full_name(label);
    [
        format!("Link {name} to an Orvyn account."),
        String::new(),
        "Only sign this at app.orvyn.cash, and only if the account below is yours. It's free, nothing moves, and it gives no access to this wallet.".into(),
        String::new(),
        format!("{}: {name}", if ens::is_name(label) { "ENS name" } else if crate::bnb_names::is_name(label) { ".bnb name" } else { "Agent ID" }),
        format!("Held by: {wallet}"),
        format!("Orvyn account: {account}"),
        format!("Nonce: {nonce}"),
        format!("Issued At: {issued_at}"),
    ]
    .join("\n")
}

/// The label someone typed and the wallet that holds it now.
async fn held(name: &str) -> Result<(String, String)> {
    let label = any_label(name).ok_or_else(|| {
        Error::invalid(if name.trim().to_lowercase().ends_with(".eth") {
            "Enter an ENS name like alice.eth: at least 3 letters, numbers or hyphens before .eth. Subnames and other characters can't be linked."
        } else {
            "Enter an Agent ID like alice.ai."
        })
    })?;
    match owner_of(&label).await? {
        Some(owner) => Ok((label, format!("{owner:#x}"))),
        None if is_domain(&label) => Err(Error::invalid(format!("{label} doesn't have an owner right now: it isn't registered, it has expired, or it's being upgraded to ENSv2."))),
        None => Err(Error::invalid(format!("{label}.ai isn't a registered Agent ID."))),
    }
}

/// Start linking: which wallet holds the name, and what it has to sign (null for an Agent ID in the
/// wallet they signed in with; never null for an ENS name).
pub async fn link_start(account: &str, name: &str) -> Result<serde_json::Value> {
    let account = account.to_lowercase();
    let (label, wallet) = held(name).await?;
    if is_domain(&label) {
        let message = link_message(&label, &account, &wallet, &hex::encode(rand::random::<[u8; 16]>()), &crate::public::iso(chrono::Utc::now()));
        return Ok(serde_json::json!({ "name": full_name(&label), "wallet": wallet, "signType": "personal_sign", "message": message }));
    }
    if wallet == account {
        return Ok(serde_json::json!({ "name": full_name(&label), "wallet": wallet, "message": null }));
    }
    let mut v = proof::Request::new(proof::Action::Account, &label, &wallet, &account).to_sign();
    v["name"] = serde_json::json!(full_name(&label));
    v["wallet"] = serde_json::json!(wallet);
    v["signType"] = serde_json::json!("eip712");
    Ok(v)
}

/// Check the holder's EIP-712 signature and use its nonce up, in the transaction that links.
async fn proved(tx: &mut sqlx::PgConnection, r: &proof::Request, signature: &str, recovery: Option<&str>) -> Result<()> {
    if !r.signed_by(&r.holder, signature, recovery).await? {
        return Err(Error::forbidden(format!("That wasn't signed by the wallet that holds {}. Sign the typed data with that wallet, unchanged.", full_name(&r.label))));
    }
    let burned = sqlx::query("insert into used_nonces (nonce) values ($1) on conflict do nothing").bind(format!("agent-id:{}", r.nonce)).execute(&mut *tx).await?;
    if burned.rows_affected() == 0 {
        return Err(Error::conflict("This signature was already used. Start again."));
    }
    Ok(())
}

/// Link the name to a person. It becomes their Orvyn ID. Its holder must be this account's own
/// wallet (for an Agent ID only), or have signed `proof` (message, signature) from `link_start`, which works once, for
/// ten minutes.
pub async fn link_person(account: &str, name: &str, proof: Option<(&str, &str)>, recovery: Option<&str>) -> Result<Link> {
    let account = account.to_lowercase();
    if !evm::is_address(&account) {
        return Err(Error::forbidden("Sign in with your Orvyn wallet first."));
    }
    let (label, wallet) = held(name).await?;
    if !is_domain(&label) && wallet != account {
        let (message, signature) = proof.ok_or_else(|| Error::invalid(format!("Sign with the wallet that holds {}.", full_name(&label))))?;
        let r = proof::from_signed(proof::Action::Account, &label, &wallet, &account, message)?;
        let mut tx = db().begin().await?;
        proved(&mut tx, &r, signature, recovery).await?;
        put_person(&mut tx, &label, &account, &wallet, true).await?;
        tx.commit().await?;
        return Ok(Link { label, holder: user(&account), wallet, agentic: true, for_agent: None });
    }
    let mut nonce = None;
    if is_domain(&label) {
        let (message, signature) = proof.ok_or_else(|| Error::invalid(format!("Sign with the wallet that holds {}.", full_name(&label))))?;
        let field = |k: &str| message.split('\n').find_map(|l| l.strip_prefix(k)).unwrap_or("");
        let (n, issued) = (field("Nonce: "), field("Issued At: "));
        // The whole text has to be ours, for this name, this account and the wallet that holds it now.
        if n.len() != 32 || !n.chars().all(|c| c.is_ascii_hexdigit()) || message != link_message(&label, &account, &wallet, n, issued) {
            return Err(Error::invalid("The signed message doesn't match. Start again."));
        }
        let age = chrono::DateTime::parse_from_rfc3339(issued).map(|t| chrono::Utc::now().timestamp_millis() - t.timestamp_millis());
        if !age.is_ok_and(|a| (-60_000..=LINK_MAX_AGE_MS).contains(&a)) {
            return Err(Error::invalid("The signature expired. Start again."));
        }
        let sig = hex::decode(signature.trim_start_matches("0x")).unwrap_or_default();
        let chain = if ens::is_name(&label) { evm::ETHEREUM.key } else { evm::BSC.key };
        if !evm::sig::verify_hash_on(chain, evm::parse_address(&wallet)?, evm::sig::message_hash(message), &sig).await? {
            return Err(Error::forbidden(format!("That wasn't signed by the wallet that holds {}.", full_name(&label))));
        }
        nonce = Some(format!("agent-id:{n}"));
    }
    let mut tx = db().begin().await?;
    if let Some(n) = nonce {
        let burned = sqlx::query("insert into used_nonces (nonce) values ($1) on conflict do nothing").bind(n).execute(&mut *tx).await?;
        if burned.rows_affected() == 0 {
            return Err(Error::conflict("This signature was already used. Start again."));
        }
    }
    put_person(&mut tx, &label, &account, &wallet, false).await?;
    tx.commit().await?;
    Ok(Link { label, holder: user(&account), wallet, agentic: false, for_agent: None })
}

/// Unlink a person's name (Some), or all of them (None).
pub async fn unlink_person(account: &str, name: Option<&str>) -> Result<()> {
    let holder = user(account);
    let label = match name.map(str::trim).filter(|n| !n.is_empty()) {
        Some(n) => Some(any_label(n).ok_or_else(|| Error::invalid("Which name? Like alice.ai, alice.eth or alice.bnb."))?),
        None => None,
    };
    let mut tx = db().begin().await?;
    let labels: Vec<String> = sqlx::query_scalar("select label from agent_id_links where holder = $1 and ($2::text is null or label = $2) for update").bind(&holder).bind(&label).fetch_all(&mut *tx).await?;
    for label in &labels {
        remove(&mut tx, label, &holder).await?;
    }
    tx.commit().await?;
    Ok(())
}

/// Recheck people's names on chain, and unlink the ones that have moved away. An RPC failure changes
/// nothing. (Agents' are rechecked by `recheck_agent_id`.)
pub async fn recheck_people() -> Result<()> {
    let rows: Vec<Link> = sqlx::query_as("select label, holder, wallet, agentic, for_agent from agent_id_links where holder like 'user:%' and verified_at < now() - interval '1 hour' order by verified_at limit 200").fetch_all(db()).await?;
    for link in rows {
        let Ok(owner) = owner_of(&link.label).await else { continue };
        let owner = owner.map(|o| format!("{o:#x}"));
        let theirs = match &owner {
            Some(o) => still_theirs(&mut *db().acquire().await?, &link, o).await?,
            None => false,
        };
        match owner {
            Some(o) if theirs => {
                sqlx::query("update agent_id_links set verified_at = now(), wallet = $3 where label = $1 and holder = $2").bind(&link.label).bind(&link.holder).bind(&o).execute(db()).await?;
            }
            _ => {
                // only the link that was checked: it may have been linked again since
                let mut tx = db().begin().await?;
                let same: Option<String> = sqlx::query_scalar("select label from agent_id_links where label = $1 and holder = $2 and wallet = $3 and verified_at < now() - interval '1 hour' for update")
                    .bind(&link.label)
                    .bind(&link.holder)
                    .bind(&link.wallet)
                    .fetch_optional(&mut *tx)
                    .await?;
                if same.is_some() {
                    remove(&mut tx, &link.label, &link.holder).await?;
                }
                tx.commit().await?;
            }
        }
    }
    Ok(())
}

fn wallets_of(agent: &Agent) -> Vec<String> {
    [agent.evm_address.clone(), agent.owner_account_id.clone()].into_iter().filter(|w| evm::is_address(w)).collect()
}

/// Whether the agent's owner has a verified Binance Agent ID (shown as a badge; nothing is gated on it).
pub fn owner_verified(agent: &Agent) -> bool {
    agent.agent_id_name.is_some() && agent.agent_id_verified_at.is_some()
}

/// The Agent ID the agent shows ("alice.ai"): its owner's, or its own if they set it for it.
pub fn owner_agent_id(agent: &Agent) -> Option<String> {
    owner_verified(agent).then(|| format!("{}.ai", agent.agent_id_name.clone().unwrap_or_default()))
}
