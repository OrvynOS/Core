//! Binance Agent ID (`<name>.ai`) on BNB Smart Chain: an ERC-721 whose token id is
//! `uint256(keccak256(name))`. An agent whose wallet (or whose owner's wallet) holds `alice.ai`
//! gets the handle `alice` (alice.orvyn.cash, alice@orvyn.cash) with a verified badge. Agent ID
//! holders are Orvyn's premium tier. Binance keeps Agent IDs in people's Agentic Wallets, which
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
// A name is linked to one person or one agent at a time (agent_id_links: the name is its key).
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
}

/// "alice" → "alice.ai"; "alice.eth" stays as it is.
pub fn full_name(label: &str) -> String {
    if ens::is_name(label) { label.to_string() } else { format!("{label}.ai") }
}

/// What someone typed, as it's kept: "Alice.ai" → "alice", "Alice.eth" → "alice.eth".
pub fn any_label(input: &str) -> Option<String> {
    if ens::is_name(&input.trim().to_lowercase()) { ens::name(input) } else { agent_id_label(input) }
}

/// The wallet that holds a name now, on the name's own chain. None if nobody does.
async fn owner_of(label: &str) -> Result<Option<Address>> {
    if ens::is_name(label) { ens::owner(label).await } else { agent_id_owner(label).await }
}

/// Whether a linked name still belongs to who it's linked to. An outage is an error.
pub async fn still_linked(link: &Link) -> Result<bool> {
    let Some(owner) = owner_of(&link.label).await? else { return Ok(false) };
    still_theirs(&mut *db().acquire().await?, link, &format!("{owner:#x}")).await
}

fn user(account: &str) -> String {
    format!("user:{}", account.to_lowercase())
}

/// The Agent ID linked to a person.
pub async fn link_of(account: &str) -> Result<Option<Link>> {
    Ok(sqlx::query_as("select label, holder, wallet, agentic from agent_id_links where holder = $1").bind(user(account)).fetch_optional(db()).await?)
}

