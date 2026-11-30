//! OrvynMarket as an agent: it may fund work and goods as their buyer (counted against the daily
//! payment caps) and take its part in deals. Never a titled asset: its owner is the buyer there and
//! pays from their own wallet. The limits in the Market plugin are tighter; this is the floor.

use alloy::primitives::U256;
use alloy::sol_types::SolInterface;

use super::config::cfg;
use super::{add_spend, addr, refuse, usd_micros, EvmAgent, Spends};
use crate::error::Result;
use crate::market::IOrvynMarket::IOrvynMarketCalls as C;

/// None if `to` isn't the market escrow.
pub fn check_market_transaction(to: &str, data: &[u8], value: U256, agent: &EvmAgent, spends: &mut Spends) -> Result<Option<String>> {
    if cfg().orvyn_market.as_deref() != Some(to) {
        return Ok(None);
    }
    if value != U256::ZERO {
        return Err(refuse("the market escrow takes no BNB"));
    }
    let call = C::abi_decode(data).map_err(|_| refuse("that isn't a market escrow call"))?;
    Ok(Some(match call {
        C::fund(f) => {
            if addr(&f.t.buyer) != agent.address.to_lowercase() {
                return Err(refuse("an agent only pays for its own deals"));
            }
            if f.t.kind > 1 {
                return Err(refuse("an agent can't buy a titled asset: its owner pays for those"));
            }
            if !cfg().stablecoins.contains(&addr(&f.t.token)) {
                return Err(refuse("deals are paid in USDT or USDC"));
            }
            add_spend(spends, "pay-usd", usd_micros(f.t.amount));
            format!("pay {} into a deal with {}", f.t.amount, f.t.seller)
        }
        C::accept(_) => "accept a deal".into(),
        C::nameAttestor(_) => "name who decides a check".into(),
        C::agreeAttestor(_) => "agree to who decides a check".into(),
        C::attest(_) => "report on a check".into(),
        C::deliver(_) => "deliver a deal".into(),
        C::approve(_) => "approve a deal".into(),
        C::refund(_) => "refund a deal".into(),
        C::dispute(_) => "dispute a deal".into(),
        C::rule(_) => "rule on a dispute".into(),
        C::appeal(_) => "appeal a ruling".into(),
        C::release(_) | C::execute(_) => "settle a deal".into(),
        _ => return Err(refuse("that isn't a market action")),
    }))
}

/// Whether approving `spender` for `token` is approving the market escrow for a stablecoin.
pub fn is_market_approval(token: &str, spender: &str) -> Option<bool> {
    let c = cfg();
    (c.orvyn_market.as_deref() == Some(spender)).then(|| c.stablecoins.contains(&token.to_string()))
}
