//! "Sign in to Agentic Wallet": how a person, or one of their agents, links a Binance Agent ID. The
//! Agent ID belongs to the person's Binance Agentic Wallet, which can't sign a message for Orvyn. So
//! they scan Binance's own QR code in the Binance App, and Orvyn reads two things, through Binance's
//! `baw` CLI: the Agent ID (`baw wallet agent-id`) and the wallet's addresses.
//!
//! - It's only a visit. The session is kept in memory, never in the database, and Orvyn signs out
//!   as soon as it has read them, whether or not that worked. It sends no orders, transfers or
//!   signatures. Binance doesn't say whether signing in affects other agents signed in to the same
//!   wallet, so people are told to check.
//! - Binance says whose Agent ID it is, but the chain decides: a wallet of the one that signed in has
//!   to hold it now. Then `agentid` links it, to one person or agent at a time.
//! - Each person or agent has one sign-in at a time. A new one, or cancelling, ends the last, which
//!   can't link anything after that (it's checked in the transaction that links).
//! - An agent that's already signed in to an Agentic Wallet (its plugin) uses that, with no QR code.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use tokio::sync::{oneshot, OwnedSemaphorePermit, Semaphore};

use crate::agentic_wallet::{self as baw, Answer, Visit};
use crate::agentid;
use crate::db::{db, Agent};
use crate::error::{Error, Result};
use crate::evm;

const CALL_TIMEOUT: Duration = Duration::from_secs(60);
/// `baw auth verify` waits up to 5 minutes.
const VERIFY_TIMEOUT: Duration = Duration::from_secs(330);
/// Each one waiting is a running `baw` (a Node process), so there's a limit.
const MOST_WAITING: usize = 15;

static WAITING: LazyLock<Arc<Semaphore>> = LazyLock::new(|| Arc::new(Semaphore::new(MOST_WAITING)));
/// By person or agent: the attempt that's waiting. Dropping its sender ends the wait.
static CANCEL: LazyLock<Mutex<HashMap<String, (String, oneshot::Sender<()>)>>> = LazyLock::new(Default::default);

/// Who it's for.
#[derive(Clone)]
struct Who {
    account: String,
    agent: Option<String>,
}

impl Who {
    fn new(account: &str, agent: Option<&Agent>) -> Result<Self> {
        let account = account.to_lowercase();
        if agent.is_some_and(|a| a.owner_account_id.to_lowercase() != account) {
            return Err(Error::forbidden("Only the agent's owner can do this."));
        }
        Ok(Self { account, agent: agent.map(|a| a.id.clone()) })
    }
    fn holder(&self) -> String {
        match &self.agent {
            Some(id) => format!("agent:{id}"),
            None => format!("user:{}", self.account),
        }
    }
}

/// What the wallet that signed in says.
struct Found {
    label: String,
    wallets: Vec<String>,
}

fn found(id: &Value, addresses: &Value) -> Result<Found> {
    if id["claimed"] != true {
        return Err(Error::invalid("This Agentic Wallet doesn't have an Agent ID yet. Claim one in the Binance App, then try again. A new one can take a minute to show up."));
    }
    let label = id["agentId"].as_str().and_then(agentid::agent_id_label).ok_or_else(|| Error::unavailable("Binance didn't say what the Agent ID is. Try again in a moment."))?;
    let list = baw::address_list(addresses);
    let wallets: Vec<String> = list.as_array().into_iter().flatten().filter_map(|a| a["address"].as_str()).filter(|a| evm::is_address(a)).map(str::to_lowercase).collect();
    if wallets.is_empty() {
        return Err(Error::unavailable("Binance didn't share the wallet's address. Try again in a moment."));
    }
    Ok(Found { label, wallets })
}

fn readable(answer: Answer) -> Result<Value> {
    match answer {
        Answer::Ok(v) => Ok(v),
        Answer::Failed { name, .. } if name == "AUTH_REJECTED" || name == "QR_CODE_EXPIRED" || name == "POLLING_TIMEOUT" => Err(Error::invalid("The sign-in wasn't confirmed, or the code expired. Start again.")),
        Answer::Failed { message, .. } => Err(Error::unavailable(format!("Binance couldn't finish the sign-in: {message}"))),
    }
}