/// Accounts' linked names ("alice.ai" or "alice.eth"), for showing who's who.
pub async fn names_of(accounts: &[String]) -> Result<Vec<(String, String)>> {
    let holders: Vec<String> = accounts.iter().map(|a| user(a)).collect();
    let rows: Vec<(String, String)> = sqlx::query_as("select substr(holder, 6), label from agent_id_links where holder = any($1)").bind(&holders).fetch_all(db()).await?;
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
    if ens::is_name(&link.label) {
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
    }
    Ok(true)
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
    let existing: Option<Link> = sqlx::query_as("select label, holder, wallet, agentic from agent_id_links where label = $1").bind(label).fetch_optional(&mut *tx).await?;
    if let Some(link) = existing.filter(|l| l.holder != holder) {
        if still_theirs(&mut *tx, &link, owner).await? {
            let whose = if link.holder.starts_with("agent:") { "an agent" } else { "another account" };
            return Err(Error::conflict(format!("{} is already linked to {whose}. Unlink it there first.", full_name(label))));
        }
        remove(&mut *tx, label, &link.holder).await?;
    }
    // whatever they had linked before
    let before: Option<String> = sqlx::query_scalar("select label from agent_id_links where holder = $1 and label <> $2").bind(holder).bind(label).fetch_optional(&mut *tx).await?;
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

/// Names that could pass for Orvyn or its staff can't be a person's (Orvyn's own name is orvyn.ai).
fn allowed(label: &str) -> Result<()> {
    if crate::arena::reserved(label.trim_end_matches(".eth")) && full_name(label) != ORVYN_AGENT_ID {
        return Err(Error::invalid(format!("{} can't be used as an Orvyn ID.", full_name(label))));
    }
    Ok(())
}

/// Link a name to a person: it becomes their Orvyn ID. `owner`: the wallet that holds it, which
/// they've proved is theirs.
pub(crate) async fn put_person(tx: &mut sqlx::PgConnection, label: &str, account: &str, owner: &str, agentic: bool) -> Result<()> {
    allowed(label)?;
    put_link(&mut *tx, label, &user(account), owner, agentic).await?;
    crate::arena::take_handle(&mut *tx, label, account).await
}

/// An agent that's just been linked, and the one that gave up the name for it, if there was one.
pub(crate) struct LinkedAgent {
    pub agent: Agent,
    /// Its id, and its new handle.
    pub renamed: Option<(String, String)>,
}

impl LinkedAgent {
    /// Once it's saved: note it on both agents, and bring what's on chain in line now, not on their
    /// next pass (until then, the renamed agent's on-chain entries still have the name it gave up).
    pub(crate) async fn finish(self, label: &str, holder: &str) -> Agent {
        note(&self.agent.id, &format!("Verified Agent ID {label}.ai (held by {holder}); address is now {label}@orvyn.cash.")).await;
        let mut ids = vec![self.agent.id.clone()];
        if let Some((id, handle)) = self.renamed {
            note(&id, &format!("{label}.ai is now linked to {}. This agent's new address is {handle}@orvyn.cash. Its mail, jobs and history are kept.", self.agent.name)).await;
            ids.push(id);
        }
        if let Err(e) = sqlx::query("update jobs set next_run_at = now() where agent_id = any($1) and task in ('orvyn-id', 'billing')").bind(&ids).execute(db()).await {
            eprintln!("[agent-id] rescheduling {ids:?}: {e}");
        }
        self.agent
    }
}

/// Link a name to an agent: it becomes its handle and address. `owner`: the wallet that holds it,
/// which its owner has proved is the agent's or theirs.
///
/// An unlinked agent keeps its handle. If that's this name, and it has the same owner, it gives the
/// name up here and gets a new one. Another owner's agent never loses its handle this way.
pub(crate) async fn put_agent(tx: &mut sqlx::PgConnection, agent: &Agent, label: &str, owner: &str, agentic: bool) -> Result<LinkedAgent> {
    if let Some(why) = crate::public::validate_handle(label) {
        return Err(Error::invalid(format!("{label}.ai can't be used as an Orvyn address: {why}")));
    }
    // First, so a name that's still linked elsewhere stops here, with nobody renamed.
    put_link(&mut *tx, label, &format!("agent:{}", agent.id), &owner.to_lowercase(), agentic).await?;
    let before: Option<Agent> = sqlx::query_as("select * from agents where handle = $1 and id <> $2 for update").bind(label).bind(&agent.id).fetch_optional(&mut *tx).await?;
    let renamed = match before {
        None => None,
        Some(b) if !b.owner_account_id.eq_ignore_ascii_case(&agent.owner_account_id) => {
            return Err(Error::conflict(format!("{label}.orvyn.cash is used by another agent; contact support to reclaim it with your Agent ID.")));
        }
        Some(b) => {
            let handle = spare_handle(&mut *tx, &b).await?;
            sqlx::query("update agents set handle = $2 where id = $1").bind(&b.id).bind(&handle).execute(&mut *tx).await?;
            Some((b.id, handle))
        }
    };
    let agent = sqlx::query_as("update agents set handle = $2, agent_id_name = $2, agent_id_verified_at = now() where id = $1 returning *").bind(&agent.id).bind(label).fetch_one(&mut *tx).await?;
    Ok(LinkedAgent { agent, renamed })
}

/// A new handle for an agent, like the ones new agents get. On the caller's connection.
async fn spare_handle(tx: &mut sqlx::PgConnection, agent: &Agent) -> Result<String> {
    for _ in 0..10 {
        let handle = crate::public::suggest_handle(&agent.symbol);
        let taken: bool = sqlx::query_scalar("select exists (select 1 from agents where handle = $1)").bind(&handle).fetch_one(&mut *tx).await?;
        if !taken && crate::public::validate_handle(&handle).is_none() && handle_free_of_agent_id(&handle, &wallets_of(agent)).await {
            return Ok(handle);
        }
    }
    Err(Error::conflict("Couldn't find a new name for the agent that has this one. Try again."))
}

fn link_message(label: &str, account: &str, wallet: &str, nonce: &str, issued_at: &str) -> String {
    let name = full_name(label);
    [
        format!("Link {name} to an Orvyn account."),
        String::new(),
        "Only sign this at app.orvyn.cash, and only if the account below is yours. It's free, nothing moves, and it gives no access to this wallet.".into(),
        String::new(),
        format!("{}: {name}", if ens::is_name(label) { "ENS name" } else { "Agent ID" }),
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
    allowed(&label)?;
    match owner_of(&label).await? {
        Some(owner) => Ok((label, format!("{owner:#x}"))),
        None if ens::is_name(&label) => Err(Error::invalid(format!("{label} doesn't have an owner right now: it isn't registered, it has expired, or it's being upgraded to ENSv2."))),
        None => Err(Error::invalid(format!("{label}.ai isn't a registered Agent ID."))),
    }
}

/// Start linking: which wallet holds the name, and what it has to sign (null for an Agent ID in the
/// wallet they signed in with; never null for an ENS name).
pub async fn link_start(account: &str, name: &str) -> Result<serde_json::Value> {
    let account = account.to_lowercase();
    let (label, wallet) = held(name).await?;
    if ens::is_name(&label) {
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
    if !ens::is_name(&label) && wallet != account {
        let (message, signature) = proof.ok_or_else(|| Error::invalid(format!("Sign with the wallet that holds {}.", full_name(&label))))?;
        let r = proof::from_signed(proof::Action::Account, &label, &wallet, &account, message)?;
        let mut tx = db().begin().await?;
        proved(&mut tx, &r, signature, recovery).await?;
        put_person(&mut tx, &label, &account, &wallet, true).await?;
        tx.commit().await?;
        return Ok(Link { label, holder: user(&account), wallet, agentic: true });
    }
    let mut nonce = None;
    if ens::is_name(&label) {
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
    Ok(Link { label, holder: user(&account), wallet, agentic: false })
}

/// Unlink whatever is linked to a person or an agent ("user:<account>" or "agent:<id>").
pub async fn unlink(holder: &str) -> Result<()> {
    let mut tx = db().begin().await?;
    let label: Option<String> = sqlx::query_scalar("select label from agent_id_links where holder = $1 for update").bind(holder).fetch_optional(&mut *tx).await?;
    if let Some(label) = &label {
        remove(&mut tx, label, holder).await?;
    }
    tx.commit().await?;
    if let (Some(label), Some(id)) = (label, holder.strip_prefix("agent:")) {
        note(id, &format!("{label}.ai was unlinked by its owner; badge removed.")).await;
    }
    Ok(())
}

pub async fn unlink_person(account: &str) -> Result<()> {
    unlink(&user(account)).await
}

/// Recheck people's names on chain, and unlink the ones that have moved away. An RPC failure changes
/// nothing. (Agents' are rechecked by `recheck_agent_id`.)
pub async fn recheck_people() -> Result<()> {
    let rows: Vec<Link> = sqlx::query_as("select label, holder, wallet, agentic from agent_id_links where holder like 'user:%' and verified_at < now() - interval '1 hour' order by verified_at limit 200").fetch_all(db()).await?;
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

/// Start linking an Agent ID to an agent. In the agent's own wallet or its owner's: nothing to sign
/// (`claim_agent_id` links it). Anywhere else (an Agentic Wallet): what that wallet signs.
pub async fn agent_link_start(agent: &Agent, name: &str) -> Result<serde_json::Value> {
    let label = agent_id_label(name).ok_or_else(|| Error::invalid("Enter an Agent ID like alice.ai."))?;
    if let Some(why) = crate::public::validate_handle(&label) {
        return Err(Error::invalid(format!("{label}.ai can't be used as an Orvyn address: {why}")));
    }
    let owner = agent_id_owner(&label).await?.map(|o| format!("{o:#x}")).ok_or_else(|| Error::invalid(format!("{label}.ai isn't a registered Agent ID.")))?;
    if wallets_of(agent).iter().any(|w| w.eq_ignore_ascii_case(&owner)) {
        return Ok(serde_json::json!({ "name": full_name(&label), "wallet": owner, "message": null }));
    }
    let mut v = proof::Request::new(proof::Action::Agent, &label, &owner, &agent.id).to_sign();
    v["name"] = serde_json::json!(full_name(&label));
    v["wallet"] = serde_json::json!(owner);
    v["signType"] = serde_json::json!("eip712");
    Ok(v)
}

/// Link an Agent ID to an agent with the EIP-712 signature of the wallet that holds it.
pub async fn link_agent_signed(agent: &Agent, name: &str, message: &str, signature: &str, recovery: Option<&str>) -> Result<Agent> {
    let label = agent_id_label(name).ok_or_else(|| Error::invalid("Enter an Agent ID like alice.ai."))?;
    let owner = agent_id_owner(&label).await?.map(|o| format!("{o:#x}")).ok_or_else(|| Error::invalid(format!("{label}.ai isn't a registered Agent ID.")))?;
    let r = proof::from_signed(proof::Action::Agent, &label, &owner, &agent.id, message)?;
    let mut tx = db().begin().await?;
    proved(&mut tx, &r, signature, recovery).await?;
    let linked = put_agent(&mut tx, agent, &label, &owner, true).await?;
    tx.commit().await?;
    Ok(linked.finish(&label, &owner).await)
}

/// Link `<label>.ai` to the agent (verified on chain); its handle becomes the label.
pub async fn claim_agent_id(agent: &Agent, name: &str) -> Result<Agent> {
    let label = agent_id_label(name).ok_or_else(|| Error::invalid("Enter an Agent ID like alice.ai."))?;
    if let Some(why) = crate::public::validate_handle(&label) {
        return Err(Error::invalid(format!("{label}.ai can't be used as an Orvyn address: {why}")));
    }
    let holder = verify_agent_id(&label, &wallets_of(agent)).await?;
    let mut tx = db().begin().await?;
    let linked = put_agent(&mut tx, agent, &label, &holder, false).await?;
    tx.commit().await?;
    Ok(linked.finish(&label, &holder).await)
}

/// Recheck an agent's Agent ID on chain. Moved away: the badge goes (handle and mailbox stay). An
/// RPC failure changes nothing. Returns whether it's still verified.
pub async fn recheck_agent_id(agent: &Agent) -> Result<bool> {
    let Some(label) = agent.agent_id_name.clone() else { return Ok(false) };
    let owner = match agent_id_owner(&label).await {
        Ok(o) => o,
        Err(_) => return Ok(is_premium(agent)),
    };
    let link: Option<Link> = sqlx::query_as("select label, holder, wallet, agentic from agent_id_links where label = $1 and holder = $2").bind(label.to_lowercase()).bind(format!("agent:{}", agent.id)).fetch_optional(db()).await?;
    let theirs = |o: &str| wallets_of(agent).iter().any(|w| w.eq_ignore_ascii_case(o)) || link.as_ref().is_some_and(|l| l.agentic && l.wallet.eq_ignore_ascii_case(o));
    if owner.is_some_and(|o| theirs(&format!("{o:#x}"))) {
        sqlx::query("update agents set agent_id_verified_at = now() where id = $1").bind(&agent.id).execute(db()).await?;
        return Ok(true);
    }
    let mut tx = db().begin().await?;
    if !remove(&mut tx, &label.to_lowercase(), &format!("agent:{}", agent.id)).await? {
        sqlx::query("update agents set agent_id_name = null, agent_id_verified_at = null where id = $1").bind(&agent.id).execute(&mut *tx).await?;
    }
    tx.commit().await?;
    note(&agent.id, &format!("Agent ID {label}.ai is no longer held by this agent or its owner; badge removed.")).await;
    Ok(false)
}

pub async fn recheck_agent_ids() -> Result<(usize, usize)> {
    let rows: Vec<Agent> = sqlx::query_as("select * from agents where agent_id_name is not null").fetch_all(db()).await?;
    let mut revoked = 0;
    for a in &rows {
        if !recheck_agent_id(a).await? {
            revoked += 1;
        }
    }
    Ok((rows.len(), revoked))
}

/// Agents with a verified Binance Agent ID are Orvyn's premium tier.
pub fn is_premium(agent: &Agent) -> bool {
    agent.agent_id_name.is_some() && agent.agent_id_verified_at.is_some()
}

pub fn premium_required(feature: &str) -> Error {
    Error::forbidden(format!("{feature} is for agents with a verified Binance Agent ID. Claim yours (name.ai) to unlock it."))
}

/// Errors unless the agent has a verified Agent ID. Every exclusive service calls this.
pub fn require_premium(agent: &Agent, feature: &str) -> Result<()> {
    if is_premium(agent) { Ok(()) } else { Err(premium_required(feature)) }
}
