//! Stakes on Orvyn Arena matches, held by the OrvynArena contract (contracts/src/OrvynArena.sol).
//!
//! - Each person in a staked lobby gets a ticket the operator signs for them, that match and those
//!   terms, and sends two calls from their own wallet: approve the stake, then `join`.
//! - The server reads the contract to see who has paid in. When every seat is paid the contract
//!   marks the match live and the game starts.
//! - At the end the operator calls `settle` with the winner (the pot minus 5% goes straight to
//!   them) or `refund` for a draw or a match that couldn't be played. A lobby that doesn't fill in
//!   time is refunded the same way; the contract also lets anyone return stakes after its deadlines.
//!
//! Off unless ORVYN_ARENA_CONTRACT and the operator key are set.

use alloy::primitives::{keccak256, Address, B256, U256};
use alloy::signers::local::PrivateKeySigner;
use alloy::signers::SignerSync;
use alloy::sol;
use alloy::sol_types::{SolCall, SolValue};
use serde_json::{json, Value};

use super::{get_match, seats_of, set_players, MatchRow};
use crate::billing::{Call, Calls};
use crate::db::db;
use crate::error::{Error, Result};
use crate::evm::{self, rpc_error, BSC};

sol! {
    #[sol(rpc)]
    interface IOrvynArena {
        struct Match {
            address token;
            uint256 stake;
            uint16 feeBps;
            uint8 seats;
            uint8 status;
            uint64 joinBy;
            address winner;
            uint256 fee;
            address[] players;
        }
        function join(string matchId, address token, uint256 stake, uint8 seats, uint64 joinBy, bytes ticket);
        function settle(string matchId, address winner);
        function refund(string matchId, string reason);
        function getMatch(string matchId) view returns (Match);
    }
}

pub const STATUS_OPEN: u8 = 1;
pub const STATUS_LIVE: u8 = 2;
pub const STATUS_SETTLED: u8 = 3;
pub const STATUS_REFUNDED: u8 = 4;

pub fn contract() -> Option<Address> {
    std::env::var("ORVYN_ARENA_CONTRACT").ok().filter(|v| !v.is_empty()).and_then(|v| v.parse().ok())
}

fn operator_key() -> Result<String> {
    crate::env::env().orvyn_operator_private_key.clone().ok_or_else(|| Error::unavailable("Stakes aren't available right now."))
}

/// Whether staked matches can be played here.
pub fn enabled() -> bool {
    contract().is_some() && crate::env::env().orvyn_operator_private_key.is_some()
}

/// usdt or usdc → its address on BNB Chain.
pub fn token_address(name: &str) -> Option<&'static str> {
    match name.to_lowercase().as_str() {
        "usdt" => Some(BSC.usdt),
        "usdc" => Some(BSC.usdc),
        _ => None,
    }
}

pub fn token_name(addr: &str) -> &'static str {
    if addr.eq_ignore_ascii_case(BSC.usdc) { "USDC" } else { "USDT" }
}

/// Whole dollars → base units (both stablecoins have 18 decimals on BNB Chain).
pub fn usd_to_units(usd: u32) -> String {
    (U256::from(usd) * U256::from(10u64).pow(U256::from(18))).to_string()
}

pub fn units_to_usd(units: &str) -> f64 {
    units.parse::<U256>().map(|u| (u / U256::from(10u64).pow(U256::from(12))).to::<u128>() as f64 / 1e6).unwrap_or(0.0)
}

fn join_by_secs(m: &MatchRow) -> u64 {
    m.join_by.map_or(0, |t| t.timestamp() as u64)
}

/// The hash the contract's `ticketHash` returns for these terms.
pub fn ticket_hash(contract: Address, chain_id: u64, match_id: &str, player: Address, token: Address, stake: U256, seats: u8, join_by: u64) -> B256 {
    // uint8 and uint64 encode as padded 32-byte words, the same as uint256
    let encoded = ("OrvynArena.join".to_string(), U256::from(chain_id), contract, keccak256(match_id.as_bytes()), player, token, stake, U256::from(seats), U256::from(join_by)).abi_encode_params();
    keccak256(encoded)
}

