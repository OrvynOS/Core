//! Binding a Binance Agent ID to the wallet an agent runs on, from outside Orvyn: through Orvyn's
//! MCP server, its HTTP API, or an agent with Binance's Agentic Wallet skill. Two signatures of the
//! same EIP-712 typed data (`agent_id_proof`), nothing else:
//! - the wallet that holds the Agent ID (BNB Chain decides which, now and again when it's bound):
//!   Binance's Agentic Wallet signs it with `baw sign-message` (Developer Mode);
//! - the agent's wallet, unless it's the same one, so nobody can attach an Agent ID to a wallet
//!   that isn't theirs.
//!
//! Orvyn never signs in to the Agentic Wallet and never sees a QR code, pairing code or session.
//! Then the agent wallet becomes a self-hosted Orvyn agent owned by the Agent ID's wallet, with the
//! Agent ID linked: its OrvynID, page and mail address follow from that.

use chrono::{DateTime, Utc};
use serde_json::{json, Value};

use crate::agent_id_proof::{self as proof, Action, Request};
use crate::agentid;
use crate::db::{db, Agent};
use crate::error::{Error, Result};
use crate::evm;

/// Start a binding: the typed data both wallets sign.
pub async fn bind_start(wallet: &str, agent_id: &str, name: &str, ip: Option<&str>) -> Result<Value> {
    let wallet = wallet.trim().to_lowercase();
    if !evm::is_address(&wallet) {
        return Err(Error::invalid("wallet: the 0x address the agent runs on"));
    }
    let label = agentid::agent_id_label(agent_id).ok_or_else(|| Error::invalid("agentId: the Agent ID to bind, like alice.ai"))?;
    if let Some(why) = crate::public::validate_handle(&label) {
        return Err(Error::invalid(format!("{label}.ai can't be used as an Orvyn address: {why}")));
    }
    let name: String = name.trim().chars().take(32).collect();
    if let Some(ip) = ip {
        let recent: i64 = sqlx::query_scalar("select count(*) from agent_id_binds where ip = $1 and created_at > now() - interval '1 hour'").bind(ip).fetch_one(db()).await?;
        if recent >= 20 {
            return Err(Error::rate_limited("Too many binding requests from here. Try again in an hour."));
        }
    }
    let holder = agentid::agent_id_owner(&label).await?.map(|o| format!("{o:#x}")).ok_or_else(|| Error::invalid(format!("{label}.ai isn't a registered Agent ID. Claim it in the Binance App first.")))?;
    let r = Request::new(Action::Bind, &label, &holder, &wallet);
    let id = format!("bind_{}", hex::encode(rand::random::<[u8; 12]>()));
    sqlx::query("insert into agent_id_binds (id, wallet, name, label, owner, nonce, issued_at, expires_at, ip) values ($1, $2, $3, $4, $5, $6, $7, now() + make_interval(secs => $8), $9)")
        .bind(&id)
        .bind(&wallet)
        .bind(&name)
        .bind(&label)
        .bind(&holder)
        .bind(&r.nonce)
        .bind(r.issued_at)
        .bind(proof::MAX_AGE_SECS as f64)
        .bind(ip)
        .execute(db())
        .await?;
    bind_view(&id).await
}

type Row = (String, String, String, Option<String>, Option<String>, Option<String>, i64, Option<String>, Option<String>, Option<String>, DateTime<Utc>);

async fn row(id: &str) -> Result<Row> {
    let r: Option<Row> = sqlx::query_as("select wallet, name, status, label, owner, nonce, coalesce(issued_at, 0), holder_proof, proof, agent_id, expires_at from agent_id_binds where id = $1").bind(id).fetch_optional(db()).await?;
    r.ok_or_else(|| Error::not_found("No such binding request."))
}

fn request(wallet: &str, label: &str, holder: &str, nonce: &str, issued_at: i64) -> Request {
    Request { action: Action::Bind, label: label.to_string(), holder: holder.to_string(), target: wallet.to_string(), nonce: nonce.to_string(), issued_at }
}

/// A signature of the typed data, from the Agent ID's wallet or the agent's.
pub async fn bind_confirm(id: &str, signature: &str, recovery: Option<&str>) -> Result<Value> {
    let (wallet, _, status, label, holder, nonce, issued_at, ..) = row(id).await?;
    if status != "pending" {
        return bind_view(id).await;
    }
    let (Some(label), Some(holder), Some(nonce)) = (label, holder, nonce) else {
        return Err(Error::invalid("This binding request is from an older version. Start again."));
    };
    let r = request(&wallet, &label, &holder, &nonce, issued_at);
    if r.expired() {
        return Err(Error::invalid("The binding request expired. Start again."));
    }
    let sig = signature.trim().to_lowercase();
    let mut matched = false;
    if r.signed_by(&holder, &sig, recovery).await? {
        sqlx::query("update agent_id_binds set holder_proof = $2, updated_at = now() where id = $1").bind(id).bind(&sig).execute(db()).await?;
        matched = true;
    }
    if wallet != holder && r.signed_by(&wallet, &sig, recovery).await? {
        sqlx::query("update agent_id_binds set proof = $2, updated_at = now() where id = $1").bind(id).bind(&sig).execute(db()).await?;
        matched = true;
    }
    if !matched {
        return Err(Error::forbidden(format!("That isn't a signature of the typed data by {holder} (the wallet that holds {label}.ai) or by the agent wallet. Sign `typedData` exactly, with EIP-712.")));
    }
    if let Err(e) = bind_finish(id).await {
        bind_fail(id, e.clone()).await;
        return Err(e);
    }
    bind_view(id).await
}

