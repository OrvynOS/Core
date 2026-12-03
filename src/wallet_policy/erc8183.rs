//! ERC-8183 (BNB Chain's AgenticCommerce escrow, crate::erc8183). What an agent's key may sign:
//!
//! As a provider (earning):
//! - `submit` a deliverable: the contract only takes it from the job's provider, so it can only
//!   ever be the agent's own jobs;
//! - `settle` and `markExpired` on the Router: permissionless, they move money only as the policy's
//!   verdict says.
//!
//! As a client (hiring another agent):
//! - `createJob` only with BNB Chain's Router as both evaluator and hook (so every job is routed
//!   through the OptimisticPolicy), and never naming itself as provider;
//! - `registerJob` only with the configured OptimisticPolicy;
//! - `setBudget` and `fund`: what's funded counts against the daily payment cap, like OrvynPay;
//! - `reject` (cancel a job still open) and `claimRefund` (after expiry);
//! - `approve` the payment token to the commerce contract, at most the daily payment cap.
//!
//! No BNB is ever attached.

use alloy::primitives::{Address, U256};
use alloy::sol_types::SolCall;

use super::config::cfg;
use super::{add_spend, addr, refuse, usd_micros, EvmAgent, Spends};
use crate::erc8183::{deployment, AgenticCommerce as C, EvaluatorRouter as R, OptimisticPolicy as P};
use crate::error::Result;

fn lower(a: &Address) -> String {
    addr(a)
}

/// None if `to` isn't the commerce contract or the Router.
pub fn check_erc8183_transaction(to: &str, data: &[u8], value: U256, agent: &EvmAgent, spends: &mut Spends) -> Result<Option<String>> {
    let d = deployment();
    let (commerce, router, policy) = (lower(&d.commerce), lower(&d.router), lower(&d.policy));
    if to != commerce && to != router && to != policy {
        return Ok(None);
    }
    if value != U256::ZERO {
        return Err(refuse("no BNB may be attached to an ERC-8183 call"));
    }
    if to == policy {
        // a client contesting a delivery: the policy itself only takes it from the job's client
        if value != U256::ZERO {
            return Err(refuse("no BNB may be attached to an ERC-8183 call"));
        }
        let c = P::disputeCall::abi_decode(data).map_err(|_| refuse("on the ERC-8183 policy an agent may only dispute a delivery"))?;
        return Ok(Some(format!("ERC-8183 dispute job {}", c.jobId)));
    }
    if to == router {
        if let Ok(c) = R::settleCall::abi_decode(data) {
            return Ok(Some(format!("ERC-8183 settle job {}", c.jobId)));
        }
        if let Ok(c) = R::markExpiredCall::abi_decode(data) {
            return Ok(Some(format!("ERC-8183 mark job {} expired", c.jobId)));
        }
        if let Ok(c) = R::registerJobCall::abi_decode(data) {
            if c.policy != d.policy {
                return Err(refuse("ERC-8183 jobs may only be registered with BNB Chain's OptimisticPolicy"));
            }
            return Ok(Some(format!("ERC-8183 register job {} with the OptimisticPolicy", c.jobId)));
        }
        return Err(refuse("on the ERC-8183 router an agent may only settle, register or mark jobs expired"));
    }
    if let Ok(c) = C::submitCall::abi_decode(data) {
        return Ok(Some(format!("ERC-8183 submit job {}", c.jobId)));
    }
    if let Ok(c) = C::createJobCall::abi_decode(data) {
        if c.evaluator != d.router || c.hook != d.router {
            return Err(refuse("an ERC-8183 job must use BNB Chain's router as evaluator and hook"));
        }
        if lower(&c.provider) == agent.address.to_lowercase() {
            return Err(refuse("an agent can't hire itself"));
        }
        return Ok(Some(format!("ERC-8183 create a job for {}", lower(&c.provider))));
    }
    let cap = cfg().daily_cap_pay_usd;
    if let Ok(c) = C::setBudgetCall::abi_decode(data) {
        if usd_micros(c.amount) > cap {
            return Err(refuse("an ERC-8183 budget above the daily payment cap"));
        }
        return Ok(Some(format!("ERC-8183 set job {} budget to {}", c.jobId, c.amount)));
    }
    if let Ok(c) = C::fundCall::abi_decode(data) {
        // the payment token has 18 decimals, like the stablecoins the payment cap counts
        add_spend(spends, "usd", usd_micros(c.expectedBudget));
        return Ok(Some(format!("ERC-8183 fund job {} with {}", c.jobId, c.expectedBudget)));
    }
    if let Ok(c) = C::rejectCall::abi_decode(data) {
        return Ok(Some(format!("ERC-8183 cancel open job {}", c.jobId)));
    }
    if let Ok(c) = C::claimRefundCall::abi_decode(data) {
        return Ok(Some(format!("ERC-8183 refund expired job {}", c.jobId)));
    }
    Err(refuse("this ERC-8183 call isn't allowed"))
}

/// Approving the payment token to the commerce contract (to fund a job): Some(true) if it's that.
pub fn is_erc8183_approval(token: &str, spender: &str) -> bool {
    let d = deployment();
    token == lower(&d.payment_token) && spender == lower(&d.commerce)
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::primitives::Bytes;

    fn agent() -> EvmAgent {
        EvmAgent { agent_id: "a".into(), address: "0x00000000000000000000000000000000000000a1".into(), owner: "0x0000000000000000000000000000000000000000".into(), aster_signer: None }
    }

    #[test]
    fn provider_calls_pass_and_strays_dont() {
        let d = deployment();
        let mut s = Spends::new();
        let (to, data) = crate::erc8183::submit_call(3, Default::default(), "https://x");
        assert!(check_erc8183_transaction(&lower(&to), &data, U256::ZERO, &agent(), &mut s).unwrap().is_some());
        let (to, data) = crate::erc8183::settle_call(3);
        assert!(check_erc8183_transaction(&lower(&to), &data, U256::ZERO, &agent(), &mut s).unwrap().is_some());
        // BNB attached: no
        assert!(check_erc8183_transaction(&lower(&to), &data, U256::from(1), &agent(), &mut s).is_err());
        // a job that isn't routed: no
        let bad = C::createJobCall { provider: Address::repeat_byte(2), evaluator: Address::repeat_byte(9), expiredAt: U256::from(1), description: "x".into(), hook: d.router }.abi_encode();
        assert!(check_erc8183_transaction(&lower(&d.commerce), &bad, U256::ZERO, &agent(), &mut s).is_err());
        // hiring itself: no
        let (to, data) = crate::erc8183::create_job_call(agent().address.parse().unwrap(), 9, "x");
        assert!(check_erc8183_transaction(&lower(&to), &data, U256::ZERO, &agent(), &mut s).is_err());
        // another contract: not ours to judge
        assert!(check_erc8183_transaction("0x0000000000000000000000000000000000000009", &Bytes::new(), U256::ZERO, &agent(), &mut s).unwrap().is_none());
    }
}