async fn read(visit: &mut Visit) -> Result<Found> {
    let id = readable(visit.run(&["wallet", "agent-id"], CALL_TIMEOUT).await?)?;
    let addresses = readable(visit.run(&["wallet", "address"], CALL_TIMEOUT).await?)?;
    found(&id, &addresses)
}

/// Link what was found, if the chain agrees and (for a QR code) this attempt is still the one waiting.
async fn link(who: &Who, attempt: Option<&str>, f: Found) -> Result<()> {
    let owner = agentid::agent_id_owner(&f.label).await?.map(|o| format!("{o:#x}"));
    let owner = owner.filter(|o| f.wallets.contains(o)).ok_or_else(|| Error::invalid(format!("BNB Chain doesn't show {}.ai in this Agentic Wallet. If you've just claimed it, try again in a minute.", f.label)))?;
    let mut tx = db().begin().await?;
    if let Some(attempt) = attempt {
        let still = sqlx::query("update agent_id_signins set status = 'linked', url = null, pairing_code = null, error = null, updated_at = now() where holder = $1 and attempt = $2 and status = 'pending'")
            .bind(who.holder())
            .bind(attempt)
            .execute(&mut *tx)
            .await?;
        if still.rows_affected() == 0 {
            return Err(Error::conflict("This sign-in was cancelled."));
        }
    }
    let linked = match &who.agent {
        None => {
            agentid::put_person(&mut tx, &f.label, &who.account, &owner, true).await?;
            None
        }
        Some(id) => {
            let agent: Agent = sqlx::query_as("select * from agents where id = $1").bind(id).fetch_one(&mut *tx).await?;
            Some(agentid::put_agent(&mut tx, &agent, &f.label, &owner, true).await?)
        }
    };
    tx.commit().await?;
    if let Some(linked) = linked {
        linked.finish(&f.label, &owner).await;
    }
    Ok(())
}

/// Start a sign-in: Binance's QR code and pairing code. An agent that's already signed in to its
/// Agentic Wallet is linked straight away.
pub async fn start(account: &str, agent: Option<&Agent>) -> Result<Value> {
    let who = Who::new(account, agent)?;
    let holder = who.holder();
    // pressed twice, or the page was reloaded: the same code, while it has time left
    let waiting = CANCEL.lock().unwrap().contains_key(&holder);
    let current: Option<DateTime<Utc>> = sqlx::query_scalar("select expires_at from agent_id_signins where holder = $1 and status = 'pending'").bind(&holder).fetch_optional(db()).await?;
    if waiting && current.is_some_and(|t| t > Utc::now() + chrono::Duration::seconds(45)) {
        return view(account, agent).await;
    }
    cancel(account, agent).await?;
    if let Some(agent) = agent {
        let signed_in = async || Ok::<_, Error>(baw::session(&agent.id).await?.is_some_and(|s| s.status == "connected"));
        if signed_in().await? {
            let read = async {
                let id = baw::call(&agent.id, &["wallet", "agent-id"]).await?;
                Ok::<_, String>((id, baw::call(&agent.id, &["wallet", "address"]).await?))
            };
            match read.await {
                Ok((id, addresses)) => {
                    link(&who, None, found(&id, &addresses)?).await?;
                    return Ok(json!({ "status": "linked" }));
                }
                // signed out since: use a QR code
                Err(_) if !signed_in().await? => {}
                Err(e) => return Err(Error::unavailable(format!("Couldn't read the agent's Agentic Wallet: {e}"))),
            }
        }
    }

    let permit = WAITING.clone().try_acquire_owned().map_err(|_| Error::unavailable("A lot of people are signing in right now. Try again in a minute."))?;
    let mut visit = Visit::new();
    let data = readable(visit.run(&["auth", "signin"], CALL_TIMEOUT).await?)?;
    // Binance's link, exactly as it gave it: it's what its own QR code holds.
    let (Some(qr), Some(url), Some(pairing)) = (data["qrCodeId"].as_str(), data["urlForWeb"].as_str().filter(|u| u.starts_with("https://")), data["pairingCode"].as_str()) else {
        return Err(Error::unavailable("Binance didn't send a QR code. Try again in a moment."));
    };
    let expires = baw::ms_time(&data["expireAt"]).unwrap_or_else(|| Utc::now() + chrono::Duration::minutes(5));
    let attempt = hex::encode(rand::random::<[u8; 16]>());
    let (stop, stopped) = oneshot::channel();
    CANCEL.lock().unwrap().insert(holder.clone(), (attempt.clone(), stop));
    sqlx::query(
        "insert into agent_id_signins (holder, attempt, status, url, pairing_code, expires_at) values ($1, $2, 'pending', $3, $4, $5)
         on conflict (holder) do update set attempt = excluded.attempt, status = 'pending', url = excluded.url, pairing_code = excluded.pairing_code, expires_at = excluded.expires_at, error = null, updated_at = now()",
    )
    .bind(&holder)
    .bind(&attempt)
    .bind(url)
    .bind(pairing)
    .bind(expires)
    .execute(db())
    .await?;
    tokio::spawn(wait(who, attempt, qr.to_string(), visit, stopped, permit));
    view(account, agent).await
}