async fn bind_fail(id: &str, e: Error) {
    let text = if e.kind == crate::error::Kind::Internal {
        eprintln!("[agent-id] binding {id}: {}", e.message);
        "Something went wrong while binding. Start again.".to_string()
    } else {
        e.message
    };
    let _ = sqlx::query("update agent_id_binds set status = 'failed', error = $2, updated_at = now() where id = $1 and status = 'pending'").bind(id).bind(&text).execute(db()).await;
}

/// Link, once both wallets have signed (one, if they're the same wallet).
async fn bind_finish(id: &str) -> Result<()> {
    let (wallet, name, status, label, holder, nonce, _, holder_proof, wallet_proof, ..) = row(id).await?;
    let (Some(label), Some(holder), Some(nonce)) = (label, holder, nonce) else { return Ok(()) };
    if status != "pending" || holder_proof.is_none() || (wallet != holder && wallet_proof.is_none()) {
        return Ok(());
    }
    // The chain decides, now: the wallet that signed still holds it.
    let now = agentid::agent_id_owner(&label).await?.map(|o| format!("{o:#x}"));
    if now.as_deref() != Some(holder.as_str()) {
        return Err(Error::invalid(format!("BNB Chain no longer shows {label}.ai in the wallet that signed. Start again.")));
    }
    // The Agent ID is a person's: whoever it's linked to on Orvyn already, or else its holder (their
    // wallet is their account). The agent belongs to them and shows it ("by alice.ai").
    let linked: Option<String> = sqlx::query_scalar("select substr(holder, 6) from agent_id_links where label = $1 and holder like 'user:%'").bind(&label).fetch_optional(db()).await?;
    let owner = linked.clone().unwrap_or_else(|| holder.clone());
    // An agent Orvyn already hosts belongs to its owner, who manages it in the Orvyn app.
    let hosted: Option<Agent> = sqlx::query_as("select * from agents where evm_address = $1 and hosting_status <> 'external'").bind(&wallet).fetch_optional(db()).await?;
    let agent = match hosted {
        Some(a) if a.owner_account_id.eq_ignore_ascii_case(&owner) => a,
        Some(_) => return Err(Error::conflict("That wallet is an agent Orvyn hosts for someone else.")),
        None => {
            let name = if name.is_empty() { format!("{label}.ai") } else { name };
            crate::external_agents::upsert_external(&owner, &wallet, &name, None, None, Some(&label), true).await?
        }
    };
    let mut tx = db().begin().await?;
    let burned = sqlx::query("insert into used_nonces (nonce) values ($1) on conflict do nothing").bind(format!("agent-id:{nonce}")).execute(&mut *tx).await?;
    if burned.rows_affected() == 0 {
        return Err(Error::conflict("This binding was already used. Start again."));
    }
    if linked.is_none() {
        // links it to the holder as a person, and shows it on all their agents
        agentid::put_person(&mut tx, &label, &holder, &holder, true).await?;
    } else {
        sqlx::query("update agents set agent_id_name = $2, agent_id_verified_at = now() where id = $1").bind(&agent.id).bind(&label).execute(&mut *tx).await?;
    }
    sqlx::query("update agent_id_binds set status = 'bound', agent_id = $2, updated_at = now() where id = $1").bind(id).bind(&agent.id).execute(&mut *tx).await?;
    tx.commit().await?;
    agentid::note(&agent.id, &format!("Bound to {owner}, whose Binance Agent ID {label}.ai it shows.")).await;
    Ok(())
}

/// Where a binding request is. `status`: pending (waiting for signatures), bound, or failed.
pub async fn bind_view(id: &str) -> Result<Value> {
    let (wallet, _, status, label, holder, nonce, issued_at, holder_proof, wallet_proof, agent_id, _) = row(id).await?;
    let error: Option<String> = sqlx::query_scalar("select error from agent_id_binds where id = $1").bind(id).fetch_one(db()).await?;
    let mut v = json!({ "requestId": id, "status": status, "wallet": wallet });
    let (Some(label), Some(holder), Some(nonce)) = (label, holder, nonce) else {
        v["status"] = json!("failed");
        v["error"] = json!("This binding request is from an older version. Start again.");
        return Ok(v);
    };
    let r = request(&wallet, &label, &holder, &nonce, issued_at);
    let same = wallet == holder;
    v["agentId"] = json!(agentid::full_name(&label));
    v["holder"] = json!(holder);
    v["signed"] = json!({ "holder": holder_proof.is_some(), "wallet": same || wallet_proof.is_some() });
    if status == "pending" && r.expired() {
        v["status"] = json!("failed");
        v["error"] = json!("The binding request expired. Start again.");
    } else if status == "pending" {
        let s = r.to_sign();
        v["typedData"] = s["typedData"].clone();
        v["message"] = s["message"].clone();
        v["agenticWallet"] = s["agenticWallet"].clone();
        let waiting: Vec<&str> = [(holder_proof.is_none(), "the wallet that holds the Agent ID (`holder`, Binance's Agentic Wallet: `agenticWallet.preview`, then `execute`)"), (!same && wallet_proof.is_none(), "the agent wallet (`wallet`)")]
            .into_iter()
            .filter_map(|(w, t)| w.then_some(t))
            .collect();
        v["next"] = json!(format!("Sign `typedData` with EIP-712 (eth_signTypedData_v4) from {}, and send each signature to bind_agent_id_confirm, within 30 minutes.", waiting.join(" and from ")));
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