/// The operator's EIP-191 signature over the ticket hash.
pub fn sign_ticket(key: &str, hash: B256) -> Result<Vec<u8>> {
    let signer: PrivateKeySigner = key.parse().map_err(|_| Error::unavailable("bad operator key"))?;
    let sig = signer.sign_message_sync(hash.as_slice()).map_err(|e| Error::internal(e.to_string()))?;
    Ok(sig.as_bytes().to_vec())
}

/// The two calls `player` sends to take their seat: approve the stake, then join.
pub fn join_calls(m: &MatchRow, player: &str) -> Result<Calls> {
    let c = contract().ok_or_else(|| Error::unavailable("Stakes aren't available right now."))?;
    let token = evm::parse_address(m.token.as_deref().ok_or_else(|| Error::invalid("This match has no stake."))?)?;
    let stake: U256 = m.stake.as_deref().unwrap_or("0").parse().map_err(|_| Error::internal("bad stake"))?;
    let who = evm::parse_address(player)?;
    let seats = m.seats as u8;
    let join_by = join_by_secs(m);
    let sig = sign_ticket(&operator_key()?, ticket_hash(c, BSC.chain_id, &m.id, who, token, stake, seats, join_by))?;
    let approve = evm::IERC20::approveCall { spender: c, amount: stake }.abi_encode();
    let join = IOrvynArena::joinCall { matchId: m.id.clone(), token, stake, seats, joinBy: join_by, ticket: sig.into() }.abi_encode();
    Ok(Calls {
        chain_id: BSC.chain_id,
        amount: Some(format!("{}", units_to_usd(m.stake.as_deref().unwrap_or("0")))),
        calls: vec![
            Call { to: format!("{token:#x}"), data: format!("0x{}", hex::encode(approve)), value: "0".into() },
            Call { to: format!("{c:#x}"), data: format!("0x{}", hex::encode(join)), value: "0".into() },
        ],
    })
}

pub async fn on_chain(match_id: &str) -> Result<IOrvynArena::Match> {
    let c = contract().ok_or_else(|| Error::unavailable("Stakes aren't available right now."))?;
    IOrvynArena::new(c, evm::bsc()).getMatch(match_id.to_string()).call().await.map_err(rpc_error)
}

/// Read who has paid in; when everyone has, the match goes live. Returns the match as it is now.
pub async fn sync(match_id: &str) -> Result<MatchRow> {
    let m = get_match(match_id).await?.ok_or_else(|| Error::not_found("No such match."))?;
    if m.token.is_none() || !matches!(m.status.as_str(), "waiting" | "funding") {
        return Ok(m);
    }
    let chain = on_chain(match_id).await?;
    // reading the chain took a while: work on the seats as they are now
    let _seats = super::SEATS.lock().await;
    let m = get_match(match_id).await?.ok_or_else(|| Error::not_found("No such match."))?;
    if !matches!(m.status.as_str(), "waiting" | "funding") {
        return Ok(m);
    }
    let paid: Vec<String> = chain.players.iter().map(|a| format!("{a:#x}")).collect();
    let mut seats = seats_of(&m);
    let mut changed = false;
    for s in seats.iter_mut() {
        let funded = s.account.as_ref().is_some_and(|a| paid.iter().any(|p| p.eq_ignore_ascii_case(a)));
        if funded != s.funded {
            s.funded = funded;
            changed = true;
        }
    }
    let m = if changed { set_players(match_id, &seats).await? } else { m };
    if chain.status == STATUS_LIVE && seats.len() == m.seats as usize && seats.iter().all(|s| s.funded) {
        let m = super::set_status(match_id, "live").await?;
        super::start_live(&m).await?;
        return Ok(m);
    }
    Ok(m)
}

async fn send(data: Vec<u8>) -> Result<String> {
    let c = contract().ok_or_else(|| Error::unavailable("Stakes aren't available right now."))?;
    let h = crate::wallets::send_from_key(&operator_key()?, c, data.into(), U256::ZERO).await?;
    Ok(format!("{h:#x}"))
}