/// Wait for the confirmation in the Binance App, read the wallet, sign out, then link.
async fn wait(who: Who, attempt: String, qr: String, mut visit: Visit, stopped: oneshot::Receiver<()>, _permit: OwnedSemaphorePermit) {
    let confirmed = {
        let args = ["auth", "verify", "--qrCodeId", &qr];
        let verify = visit.run(&args, VERIFY_TIMEOUT);
        // A confirmation that's already in comes first, so it's always signed out below. Otherwise
        // `baw` is stopped before it has a session, and the only keys that could get one go with it.
        tokio::select! {
            biased;
            a = verify => Some(a),
            _ = stopped => None,
        }
    };
    let Some(answer) = confirmed else { return };
    let read = async {
        if readable(answer?)?["status"] != "SUCCESS" {
            return Err(Error::invalid("Binance didn't confirm the sign-in. Start again."));
        }
        read(&mut visit).await
    }
    .await;
    // Whatever happened, the visit is over. Try twice: it's the only way to end it from here.
    for _ in 0..2 {
        if visit.signed_out() || matches!(visit.run(&["auth", "signout"], CALL_TIMEOUT).await, Ok(Answer::Ok(_))) {
            break;
        }
    }
    drop(visit);
    let outcome = match read {
        Ok(f) => link(&who, Some(&attempt), f).await,
        Err(e) => Err(e),
    };
    let holder = who.holder();
    if let Err(e) = outcome {
        let text = if e.kind == crate::error::Kind::Internal {
            eprintln!("[agent-id] sign-in for {holder}: {}", e.message);
            "Something went wrong while linking. Start again.".to_string()
        } else {
            e.message
        };
        let _ = sqlx::query("update agent_id_signins set status = 'failed', error = $3, url = null, pairing_code = null, updated_at = now() where holder = $1 and attempt = $2 and status = 'pending'")
            .bind(&holder)
            .bind(&attempt)
            .bind(&text)
            .execute(db())
            .await;
    }
    let mut waiting = CANCEL.lock().unwrap();
    if waiting.get(&holder).is_some_and(|(a, _)| *a == attempt) {
        waiting.remove(&holder);
    }
}

/// Where the last sign-in got to. `status`: none, pending, linked or failed.
pub async fn view(account: &str, agent: Option<&Agent>) -> Result<Value> {
    type Row = (String, Option<String>, Option<String>, DateTime<Utc>, Option<String>);
    let row: Option<Row> = sqlx::query_as("select status, url, pairing_code, expires_at, error from agent_id_signins where holder = $1").bind(Who::new(account, agent)?.holder()).fetch_optional(db()).await?;
    Ok(match row {
        None => json!({ "status": "none" }),
        // nobody is waiting on it any more: it ran out, or the server restarted meanwhile
        Some((s, _, _, expires, _)) if s == "pending" && expires + chrono::Duration::seconds(60) < Utc::now() => json!({ "status": "failed", "error": "The code expired. Start again." }),
        Some((s, url, pairing, expires, _)) if s == "pending" => json!({ "status": s, "url": url, "pairingCode": pairing, "expiresAt": crate::public::iso(expires) }),
        Some((s, _, _, _, error)) => json!({ "status": s, "error": error }),
    })
}

/// Stop waiting. Nothing can be linked by that sign-in after this.
pub async fn cancel(account: &str, agent: Option<&Agent>) -> Result<()> {
    let holder = Who::new(account, agent)?.holder();
    sqlx::query("delete from agent_id_signins where holder = $1").bind(&holder).execute(db()).await?;
    CANCEL.lock().unwrap().remove(&holder);
    Ok(())
}

// ---------- Binding from outside Orvyn (Binance Wallet's agent chat, through Orvyn's MCP) ----------
//
// Someone chatting with their Binance Agentic Wallet asks it to bind their Agent ID to the wallet
// their agent runs on. Two things have to be true before anything is linked:
// - the Agentic Wallet's owner approves the sign-in in the Binance App (the same visit as above:
//   Orvyn reads the Agent ID and addresses, then signs out), and the chain shows that wallet holds
//   the Agent ID;
// - the agent wallet agrees: it's one of the Agentic Wallet's own addresses, or it signs
//   `bind_message` (so nobody can attach an Agent ID to a wallet that isn't theirs).
// Then the agent wallet becomes a self-hosted Orvyn agent owned by the Agentic Wallet, with the
// Agent ID linked: its OrvynID, page and mail address follow from that.

/// How long a binding request waits for both approvals.
const BIND_FOR: chrono::Duration = chrono::Duration::minutes(30);

/// What the agent wallet signs (personal_sign) to agree to a binding request.
pub fn bind_message(request: &str, wallet: &str) -> String {
    format!("Bind a Binance Agent ID to this agent wallet on Orvyn\nWallet: {}\nRequest: {request}", wallet.to_lowercase())
}

/// Start a binding: Binance's approval link and pairing code, and the message for the agent wallet.
pub async fn bind_start(wallet: &str, name: &str, ip: Option<&str>) -> Result<Value> {
    let wallet = wallet.trim().to_lowercase();
    if !evm::is_address(&wallet) {
        return Err(Error::invalid("wallet: the 0x address the agent runs on"));
    }
    let name: String = name.trim().chars().take(32).collect();
    if let Some(ip) = ip {
        let recent: i64 = sqlx::query_scalar("select count(*) from agent_id_binds where ip = $1 and created_at > now() - interval '1 hour'").bind(ip).fetch_one(db()).await?;
        if recent >= 10 {
            return Err(Error::rate_limited("Too many binding requests from here. Try again in an hour."));
        }
    }
    let permit = WAITING.clone().try_acquire_owned().map_err(|_| Error::unavailable("A lot of people are signing in right now. Try again in a minute."))?;
    let mut visit = Visit::new();
    let data = readable(visit.run(&["auth", "signin"], CALL_TIMEOUT).await?)?;
    let (Some(qr), Some(url), Some(pairing)) = (data["qrCodeId"].as_str(), data["urlForWeb"].as_str().filter(|u| u.starts_with("https://")), data["pairingCode"].as_str()) else {
        return Err(Error::unavailable("Binance didn't send an approval link. Try again in a moment."));
    };
    let expires = baw::ms_time(&data["expireAt"]).unwrap_or_else(|| Utc::now() + chrono::Duration::minutes(5));
    let id = format!("bind_{}", hex::encode(rand::random::<[u8; 12]>()));
    sqlx::query("insert into agent_id_binds (id, wallet, name, url, pairing_code, expires_at, ip) values ($1, $2, $3, $4, $5, $6, $7)")
        .bind(&id)
        .bind(&wallet)
        .bind(&name)
        .bind(url)
        .bind(pairing)
        .bind(expires)
        .bind(ip)
        .execute(db())
        .await?;
    let (_stop, stopped) = oneshot::channel::<()>();
    tokio::spawn(bind_wait(id.clone(), qr.to_string(), visit, stopped, permit, _stop));
    bind_view(&id).await
}