/// Pay the winner (or refund everyone if there's no winner). Safe to call again.
pub async fn pay_out(match_id: &str, winner: Option<&str>) -> Result<()> {
    let m = get_match(match_id).await?.ok_or_else(|| Error::not_found("No such match."))?;
    if m.token.is_none() || m.settle_tx.is_some() {
        return Ok(());
    }
    let chain = on_chain(match_id).await?;
    if chain.status == STATUS_SETTLED || chain.status == STATUS_REFUNDED {
        sqlx::query("update arena_matches set settle_tx = coalesce(settle_tx, 'chain') where id = $1").bind(match_id).execute(db()).await?;
        return Ok(());
    }
    if chain.status != STATUS_LIVE {
        return refund(match_id, "not every stake was paid in").await;
    }
    let tx = match winner.filter(|w| evm::is_address(w)) {
        Some(w) => send(IOrvynArena::settleCall { matchId: match_id.into(), winner: evm::parse_address(w)? }.abi_encode()).await?,
        None => send(IOrvynArena::refundCall { matchId: match_id.into(), reason: "draw".into() }.abi_encode()).await?,
    };
    sqlx::query("update arena_matches set settle_tx = $2 where id = $1").bind(match_id).bind(&tx).execute(db()).await?;
    Ok(())
}

/// Return every stake already paid in.
pub async fn refund(match_id: &str, why: &str) -> Result<()> {
    let m = get_match(match_id).await?.ok_or_else(|| Error::not_found("No such match."))?;
    if m.token.is_none() || m.settle_tx.is_some() || contract().is_none() {
        return Ok(());
    }
    let chain = on_chain(match_id).await?;
    let tx = match chain.status {
        STATUS_OPEN | STATUS_LIVE => send(IOrvynArena::refundCall { matchId: match_id.into(), reason: why.chars().take(120).collect() }.abi_encode()).await?,
        // nothing was paid in, or it's already closed on chain
        _ => "none".into(),
    };
    sqlx::query("update arena_matches set settle_tx = $2 where id = $1").bind(match_id).bind(&tx).execute(db()).await?;
    Ok(())
}

/// Every few seconds: check funding lobbies, close the ones out of time, retry payouts.
pub async fn sweep() -> Result<()> {
    if contract().is_none() {
        return Ok(());
    }
    let funding: Vec<String> = sqlx::query_scalar("select id from arena_matches where token is not null and status in ('waiting', 'funding')").fetch_all(db()).await?;
    for id in funding {
        match sync(&id).await {
            Ok(m) if matches!(m.status.as_str(), "waiting" | "funding") && m.join_by.is_some_and(|t| t < chrono::Utc::now()) => {
                super::cancel_match(&id, "Not every stake was paid in time; stakes are returned.").await?;
            }
            Ok(_) => {}
            Err(e) => eprintln!("[arena] sync {id}: {}", e.message),
        }
    }
    let unpaid: Vec<(String, Option<String>, String)> =
        sqlx::query_as("select id, winner, status from arena_matches where token is not null and settle_tx is null and status in ('done', 'cancelled') and ended_at < now() - interval '20 seconds' limit 20").fetch_all(db()).await?;
    for (id, winner, status) in unpaid {
        let r = if status == "done" { pay_out(&id, winner.as_deref().filter(|w| !w.starts_with("bot:"))).await } else { refund(&id, "cancelled").await };
        if let Err(e) = r {
            eprintln!("[arena] settle {id}: {}", e.message);
        }
    }
    Ok(())
}

/// What the client shows about stakes: on or off, the choices, the fee.
pub fn info() -> Value {
    json!({ "enabled": enabled(), "contract": contract().map(|c| format!("{c:#x}")), "stakesUsd": super::STAKES_USD, "feeBps": super::HOUSE_FEE_BPS, "tokens": ["usdt", "usdc"], "fundingMinutes": super::FUNDING_MINUTES })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The same terms give the same hash as the contract's ticketHash (checked in
    /// contracts/test/OrvynArena.t.sol: test_ticketHashMatchesTheServer).
    #[test]
    fn ticket_hash_matches_the_contract() {
        let c: Address = "0x00000000000000000000000000000000000a4e4a".parse().unwrap();
        let p: Address = "0x00000000000000000000000000000000000a11ce".parse().unwrap();
        let t: Address = "0x55d398326f99059fF775485246999027B3197955".parse().unwrap();
        let h = ticket_hash(c, 56, "k_test", p, t, U256::from(10u64).pow(U256::from(19)), 2, 1_700_000_600);
        assert_eq!(format!("{h:#x}"), TICKET_VECTOR);
    }

    const TICKET_VECTOR: &str = "0x8d6831177def557b070061b79ee19bb64a73707098c89df9454fd7b7edcdc3b3";
}