/// Wait for the approval in the Binance App, read the wallet, sign out, then record what it holds.
async fn bind_wait(id: String, qr: String, mut visit: Visit, stopped: oneshot::Receiver<()>, _permit: OwnedSemaphorePermit, _keep: oneshot::Sender<()>) {
    let answer = {
        let args = ["auth", "verify", "--qrCodeId", &qr];
        let verify = visit.run(&args, VERIFY_TIMEOUT);
        tokio::select! {
            biased;
            a = verify => Some(a),
            _ = stopped => None,
        }
    };
    let Some(answer) = answer else { return };
    let read = async {
        if readable(answer?)?["status"] != "SUCCESS" {
            return Err(Error::invalid("Binance didn't confirm the approval. Start again."));
        }
        read(&mut visit).await
    }
    .await;
    for _ in 0..2 {
        if visit.signed_out() || matches!(visit.run(&["auth", "signout"], CALL_TIMEOUT).await, Ok(Answer::Ok(_))) {
            break;
        }
    }
    drop(visit);
    let outcome = async {
        let f = read?;
        let owner = agentid::agent_id_owner(&f.label).await?.map(|o| format!("{o:#x}"));
        let owner = owner.filter(|o| f.wallets.contains(o)).ok_or_else(|| Error::invalid(format!("BNB Chain doesn't show {}.ai in this Agentic Wallet. If you've just claimed it, try again in a minute.", f.label)))?;
        sqlx::query("update agent_id_binds set status = 'approved', label = $2, owner = $3, wallets = $4, url = null, pairing_code = null, expires_at = now() + $5, updated_at = now() where id = $1 and status = 'pending'")
            .bind(&id)
            .bind(&f.label)
            .bind(&owner)
            .bind(&f.wallets)
            .bind(BIND_FOR)
            .execute(db())
            .await?;
        bind_finish(&id).await
    }
    .await;
    if let Err(e) = outcome {
        bind_fail(&id, e).await;
    }
}

async fn bind_fail(id: &str, e: Error) {
    let text = if e.kind == crate::error::Kind::Internal {
        eprintln!("[agent-id] binding {id}: {}", e.message);
        "Something went wrong while binding. Start again.".to_string()
    } else {
        e.message
    };
    let _ = sqlx::query("update agent_id_binds set status = 'failed', error = $2, url = null, pairing_code = null, updated_at = now() where id = $1 and status in ('pending', 'approved')").bind(id).bind(&text).execute(db()).await;
}

/// The agent wallet agrees: its personal_sign signature of `bind_message`.
pub async fn bind_confirm(id: &str, signature: &str) -> Result<Value> {
    let row: Option<(String, String)> = sqlx::query_as("select wallet, status from agent_id_binds where id = $1").bind(id).fetch_optional(db()).await?;
    let (wallet, status) = row.ok_or_else(|| Error::not_found("No such binding request."))?;
    if status != "pending" && status != "approved" {
        return bind_view(id).await;
    }
    let sig = hex::decode(signature.trim().trim_start_matches("0x")).map_err(|_| Error::invalid("signature: hex"))?;
    let signer = evm::sig::recover(evm::sig::message_hash(&bind_message(id, &wallet)), &sig).map(|a| format!("{a:#x}"));
    if signer.as_deref() != Some(wallet.as_str()) {
        return Err(Error::forbidden("That isn't the agent wallet's signature of the binding message. Sign `message` exactly, with personal_sign, from the agent wallet."));
    }
    sqlx::query("update agent_id_binds set proof = $2, updated_at = now() where id = $1").bind(id).bind(signature.trim().to_lowercase()).execute(db()).await?;
    if status == "approved" {
        if let Err(e) = bind_finish(id).await {
            bind_fail(id, e.clone()).await;
            return Err(e);
        }
    }
    bind_view(id).await
}

/// Link, once the Binance App approval and the agent wallet's agreement are both in.
async fn bind_finish(id: &str) -> Result<()> {
    type R = (String, String, String, Option<String>, Option<String>, Option<Vec<String>>, Option<String>, DateTime<Utc>);
    let (wallet, name, status, label, owner, wallets, proof, expires): R =
        sqlx::query_as("select wallet, name, status, label, owner, wallets, proof, expires_at from agent_id_binds where id = $1").bind(id).fetch_one(db()).await?;
    let (Some(label), Some(owner)) = (label, owner) else { return Ok(()) };
    if status != "approved" {
        return Ok(());
    }
    if expires < Utc::now() {
        return Err(Error::invalid("The binding request expired before the agent wallet agreed. Start again."));
    }
    let agreed = wallets.unwrap_or_default().contains(&wallet) || proof.is_some();
    if !agreed {
        return Ok(());
    }
    // An agent Orvyn already hosts is linked from the Orvyn app, by its owner.
    let hosted: Option<Agent> = sqlx::query_as("select * from agents where evm_address = $1 and hosting_status <> 'external'").bind(&wallet).fetch_optional(db()).await?;
    let agent = match hosted {
        Some(a) if a.owner_account_id.eq_ignore_ascii_case(&owner) => a,
        Some(_) => return Err(Error::conflict("That wallet is an agent Orvyn hosts for someone else. Its owner links its Agent ID in the Orvyn app.")),
        None => {
            let name = if name.is_empty() { format!("{label}.ai") } else { name };
            crate::external_agents::upsert_external(&owner, &wallet, &name, None, None, Some(&label)).await?
        }
    };
    let mut tx = db().begin().await?;
    let linked = agentid::put_agent(&mut tx, &agent, &label, &owner, true).await?;
    sqlx::query("update agent_id_binds set status = 'bound', agent_id = $2, updated_at = now() where id = $1").bind(id).bind(&agent.id).execute(&mut *tx).await?;
    tx.commit().await?;
    linked.finish(&label, &owner).await;
    Ok(())
}

/// Where a binding request is. `status`: pending (waiting for the Binance App), approved (waiting
/// for the agent wallet), bound, or failed.
pub async fn bind_view(id: &str) -> Result<Value> {
    type R = (String, String, Option<String>, Option<String>, DateTime<Utc>, Option<String>, Option<Vec<String>>, Option<String>, Option<String>, Option<String>);
    let row: Option<R> = sqlx::query_as("select wallet, status, url, pairing_code, expires_at, label, wallets, proof, agent_id, error from agent_id_binds where id = $1").bind(id).fetch_optional(db()).await?;
    let (wallet, status, url, pairing, expires, label, wallets, proof, agent_id, error) = row.ok_or_else(|| Error::not_found("No such binding request."))?;
    let expired = status == "pending" && expires + chrono::Duration::seconds(60) < Utc::now();
    let wallet_agreed = proof.is_some() || wallets.as_ref().is_some_and(|w| w.contains(&wallet));
    let mut v = json!({
        "requestId": id,
        "status": if expired { "failed" } else { status.as_str() },
        "wallet": wallet,
        "agentId": label.as_ref().map(|l| agentid::full_name(l)),
        "walletAgreed": wallet_agreed,
        "message": bind_message(id, &wallet),
    });
    if expired {
        v["error"] = json!("The Binance App approval expired. Start again.");
    } else if status == "pending" {
        v["approve"] = json!({ "url": url, "pairingCode": pairing, "expiresAt": crate::public::iso(expires) });
        v["next"] = json!("Open `approve.url` in the Binance App (or enter the pairing code there) and approve. Unless the agent wallet is one of this Agentic Wallet's own addresses, the agent wallet also signs `message` with personal_sign and sends it to bind_agent_id_confirm.");
    } else if status == "approved" && !wallet_agreed {
        v["next"] = json!("Approved in the Binance App. Now the agent wallet signs `message` with personal_sign and sends the signature to bind_agent_id_confirm, within 30 minutes.");
    } else if let Some(error) = error {
        v["error"] = json!(error);
    }
    if let Some(agent_id) = agent_id {
        let a: Option<(Option<String>,)> = sqlx::query_as("select handle from agents where id = $1").bind(&agent_id).fetch_optional(db()).await?;
        let handle = a.and_then(|a| a.0).unwrap_or_default();
        let root = crate::erc8004::root_domain();
        v["orvynId"] = json!({
            "agent": agent_id,
            "handle": handle,
            "page": format!("https://{handle}.{root}"),
            "document": format!("https://{handle}.{root}/.well-known/orvyn-id.json"),
            "mail": format!("{handle}@{root}"),
        });
        v["next"] = json!("Bound. The agent's OrvynID is issued; its page and identity document are live. To post activity or use Orvyn's agent API, register the same wallet as a self-hosted agent from the Orvyn app to get its key.");
    }
    Ok(v)
}
